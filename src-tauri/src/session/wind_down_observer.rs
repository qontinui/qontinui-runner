//! Wind-down observation — the ONE place that turns live runner state into
//! [`qontinui_runner_lib::wind_down::eligibility`] inputs and attaches the
//! verdict to a census pass (plan `2026-09-13-drained-runner-never-reaches-idle`).
//!
//! Two callers, one body:
//!
//! - `GET /restart-readiness` calls [`observe_and_apply`] on its fresh pass and
//!   reports the result read-only;
//! - the drain arm of the wind-down tick calls the same function on its own
//!   pass, and while the device is drained that is also what keeps each pane's
//!   grid-idle window advancing between readiness requests (a window only
//!   extends on an observation — see `wind_down::GridIdleTracker`).
//!
//! The closer of finished sessions ([`crate::session::closing`]) acts on none of
//! these verdicts. It gathers its own facts, and from here it takes two readings,
//! [`looping_terminal_ids`] and [`work_status_for`], and the event that tells the
//! window which sessions are finished ([`TerminalWorkStatusEvent`]).
//!
//! **The grid read is sleep-free.** Each pane is observed with ONE grid snapshot
//! bracketed by two reads of its grid generation (`TerminalSession::
//! observe_grid_idle`); a generation that moved during the read counts as busy,
//! and the tracker extends a window only across observations with an unchanged
//! generation. That continuity check replaces a quiescence debounce, so
//! `/restart-readiness` — polled on every Stop turn by `wip-custody-record.sh`
//! under a 2 s client timeout — pays microseconds per pane, not a sleep. The
//! record read is the slow input: it runs off the executor, bounded by
//! [`RECORD_READ_TIMEOUT`].
//!
//! Nothing here closes anything. The pure rules live in the lib crate; this
//! module only gathers inputs:
//!
//! - **work axis** — the per-process `session_status` the pass already carries.
//!   The caller must have run `tracking_health::compute` with a FRESHLY fetched
//!   status map; the 600 s background census passes an empty one, which would
//!   make every terminal session `Unknown`;
//! - **finished_at** — when coord's row became `finished`, from the same fetch
//!   (`StatusFetch::finished_at_by_session_id`); absent on a coord that does not
//!   serve it, in which case the declaration does not bound the idle window;
//! - **sideband** — the pane's runner-local last OSC 9999 state;
//! - **grid** — the pane's tracked idle observation (reported as
//!   `idleEvidence`; it no longer decides "is it working?");
//! - **prompt** — the pane's input area through
//!   `graceful_exit::exit_input_area_clear`: the grid's one remaining job, a
//!   veto on an unsent draft or an open dialog;
//! - **record** — Claude Code's own `sessions/<pid>.json` status through
//!   `claude_activity::classify_from_record`, plus the transcript's last
//!   message time, read off the executor under [`RECORD_READ_TIMEOUT`]. It
//!   counts only when it is about the session bound to the process
//!   (`claude_activity::wind_down_record`);
//! - **children** — `has_live_children` from the pass's own snapshot, passed
//!   through as the `Option` it already is: `None` (the snapshot never
//!   enumerated that pid) must reach `eligibility` as `ChildrenUnknown` rather
//!   than being flattened into a confident "no children";
//! - **kind** — steward registry, then looping-agent registry, else terminal.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::mcp::session_work_status::StatusFetch;
use crate::session::claude_activity;
use crate::session::session_lifecycle_store::TerminalSessionRecord;
use crate::session::tracking_health::{
    LiveClaudeProcess, SessionWorkStatus, TrackingHealthPass, TrackingHealthReport,
};
use crate::terminal::agent_status_sideband::ObservedAgentState;
use crate::terminal::TerminalManager;
use qontinui_runner_lib::wind_down::{
    self, EligibilityInputs, GridIdle, PromptScreen, SessionKind, SessionRecord, Sideband,
    SidebandState, WindDownView, WorkStatus,
};

/// The cause recorded when the terminal-session plane cannot be counted
/// because `tracking_health::compute` saw an UNKNOWN process table. Shared
/// with the restart-readiness tests so the two cannot drift.
pub(crate) const TERMINAL_PLANE_TABLE_UNKNOWN: &str = "the terminal-session plane could not be determined: the process table is unreadable (the fresh process-table read failed or served only the stale last-good table, ProcessSnapshot::is_unknown), so live `claude` processes cannot be enumerated";

/// The census's undecided population, logged by its one reader: every
/// `/restart-readiness` request and every wind-down pass come through
/// [`fresh_pass`], so this is the only place it is observed, and one line
/// names both consequences (see [`undecided_unknown`]).
static CENSUS_UNDECIDED_LOG: crate::session::tracking_health::UndecidedLog =
    crate::session::tracking_health::UndecidedLog::new(
        "live-claude census",
        "a restart is refused (safe_to_restart: false) AND the wind-down executor's drain arm \
         closes nothing while it lasts",
    );

/// The `unknowns` entry for a pass whose census holds processes Claude Code's
/// session registry could not settle
/// ([`crate::session::tracking_health::TrackingHealthReport::undecided`]): a
/// possible npm-installed `claude` is never read as absent, so the pass is not
/// safe to act on. `None` when every process was decided.
pub(crate) fn undecided_unknown(
    report: &crate::session::tracking_health::TrackingHealthReport,
) -> Option<String> {
    let n = report.undecided.len();
    (n > 0).then(|| {
        let pids: Vec<String> = report.undecided.iter().map(|u| u.pid.to_string()).collect();
        format!(
            "{n} process{} (pid {}) may be a live npm-installed `claude` that Claude Code's \
             session registry could not settle ({}), so the live-`claude` census is UNDECIDED",
            if n == 1 { "" } else { "es" },
            pids.join(", "),
            report.undecided[0].reason,
        )
    })
}

