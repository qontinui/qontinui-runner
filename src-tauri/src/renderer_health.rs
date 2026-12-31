//! `/health` `webviewRenderer`: what the renderer watchdog last measured, and
//! what it would have done about it.
//!
//! Plan `2026-12-08-runner-webview-renderer-memory-is-bounded-and-self-checked`,
//! Phases 3 and 4. The watchdog samples; this module turns a sample into one
//! reading with a verdict. Three rules shape it:
//!
//! - **`unknown` is never rendered as `ok`.** No sampler on this OS, a failed
//!   read, a window with no renderer process, or a sample that stopped being
//!   refreshed all read `unknown`, with the reason beside it.
//! - **An uncalibrated ceiling decides nothing.** The watchdog's default
//!   ceilings were never confirmed by a calibration run. Until an operator sets
//!   both, a breach, of a slope threshold too, is reported as `shadow` and does
//!   not colour the verdict.
//!   Healing, where it is supported and switched on, acts on them all the same.
//! - **A leftover renderer is a warning whatever its size.** `orphanCount` is
//!   how many renderer processes exist beyond the windows that could own them.

use crate::renderer_watchdog::{Snapshot, WebViewProcessKind};
use serde_json::{json, Value};

/// What a sampler knows about one process beyond its memory.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProcessDetail {
    pub pid: u32,
    /// Wall-clock start, unix ms.
    pub started_unix_ms: u64,
    /// CPU over the last sampling interval, 100 = one full core. `None` on
    /// the first sample of a process.
    pub cpu_pct: Option<f64>,
}

/// The windows that exist while a sample is taken.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowFacts {
    /// Every live webview window, the main one included.
    pub webviews: usize,
    /// When the current main window began to be built, unix ms. `None` while
    /// there is no main window: every renderer is then somebody else's.
    pub main_built_at_unix_ms: Option<u64>,
    /// The main renderer as an earlier sample settled it.
    pub known_main: Option<KnownMain>,
}

/// A main renderer that was once the only candidate, so its identity is sure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownMain {
    pub pid: u32,
    pub started_unix_ms: u64,
    /// The window build it was settled for.
    pub built_at_unix_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    Warn,
    Critical,
    Unknown,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Critical => "critical",
            Self::Unknown => "unknown",
        }
    }
}

/// The main window's renderer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MainRenderer {
    pub pid: u32,
    pub rss_bytes: u64,
    pub cpu_pct: Option<f64>,
    pub started_unix_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RendererHealth {
    /// `None` when the renderer serving the main window cannot be named.
    pub main: Option<MainRenderer>,
    /// Handed to the next sample as [`WindowFacts::known_main`].
    pub known_main: Option<KnownMain>,
    /// `None` where renderer processes do not map one-to-one onto windows.
    pub orphan_count: Option<usize>,
    /// `None` when some process could not be read or told apart.
    pub renderer_count: Option<usize>,
    pub webviews: usize,
    /// `None` when some process could not be read.
    pub total_bytes: Option<u64>,
    pub verdict: Verdict,
    pub reason: &'static str,
    /// The watchdog's breach token at this sample, if any.
    pub breach: Option<&'static str>,
    pub sampled_at_unix_ms: u64,
}

/// How much earlier than the recorded build start a renderer's own start may
/// read. `btime` in `/proc/stat` has one-second resolution.
const START_SLACK_MS: u64 = 2_000;

/// Whether renderer processes and webviews are one-to-one on this OS. True for
/// WebKitGTK; Chromium shares and pools them.
const ONE_RENDERER_PER_WEBVIEW: bool = cfg!(target_os = "linux");

/// The renderer serving the main window: the only one started since that window
/// began to be built, or the one an earlier sample settled that way. It is
/// settled only while the main window is the only window. With a pop-out open
/// and nothing settled, `None`: a single young renderer may be the pop-out's
/// beside a leftover old one, and the older of two is not proof either, because
/// WebKit replaces a crashed renderer inside the same window.
///
/// One case stays open: the main renderer is dead and not yet replaced while
/// the renderer of a pop-out that just closed is still in the process table.
/// That one is then named until it exits.
fn main_renderer(
    snapshot: &Snapshot,
    details: &[ProcessDetail],
    windows: WindowFacts,
) -> Option<MainRenderer> {
    let built = windows.main_built_at_unix_ms?;
    let since = built.saturating_sub(START_SLACK_MS);
    let candidates: Vec<MainRenderer> = snapshot
        .processes
        .iter()
        .filter(|p| p.kind == WebViewProcessKind::Renderer)
        .filter_map(|p| {
            let detail = details.iter().find(|d| d.pid == p.pid)?;
            (detail.started_unix_ms >= since).then_some(MainRenderer {
                pid: p.pid,
                rss_bytes: p.working_set_bytes,
                cpu_pct: detail.cpu_pct,
                started_unix_ms: detail.started_unix_ms,
            })
        })
        .collect();
    if let ([only], 1) = (&candidates[..], windows.webviews) {
        return Some(*only);
    }
    let known = windows.known_main.filter(|k| k.built_at_unix_ms == built)?;
    candidates
        .into_iter()
        .find(|m| (m.pid, m.started_unix_ms) == (known.pid, known.started_unix_ms))
}

