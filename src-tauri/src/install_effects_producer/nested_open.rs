//! The `/control/session-open` check for a NESTED Claude Code (plan
//! `2026-11-06-nested-claude-rebinds-its-parent-pane`, Phase 3).
//!
//! A `claude` started from inside a pane session's tool call inherits the
//! pane's terminal id. When it also carries the runner's SessionStart hook (a
//! pane adopted from an older runner keeps that build's identity shim, and a
//! caller can pass the settings file itself), it posts `source: "startup"`
//! with its own id. Recording that would bind the pane, its tab and its coord
//! row to a child that exits seconds later.
//!
//! The identity shims stop this at the source. This check is the second layer.
//! It refuses only on positive evidence that the pane's OWN Claude Code, the
//! oldest one in its process tree, runs another session confirmed on the same
//! terminal. Anything it cannot read records as before and is counted.
//!
//! A second `claude` started beside a suspended one (Ctrl-Z, then `claude`)
//! looks the same from here and is refused too: the pane stays with the first
//! until the second reports a `/resume`, `/clear` or compaction.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use qontinui_runner_lib::cli_profile::claude::PROFILE;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use tracing::{info, warn};

use super::{record_session_open_into, SessionOpenRequest};
use crate::session::claude_activity::ProviderRowValidity;
use crate::session::reconcile::{compute_provider_rows_blocking, LivePty};
use crate::session::session_lifecycle_store::SessionLifecycleStore;
use crate::session::tracking_health;
use crate::terminal::graceful_exit::PaneLook;

/// The `SessionStart` source of a new process. The only source checked: an
/// in-process `/resume` or `/clear` reports its new id while the provider's own
/// record may still name the old one.
const HOOK_SOURCE_STARTUP: &str = "startup";

/// Longest the evidence read may hold the reply. The hook's `curl` gives up at
/// 10 s, and a request it abandons is dropped before anything is recorded; a
/// process-table read alone may take longer than that on a loaded box.
const EVIDENCE_BUDGET: Duration = Duration::from_secs(5);

/// `reason` of a refused open.
pub(super) const REASON_NESTED: &str = "nested_child_of_live_session";

/// What `POST /control/session-open` did, as its `data`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct SessionOpenOutcome {
    /// Whether this request wrote the session to the lifecycle store.
    pub recorded: bool,
    /// Why it did not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

impl SessionOpenOutcome {
    pub(super) const RECORDED: Self = Self {
        recorded: true,
        reason: None,
    };

    pub(super) const fn not_recorded(reason: &'static str) -> Self {
        Self {
            recorded: false,
            reason: Some(reason),
        }
    }
}

/// Whose session a startup post reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Nesting {
    /// The pane's own, as far as the evidence goes: record it.
    Own,
    /// A child of the live session the pane's own Claude Code runs: refuse it.
    Nested {
        live_session_id: String,
        live_pid: u32,
    },
    /// The evidence could not be read: record it, and count it.
    Unknown(&'static str),
}

/// The OTHER sessions confirmed open on this terminal, when `req` is a post
/// that could be a nested child's. Empty means there is nothing to check, which
/// is the ordinary startup: no process table is read for it. Every confirmed
/// row counts, not only the top-ranked one, or a stale nested row would hide
/// the live parent.
fn rivals(
    store: &SessionLifecycleStore,
    req: &SessionOpenRequest,
    provider: &str,
) -> BTreeSet<String> {
    if req.source.as_deref() != Some(HOOK_SOURCE_STARTUP) || provider != PROFILE.id {
        return BTreeSet::new();
    }
    store
        .open_records()
        .into_iter()
        .filter(|r| {
            r.terminal_id == req.terminal_id
                && r.provider == provider
                && r.confirmed_at.is_some()
                && r.claude_session_id != req.session_id
        })
        .map(|r| r.claude_session_id)
        .collect()
}