/// What one [`observe_and_apply`] pass looked at, kept so a caller that ACTS on
/// a verdict (the Phase 4 wind-down executor) can log the inputs the verdict
/// was reached on, and resolve a process's pane and kind. Readiness ignores it.
#[derive(Debug, Clone, Default)]
pub struct ObservedInputs {
    /// `claude_session_id` → `terminal_id`.
    pub terminal_by_session: HashMap<String, String>,
    /// `terminal_id` → what its pane showed.
    pub by_terminal: HashMap<String, TerminalObservation>,
    pub steward_terminal_ids: HashSet<String>,
    pub looping_terminal_ids: HashSet<String>,
    /// Whether the looping-agent registry answered this pass. When it did
    /// not, `looping_terminal_ids` is empty and every looping agent's pane
    /// resolves to [`SessionKind::Terminal`], the strictest kind: it must also
    /// be finished. [`recheck`] gives no verdict then.
    pub looping_registry_resolved: bool,
    /// The instant every verdict in the pass was judged at.
    pub now_ms: i64,
}

impl ObservedInputs {
    /// The pane hosting `claude_session_id`, when the pass resolved one.
    pub fn terminal_for(&self, claude_session_id: &str) -> Option<&str> {
        self.terminal_by_session
            .get(claude_session_id)
            .map(String::as_str)
    }

    /// What that pane showed, or [`TerminalObservation::UNOBSERVABLE`].
    pub fn observation_for(&self, terminal_id: &str) -> TerminalObservation {
        self.by_terminal
            .get(terminal_id)
            .copied()
            .unwrap_or(TerminalObservation::UNOBSERVABLE)
    }

    /// The session kind the pass resolved for that pane.
    pub fn kind_for(&self, terminal_id: &str) -> SessionKind {
        session_kind_for(
            terminal_id,
            &self.steward_terminal_ids,
            &self.looping_terminal_ids,
        )
    }
}

/// Observe every top-level terminal-hosted process in `pass` and attach its
/// wind-down verdict (`LiveClaudeProcess::wind_down`). Nested subagents get
/// `None`. The verdict's clock is read AFTER the observations, so an
/// observation's `since` is never later than the `now` it is judged at.
pub fn observe_and_apply(
    app: &tauri::AppHandle,
    pass: &mut TrackingHealthPass,
    finished_at_by_session: &HashMap<String, i64>,
    records: &HashMap<u32, SessionRecord>,
    grace: Duration,
) -> ObservedInputs {
    use tauri::Manager;

    let terminal_by_session = terminal_ids_by_session(&pass.open_records);
    let wanted: HashSet<String> = pass
        .report
        .terminal_hosted
        .iter()
        .filter(|proc| !proc.nested_under_claude)
        .filter_map(|proc| proc.session_id.as_ref())
        .filter_map(|sid| terminal_by_session.get(sid).cloned())
        .collect();
    let manager = app
        .try_state::<Arc<TerminalManager>>()
        .map(|s| s.inner().clone());
    // Registry reads FIRST, pane observations second, and the clock last — so
    // `now_ms` is still read after the observations it judges (see this
    // function's doc comment). Hoisting these two above the observations, as
    // this code briefly did, pushed `now_ms` later than the observations by the
    // cost of two registry reads, which can only make an idle window look
    // longer than it was — the one direction that must never drift.
    let steward_terminal_ids = crate::mcp::steward::steward_terminal_ids();
    let looping = looping_terminal_ids(app);
    let looping_registry_resolved = looping.is_some();
    let looping_terminal_ids = looping.unwrap_or_default();
    let observations = observe_terminals(manager.as_deref(), wanted);
    let now_ms = chrono::Utc::now().timestamp_millis();
    apply_wind_down(
        &mut pass.report.terminal_hosted,
        &terminal_by_session,
        &observations,
        finished_at_by_session,
        records,
        &steward_terminal_ids,
        &looping_terminal_ids,
        grace,
        now_ms,
    );
    ObservedInputs {
        terminal_by_session,
        by_terminal: observations,
        steward_terminal_ids,
        looping_terminal_ids,
        looping_registry_resolved,
        now_ms,
    }
}

/// One freshly computed, freshly observed census pass — everything both
/// wind-down callers need, gathered once.
///
/// Built by [`fresh_pass`], which is the ONE place the sequence
/// "read the open ids → fetch the coord work axis in bulk → `tracking_health::
/// compute` with that FRESH map → [`observe_and_apply`]" lives. `GET
/// /restart-readiness` and the Phase 4 wind-down tick both go through it, so
/// the two can never drift into two differently-built censuses (the "second
/// census" the plan forbids).
pub struct FreshPass {
    /// `None` when the terminal plane could not be determined at all; the
    /// reason is then in `unknowns`. A pass that IS here can still be
    /// incomplete — a census with undecided processes ([`undecided_unknown`]) —
    /// and then `unknowns` names why: a caller that ACTS on the pass must act
    /// on nothing while `unknowns` is non-empty.
    pub pass: Option<TrackingHealthPass>,
    pub status_fetch: StatusFetch,
    pub observed: ObservedInputs,
    /// Claude Code's records for the pass's top-level terminal-hosted
    /// processes, as read for the verdict — handed on so `GET
    /// /restart-readiness`'s activity report does not read them a second
    /// time. Empty when the read missed.
    pub records: HashMap<u32, claude_activity::RecordReading>,
    /// What the record read left of [`RECORD_READ_TIMEOUT`]. A caller that
    /// reads more records for the same answer spends this, not a second full
    /// budget.
    pub record_read_left: Duration,
    /// Human-readable reasons the pass is incomplete, in the order they were
    /// discovered. `/restart-readiness` renders these verbatim.
    pub unknowns: Vec<String>,
}

