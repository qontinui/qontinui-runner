//! `qontinui-lifecycle run`: the SHADOW run loop (lifecycle plan Phase 40,
//! item 10; Vet 2026-12-14).
//!
//! Every [`TICK_INTERVAL_MS`], per live pane: assemble the kernel's
//! `SessionState` / `Dials` from this host's reads ([`crate::verdict::assemble`]),
//! read C2 (`GET /coord/overlord/session-obligations/:ccsid`) into
//! `WorkItemView`s ([`c2`]; every field Phase 35 has not served reads
//! UNKNOWN), call the kernel's `decide(.., host_caps(..), now)`, journal the
//! decision with what was read and every UNKNOWN reason, then attempt C3
//! (which answers `door_absent: wire (Phase 41)` and sends nothing until
//! Phase 41's wire type lands). One pane's failure never aborts the tick.
//!
//! **The loop moves nothing.** Gate cell: "the run loop invokes no actuator."
//! It holds no write seam at all: [`RunReads`] has only read methods, the C3
//! writer is an event record rather than an actuator, and the journal sink is
//! local. Whatever `--act` says, a decision that would act is journaled as
//! SUPPRESSED until Phase [`ACTUATORS_ARM_PHASE`] arms the actuators; no code
//! path here reaches a pane, a lease or a finish/resume door. What holds this
//! is the TYPE SEAM (the loop is handed only the read trait, the C3 writer,
//! the sink and the clock, so it has nothing to actuate with) plus SOURCE
//! SCANS: over this module for every actuator and write-door name, over the
//! modules [`host::HostRunReads`] delegates to for every write door they could
//! reach, and over the runner client's read methods for a non-GET request
//! (see `tests.rs`). A test also checks the read trait's method names
//! exactly against an allow-list.
//!
//! **Fresh every tick.** [`RunReads::begin_tick`] runs first in each tick: the
//! real reads drop their cached I1 build match and runner OS there (so a
//! runner rebuilt onto an unlisted build reads unlisted at the next tick), and
//! re-stage the coord bearers after [`CREDENTIAL_REFRESH_MS`] or after any 401.
//!
//! **Exit.** After [`RUN_WINDOW_MS`] (six days) the loop returns exit 0 at a
//! safe point: between ticks, never inside one, so never mid-journal-write. A
//! stop request (SIGINT/SIGTERM on unix, see [`host::install_stop_handler`])
//! is honoured at the same safe points.
//!
//! **Fail closed.** UNKNOWN is never True: an unread axis stays `Unknown`, an
//! unread C2 is an `Unknown` work item, an unreadable pane is journaled with
//! its reason and never skipped silently, and an unreadable pane LIST is
//! journaled too.

pub mod c2;
pub mod host;
pub mod pane;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_guard;
#[cfg(test)]
mod tests_host;

use serde_json::{json, Value};

use crate::coord::joins::Owner as Tenancy;
use crate::runner::{OpenSession, SessionRow};
use crate::verdict::{DrainRead, SessionReads};
pub use c2::C2Read;
pub use pane::{evaluate_pane, PaneOutcome};

/// How often a tick runs: every 2 minutes.
pub const TICK_INTERVAL_MS: i64 = 2 * 60 * 1000;

/// How long one run lasts before it exits 0 at a safe point: 6 days.
pub const RUN_WINDOW_MS: i64 = 6 * 24 * 60 * 60 * 1000;

/// The longest single sleep between safe-point checks, so a stop request is
/// honoured within about a second.
pub const SLEEP_SLICE_MS: i64 = 1000;

/// How old the staged coord bearers may get before a tick re-stages them
/// (a device JWT lives about 4 h). A 401 re-stages at the next tick anyway.
pub const CREDENTIAL_REFRESH_MS: i64 = 30 * 60 * 1000;

/// The plan phase that arms the actuators. Until it lands, nothing acts.
pub const ACTUATORS_ARM_PHASE: u32 = 49;

/// What a journaled would-act decision says under `--act`.
pub const ACT_SUPPRESSED: &str =
    "--act is set, but the actuators are unarmed until Phase 49: suppressed, nothing was done";