/// Judge `session_id` against the pane's own Claude Code, read the way the
/// session binder reads it: the oldest one under the pane's root, and the
/// session its registry row names when that row provably belongs to that
/// process. Blocking file I/O.
fn judge(
    rivals: &BTreeSet<String>,
    session_id: &str,
    pty: &LivePty,
    look: &PaneLook,
    config_dirs: impl FnOnce() -> Vec<PathBuf>,
) -> Nesting {
    let rows = compute_provider_rows_blocking(std::slice::from_ref(pty), look, config_dirs);
    let Some((_, (live_pid, _), verdict)) = rows.entries().next() else {
        // A shim posts before it starts the real tool, so a relaunch after an
        // earlier session ended finds no Claude Code here at all: not nested.
        let hosts_none = !look.snapshot().is_unknown()
            && pty
                .pid
                .is_some_and(|root| matches!(look.claude_anchor(root), Ok(None)));
        return if hosts_none {
            Nesting::Own
        } else {
            Nesting::Unknown("the pane's own process could not be identified")
        };
    };
    match verdict {
        ProviderRowValidity::Valid { session_id: id, .. }
            if id != session_id && rivals.contains(id) =>
        {
            Nesting::Nested {
                live_session_id: id.clone(),
                live_pid,
            }
        }
        ProviderRowValidity::Valid { session_id: id, .. } if id == session_id => Nesting::Own,
        ProviderRowValidity::Valid { .. } => {
            Nesting::Unknown("the pane's own process names a session not confirmed here")
        }
        ProviderRowValidity::Stale | ProviderRowValidity::Unknown => {
            Nesting::Unknown("the pane's own process has no usable session record")
        }
    }
}

/// Read the evidence for `req` and judge it. The common startup returns
/// before any process is looked at. The look is a fresh one: a memoized table
/// could still show a session that was just killed, and refuse the one that
/// replaced it.
pub(super) async fn check(
    app_handle: &tauri::AppHandle,
    store: &SessionLifecycleStore,
    req: &SessionOpenRequest,
    provider: &str,
) -> Nesting {
    use tauri::Manager;

    let rivals = rivals(store, req, provider);
    if rivals.is_empty() {
        return Nesting::Own;
    }
    let pty = app_handle
        .try_state::<Arc<crate::terminal::TerminalManager>>()
        .and_then(|tm| {
            tm.list()
                .iter()
                .find(|t| t.id == req.terminal_id)
                .map(LivePty::from_info)
        });
    let Some((pty, root)) = pty.and_then(|p| p.pid.map(|root| (p, root))) else {
        return Nesting::Unknown("the terminal's root process is not known");
    };
    let session_id = req.session_id.clone();
    let evidence = async move {
        let look = PaneLook::take_fresh(&[root]).await;
        spawn_blocking_tracked(move || {
            judge(&rivals, &session_id, &pty, &look, || {
                crate::terminal::transcript::find_transcript_config_dirs(&PROFILE)
            })
        })
        .await
    };
    match tokio::time::timeout(EVIDENCE_BUDGET, evidence).await {
        Ok(Ok(nesting)) => nesting,
        Ok(Err(_)) => Nesting::Unknown("the evidence read failed"),
        Err(_) => Nesting::Unknown("the evidence read took too long"),
    }
}