/// Compute + observe one fresh pass. See [`FreshPass`]. `depth` names the
/// record statuses whose transcript tail is read:
/// [`claude_activity::RecordDepth::WindDown`] for a caller that only needs
/// the verdict, [`claude_activity::RecordDepth::ActivityAndWindDown`] for one
/// that will also report activity from the same read. `lane` picks the
/// one-at-a-time flag the record read takes — see [`RecordReadLane`].
/// `only_session` narrows the record read to that one Claude session's
/// process: every other process in the pass then reads `record_unknown`
/// (never closable), so only a caller that uses one verdict and discards the
/// rest — [`recheck`] — may pass it.
pub async fn fresh_pass(
    app: &tauri::AppHandle,
    grace: Duration,
    depth: claude_activity::RecordDepth,
    lane: RecordReadLane,
    only_session: Option<&str>,
) -> FreshPass {
    use tauri::Manager;

    let mut unknowns: Vec<String> = Vec::new();

    // `compute` reads `store.open_records()` itself, so it cannot be handed a
    // status map unless the ids are known first. A record that APPEARS between
    // this read and `compute`'s own gets no status and therefore blocks —
    // fail-closed by construction.
    let open_ids: Option<Vec<String>> = app
        .try_state::<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
        .map(|store| {
            store
                .open_records()
                .into_iter()
                .map(|r| r.claude_session_id)
                .collect()
        });
    let status_fetch: StatusFetch = match &open_ids {
        Some(ids) => crate::mcp::session_work_status::fetch(ids).await,
        // An unresolvable store is NOT "there was nothing to ask about" — it is
        // an axis that could not be consulted at all.
        None => StatusFetch::store_unavailable(),
    };

    let mut pass = 'terminal: {
        let Some(tm) = app.try_state::<Arc<TerminalManager>>() else {
            unknowns.push(
                "the terminal-session plane could not be determined: TerminalManager did not resolve"
                    .to_string(),
            );
            break 'terminal None;
        };
        let Some(store) =
            app.try_state::<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
        else {
            unknowns.push(
                "the terminal-session plane could not be determined: SessionLifecycleStore did not resolve"
                    .to_string(),
            );
            break 'terminal None;
        };
        let Some(sm) = app.try_state::<Arc<crate::claude_session::SessionManager>>() else {
            unknowns.push(
                "the terminal-session plane could not be determined: SessionManager did not resolve, so the exempt AI plane cannot be subtracted"
                    .to_string(),
            );
            break 'terminal None;
        };
        // NEVER `now()` here — that reference feeds the PID-reuse guard and
        // substituting it falsely flips live idle sessions to tracked-dead.
        let Some(boot_ms) = crate::session::tracking_health::primary_boot_unix_millis() else {
            unknowns.push(
                "the terminal-session plane could not be determined: the PID-reuse guard's primary-boot reference is not initialized yet (the runner is still starting)"
                    .to_string(),
            );
            break 'terminal None;
        };

        match crate::session::tracking_health::compute(
            tm.inner(),
            store.inner(),
            sm.inner(),
            boot_ms,
            &status_fetch.by_session_id,
            &status_fetch.since_by_session_id,
        )
        .await
        {
            Some(pass) => {
                // UNDECIDED reads as not-safe: the pass is kept (its counts
                // are reported), but it is incomplete, and a caller that acts
                // on a pass acts on none with an `unknowns` entry.
                let _ = CENSUS_UNDECIDED_LOG.observe(&pass.report.undecided);
                unknowns.extend(undecided_unknown(&pass.report));
                Some(pass)
            }
            None => {
                unknowns.push(TERMINAL_PLANE_TABLE_UNKNOWN.to_string());
                None
            }
        }
    };

    let mut records = HashMap::new();
    let mut record_read_left = RECORD_READ_TIMEOUT;
    let observed = match pass.as_mut() {
        Some(p) => {
            let read_began = std::time::Instant::now();
            records =
                read_wind_down_records(wind_down_pids(&p.report, only_session), depth, lane).await;
            record_read_left = RECORD_READ_TIMEOUT.saturating_sub(read_began.elapsed());
            let now_ms = chrono::Utc::now().timestamp_millis();
            let record_inputs = wind_down_records(&records, &p.report.terminal_hosted, now_ms);
            observe_and_apply(
                app,
                p,
                &status_fetch.finished_at_by_session_id,
                &record_inputs,
                grace,
            )
        }
        None => ObservedInputs::default(),
    };

    publish_work_status(app, pass.as_ref(), &observed);

    FreshPass {
        pass,
        status_fetch,
        observed,
        records,
        record_read_left,
        unknowns,
    }
}

/// Tauri event telling the webview which terminals host a session coord reads
/// as finished. The webview trims a hidden finished pane's scrollback on it.
pub const TERMINAL_WORK_STATUS_EVENT: &str = "terminal-work-status";

/// Payload of [`TERMINAL_WORK_STATUS_EVENT`].
///
/// Always coord's word on the session, read by the pass that sends it: the
/// closer's every 30 seconds, whether or not closing is switched on, that of
/// every `/restart-readiness` read, and those of the drain arm while the
/// computer is drained.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalWorkStatusEvent {
    /// `terminalId` → whether its session's work is finished; `null` = the
    /// terminal hosts a session whose status is UNKNOWN. A terminal hosting no
    /// session, or one that cannot be told, is absent, and absent is unknown:
    /// each event is the whole picture, so an empty one is sent too.
    pub finished: std::collections::BTreeMap<String, Option<bool>>,
}

impl TerminalWorkStatusEvent {
    pub fn send(&self, app: &tauri::AppHandle) {
        use tauri::Emitter;
        if let Err(e) = app.emit(TERMINAL_WORK_STATUS_EVENT, self) {
            tracing::debug!(error = %e, "emitting {TERMINAL_WORK_STATUS_EVENT} failed");
        }
    }
}

/// Coord's word on a session as [`TerminalWorkStatusEvent`] says it.
pub fn finished_or_unknown(coords_word: Option<&str>) -> Option<bool> {
    match work_status_of(coords_word) {
        WorkStatus::Finished => Some(true),
        WorkStatus::NotFinished => Some(false),
        WorkStatus::Unknown => None,
    }
}

/// Pure half of [`publish_work_status`]. Several sessions on one terminal: it
/// is finished only when every one is, and unknown when any of them is.
fn terminal_work_status(
    processes: &[LiveClaudeProcess],
    terminal_by_session: &HashMap<String, String>,
) -> TerminalWorkStatusEvent {
    let mut event = TerminalWorkStatusEvent::default();
    for process in processes.iter().filter(|p| !p.nested_under_claude) {
        let Some(terminal) = process
            .session_id
            .as_ref()
            .and_then(|sid| terminal_by_session.get(sid))
        else {
            continue;
        };
        let finished = finished_or_unknown(process.session_status.as_deref());
        event
            .finished
            .entry(terminal.clone())
            .and_modify(|all| *all = all.zip(finished).map(|(a, b)| a && b))
            .or_insert(finished);
    }
    event
}

fn publish_work_status(
    app: &tauri::AppHandle,
    pass: Option<&TrackingHealthPass>,
    observed: &ObservedInputs,
) {
    let Some(pass) = pass else { return };
    terminal_work_status(&pass.report.terminal_hosted, &observed.terminal_by_session).send(app);
}

