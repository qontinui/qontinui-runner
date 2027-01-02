//! The WebKitGTK renderer processes this runner owns, and the retirement of
//! one whose window is gone.
//!
//! Plan `2026-12-08-runner-webview-renderer-memory-is-bounded-and-self-checked`,
//! Phases 0 and 3. On Linux a recreate used to be able to leave the old main
//! window's `WebKitWebProcess` running, holding gigabytes and more than a full
//! core, because a renderer whose main thread is busy does not act on the
//! "your page closed" message.
//!
//! Two mechanisms, in this order:
//!
//! 1. [`terminate_web_process`] asks WebKit to kill the process behind ONE
//!    view, before that view is destroyed. It is exact: WebKit knows which
//!    process serves which view, so a pop-out's renderer is never at risk.
//! 2. [`reap_after_recreate`] is the backstop. It compares the renderers that
//!    existed before the recreate with those alive a few seconds after it,
//!    and terminates a survivor only when nothing else can own it
//!    ([`judge_survivors`]). Anything ambiguous is logged, never killed.
//!
//! # Identity
//!
//! A renderer is a DIRECT child of this process whose executable is named
//! `WebKitWebProcess`. Never `comm`, which the kernel cuts to 15 characters.
//! Direct children rather than the whole subtree: WebKit spawns its processes
//! from the UI process itself, and a second runner started from a terminal
//! pane is in this runner's subtree with renderers of its own.

use crate::process_capture::process_tree::ProcessSnapshot;

/// Which WebKitGTK auxiliary process an executable is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebKitProcess {
    /// `WebKitWebProcess`: renders one or more views.
    Renderer,
    /// `WebKitNetworkProcess`: one per runner, shared by every view.
    Network,
}

/// One process, named so that a reused pid is never mistaken for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcessKey {
    pub pid: u32,
    /// `/proc/<pid>/stat` field 22, exact ([`ProcessSnapshot::start_ticks`]).
    pub start_ticks: u64,
}

/// Classify an executable path. A replaced package leaves the running image
/// as `<path> (deleted)`, which is still the same program.
pub fn classify_exe(exe: &str) -> Option<WebKitProcess> {
    let exe = exe.strip_suffix(" (deleted)").unwrap_or(exe);
    match exe.rsplit('/').next()? {
        "WebKitWebProcess" => Some(WebKitProcess::Renderer),
        "WebKitNetworkProcess" => Some(WebKitProcess::Network),
        _ => None,
    }
}

/// This runner's WebKit processes in `snapshot`, oldest first. `None` is
/// UNKNOWN: a stale or empty table, from which no absence may be concluded.
///
/// A child whose executable or start time could not be read is left out, so it
/// can never be killed. The reap may then miss it; the next sample's
/// `orphanCount` still shows it.
pub fn webkit_children(
    runner_pid: u32,
    snapshot: &ProcessSnapshot,
) -> Option<Vec<(ProcessKey, WebKitProcess)>> {
    if snapshot.is_unknown() {
        return None;
    }
    let mut found: Vec<(ProcessKey, WebKitProcess)> = snapshot
        .parent_map
        .get(&runner_pid)
        .into_iter()
        .flatten()
        .filter_map(|pid| {
            let kind = classify_exe(snapshot.exe_paths.get(pid)?)?;
            let start_ticks = *snapshot.start_ticks.get(pid)?;
            Some((
                ProcessKey {
                    pid: *pid,
                    start_ticks,
                },
                kind,
            ))
        })
        .collect();
    found.sort_by_key(|(key, _)| (key.start_ticks, key.pid));
    Some(found)
}