/// Record the open, or refuse it when it is a nested child's. A refusal writes
/// nothing, and the route skips everything that would follow a record.
pub(super) fn record_unless_nested(
    store: &SessionLifecycleStore,
    req: &SessionOpenRequest,
    provider: &str,
    live_page: Option<&str>,
    nesting: &Nesting,
) -> SessionOpenOutcome {
    match nesting {
        Nesting::Nested {
            live_session_id,
            live_pid,
        } => {
            let total = tracking_health::note_session_open_nested_child_refused();
            warn!(
                terminal_id = %req.terminal_id,
                session_id = %req.session_id,
                live_session_id = %live_session_id,
                live_pid,
                counter = tracking_health::SESSION_OPEN_NESTED_CHILD_REFUSED,
                total,
                "control/session-open: refused a startup while the pane's own Claude Code runs \
                 another session; the pane keeps that session"
            );
            return SessionOpenOutcome::not_recorded(REASON_NESTED);
        }
        Nesting::Unknown(why) => {
            let total = tracking_health::note_session_open_nesting_unknown();
            info!(
                terminal_id = %req.terminal_id,
                session_id = %req.session_id,
                why,
                counter = tracking_health::SESSION_OPEN_NESTING_UNKNOWN,
                total,
                "control/session-open: another session is confirmed on this terminal and \
                 whether this one is nested in it is unknown; recording it"
            );
        }
        Nesting::Own => {}
    }
    record_session_open_into(store, req, provider, live_page);
    SessionOpenOutcome::RECORDED
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process_capture::process_tree::ProcessSnapshot;
    use crate::terminal::graceful_exit::RegistryWitness;
    use std::collections::HashMap;

    const TERM: &str = "term-nested";
    const PARENT: &str = "parent-session";
    const CHILD: &str = "child-session";
    /// The pane root (a shell), its own Claude Code, and the nested one.
    const ROOT: u32 = 3_999_100;
    const PARENT_PID: u32 = 3_999_101;
    const CHILD_PID: u32 = 3_999_102;
    const STARTED: i64 = 1_795_762_191;

    fn filetime(secs: i64) -> i64 {
        (secs + 11_644_473_600) * 10_000_000
    }

    struct Rig {
        dir: tempfile::TempDir,
        store: SessionLifecycleStore,
    }

    impl Rig {
        /// A store where [`PARENT`] is confirmed open on [`TERM`].
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store =
                SessionLifecycleStore::open(&dir.path().join("terminal-sessions.json")).unwrap();
            record_session_open_into(&store, &post(PARENT, Some("startup")), &PROFILE.id, None);
            assert_eq!(top(&store).as_deref(), Some(PARENT), "the rig's premise");
            Self { dir, store }
        }

        /// `<config dir>/sessions/<pid>.json` naming `session_id`. A
        /// Windows-domain row, whose start clock is checked against the exact
        /// creation FILETIME on every OS.
        fn registry_row(&self, pid: u32, session_id: &str, started: i64) {
            let sessions = self.dir.path().join("sessions");
            std::fs::create_dir_all(&sessions).unwrap();
            std::fs::write(
                sessions.join(format!("{pid}.json")),
                serde_json::json!({
                    "pid": pid,
                    "sessionId": session_id,
                    "pidDomain": "win32:test",
                    "procStart": filetime(started).to_string(),
                })
                .to_string(),
            )
            .unwrap();
        }

        /// The whole decision and write for `req`, against `look`.
        fn open(&self, req: &SessionOpenRequest, look: &PaneLook) -> (Nesting, SessionOpenOutcome) {
            let rivals = rivals(&self.store, req, &PROFILE.id);
            let nesting = if rivals.is_empty() {
                Nesting::Own
            } else {
                judge(&rivals, &req.session_id, &pty(), look, || {
                    vec![self.dir.path().to_path_buf()]
                })
            };
            let outcome = record_unless_nested(&self.store, req, &PROFILE.id, None, &nesting);
            (nesting, outcome)
        }
    }

    fn top(store: &SessionLifecycleStore) -> Option<String> {
        store
            .find_confirmed_open_by_terminal(TERM)
            .map(|r| r.claude_session_id)
    }

    fn post(session_id: &str, source: Option<&str>) -> SessionOpenRequest {
        SessionOpenRequest {
            terminal_id: TERM.to_string(),
            session_id: session_id.to_string(),
            source: source.map(str::to_string),
            provider: None,
            // An empty dir, so the name stamp after a record reads no real account.
            config_dir: Some("/nonexistent-nested-open-test".to_string()),
            cwd: None,
            resume_id: None,
            argv: None,
        }
    }

    fn pty() -> LivePty {
        LivePty {
            terminal_id: TERM.to_string(),
            pid: Some(ROOT),
            working_dir: String::new(),
            page_id: "default".to_string(),
            title: String::new(),
            ai_pid: None,
            ai_start_unix: None,
        }
    }

    /// The pane's process tree: its shell, and each `(pid, parent, start)`
    /// Claude Code.
    fn table(claudes: &[(u32, u32, i64)]) -> ProcessSnapshot {
        let mut snapshot = ProcessSnapshot {
            stale: false,
            names: HashMap::from([(ROOT, "bash".to_string())]),
            // The runner's own row: a table without one reads as a failed read.
            parent_map: HashMap::from([(ROOT - 1, vec![ROOT])]),
            creation_times: HashMap::from([(ROOT, STARTED - 60)]),
            ..Default::default()
        };
        for &(pid, parent, started) in claudes {
            snapshot.names.insert(pid, "claude".to_string());
            snapshot.parent_map.entry(parent).or_default().push(pid);
            snapshot.creation_times.insert(pid, started);
            snapshot
                .creation_filetimes
                .insert(pid, filetime(started) as u64);
        }
        snapshot
    }

    fn look(snapshot: ProcessSnapshot) -> PaneLook {
        PaneLook::from_parts(&[ROOT], snapshot, RegistryWitness::naming(&[]))
    }

    /// The incident's tree: a child Claude Code under the pane's own one.
    fn incident() -> PaneLook {
        look(table(&[
            (PARENT_PID, ROOT, STARTED),
            (CHILD_PID, PARENT_PID, STARTED + 300),
        ]))
    }

    #[test]
    fn nested_startup_is_refused_and_the_pane_keeps_its_session() {
        let rig = Rig::new();
        rig.registry_row(PARENT_PID, PARENT, STARTED);
        rig.registry_row(CHILD_PID, CHILD, STARTED + 300);
        // Twice: the refusal leaves nothing behind that lets the second in.
        for _ in 0..2 {
            let before = tracking_health::session_open_nested_child_refused_total();
            let (nesting, outcome) = rig.open(&post(CHILD, Some("startup")), &incident());
            assert_eq!(
                nesting,
                Nesting::Nested {
                    live_session_id: PARENT.to_string(),
                    live_pid: PARENT_PID,
                }
            );
            assert_eq!(outcome, SessionOpenOutcome::not_recorded(REASON_NESTED));
            assert!(rig.store.get(CHILD).is_none(), "nothing is written");
            assert_eq!(top(&rig.store).as_deref(), Some(PARENT));
            assert!(tracking_health::session_open_nested_child_refused_total() > before);
        }
    }

    /// A stale nested row (confirmed, ranked first, no process) must not hide
    /// the live parent from the next child's check.
    #[test]
    fn nested_startup_is_refused_when_a_stale_row_outranks_the_parent() {
        let rig = Rig::new();
        record_session_open_into(
            &rig.store,
            &post("stale-child", Some("startup")),
            &PROFILE.id,
            None,
        );
        assert_eq!(top(&rig.store).as_deref(), Some("stale-child"));
        rig.registry_row(PARENT_PID, PARENT, STARTED);
        let (_, outcome) = rig.open(&post(CHILD, Some("startup")), &incident());
        assert_eq!(outcome.reason, Some(REASON_NESTED));
        assert!(rig.store.get(CHILD).is_none());
    }

    /// Evidence that cannot be read never refuses.
    #[test]
    fn nested_evidence_that_is_unknown_records_and_is_counted() {
        let stale_table = ProcessSnapshot {
            stale: true,
            ..table(&[(PARENT_PID, ROOT, STARTED)])
        };
        let undecided = {
            let mut t = table(&[(PARENT_PID, ROOT, STARTED)]);
            t.names.insert(CHILD_PID, "node".to_string());
            t.parent_map.entry(ROOT).or_default().push(CHILD_PID);
            // A look whose registry was read for another root settles nothing here.
            PaneLook::from_parts(&[CHILD_PID + 1], t, RegistryWitness::naming(&[]))
        };
        let live = || look(table(&[(PARENT_PID, ROOT, STARTED)]));
        // (label, look, the registry row's start; `None` writes no row)
        for (label, look, row) in [
            ("unknown table", look(stale_table), Some(STARTED)),
            ("undecided pane", undecided, Some(STARTED)),
            ("no registry row", live(), None),
            (
                "a row of an earlier pid holder",
                live(),
                Some(STARTED - 9_000),
            ),
        ] {
            let rig = Rig::new();
            if let Some(started) = row {
                rig.registry_row(PARENT_PID, PARENT, started);
            }
            let before = tracking_health::session_open_nesting_unknown_total();
            let (nesting, outcome) = rig.open(&post(CHILD, Some("startup")), &look);
            assert!(
                matches!(nesting, Nesting::Unknown(_)),
                "{label}: {nesting:?}"
            );
            assert_eq!(outcome, SessionOpenOutcome::RECORDED, "{label}");
            assert!(rig.store.get(CHILD).is_some(), "{label}");
            assert!(
                tracking_health::session_open_nesting_unknown_total() > before,
                "{label}"
            );
        }
    }

    /// The pane's own Claude Code runs the posted session, or there is none yet
    /// (a shim posts before it starts one): the post is the pane's own.
    #[test]
    fn nested_check_records_the_panes_own_session() {
        for (label, claudes) in [
            ("running", &[(PARENT_PID, ROOT, STARTED)][..]),
            ("not started yet", &[][..]),
        ] {
            let rig = Rig::new();
            rig.registry_row(PARENT_PID, CHILD, STARTED);
            let (nesting, outcome) = rig.open(&post(CHILD, Some("startup")), &look(table(claudes)));
            assert_eq!(nesting, Nesting::Own, "{label}");
            assert_eq!(outcome, SessionOpenOutcome::RECORDED, "{label}");
            assert_eq!(top(&rig.store).as_deref(), Some(CHILD), "{label}");
        }
    }

    /// The pane's own Claude Code names a session no row on this terminal
    /// confirms (its record lags a `/resume`): recorded, and counted.
    #[test]
    fn nested_check_counts_a_row_naming_an_unconfirmed_session() {
        let rig = Rig::new();
        rig.registry_row(PARENT_PID, "session-of-another-terminal", STARTED);
        let (nesting, outcome) = rig.open(&post(CHILD, Some("startup")), &incident());
        assert!(matches!(nesting, Nesting::Unknown(_)), "{nesting:?}");
        assert_eq!(outcome, SessionOpenOutcome::RECORDED);
    }

    /// Only a startup for a NEW id is ever checked, even with the incident's
    /// evidence in place.
    #[test]
    fn nested_check_leaves_every_other_source_alone() {
        for source in [Some("resume"), Some("compact"), Some("clear"), None] {
            let rig = Rig::new();
            rig.registry_row(PARENT_PID, PARENT, STARTED);
            let (nesting, outcome) = rig.open(&post(CHILD, source), &incident());
            assert_eq!(nesting, Nesting::Own, "{source:?}");
            assert_eq!(outcome, SessionOpenOutcome::RECORDED, "{source:?}");
            let adopted = rig.store.get(CHILD).unwrap().adopted_from;
            assert_eq!(
                adopted.as_deref(),
                (source == Some("clear")).then_some(PARENT),
                "{source:?}"
            );
        }
        let rig = Rig::new();
        rig.registry_row(PARENT_PID, PARENT, STARTED);
        let (_, outcome) = rig.open(&post(PARENT, Some("startup")), &incident());
        assert_eq!(outcome, SessionOpenOutcome::RECORDED, "the parent itself");
    }

    /// A row on another terminal, of another provider, or never confirmed is
    /// no rival, so the ordinary startup looks at no process.
    #[test]
    fn nested_check_reads_no_process_without_a_confirmed_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            SessionLifecycleStore::open(&dir.path().join("terminal-sessions.json")).unwrap();
        let mut elsewhere = post(PARENT, Some("startup"));
        elsewhere.terminal_id = "term-other".to_string();
        record_session_open_into(&store, &elsewhere, &PROFILE.id, None);
        record_session_open_into(&store, &post("codex-session", None), "codex", None);
        let child = post(CHILD, Some("startup"));
        assert!(rivals(&store, &child, &PROFILE.id).is_empty());
        assert!(rivals(&store, &child, "codex").is_empty(), "claude only");
    }

    #[test]
    fn nested_refusal_is_said_in_the_reply() {
        assert_eq!(
            serde_json::to_value(SessionOpenOutcome::not_recorded(REASON_NESTED)).unwrap(),
            serde_json::json!({"recorded": false, "reason": "nested_child_of_live_session"})
        );
        assert_eq!(
            serde_json::to_value(SessionOpenOutcome::RECORDED).unwrap(),
            serde_json::json!({"recorded": true})
        );
    }
}