/// Re-derive ONE session's wind-down verdict from a brand-new pass.
///
/// The Phase 4 executor closes up to four panes per tick and each close can
/// wait a full `EXIT_DEADLINE`, so the verdict that authorised the LAST close
/// in a batch can be minutes old by the time `/exit` is typed into its pane —
/// and in those minutes an operator can have returned to that session, worked
/// in it, and left it momentarily quiet again. `exit_prompt_ready` cannot tell
/// that state from idleness; only a re-observed grace window can. This is the
/// door for that re-check.
///
/// It re-runs [`fresh_pass`] rather than re-observing the pane alone,
/// deliberately: a pane observation refreshes only the pane's own inputs (grid,
/// prompt, sideband). A cheaper partial re-check would leave Claude Code's
/// record, `has_live_children` and coord's work axis frozen at the tick's start,
/// which is the very staleness this exists to remove.
///
/// **What it costs, in full.** One process-table census, this one session's
/// record and transcript tail (bounded by [`RECORD_READ_TIMEOUT`]), plus one
/// bulk work-status read — and that read is a coord HTTP call whose credential
/// resolution can block on the platform keychain. At `MAX_CLOSES_PER_TICK` of
/// four, with the first candidate exempt, that is up to three per tick, paid
/// only while the device is drained. It buys the difference between closing a
/// session on a verdict and closing one on a verdict that was true four
/// minutes ago.
///
/// `None` means the session is no longer a top-level terminal-hosted `claude`
/// this pass can see at all — which is not eligibility either — or that the
/// looping-agent registry did not answer, so the verdict's `kind` cannot be
/// trusted (the caller closes nothing on `None`).
pub async fn recheck(
    app: &tauri::AppHandle,
    grace: Duration,
    claude_session_id: &str,
    terminal_id: &str,
) -> Option<WindDownView> {
    let fresh = fresh_pass(
        app,
        grace,
        claude_activity::RecordDepth::WindDown,
        RecordReadLane::Executor,
        // Only this session's verdict is used, so only its record (and its
        // transcript tail) is read: a full read per candidate would put every
        // idle session's tail inside one `RECORD_READ_TIMEOUT` again.
        Some(claude_session_id),
    )
    .await;
    // An incomplete pass (see [`FreshPass::pass`]) re-derives no verdict.
    if !fresh.observed.looping_registry_resolved || !fresh.unknowns.is_empty() {
        return None;
    }
    // The pane must still host this session: a terminal id that has been
    // rebound to another session since the tick's first pass is not the pane
    // whose verdict we are re-checking.
    if fresh.observed.terminal_for(claude_session_id) != Some(terminal_id) {
        return None;
    }
    fresh
        .pass?
        .report
        .terminal_hosted
        .iter()
        .find(|proc| {
            !proc.nested_under_claude && proc.session_id.as_deref() == Some(claude_session_id)
        })
        .and_then(|proc| proc.wind_down.clone())
}

/// How long the wind-down record read may take. A read that fails or times
/// out costs the records — every process reads `record_unknown`, which is
/// never closable — never the verdict's availability.
pub const RECORD_READ_TIMEOUT: Duration = Duration::from_secs(3);

/// Which caller a pass's record read belongs to. Each lane has its OWN
/// one-at-a-time flag, so a reporting caller (`GET /restart-readiness`, which
/// may be polled every Stop turn and reads transcript tails for every status)
/// can never hold the flag the wind-down executor needs: a contended executor
/// read makes every session `record_unknown`, and nothing closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordReadLane {
    /// The wind-down executor: its pass and its pre-close [`recheck`].
    Executor,
    /// A read-only report (`GET /restart-readiness`).
    Report,
}

impl RecordReadLane {
    fn flag(self) -> &'static std::sync::atomic::AtomicBool {
        match self {
            RecordReadLane::Executor => &EXECUTOR_RECORD_READ_IN_FLIGHT,
            RecordReadLane::Report => &REPORT_RECORD_READ_IN_FLIGHT,
        }
    }
}

/// Set while an executor-lane wind-down record read is running; see
/// [`claude_activity::InFlightRead`] and [`RecordReadLane`].
static EXECUTOR_RECORD_READ_IN_FLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set while a report-lane wind-down record read is running; see
/// [`RecordReadLane`].
static REPORT_RECORD_READ_IN_FLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The unlistable-`sessions/`-dir condition as the wind-down reads last logged
/// it, both lanes together.
static UNLISTABLE_SESSIONS_LOG: claude_activity::UnlistableLog =
    claude_activity::UnlistableLog::new(
        "wind-down",
        "every session without a record elsewhere reads record_unknown and is never eligible",
    );

/// The top-level terminal-hosted processes of `report` — the ones a verdict
/// is computed for — with the census's process start for the record's
/// identity check. With `only_session`, just that session's process.
fn wind_down_pids(
    report: &TrackingHealthReport,
    only_session: Option<&str>,
) -> Vec<claude_activity::LivePid> {
    report
        .terminal_hosted
        .iter()
        .filter(|p| !p.nested_under_claude)
        .filter(|p| only_session.is_none_or(|sid| p.session_id.as_deref() == Some(sid)))
        .map(|p| claude_activity::LivePid {
            pid: p.pid,
            process_started_ms: p.age_s.map(|age_s| report.checked_at_ms - age_s * 1000),
        })
        .collect()
}

/// Claude Code's record for every top-level terminal-hosted process, read
/// ONCE per pass through [`claude_activity::read_records_bounded`] with
/// transcript tails at `depth`. Config-dir discovery runs inside the
/// blocking, timed section. Empty — every process `record_unknown`, which is
/// never closable — on any miss.
async fn read_wind_down_records(
    pids: Vec<claude_activity::LivePid>,
    depth: claude_activity::RecordDepth,
    lane: RecordReadLane,
) -> HashMap<u32, claude_activity::RecordReading> {
    read_wind_down_records_with(lane.flag(), RECORD_READ_TIMEOUT, pids, move |pids| {
        read_and_log_unlistable(
            &crate::terminal::transcript::find_transcript_config_dirs(
                &qontinui_runner_lib::cli_profile::claude::PROFILE,
            ),
            &pids,
            depth,
            &UNLISTABLE_SESSIONS_LOG,
        )
    })
    .await
}