/// Why C3 was not attempted for a pane whose decision record failed to append.
pub const C3_SKIPPED_UNJOURNALED: &str = "decision not journaled";

/// What a journaled would-act decision says in shadow mode.
pub const SHADOW_ONLY: &str = "shadow (no --act): journaled only, nothing was done";

/// Every read one tick takes. There is NO write method here: the run loop
/// receives this, a C3 writer and a local journal sink, and nothing else.
pub trait RunReads {
    /// Called once at the start of every tick, before any other read: drop
    /// per-run caches (the I1 build match, the runner's OS) and re-stage the
    /// coord bearers when they are due. Returns what was refreshed, for the
    /// tick report (never a bearer).
    fn begin_tick(&self, now_ms: i64) -> Option<String>;
    /// The runner's live panes (terminal ids `GET /terminals` lists alive).
    fn live_panes(&self) -> Result<Vec<String>, String>;
    /// The runner's open session records (the terminal -> Claude join).
    fn open_sessions(&self) -> Result<Vec<OpenSession>, String>;
    /// One session's runner row (its `coord.sessions.id` and coord status).
    fn session_row(&self, claude_session_id: &str) -> Result<SessionRow, String>;
    /// The per-session host reads (transcript, composer, proc, I1).
    fn session(&self, s: &OpenSession) -> SessionReads;
    /// I8: the device's drain. This loop holds no restart hold, so any drain
    /// is foreign.
    fn drain(&self) -> DrainRead;
    /// Which staged tenant owns the session (its bearer gets a 2xx).
    fn owner(&self, claude_session_id: &str) -> Tenancy;
    /// C2 under the owning tenant's bearer.
    fn obligations(&self, claude_session_id: &str, tenant: &str) -> C2Read;
}

/// The clock and sleep seam, plus the stop request.
pub trait Clock {
    /// Unix milliseconds.
    fn now_ms(&self) -> i64;
    fn sleep_ms(&self, ms: i64);
    /// A stop was requested (Ctrl-C); honoured at the next safe point.
    fn stop_requested(&self) -> bool;
}

/// Where journal records go: the append-only journal in production
/// ([`host`]), a vector in tests.
pub trait RecordSink {
    fn append(
        &self,
        now_unix: i64,
        kind: &str,
        op_id: &str,
        terminal_id: Option<&str>,
        session_id: Option<&str>,
        detail: Value,
    ) -> Result<(), String>;
}

/// The run's configuration.
#[derive(Debug, Clone, Copy)]
pub struct RunConfig {
    /// `--act` was given. It arms nothing: it only changes what a would-act
    /// decision's journal record says.
    pub act_requested: bool,
}

/// One tick's report (printed as one JSON line).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct TickReport {
    pub tick: u64,
    pub at_ms: i64,
    /// What [`RunReads::begin_tick`] refreshed (credentials re-staged, or
    /// why a re-stage failed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refreshed: Option<String>,
    /// `None`: the pane list was unreadable (journaled as such).
    pub panes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panes_error: Option<String>,
    pub journaled: usize,
    pub journal_failures: Vec<String>,
    /// Panes whose decision would act (each journaled as suppressed).
    pub would_act: usize,
    /// Panes with at least one UNKNOWN read.
    pub with_unknowns: usize,
}

/// Why the loop returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    WindowElapsed,
    StopRequested,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RunExit {
    pub reason: StopReason,
    pub ticks: u64,
    pub started_ms: i64,
    pub stopped_ms: i64,
    pub exit_code: i32,
}

/// The op id of one pane's evaluation in one tick.
fn op_id(run_id: &str, tick: u64, terminal_id: &str) -> String {
    format!("run-{run_id}-t{tick}-{terminal_id}")
}