impl RendererHealth {
    /// The process table could not be read, so nothing about any renderer is
    /// known: every figure is absent, none is zero.
    pub fn unreadable(windows: WindowFacts, now_unix_ms: u64) -> Self {
        Self {
            main: None,
            known_main: windows.known_main,
            orphan_count: None,
            renderer_count: None,
            webviews: windows.webviews,
            total_bytes: None,
            verdict: Verdict::Unknown,
            reason: "the process table could not be read",
            breach: None,
            sampled_at_unix_ms: now_unix_ms,
        }
    }
}

/// Turn one sample into a reading. `calibrated` is whether an operator set the
/// ceilings behind `breach`.
pub fn assess(
    snapshot: &Snapshot,
    details: &[ProcessDetail],
    windows: WindowFacts,
    breach: Option<&'static str>,
    calibrated: bool,
    now_unix_ms: u64,
) -> RendererHealth {
    let renderer_count = snapshot
        .processes
        .iter()
        .filter(|p| p.kind == WebViewProcessKind::Renderer)
        .count();
    let complete = snapshot.unreadable_processes == 0;
    let classified = !snapshot
        .processes
        .iter()
        .any(|p| p.kind == WebViewProcessKind::Unknown);
    let orphan_count = (ONE_RENDERER_PER_WEBVIEW && complete)
        .then(|| renderer_count.saturating_sub(windows.webviews));

    // With fewer renderers than windows, one window has none, and which one
    // cannot be told from the process table: name nobody.
    let short = complete && ONE_RENDERER_PER_WEBVIEW && renderer_count < windows.webviews;
    let main = if short || !complete {
        None
    } else {
        main_renderer(snapshot, details, windows)
    };

    let (verdict, reason) = if calibrated && breach.is_some() {
        (Verdict::Critical, "the renderer is past a memory threshold")
    } else if !complete {
        (Verdict::Unknown, "a renderer process could not be read")
    } else if !classified {
        (
            Verdict::Unknown,
            "a process could not be told apart from a renderer",
        )
    } else if windows.webviews == 0 && renderer_count == 0 {
        (Verdict::Unknown, "this runner has no window")
    } else if renderer_count == 0 {
        (
            Verdict::Unknown,
            "a window exists but no renderer process was found",
        )
    } else if orphan_count.is_some_and(|n| n > 0) {
        (
            Verdict::Warn,
            "a renderer process is running that no window owns",
        )
    } else if !calibrated {
        (
            Verdict::Unknown,
            "no operator has set both memory ceilings, and the defaults are not calibrated",
        )
    } else if short {
        (Verdict::Unknown, "a window has no renderer process")
    } else if ONE_RENDERER_PER_WEBVIEW && main.is_none() {
        (
            Verdict::Unknown,
            "the main window's renderer could not be identified",
        )
    } else {
        (Verdict::Ok, "within every memory threshold")
    };

    // Kept while the process lives: a sample that cannot settle it (partial, or
    // short) says nothing against it. A pid that is gone never matches again.
    let known_main = main
        .zip(windows.main_built_at_unix_ms)
        .map(|(m, built_at_unix_ms)| KnownMain {
            pid: m.pid,
            started_unix_ms: m.started_unix_ms,
            built_at_unix_ms,
        })
        .or(windows.known_main);

    RendererHealth {
        main,
        known_main,
        orphan_count,
        renderer_count: (complete && classified).then_some(renderer_count),
        webviews: windows.webviews,
        total_bytes: complete.then_some(snapshot.total_bytes),
        verdict,
        reason,
        breach,
        sampled_at_unix_ms: now_unix_ms,
    }
}