/// One read of `config_dirs`. An unlistable `sessions/` dir turns every
/// would-be `Missing` into `Unlisted`, which `wind_down_record` reads as
/// `record_unknown`, never closable. So the verdicts need no handling of it,
/// but nothing else says WHY those sessions read unknown: `log` names the dir,
/// once per transition.
fn read_and_log_unlistable(
    config_dirs: &[std::path::PathBuf],
    pids: &[claude_activity::LivePid],
    depth: claude_activity::RecordDepth,
    log: &claude_activity::UnlistableLog,
) -> HashMap<u32, claude_activity::RecordReading> {
    let readings =
        claude_activity::read_records(config_dirs, pids, &claude_activity::proc_start_ticks, depth);
    log.observe(config_dirs, &readings.unlistable);
    readings.by_pid
}

/// [`read_wind_down_records`] with its flag, deadline and reader injected —
/// the seam its miss handling is tested through.
async fn read_wind_down_records_with<F>(
    flag: &'static std::sync::atomic::AtomicBool,
    timeout: Duration,
    pids: Vec<claude_activity::LivePid>,
    read: F,
) -> HashMap<u32, claude_activity::RecordReading>
where
    F: FnOnce(Vec<claude_activity::LivePid>) -> HashMap<u32, claude_activity::RecordReading>
        + Send
        + 'static,
{
    if pids.is_empty() {
        return HashMap::new();
    }
    match claude_activity::read_records_bounded(flag, timeout, move || read(pids)).await {
        Ok(readings) => readings,
        Err(miss) => {
            tracing::warn!("wind-down: {miss} — every session reads record_unknown");
            HashMap::new()
        }
    }
}

/// The wind-down record input for each reading, judged against the session that
/// `processes` binds to its pid: the one whose `finished` the verdict reads.
pub fn wind_down_records(
    readings: &HashMap<u32, claude_activity::RecordReading>,
    processes: &[LiveClaudeProcess],
    now_ms: i64,
) -> HashMap<u32, SessionRecord> {
    let bound: HashMap<u32, &str> = processes
        .iter()
        .filter_map(|p| Some((p.pid, p.session_id.as_deref()?)))
        .collect();
    readings
        .iter()
        .map(|(pid, reading)| {
            let record =
                claude_activity::wind_down_record(reading, bound.get(pid).copied(), now_ms);
            (*pid, record)
        })
        .collect()
}

/// What one terminal pane showed wind-down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalObservation {
    pub sideband: Sideband,
    pub grid: GridIdle,
    /// The input area, judged by `graceful_exit::exit_input_area_clear` — the
    /// grid's veto on a close (unsent draft, dialog, no prompt).
    pub prompt: PromptScreen,
    /// Since when this process has seen the pane's screen unchanged — the
    /// grace clock's per-process floor. `None` when it could not be read.
    pub screen_quiet_since_ms: Option<i64>,
    /// When input was last written to the pane's PTY — the grace clock's
    /// input floor. `None` when none has been since this process made it.
    pub last_input_at_ms: Option<i64>,
}

impl TerminalObservation {
    /// No live pane to look at: every pane-derived input is unknown.
    pub const UNOBSERVABLE: Self = Self {
        sideband: Sideband::Unreadable,
        grid: GridIdle::Unknown,
        prompt: PromptScreen::Unknown,
        screen_quiet_since_ms: None,
        last_input_at_ms: None,
    };
}

/// The coord work axis as eligibility reads it — from the per-process status
/// the caller's FRESH work-status read resolved (never the background census's
/// empty map). Absent, unset, unrecognised and ambiguous are all `Unknown`.
pub fn work_status_for(process: &LiveClaudeProcess) -> WorkStatus {
    work_status_of(process.session_status.as_deref())
}

fn work_status_of(coords_word: Option<&str>) -> WorkStatus {
    match coords_word.map(SessionWorkStatus::parse) {
        Some(SessionWorkStatus::Finished) => WorkStatus::Finished,
        Some(SessionWorkStatus::Unrecognised(_)) | None => WorkStatus::Unknown,
        Some(_) => WorkStatus::NotFinished,
    }
}

/// A pane's last-state slot as eligibility reads it.
pub fn sideband_from(read: Result<Option<ObservedAgentState>, String>) -> Sideband {
    match read {
        Ok(None) => Sideband::NeverReported,
        Ok(Some(observed)) => Sideband::Reported {
            state: if observed.is_working() {
                SidebandState::Working
            } else {
                SidebandState::NotWorking
            },
            set_at_ms: observed.set_at_ms,
        },
        Err(_) => Sideband::Unreadable,
    }
}

/// Steward first, then looping agent, else an ordinary terminal session — the
/// strictest kind, so an unresolvable registry never relaxes the `finished`
/// requirement.
pub fn session_kind_for(
    terminal_id: &str,
    steward_terminal_ids: &HashSet<String>,
    looping_terminal_ids: &HashSet<String>,
) -> SessionKind {
    if steward_terminal_ids.contains(terminal_id) {
        SessionKind::Steward
    } else if looping_terminal_ids.contains(terminal_id) {
        SessionKind::Looping
    } else {
        SessionKind::Terminal
    }
}

/// `claude_session_id` → `terminal_id`, from the pass's open records.
pub fn terminal_ids_by_session(open_records: &[TerminalSessionRecord]) -> HashMap<String, String> {
    open_records
        .iter()
        .map(|r| (r.claude_session_id.clone(), r.terminal_id.clone()))
        .collect()
}