/// How many WebKit children [`webkit_children`] left out for want of a start
/// time. A sample missing them is partial. A child whose EXECUTABLE cannot be
/// read is not counted: that is what every zombie looks like.
pub fn unstamped_webkit_children(runner_pid: u32, snapshot: &ProcessSnapshot) -> u32 {
    let count = snapshot
        .parent_map
        .get(&runner_pid)
        .into_iter()
        .flatten()
        .filter(|pid| !snapshot.start_ticks.contains_key(pid))
        .filter(|pid| {
            snapshot
                .exe_paths
                .get(pid)
                .is_some_and(|exe| classify_exe(exe).is_some())
        })
        .count();
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// [`webkit_children`], renderers only.
pub fn renderers(runner_pid: u32, snapshot: &ProcessSnapshot) -> Option<Vec<ProcessKey>> {
    Some(
        webkit_children(runner_pid, snapshot)?
            .into_iter()
            .filter(|(_, kind)| *kind == WebKitProcess::Renderer)
            .map(|(key, _)| key)
            .collect(),
    )
}

/// What to do about the renderers that were alive before a recreate and still
/// are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurvivorVerdict {
    /// Every survivor is accounted for by a window that was not rebuilt.
    Clean,
    /// These serve no window and may be terminated.
    Orphans(Vec<ProcessKey>),
    /// At least one survivor serves no window, but which one cannot be told.
    Ambiguous { why: &'static str },
}

/// Pure decision of the backstop.
///
/// `other_webviews` is how many webviews besides the main window existed
/// before and exist now. Each may own one surviving renderer legitimately.
pub fn judge_survivors(
    before: &[ProcessKey],
    now: &[ProcessKey],
    other_webviews_before: usize,
    other_webviews_now: usize,
) -> SurvivorVerdict {
    let survivors: Vec<ProcessKey> = before.iter().copied().filter(|k| now.contains(k)).collect();
    if survivors.is_empty() {
        return SurvivorVerdict::Clean;
    }
    // No renderer is newer than the recreate, so a survivor may be the one
    // drawing the NEW main window.
    if now.iter().all(|k| before.contains(k)) {
        return SurvivorVerdict::Ambiguous {
            why: "no renderer started after the recreate, so a surviving one may serve the new window",
        };
    }
    if other_webviews_before != other_webviews_now {
        return SurvivorVerdict::Ambiguous {
            why: "another window opened or closed during the recreate",
        };
    }
    if survivors.len() <= other_webviews_now {
        return SurvivorVerdict::Clean;
    }
    if other_webviews_now > 0 {
        return SurvivorVerdict::Ambiguous {
            why: "other windows are open and own some of the surviving renderers",
        };
    }
    SurvivorVerdict::Orphans(survivors)
}

/// The renderers and windows that exist just before a recreate.
#[derive(Debug, Clone)]
pub struct BeforeRecreate {
    renderers: Vec<ProcessKey>,
    other_webviews: usize,
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::time::Duration;
    use tauri::Manager;
    use tracing::{info, warn};

    /// How long a renderer gets to leave by itself after the new window is built.
    const REAP_GRACE: Duration = Duration::from_secs(5);
    /// How long SIGTERM gets before SIGKILL.
    const TERM_GRACE: Duration = Duration::from_secs(5);

    /// Kill the web process behind `window`'s view, for a window that is about
    /// to be destroyed. Dispatched onto the same event loop as `destroy()`, so
    /// it runs first when it is posted first. WebKit kills the process itself,
    /// so a renderer too busy to answer still goes.
    pub fn terminate_web_process(window: &tauri::WebviewWindow) {
        use webkit2gtk::WebViewExt;
        let sent = window.with_webview(|view| view.inner().terminate_web_process());
        if let Err(e) = sent {
            warn!(error = %e, "UI recovery: could not ask WebKit to end the old window's renderer");
        }
    }

    fn other_webviews(app: &tauri::AppHandle) -> usize {
        let main = qontinui_runner_lib::get_main_window_label();
        app.webview_windows()
            .keys()
            .filter(|label| label.as_str() != main)
            .count()
    }

    /// The process table, read on a thread of its own: the recreate waits for
    /// it, and the blocking pool may be full just then.
    async fn fresh_process_table() -> Option<crate::process_capture::process_tree::ProcessSnapshot>
    {
        crate::off_runtime::on_own_thread(
            "reading the process table",
            crate::process_capture::process_table::snapshot_fresh_blocking,
        )
        .await
        .map_err(|e| warn!("UI recovery: {e}"))
        .ok()
    }

    /// Record what exists before the main window is destroyed. `None` when the
    /// process table could not be read: with no record, nothing is reaped.
    pub async fn before_recreate(app: &tauri::AppHandle) -> Option<BeforeRecreate> {
        let snapshot = fresh_process_table().await?;
        Some(BeforeRecreate {
            renderers: renderers(std::process::id(), &snapshot)?,
            other_webviews: other_webviews(app),
        })
    }

    /// Whether `key` still names the live process it was recorded for.
    fn still_the_same(key: ProcessKey) -> bool {
        std::fs::read_to_string(format!("/proc/{}/stat", key.pid))
            .ok()
            .and_then(|stat| parse_start_ticks(&stat))
            == Some(key.start_ticks)
    }

    fn signal(key: ProcessKey, sig: libc::c_int) -> bool {
        let Ok(pid) = libc::pid_t::try_from(key.pid) else {
            return false;
        };
        // SAFETY: a plain kill(2) on a pid whose start time was just re-read.
        still_the_same(key) && unsafe { libc::kill(pid, sig) } == 0
    }

    /// Backstop: once the new window is built, end any pre-recreate
    /// renderer that no window can own. Runs detached, outside the recovery
    /// latch, because it only ever touches processes recorded before.
    pub fn reap_after_recreate(app: &tauri::AppHandle, before: Option<BeforeRecreate>) {
        let Some(before) = before else {
            warn!(
                "UI recovery: the process table was unreadable before the recreate, so a \
                 leftover renderer cannot be looked for"
            );
            return;
        };
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(REAP_GRACE).await;
            let now = fresh_process_table()
                .await
                .and_then(|snapshot| renderers(std::process::id(), &snapshot));
            let Some(now) = now else {
                warn!("UI recovery: the process table is unreadable, leftover renderers UNKNOWN");
                return;
            };
            let others = other_webviews(&app);
            match judge_survivors(&before.renderers, &now, before.other_webviews, others) {
                SurvivorVerdict::Clean => {
                    info!(
                        renderers = now.len(),
                        "UI recovery: no renderer was left behind by the recreate"
                    );
                }
                SurvivorVerdict::Ambiguous { why } => {
                    warn!(
                        why,
                        ?now,
                        "UI recovery: a renderer may have been left behind; not terminating a guess"
                    );
                }
                SurvivorVerdict::Orphans(orphans) => {
                    for key in &orphans {
                        warn!(pid = key.pid, "UI recovery: ending a leftover renderer");
                        signal(*key, libc::SIGTERM);
                    }
                    tokio::time::sleep(TERM_GRACE).await;
                    for key in orphans.into_iter().filter(|k| still_the_same(*k)) {
                        warn!(
                            pid = key.pid,
                            "UI recovery: the leftover renderer ignored SIGTERM"
                        );
                        signal(key, libc::SIGKILL);
                    }
                }
            }
        });
    }
}