/// One tick over every live pane. Pure over its seams: a test drives it with
/// an injected `now_ms`.
pub fn tick(
    cfg: RunConfig,
    run_id: &str,
    n: u64,
    now_ms: i64,
    reads: &dyn RunReads,
    c3: &dyn crate::act::doors::Posters,
    sink: &dyn RecordSink,
) -> TickReport {
    let mut report = TickReport {
        tick: n,
        at_ms: now_ms,
        ..TickReport::default()
    };
    let now_unix = now_ms / 1000;
    report.refreshed = reads.begin_tick(now_ms);
    let panes = match reads.live_panes() {
        Ok(p) => p,
        Err(e) => {
            // Never skipped silently: the unreadable list is itself a record.
            let detail = json!({"tick": n, "panes": {"state": "unknown", "reason": e}});
            match sink.append(
                now_unix,
                "run.panes_unknown",
                &format!("run-{run_id}-t{n}"),
                None,
                None,
                detail,
            ) {
                Ok(()) => report.journaled += 1,
                Err(j) => report.journal_failures.push(format!("pane list: {j}")),
            }
            report.panes_error = Some(e);
            return report;
        }
    };
    report.panes = Some(panes.len());
    // Read once per tick: the join list and the device drain.
    let open = reads.open_sessions();
    let drain = reads.drain();
    for terminal_id in &panes {
        let op = op_id(run_id, n, terminal_id);
        let out = evaluate_pane(cfg, n, now_ms, terminal_id, &open, &drain, reads);
        if out.would_act {
            report.would_act += 1;
        }
        if !out.unknowns.is_empty() {
            report.with_unknowns += 1;
        }
        // Journal, then C3 (journal-then-post): a decision that is not on
        // disk is not posted.
        let journaled = match sink.append(
            now_unix,
            "run.decision",
            &op,
            Some(terminal_id),
            out.claude_session_id.as_deref(),
            out.detail.clone(),
        ) {
            Ok(()) => {
                report.journaled += 1;
                true
            }
            Err(e) => {
                report
                    .journal_failures
                    .push(format!("{terminal_id} decision: {e}"));
                false
            }
        };
        let c3_out = if journaled {
            pane::post_c3(&out, &op, c3)
        } else {
            json!({"posted": false, "c3_skipped": C3_SKIPPED_UNJOURNALED})
        };
        match sink.append(
            now_unix,
            "run.c3",
            &op,
            Some(terminal_id),
            out.claude_session_id.as_deref(),
            c3_out,
        ) {
            Ok(()) => report.journaled += 1,
            Err(e) => report
                .journal_failures
                .push(format!("{terminal_id} c3: {e}")),
        }
    }
    report
}

/// The loop: a tick every [`TICK_INTERVAL_MS`] until [`RUN_WINDOW_MS`] has
/// elapsed or a stop is requested, each checked only between ticks.
/// `on_tick` sees every report (the CLI prints it).
pub fn run_loop(
    cfg: RunConfig,
    run_id: &str,
    reads: &dyn RunReads,
    c3: &dyn crate::act::doors::Posters,
    sink: &dyn RecordSink,
    clock: &dyn Clock,
    on_tick: &mut dyn FnMut(&TickReport),
) -> RunExit {
    let started = clock.now_ms();
    let mut next_tick = started;
    let mut ticks = 0u64;
    let finish = |reason: StopReason, ticks: u64| RunExit {
        reason,
        ticks,
        started_ms: started,
        stopped_ms: clock.now_ms(),
        exit_code: 0,
    };
    loop {
        // The safe point: no tick (so no journal write) is in progress here.
        if clock.stop_requested() {
            return finish(StopReason::StopRequested, ticks);
        }
        let now = clock.now_ms();
        if now.saturating_sub(started) >= RUN_WINDOW_MS {
            return finish(StopReason::WindowElapsed, ticks);
        }
        if now >= next_tick {
            ticks += 1;
            let r = tick(cfg, run_id, ticks, now, reads, c3, sink);
            on_tick(&r);
            // An overrunning tick is followed at once, never doubled up.
            next_tick = next_tick.saturating_add(TICK_INTERVAL_MS).max(now);
            continue;
        }
        let window_end = started.saturating_add(RUN_WINDOW_MS);
        let wait = next_tick.min(window_end).saturating_sub(now);
        clock.sleep_ms(wait.clamp(1, SLEEP_SLICE_MS));
    }
}