/// The wind-down view for one process, or `None` for a nested subagent (a
/// graceful exit targets the pane's top-level `claude`; a nested one leaves
/// with it).
#[allow(clippy::too_many_arguments)]
pub fn wind_down_for_process(
    process: &LiveClaudeProcess,
    terminal_by_session: &HashMap<String, String>,
    observations: &HashMap<String, TerminalObservation>,
    finished_at_by_session: &HashMap<String, i64>,
    records: &HashMap<u32, SessionRecord>,
    steward_terminal_ids: &HashSet<String>,
    looping_terminal_ids: &HashSet<String>,
    grace: Duration,
    now_ms: i64,
) -> Option<WindDownView> {
    if process.nested_under_claude {
        return None;
    }
    let terminal_id = process
        .session_id
        .as_ref()
        .and_then(|sid| terminal_by_session.get(sid));
    let kind = terminal_id.map_or(SessionKind::Terminal, |tid| {
        session_kind_for(tid, steward_terminal_ids, looping_terminal_ids)
    });
    let observation = terminal_id
        .and_then(|tid| observations.get(tid))
        .copied()
        .unwrap_or(TerminalObservation::UNOBSERVABLE);
    let work_status = work_status_for(process);
    let finished_at_ms = match work_status {
        WorkStatus::Finished => process
            .session_id
            .as_ref()
            .and_then(|sid| finished_at_by_session.get(sid))
            .copied(),
        _ => None,
    };
    let inputs = EligibilityInputs {
        kind,
        work_status,
        sideband: observation.sideband,
        grid: observation.grid,
        prompt: observation.prompt,
        screen_quiet_since_ms: observation.screen_quiet_since_ms,
        last_input_at_ms: observation.last_input_at_ms,
        // No record read for this pid (none found, a failed or timed-out
        // read) is UNKNOWN, which is never closable.
        record: records
            .get(&process.pid)
            .copied()
            .unwrap_or(SessionRecord::UNKNOWN),
        // Passed through, NOT re-wrapped in `Some`. A snapshot that never
        // enumerated this pid carries `None` here, and that has to survive as
        // far as `eligibility`, which turns it into `ChildrenUnknown`. Wrapping
        // it — which this line used to do — made an uncomputable input render
        // as a confident "no children" and left `ChildrenUnknown` unreachable.
        has_live_children: process.has_live_children,
        finished_at_ms,
        grace,
    };
    Some(WindDownView::from_verdict(
        &wind_down::eligibility(&inputs, now_ms),
        kind,
        observation.grid,
    ))
}

/// Attach [`wind_down_for_process`] to every process in `processes`.
#[allow(clippy::too_many_arguments)]
pub fn apply_wind_down(
    processes: &mut [LiveClaudeProcess],
    terminal_by_session: &HashMap<String, String>,
    observations: &HashMap<String, TerminalObservation>,
    finished_at_by_session: &HashMap<String, i64>,
    records: &HashMap<u32, SessionRecord>,
    steward_terminal_ids: &HashSet<String>,
    looping_terminal_ids: &HashSet<String>,
    grace: Duration,
    now_ms: i64,
) {
    for process in processes.iter_mut() {
        process.wind_down = wind_down_for_process(
            process,
            terminal_by_session,
            observations,
            finished_at_by_session,
            records,
            steward_terminal_ids,
            looping_terminal_ids,
            grace,
            now_ms,
        );
    }
}

/// Observe every named pane: its last sideband state and one tracked grid-idle
/// snapshot. A pane that no longer exists, or no `TerminalManager` at all, is
/// [`TerminalObservation::UNOBSERVABLE`]. No sleep, no await.
pub fn observe_terminals(
    manager: Option<&TerminalManager>,
    terminal_ids: HashSet<String>,
) -> HashMap<String, TerminalObservation> {
    terminal_ids
        .into_iter()
        .map(|terminal_id| {
            let observation = match manager.and_then(|m| m.get(&terminal_id)) {
                Some(session) => {
                    let (screen, screen_quiet_since_ms) = session.observe_screen_quiet();
                    TerminalObservation {
                        sideband: sideband_from(session.last_agent_status()),
                        grid: session.observe_grid_idle(),
                        prompt: prompt_screen_from(&screen),
                        screen_quiet_since_ms,
                        last_input_at_ms: session.last_input_at_ms(),
                    }
                }
                None => TerminalObservation::UNOBSERVABLE,
            };
            (terminal_id, observation)
        })
        .collect()
}

/// The grid's veto input: [`crate::terminal::graceful_exit::exit_input_area_clear`]
/// over one screen read.
pub fn prompt_screen_from(screen: &crate::terminal::graceful_exit::ScreenText) -> PromptScreen {
    match crate::terminal::graceful_exit::exit_input_area_clear(screen) {
        Ok(()) => PromptScreen::Ready,
        Err(_) => PromptScreen::NotReady,
    }
}