#[cfg(target_os = "linux")]
pub use linux::{before_recreate, reap_after_recreate, terminate_web_process};

/// Field 22 of a `/proc/<pid>/stat` line. `comm` may hold spaces and
/// parentheses, so the fields are counted after its last `)`.
#[cfg(any(target_os = "linux", test))]
fn parse_start_ticks(stat: &str) -> Option<u64> {
    let (_, tail) = stat.rsplit_once(')')?;
    tail.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The blocking pool may be full just when the UI needs recovering, so no
    /// read here may queue in it.
    #[test]
    fn the_process_table_is_read_off_the_blocking_pool() {
        let source = crate::window_thread::faulted(
            "renderer_process.rs",
            include_str!("renderer_process.rs"),
        );
        let production = source.split("\nmod tests {").next().expect("source");
        assert_eq!(production.matches("fresh_process_table()").count(), 3);
        assert_eq!(production.matches("on_own_thread(").count(), 1);
        for pooled in ["snapshot_fresh()", "snapshot()", "spawn_blocking"] {
            assert!(!production.contains(pooled), "{pooled} uses the pool");
        }
    }

    const RUNNER: u32 = 100;

    fn key(pid: u32) -> ProcessKey {
        ProcessKey {
            pid,
            start_ticks: u64::from(pid) * 10,
        }
    }

    fn table(rows: &[(u32, u32, &str)]) -> ProcessSnapshot {
        let mut snap = ProcessSnapshot {
            stale: false,
            ..ProcessSnapshot::default()
        };
        for (pid, parent, exe) in rows {
            snap.parent_map.entry(*parent).or_default().push(*pid);
            snap.exe_paths.insert(*pid, (*exe).to_string());
            snap.start_ticks.insert(*pid, u64::from(*pid) * 10);
        }
        snap
    }

    #[test]
    fn an_executable_is_classified_by_its_full_name() {
        let dir = "/usr/lib/x86_64-linux-gnu/webkit2gtk-4.1";
        assert_eq!(
            classify_exe(&format!("{dir}/WebKitWebProcess")),
            Some(WebKitProcess::Renderer)
        );
        assert_eq!(
            classify_exe(&format!("{dir}/WebKitWebProcess (deleted)")),
            Some(WebKitProcess::Renderer),
            "a package upgrade under a live runner must not hide its renderer"
        );
        assert_eq!(
            classify_exe(&format!("{dir}/WebKitNetworkProcess")),
            Some(WebKitProcess::Network)
        );
        // The kernel's 15-character `comm` is not a name this accepts.
        assert_eq!(classify_exe("WebKitWebProces"), None);
        assert_eq!(classify_exe("/usr/bin/bash"), None);
    }

    #[test]
    fn only_this_runners_own_renderers_are_listed() {
        let web = "/x/WebKitWebProcess";
        let snap = table(&[
            (RUNNER, 1, "/x/qontinui-runner"),
            (120, RUNNER, web),
            (110, RUNNER, web),
            (111, RUNNER, "/x/WebKitNetworkProcess"),
            (130, RUNNER, "/bin/bash"),
            // A second runner started from a pane, and its renderer.
            (131, 130, "/x/qontinui-runner"),
            (132, 131, web),
            // A stranger's.
            (140, 1, web),
        ]);
        assert_eq!(renderers(RUNNER, &snap), Some(vec![key(110), key(120)]));
    }

    #[test]
    fn a_webkit_child_without_a_start_time_is_counted_as_missing() {
        let mut snap = table(&[
            (110, RUNNER, "/x/WebKitWebProcess"),
            (120, RUNNER, "/x/WebKitWebProcess"),
            (130, RUNNER, "/bin/bash"),
        ]);
        assert_eq!(unstamped_webkit_children(RUNNER, &snap), 0);
        snap.start_ticks.remove(&120);
        snap.start_ticks.remove(&130);
        assert_eq!(renderers(RUNNER, &snap), Some(vec![key(110)]));
        assert_eq!(unstamped_webkit_children(RUNNER, &snap), 1);
    }

    #[test]
    fn an_unreadable_table_is_unknown_and_never_an_empty_list() {
        assert_eq!(renderers(RUNNER, &ProcessSnapshot::default()), None);
        let mut stale = table(&[(110, RUNNER, "/x/WebKitWebProcess")]);
        stale.stale = true;
        assert_eq!(renderers(RUNNER, &stale), None);
    }

    #[test]
    fn a_renderer_that_outlived_its_only_window_is_an_orphan() {
        assert_eq!(
            judge_survivors(&[key(1)], &[key(1), key(2)], 0, 0),
            SurvivorVerdict::Orphans(vec![key(1)])
        );
        assert_eq!(
            judge_survivors(&[key(1)], &[key(2)], 0, 0),
            SurvivorVerdict::Clean
        );
    }

    #[test]
    fn a_reused_pid_is_not_a_survivor() {
        let reborn = ProcessKey {
            pid: 1,
            start_ticks: 999,
        };
        assert_eq!(
            judge_survivors(&[key(1)], &[reborn], 0, 0),
            SurvivorVerdict::Clean
        );
    }

    #[test]
    fn a_renderer_that_may_draw_the_new_window_is_never_an_orphan() {
        assert!(matches!(
            judge_survivors(&[key(1)], &[key(1)], 0, 0),
            SurvivorVerdict::Ambiguous { .. }
        ));
    }

    #[test]
    fn pop_out_renderers_are_never_terminated() {
        // The main renderer went, the pop-out's stayed.
        assert_eq!(
            judge_survivors(&[key(1), key(2)], &[key(2), key(3)], 1, 1),
            SurvivorVerdict::Clean
        );
        // Both stayed: one is an orphan, but nothing says which.
        assert!(matches!(
            judge_survivors(&[key(1), key(2)], &[key(1), key(2), key(3)], 1, 1),
            SurvivorVerdict::Ambiguous { .. }
        ));
        // A pop-out closed or opened meanwhile.
        for (before, now) in [(1, 0), (0, 1)] {
            assert!(matches!(
                judge_survivors(&[key(1)], &[key(1), key(3)], before, now),
                SurvivorVerdict::Ambiguous { .. }
            ));
        }
    }

    #[test]
    fn start_ticks_are_read_after_the_last_parenthesis() {
        let stat = "7 (a (b) c) S 1 7 7 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 5000 0 0";
        assert_eq!(parse_start_ticks(stat), Some(5000));
        assert_eq!(parse_start_ticks("7 (x) S 1"), None);
    }
}