/// What the watchdog does with a breach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShadowState {
    /// Whether a breach leads to a heal, or is only recorded.
    pub armed: bool,
    /// Breaches that would have started a heal while not armed.
    pub would_have_healed: u64,
}

const MIB: u64 = 1024 * 1024;

fn rfc3339(unix_ms: u64) -> Value {
    i64::try_from(unix_ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map_or(Value::Null, |t| json!(t.to_rfc3339()))
}

/// The `/health` block. `pid`, `rssMb`, `cpuPct`, `ageSecs` and `orphanCount`
/// are always `null` on Windows: WebView2 pools and shares its renderers, so
/// none of them is THE main window's. `rendererCount` and `totalMb` are what
/// that platform measures. A sample older than `max_age_ms` is no longer a
/// reading: its figures are dropped and only `sampledAt` stays.
pub fn health_json(
    health: Option<&RendererHealth>,
    shadow: ShadowState,
    max_age_ms: u64,
    now_unix_ms: u64,
) -> Value {
    let shadow_json = json!({
        "armed": shadow.armed,
        "breach": health.and_then(|h| h.breach),
        "wouldHaveHealed": shadow.would_have_healed,
    });
    let unknown = |reason: &str, sampled_at: Value| {
        json!({
            "pid": null, "rssMb": null, "cpuPct": null, "ageSecs": null,
            "orphanCount": null, "rendererCount": null, "windowCount": null, "totalMb": null,
            "verdict": Verdict::Unknown.as_str(),
            "reason": reason,
            "sampledAt": sampled_at,
            "shadow": shadow_json.clone(),
        })
    };
    let Some(h) = health else {
        let reason = if cfg!(any(target_os = "linux", windows)) {
            "no renderer sample has been taken in this process yet"
        } else {
            "this platform has no renderer sampler"
        };
        return unknown(reason, Value::Null);
    };
    let sampled_at = rfc3339(h.sampled_at_unix_ms);
    if now_unix_ms.saturating_sub(h.sampled_at_unix_ms) > max_age_ms {
        return unknown("the renderer sampler has stopped refreshing", sampled_at);
    }
    json!({
        "pid": h.main.map(|m| m.pid),
        "rssMb": h.main.map(|m| m.rss_bytes / MIB),
        "cpuPct": h.main.and_then(|m| m.cpu_pct).map(|c| c.round()),
        "ageSecs": h.main.map(|m| now_unix_ms.saturating_sub(m.started_unix_ms) / 1000),
        "orphanCount": h.orphan_count,
        "rendererCount": h.renderer_count,
        "windowCount": h.webviews,
        "totalMb": h.total_bytes.map(|b| b / MIB),
        "verdict": h.verdict.as_str(),
        "reason": h.reason,
        "sampledAt": sampled_at,
        "shadow": shadow_json,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer_watchdog::ProcessSample;

    const BUILT: u64 = 1_000_000;

    fn snapshot(rows: &[(u32, WebViewProcessKind, u64)]) -> Snapshot {
        let processes: Vec<ProcessSample> = rows
            .iter()
            .map(|(pid, kind, bytes)| ProcessSample {
                pid: *pid,
                kind: *kind,
                working_set_bytes: *bytes,
                first_seen_unix_ms: 0,
            })
            .collect();
        Snapshot {
            total_bytes: processes.iter().map(|p| p.working_set_bytes).sum(),
            processes,
            ..Snapshot::default()
        }
    }

    fn detail(pid: u32, started_unix_ms: u64) -> ProcessDetail {
        ProcessDetail {
            pid,
            started_unix_ms,
            cpu_pct: Some(12.4),
        }
    }

    fn windows(webviews: usize) -> WindowFacts {
        WindowFacts {
            webviews,
            main_built_at_unix_ms: Some(BUILT),
            known_main: None,
        }
    }

    use WebViewProcessKind::{Renderer, Utility};

    #[test]
    fn the_main_renderer_is_the_only_one_started_for_the_current_window() {
        let snap = snapshot(&[
            (1, Renderer, 9 * MIB), // left over from the previous window
            (2, Renderer, 5 * MIB),
            (4, Utility, MIB),
        ]);
        let details = [
            detail(1, BUILT - 60_000),
            detail(2, BUILT - 900), // whole-second boot time
            detail(4, BUILT),
        ];
        let h = assess(&snap, &details, windows(1), None, true, BUILT + 100_000);
        assert_eq!(h.main.map(|m| (m.pid, m.rss_bytes)), Some((2, 5 * MIB)));
        assert_eq!(
            h.renderer_count,
            Some(2),
            "the network process is not a renderer"
        );
    }

    /// A pop-out opens, then the main renderer crashes and WebKit starts a
    /// replacement in the same window: the pop-out's is now the older one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pop_outs_renderer_is_never_named_as_the_main_windows() {
        let at = |rows: &[(u32, u64)], webviews, known_main| {
            let kinds: Vec<_> = rows.iter().map(|(pid, _)| (*pid, Renderer, MIB)).collect();
            let details: Vec<_> = rows.iter().map(|(pid, t)| detail(*pid, *t)).collect();
            let facts = WindowFacts {
                known_main,
                ..windows(webviews)
            };
            assess(&snapshot(&kinds), &details, facts, None, true, BUILT)
        };
        let alone = at(&[(2, BUILT)], 1, None);
        assert_eq!(alone.main.map(|m| m.pid), Some(2));
        let popped = at(&[(2, BUILT), (3, BUILT + 9_000)], 2, alone.known_main);
        assert_eq!(popped.main.map(|m| m.pid), Some(2), "settled before");
        assert_eq!(popped.verdict, Verdict::Ok);
        let replaced = [(3, BUILT + 9_000), (4, BUILT + 20_000)];
        let h = at(&replaced, 2, popped.known_main);
        assert_eq!((h.main, h.verdict), (None, Verdict::Unknown));
        assert_eq!(at(&replaced, 2, None).main, None, "nothing settled");
        let h = at(&[(4, BUILT + 20_000)], 1, h.known_main);
        assert_eq!(h.main.map(|m| m.pid), Some(4), "the pop-out closed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_renderer_beyond_the_windows_is_an_orphan_and_a_warning() {
        let snap = snapshot(&[(1, Renderer, MIB), (2, Renderer, MIB)]);
        let details = [detail(1, 0), detail(2, BUILT)];
        let h = assess(&snap, &details, windows(1), None, false, BUILT);
        assert_eq!((h.orphan_count, h.verdict), (Some(1), Verdict::Warn));
        let settled = WindowFacts {
            known_main: h.known_main,
            ..windows(2)
        };
        let h = assess(&snap, &details, settled, None, true, BUILT);
        assert_eq!((h.orphan_count, h.verdict), (Some(0), Verdict::Ok));
    }

    /// The counts agree, yet the one young renderer is the pop-out's: the main
    /// window's died and an older one was left behind.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_leftover_does_not_make_the_pop_outs_renderer_the_main_windows() {
        let snap = snapshot(&[(1, Renderer, MIB), (3, Renderer, MIB)]);
        let details = [detail(1, 0), detail(3, BUILT + 90_000)];
        let h = assess(&snap, &details, windows(2), None, true, BUILT + 100_000);
        assert_eq!((h.main, h.known_main), (None, None));
        assert_eq!(h.verdict, Verdict::Unknown);
    }

    /// Sampled while the main window is gone and only a pop-out is left.
    #[test]
    fn without_a_main_window_no_renderer_is_the_main_windows() {
        let snap = snapshot(&[(3, Renderer, MIB)]);
        let no_main = WindowFacts {
            main_built_at_unix_ms: None,
            ..windows(1)
        };
        let h = assess(&snap, &[detail(3, BUILT)], no_main, None, false, BUILT);
        assert_eq!((h.main, h.verdict), (None, Verdict::Unknown));
    }

    #[test]
    fn what_could_not_be_measured_is_unknown() {
        let none = snapshot(&[]);
        for webviews in [0, 1] {
            let h = assess(&none, &[], windows(webviews), None, true, BUILT);
            assert_eq!(h.verdict, Verdict::Unknown, "{webviews} windows");
        }
        let mut partial = snapshot(&[(1, Renderer, MIB)]);
        partial.unreadable_processes = 1;
        let h = assess(&partial, &[detail(1, BUILT)], windows(1), None, true, BUILT);
        assert_eq!((h.orphan_count, h.verdict), (None, Verdict::Unknown));
        assert_eq!((h.renderer_count, h.total_bytes), (None, None));
        assert_eq!(
            (h.main, h.reason),
            (None, "a renderer process could not be read")
        );

        // The one renderer there is could not be read at all.
        let mut blind = snapshot(&[]);
        blind.unreadable_processes = 1;
        let h = assess(&blind, &[], windows(1), None, true, BUILT);
        assert_eq!((h.renderer_count, h.total_bytes), (None, None));
        assert_eq!(h.reason, "a renderer process could not be read");
    }

    #[test]
    fn an_unclassified_process_leaves_the_count_unknown_and_hides_no_breach() {
        let snap = snapshot(&[(1, WebViewProcessKind::Unknown, 2_000 * MIB)]);
        let h = assess(&snap, &[], windows(1), None, true, BUILT);
        assert_eq!((h.renderer_count, h.verdict), (None, Verdict::Unknown));
        assert_eq!(h.total_bytes, Some(2_000 * MIB));
        let breach = Some("renderer_ceiling");
        let h = assess(&snap, &[], windows(1), breach, true, BUILT);
        assert_eq!(h.verdict, Verdict::Critical);
    }

    #[test]
    fn an_unreadable_process_table_reports_no_figure_at_all() {
        let h = RendererHealth::unreadable(windows(1), BUILT);
        let block = health_json(Some(&h), ShadowState::default(), 90_000, BUILT);
        assert_eq!(block["verdict"], "unknown");
        for field in ["pid", "rssMb", "orphanCount", "rendererCount", "totalMb"] {
            assert!(block[field].is_null(), "{field} must be null, not zero");
        }
    }

    /// The main renderer died and a pop-out's lives on.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_window_without_a_renderer_is_unknown_and_borrows_nobodys_pid() {
        let snap = snapshot(&[(3, Renderer, MIB)]);
        let details = [detail(3, BUILT + 90_000)];
        let h = assess(&snap, &details, windows(2), None, true, BUILT + 100_000);
        assert_eq!((h.verdict, h.main), (Verdict::Unknown, None));
        // Enough processes, but none of them started for this window.
        let snap = snapshot(&[(1, Renderer, MIB)]);
        let h = assess(&snap, &[detail(1, 0)], windows(1), None, true, BUILT);
        assert_eq!((h.verdict, h.main), (Verdict::Unknown, None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_critical_breach_is_not_softened_by_an_orphan() {
        let snap = snapshot(&[(1, Renderer, MIB), (2, Renderer, MIB)]);
        let details = [detail(1, 0), detail(2, BUILT)];
        let breach = Some("total_ceiling");
        let h = assess(&snap, &details, windows(1), breach, true, BUILT);
        assert_eq!((h.orphan_count, h.verdict), (Some(1), Verdict::Critical));
    }

    #[test]
    fn an_uncalibrated_ceiling_is_reported_but_decides_nothing() {
        let snap = snapshot(&[(1, Renderer, 2_000 * MIB)]);
        let details = [detail(1, BUILT)];
        for breach in [Some("fast_slope"), Some("total_ceiling")] {
            let h = assess(&snap, &details, windows(1), breach, false, BUILT);
            assert_eq!((h.verdict, h.breach), (Verdict::Unknown, breach));
        }
        let breach = Some("total_ceiling");
        let h = assess(&snap, &details, windows(1), breach, true, BUILT);
        assert_eq!(h.verdict, Verdict::Critical);
        let h = assess(&snap, &details, windows(1), None, true, BUILT);
        assert_eq!(h.verdict, Verdict::Ok);
    }

    #[test]
    fn the_health_block_ages_out_to_unknown() {
        let snap = snapshot(&[(7, Renderer, 300 * MIB)]);
        let h = assess(&snap, &[detail(7, BUILT)], windows(1), None, true, BUILT);
        let shadow = ShadowState::default();
        let fresh = health_json(Some(&h), shadow, 90_000, BUILT + 5_000);
        assert_eq!(fresh["verdict"], "ok");
        assert_eq!(fresh["pid"], 7);
        assert_eq!(fresh["rssMb"], 300);
        assert_eq!(fresh["cpuPct"], 12.0);
        assert_eq!(fresh["ageSecs"], 5);
        assert_eq!(fresh["shadow"]["armed"], false);
        let old = health_json(Some(&h), shadow, 90_000, BUILT + 90_001);
        assert_eq!(old["verdict"], "unknown");
        assert!(old["rssMb"].is_null() && old["ageSecs"].is_null());
        assert_eq!(
            old["sampledAt"], fresh["sampledAt"],
            "when it was last known"
        );
        let never = health_json(None, shadow, 90_000, BUILT);
        assert_eq!(never["verdict"], "unknown");
        assert!(never["rssMb"].is_null() && never["sampledAt"].is_null());
    }
}