/// Terminal ids the looping-agent registry currently attributes to an agent,
/// or `None` when the registry is not reachable. Then no caller may read a pane
/// as an ordinary session's ([`ObservedInputs::looping_registry_resolved`]).
pub fn looping_terminal_ids(app: &tauri::AppHandle) -> Option<HashSet<String>> {
    use tauri::Manager;

    app.try_state::<Arc<qontinui_runner_lib::looping_agent::registry::LoopingAgentRegistry>>()
        .map(|registry| {
            registry
                .list()
                .into_iter()
                .filter_map(|rec| rec.runtime.terminal_id)
                .collect()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(session_id: Option<&str>, status: Option<&str>) -> LiveClaudeProcess {
        LiveClaudeProcess {
            pid: 1,
            parent_pid: None,
            image: Some("claude".to_string()),
            age_s: Some(60),
            cwd: None,
            has_live_children: Some(false),
            nested_under_claude: false,
            session_id: session_id.map(str::to_string),
            session_status: status.map(str::to_string),
            session_status_since: None,
            blocks_restart: status != Some("finished"),
            wind_down: None,
            stray_wait_shells: 0,
        }
    }

    #[test]
    fn a_terminals_work_status_is_what_coord_resolved_or_unknown() {
        let by_session: HashMap<String, String> = [
            ("done", "t-done"),
            ("busy", "t-busy"),
            ("silent", "t-silent"),
            ("shared-a", "t-shared"),
            ("shared-b", "t-shared"),
            ("half-a", "t-half"),
            ("half-b", "t-half"),
        ]
        .into_iter()
        .map(|(s, t)| (s.to_string(), t.to_string()))
        .collect();
        let mut nested = process(Some("busy"), Some("finished"));
        nested.nested_under_claude = true;
        let event = terminal_work_status(
            &[
                process(Some("done"), Some("finished")),
                process(Some("busy"), Some("working")),
                nested,
                process(Some("silent"), None),
                process(Some("shared-a"), Some("finished")),
                process(Some("shared-b"), Some("working")),
                process(Some("half-a"), Some("finished")),
                process(Some("half-b"), None),
                process(Some("no-terminal"), Some("finished")),
            ],
            &by_session,
        );
        let want = [
            ("t-busy", Some(false)),
            ("t-done", Some(true)),
            ("t-half", None),
            ("t-shared", Some(false)),
            ("t-silent", None),
        ];
        assert_eq!(
            event.finished.into_iter().collect::<Vec<_>>(),
            want.map(|(t, f)| (t.to_string(), f)).to_vec()
        );
    }

    #[test]
    fn wind_down_work_status_mapping() {
        let p = |s: Option<&str>| process(Some("s"), s);
        assert_eq!(work_status_for(&p(Some("finished"))), WorkStatus::Finished);
        assert_eq!(work_status_for(&p(Some("done"))), WorkStatus::Finished);
        for word in ["working", "blocked", "stalled", "waiting_human"] {
            assert_eq!(work_status_for(&p(Some(word))), WorkStatus::NotFinished);
        }
        assert_eq!(work_status_for(&p(Some("vibing"))), WorkStatus::Unknown);
        assert_eq!(work_status_for(&p(None)), WorkStatus::Unknown);
    }

    #[test]
    fn wind_down_sideband_mapping() {
        assert_eq!(sideband_from(Ok(None)), Sideband::NeverReported);
        assert_eq!(sideband_from(Err("poisoned".into())), Sideband::Unreadable);
        assert_eq!(
            sideband_from(Ok(Some(ObservedAgentState {
                state: "working".into(),
                set_at_ms: 5
            }))),
            Sideband::Reported {
                state: SidebandState::Working,
                set_at_ms: 5
            }
        );
        assert_eq!(
            sideband_from(Ok(Some(ObservedAgentState {
                state: "finished".into(),
                set_at_ms: 6
            }))),
            Sideband::Reported {
                state: SidebandState::NotWorking,
                set_at_ms: 6
            }
        );
    }

    #[test]
    fn wind_down_kind_resolution_prefers_steward_then_looping() {
        let stewards: HashSet<String> = ["t-steward".to_string()].into();
        let loops: HashSet<String> = ["t-loop".to_string(), "t-steward".to_string()].into();
        assert_eq!(
            session_kind_for("t-steward", &stewards, &loops),
            SessionKind::Steward
        );
        assert_eq!(
            session_kind_for("t-loop", &stewards, &loops),
            SessionKind::Looping
        );
        assert_eq!(
            session_kind_for("t-other", &stewards, &loops),
            SessionKind::Terminal
        );
    }

    #[test]
    fn finished_at_bounds_the_window_only_for_a_finished_row() {
        let grace = Duration::from_secs(600);
        let terminal_by_session: HashMap<String, String> =
            [("s".to_string(), "t".to_string())].into();
        let observations: HashMap<String, TerminalObservation> = [(
            "t".to_string(),
            TerminalObservation {
                sideband: Sideband::NeverReported,
                grid: GridIdle::Idle { since_ms: 1_000 },
                prompt: PromptScreen::Ready,
                screen_quiet_since_ms: Some(1_000),
                last_input_at_ms: None,
            },
        )]
        .into();
        let finished_at: HashMap<String, i64> = [("s".to_string(), 500_000)].into();
        let view = |status: &str, now_ms: i64| {
            wind_down_for_process(
                &process(Some("s"), Some(status)),
                &terminal_by_session,
                &observations,
                &finished_at,
                &[(
                    1,
                    SessionRecord {
                        status: qontinui_runner_lib::wind_down::RecordStatus::Idle,
                        last_message_ms: Some(1_000),
                    },
                )]
                .into(),
                &HashSet::new(),
                &HashSet::new(),
                grace,
                now_ms,
            )
            .unwrap()
        };
        let not_yet = view("finished", 1_000 + 600_000);
        assert_eq!(
            (not_yet.eligibility, not_yet.since),
            ("not_yet", Some(500_000))
        );
        assert_eq!(view("finished", 500_000 + 600_000).eligibility, "eligible");
        // The same map entry is not consulted for a row that does not read
        // finished (and that row is ineligible anyway).
        assert_eq!(view("working", i64::MAX).reason, Some("not_finished"));
    }

    /// (e)/(f) at the seam: the screen that becomes the verdict's `prompt`
    /// input. A draft or a permission dialog under a completed-turn line is
    /// NotReady; an empty prompt is Ready even when the turn-complete
    /// heuristic would read the grid busy.
    #[test]
    fn prompt_screen_vetoes_a_draft_and_a_dialog_only() {
        use crate::terminal::graceful_exit::ScreenText;
        let edge = "─".repeat(75);
        let screen = |rows: Vec<&str>, cursor_row: u16, cursor_col: u16| ScreenText {
            lines: rows.into_iter().map(str::to_string).collect(),
            cursor_row,
            cursor_col,
            cursor_row_dim: None,
        };
        let draft = screen(
            vec![
                "✻ Cooked for 5m 33s · done 8:55 PM",
                &edge,
                "❯\u{a0}draft text",
                &edge,
            ],
            2,
            12,
        );
        assert_eq!(prompt_screen_from(&draft), PromptScreen::NotReady);
        let dialog = screen(
            vec![
                "✻ Cooked for 5m 33s · done 8:55 PM",
                " Do you want to proceed?",
                " ❯ 1. Yes",
                "   2. No, and tell Claude what to do differently (esc)",
            ],
            2,
            3,
        );
        assert_eq!(prompt_screen_from(&dialog), PromptScreen::NotReady);
        let clean_but_odd_wording = screen(
            vec!["✻ Cooked for about 5 minutes", &edge, "❯\u{a0}", &edge],
            2,
            2,
        );
        assert_eq!(
            prompt_screen_from(&clean_but_odd_wording),
            PromptScreen::Ready
        );
    }

    /// A record read that is contended, unwinds, or times out leaves every
    /// session `record_unknown` — never closable.
    #[tokio::test]
    async fn a_missed_record_read_makes_every_session_record_unknown() {
        use std::sync::atomic::AtomicBool;
        let pids = vec![claude_activity::LivePid {
            pid: 1,
            process_started_ms: None,
        }];
        let idle_reading = || -> HashMap<u32, claude_activity::RecordReading> {
            [(
                1,
                claude_activity::RecordReading::Parsed(claude_activity::RecordEvidence {
                    status: "idle".to_string(),
                    status_updated_at_ms: Some(1),
                    last_message_ms: Some(1),
                    session_id: None,
                    identity_checked: true,
                }),
            )]
            .into()
        };
        static HELD: AtomicBool = AtomicBool::new(true);
        static PANICS: AtomicBool = AtomicBool::new(false);
        static SLOW: AtomicBool = AtomicBool::new(false);
        static OK: AtomicBool = AtomicBool::new(false);
        let contended =
            read_wind_down_records_with(&HELD, Duration::from_secs(5), pids.clone(), move |_| {
                idle_reading()
            })
            .await;
        let unwound = read_wind_down_records_with(
            &PANICS,
            Duration::from_secs(5),
            pids.clone(),
            |_| -> HashMap<u32, claude_activity::RecordReading> { panic!("unwinds") },
        )
        .await;
        // The read ends only when `release` is dropped, so it cannot win the
        // race against the deadline on a loaded machine.
        let (release, held) = std::sync::mpsc::channel::<()>();
        let timed_out = read_wind_down_records_with(
            &SLOW,
            Duration::from_millis(20),
            pids.clone(),
            move |_| {
                let _ = held.recv();
                idle_reading()
            },
        )
        .await;
        drop(release);
        let ok =
            read_wind_down_records_with(&OK, Duration::from_secs(5), pids, move |_| idle_reading())
                .await;

        let reason = |readings: &HashMap<u32, claude_activity::RecordReading>| {
            let terminal_by_session: HashMap<String, String> =
                [("s".to_string(), "t".to_string())].into();
            let observations: HashMap<String, TerminalObservation> = [(
                "t".to_string(),
                TerminalObservation {
                    sideband: Sideband::NeverReported,
                    grid: GridIdle::Idle { since_ms: 1 },
                    prompt: PromptScreen::Ready,
                    screen_quiet_since_ms: Some(1),
                    last_input_at_ms: None,
                },
            )]
            .into();
            let proc = process(Some("s"), Some("finished"));
            wind_down_for_process(
                &proc,
                &terminal_by_session,
                &observations,
                &HashMap::new(),
                &wind_down_records(readings, std::slice::from_ref(&proc), 10),
                &HashSet::new(),
                &HashSet::new(),
                Duration::from_secs(600),
                i64::MAX,
            )
            .unwrap()
            .reason
        };
        for (what, readings) in [
            ("contended", &contended),
            ("unwound", &unwound),
            ("timed out", &timed_out),
        ] {
            assert!(readings.is_empty(), "{what}");
            assert_eq!(reason(readings), Some("record_unknown"), "{what}");
        }
        assert_eq!(reason(&ok), None, "the control: an idle record is eligible");
    }

    /// The view of a finished session `s` in pane `t`, long past its grace
    /// period unless `observation` or `record` says otherwise.
    fn finished_view(
        observation: TerminalObservation,
        record: claude_activity::RecordEvidence,
        now_ms: i64,
    ) -> WindDownView {
        let proc = process(Some("s"), Some("finished"));
        wind_down_for_process(
            &proc,
            &[("s".to_string(), "t".to_string())].into(),
            &[("t".to_string(), observation)].into(),
            &HashMap::new(),
            &wind_down_records(
                &[(proc.pid, claude_activity::RecordReading::Parsed(record))].into(),
                std::slice::from_ref(&proc),
                now_ms,
            ),
            &HashSet::new(),
            &HashSet::new(),
            Duration::from_secs(600),
            now_ms,
        )
        .unwrap()
    }

    fn idle_record_of(session_id: &str) -> claude_activity::RecordEvidence {
        claude_activity::RecordEvidence {
            status: "idle".to_string(),
            status_updated_at_ms: Some(1_000),
            last_message_ms: Some(1_000),
            session_id: Some(session_id.to_string()),
            identity_checked: true,
        }
    }

    const QUIET_PANE: TerminalObservation = TerminalObservation {
        sideband: Sideband::NeverReported,
        grid: GridIdle::Idle { since_ms: 1_000 },
        prompt: PromptScreen::Ready,
        screen_quiet_since_ms: Some(1_000),
        last_input_at_ms: None,
    };

    /// The operator ran `/clear` in a finished session's pane: the binding
    /// still names the finished `s`, while the process runs `s2`, idle past the
    /// grace period and never declared finished.
    #[test]
    fn an_idle_record_of_another_session_never_makes_a_finished_one_eligible() {
        let drifted = finished_view(QUIET_PANE, idle_record_of("s2"), 10_000_000);
        assert_eq!(
            (drifted.eligibility, drifted.reason),
            ("ineligible", Some("record_unknown"))
        );
        let own = finished_view(QUIET_PANE, idle_record_of("s"), 10_000_000);
        assert_eq!(own.eligibility, "eligible", "the control: its own record");
    }

    /// The pane's quiet time and its last input each reach the grace clock.
    #[test]
    fn the_screen_quiet_and_input_floors_restart_the_grace_period() {
        let now_ms = 10_000_000;
        let recent = now_ms - 1_000;
        for (what, observation) in [
            (
                "screen quiet",
                TerminalObservation {
                    screen_quiet_since_ms: Some(recent),
                    ..QUIET_PANE
                },
            ),
            (
                "last input",
                TerminalObservation {
                    last_input_at_ms: Some(recent),
                    ..QUIET_PANE
                },
            ),
        ] {
            let view = finished_view(observation, idle_record_of("s"), now_ms);
            assert_eq!(
                (view.eligibility, view.since),
                ("not_yet", Some(recent)),
                "{what}"
            );
        }
    }

    /// A `sessions` that cannot be listed is logged by the wind-down's own
    /// reader, and its pids read unknown.
    #[test]
    fn an_unlistable_sessions_dir_is_logged() {
        static LOG: claude_activity::UnlistableLog =
            claude_activity::UnlistableLog::new("test", "test");
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        std::fs::write(&sessions, "not a directory").unwrap();
        let readings = read_and_log_unlistable(
            &[root.path().to_path_buf()],
            &[claude_activity::LivePid {
                pid: 1,
                process_started_ms: None,
            }],
            claude_activity::RecordDepth::WindDown,
            &LOG,
        );
        assert_eq!(readings[&1], claude_activity::RecordReading::Unlisted);
        assert_eq!(LOG.reported(), vec![sessions]);
    }

    #[test]
    fn observing_without_a_terminal_manager_is_unobservable() {
        let got = observe_terminals(None, ["t1".to_string()].into());
        assert_eq!(got.get("t1"), Some(&TerminalObservation::UNOBSERVABLE));
    }
}
