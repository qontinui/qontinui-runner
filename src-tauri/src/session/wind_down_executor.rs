//! The wind-down tick: every [`TICK`], what this runner closes by itself.
//!
//! One tick, under the one pass lock ([`acquire_close_pass`]):
//!
//! 1. The wall clock is compared with the monotonic clock ([`ClockJumpGuard`]).
//! 2. The closer of finished sessions works ([`crate::session::closing`]),
//!    whatever the drain state says.
//! 3. While coord holds this device drained, the drain arm ([`wind_down_once`])
//!    gets what is left of the tick's budget ([`drain_share_after`]). When the
//!    drain is over, the stewards it stopped are started again ([`undrain`]).
//!
//! A drain state that could not be read is neither a drain nor the end of one,
//! so step 3 does nothing then.
//!
//! ## The drain arm
//!
//! It asks whether this computer can become quiet, not whether a session is
//! finished: every session that is idle past its grace period
//! ([`qontinui_runner_lib::wind_down::eligibility`]) is asked to leave, looping
//! agents and stewards included. A loop's definition stays, so its supervisor
//! brings the agent back after the drain. A stopped steward is remembered on
//! disk ([`StoppedByDrain`]), because nothing else would start it again.
//!
//! It presents no close authority, so the primitive refuses every pane in which
//! a `claude` still lives. That is recorded as [`WIND_DOWN_NO_CLOSE_AUTHORITY`].
//!
//! ## No kill
//!
//! Both arms reach a pane through [`wind_down_exit`], which calls
//! `TerminalManager::graceful_exit`, and never through `TerminalManager::close`,
//! which kills. The primitive proves the pane clear once more right before it
//! removes it, so a `claude` that was started again in the meantime survives as
//! [`WIND_DOWN_CLOSE_REFUSED`].
//!
//! Such a refusal leaves a pane with a bare shell. A steward in it counts as
//! stopped ([`claude_left`]). A looping agent in it still counts as running until
//! its supervisor relaunches it (`looping_agent_supervisor::resolve_live_session`
//! looks at the shell).
//!
//! ## The grace period is wall-clock time
//!
//! So is every clock that `eligibility` folds: the transcript's last message,
//! coord's `finished_at`, the sideband report, the screen's quiet time. The first
//! two are not measured here, so they cannot be counted on the monotonic clock. A
//! step of the wall clock by a grace period or more would make every pane look
//! idle for that long. So a step past [`CLOCK_SKEW_TOLERANCE`], in either
//! direction, stops the drain arm for a full grace period.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use tracing::{debug, info, warn};

use crate::coord_drain_state::CoordDrainState;
use crate::session::closing::GuardClose;
use crate::session::session_lifecycle_store::{
    SessionLifecycleStore, WIND_DOWN_ARM_DRAIN, WIND_DOWN_ARM_FINISHED_CLOSE, WIND_DOWN_CLOSED,
    WIND_DOWN_CLOSE_REFUSED, WIND_DOWN_CLOSE_UNKNOWN, WIND_DOWN_EXIT_STUCK,
    WIND_DOWN_NOT_ATTEMPTED, WIND_DOWN_NO_CLOSE_AUTHORITY,
};
use crate::session::tracking_health::{LiveClaudeProcess, TrackingHealthPass};
use crate::session::wind_down_observer;
use crate::terminal::close_authority::CloseAuthority;
use crate::terminal::graceful_exit::{ChildExemptions, GracefulExitOutcome};
use crate::terminal::TerminalManager;
use qontinui_runner_lib::wind_down::{self, SessionKind};

/// How often the executor looks (plan Phase 4).
pub const TICK: Duration = Duration::from_secs(30);

/// Boot-settle delay before the first tick, matching the looping supervisor's.
/// A runner that has just started has no trustworthy idle windows anyway.
pub const BOOT_SETTLE_DELAY: Duration = Duration::from_secs(60);

/// Deadline handed to each `graceful_exit` — the primitive's own default.
pub const EXIT_DEADLINE: Duration = crate::terminal::graceful_exit::DEFAULT_DEADLINE;

/// Closes attempted per tick. Each one can wait up to [`EXIT_DEADLINE`], so an
/// unbounded batch would make one tick outlast many; the rest come back on the
/// next tick, which is the whole point of a tick.
pub const MAX_CLOSES_PER_TICK: usize = 4;

/// Wall-clock/monotonic disagreement past which this tick's idle windows are
/// not trusted. Generous enough for timer granularity and a late tick —
/// lateness moves BOTH clocks — and far below the 10 min grace.
pub const CLOCK_SKEW_TOLERANCE: Duration = Duration::from_secs(5);

/// Environment kill switch: exactly `0` disables the executor on this machine.
/// Absent, `1`, or anything else leaves it on.
pub const ENABLE_ENV: &str = "QONTINUI_WIND_DOWN_EXECUTOR";

/// Is the executor armed on this machine? See [`ENABLE_ENV`].
pub fn enabled() -> bool {
    std::env::var(ENABLE_ENV).ok().as_deref() != Some("0")
}

// ---------------------------------------------------------------------------
// The pure core
// ---------------------------------------------------------------------------

/// What one tick does about the drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickAction {
    /// Drained: look for eligible sessions and close them (the drain arm).
    WindDown,
    /// Autonomous spawns are allowed again after a drain: restart what the
    /// drain stopped.
    Undrain,
    /// Not drained and nothing owed, or the state could not be read.
    Nothing,
}

/// What the drain arm may still do on a tick: the rest of the tick's one
/// budget, and the sessions it must leave alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DrainShare {
    /// Close attempts left for the drain arm this tick.
    pub budget: usize,
    /// `claude` session ids that the closer of finished sessions tried to close
    /// this tick. What came of it stands until the next tick.
    pub skip: BTreeSet<String>,
}

/// PURE: the drain arm's share of a tick on which the closer of finished
/// sessions ([`crate::session::closing`]) tried to close `tried`. Every try,
/// whatever came of it, spent one slot of [`MAX_CLOSES_PER_TICK`].
pub(crate) fn drain_share_after(tried: Vec<String>) -> DrainShare {
    DrainShare {
        budget: MAX_CLOSES_PER_TICK.saturating_sub(tried.len()),
        skip: tried.into_iter().collect(),
    }
}

/// PURE: decide one tick from the drain state and whether this runner still
/// OWES an undrain — a drain it has seen (or, across a restart, one whose
/// stopped-by-drain set it inherited) that has not yet been undone.
///
/// A `Drained` whose `until` has already passed is over, and is read as
/// allowing — the same rule `coord_drain_state::gate_for_at` applies, so the
/// executor and the spawn gate can never disagree about an expired drain.
///
/// `NotEnrolled` sits with `Clear`: both ALLOW autonomous spawns, so if this
/// runner was wound down and is now un-drained by either route, what the drain
/// stopped is owed a restart. `Unknown` is neither a drain nor an undrain, and
/// does nothing: an unreadable state is not evidence for any action.
pub fn decide_tick(state: &CoordDrainState, owes_undrain: bool, now: DateTime<Utc>) -> TickAction {
    let allows = match state {
        CoordDrainState::Clear | CoordDrainState::NotEnrolled { .. } => true,
        CoordDrainState::Drained { until: Some(u), .. } => *u <= now,
        CoordDrainState::Drained { .. } => false,
        // Not a drain and not an undrain. Never an action.
        CoordDrainState::Unknown { .. } => return TickAction::Nothing,
    };
    match (allows, owes_undrain) {
        (false, _) => TickAction::WindDown,
        (true, true) => TickAction::Undrain,
        (true, false) => TickAction::Nothing,
    }
}

/// PURE: hold an `Undrain` while the dispatch role closes the agent lane.
///
/// The undrain's only job is to restart the stewards a drain stopped, and every
/// one of those restarts is an autonomous spawn the role defers. Running it
/// anyway would retry (and log) every tick for as long as the role holds. Held,
/// the obligation is kept (`was_drained` stays true and the stopped-by-drain set
/// is untouched), and the first tick after the role reopens the lane undrains.
pub fn hold_undrain_for_role(
    action: TickAction,
    drain: &crate::coord_drain_state::CoordDrainState,
    role: impl Into<crate::coord_drain_state::RoleReading>,
) -> TickAction {
    // Held exactly when the gate would defer the steward restarts the undrain
    // makes — a closing role, or an UNKNOWN one — and never while the state is
    // not enrolled, where the gate ignores the role.
    let blocked = !crate::coord_drain_state::autonomous_allowed(drain, role.into());
    match action {
        TickAction::Undrain if blocked => TickAction::Nothing,
        other => other,
    }
}

/// Wall-clock jump detector. Monotonic time is the reference; wall-clock time
/// is the thing under suspicion.
#[derive(Debug, Default)]
pub struct ClockJumpGuard {
    last: Option<(Instant, i64)>,
    quarantine_until: Option<Instant>,
}

/// What [`ClockJumpGuard::check`] concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockVerdict {
    /// The clocks agree and no quarantine is running.
    Trustworthy,
    /// A jump was just detected; `skew_ms` is wall-clock minus monotonic.
    Jumped { skew_ms: i64 },
    /// An earlier jump's quarantine has not expired yet.
    Quarantined,
}

impl ClockJumpGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one tick's clocks and say whether this tick's idle windows may be
    /// acted on. `quarantine` should be the grace period: after a jump, every
    /// window in play has to be re-established before any of them means
    /// anything. `tolerance` is the disagreement below which the two clocks
    /// count as agreeing — a parameter so the boundary is testable at values
    /// other than the shipped [`CLOCK_SKEW_TOLERANCE`].
    ///
    /// The FIRST call establishes the reference and is trustworthy, for two
    /// separate reasons:
    ///
    /// * the window's FLOOR is the screen-quiet time carried on a
    ///   per-`TerminalSession` `ScreenQuietTracker`, which starts at that
    ///   tracker's first observation; this process created every
    ///   `TerminalSession` it can see (a handoff-adopted pane included), so the
    ///   window cannot predate the process — a full grace must pass under this
    ///   process's own clock before anything is eligible;
    /// * every other clock — the transcript's last message, coord's
    ///   `finished_at`, the sideband report — DOES routinely predate the
    ///   process, but each only `.max()`es `since_ms` in
    ///   `wind_down::eligibility` above that floor, so it can move a session
    ///   towards `NotYet` and never towards `Eligible`. A stale one cannot
    ///   authorise a close.
    ///
    /// Both of those need the guard to live for the PROCESS ([`clock_guard`]),
    /// not for one run of the loop: a per-run guard would drop a live
    /// quarantine on every supervised respawn and then read the next tick as a
    /// trustworthy first call.
    pub fn check(
        &mut self,
        mono: Instant,
        wall_ms: i64,
        quarantine: Duration,
        tolerance: Duration,
    ) -> ClockVerdict {
        let skew = self.skew_past_tolerance(mono, wall_ms, tolerance);
        self.last = Some((mono, wall_ms));
        if let Some(skew_ms) = skew {
            self.quarantine_until = Some(mono + quarantine);
            return ClockVerdict::Jumped { skew_ms };
        }
        match self.quarantine_until {
            Some(until) if mono < until => ClockVerdict::Quarantined,
            Some(_) => {
                self.quarantine_until = None;
                ClockVerdict::Trustworthy
            }
            None => ClockVerdict::Trustworthy,
        }
    }

    /// Wall-clock minus monotonic since the last recorded tick, when it is
    /// past `tolerance`.
    fn skew_past_tolerance(&self, mono: Instant, wall_ms: i64, tolerance: Duration) -> Option<i64> {
        let (last_mono, last_wall) = self.last?;
        let mono_delta_ms = i64::try_from(mono.saturating_duration_since(last_mono).as_millis())
            .unwrap_or(i64::MAX);
        let skew_ms = (wall_ms - last_wall).saturating_sub(mono_delta_ms);
        (skew_ms.unsigned_abs() > tolerance.as_millis() as u64).then_some(skew_ms)
    }
}

/// The ONE clock guard, for the life of the process.
///
/// It must outlive the loop. `spawn_supervised_forever` rebuilds the loop
/// future on a panic, so a guard held in the loop's own state would come back
/// `Default` — `quarantine_until: None` — and the very next tick would read as
/// a trustworthy first call and close on exactly the windows the quarantine
/// existed to protect.
fn clock_guard() -> &'static std::sync::Mutex<ClockJumpGuard> {
    static GUARD: std::sync::OnceLock<std::sync::Mutex<ClockJumpGuard>> =
        std::sync::OnceLock::new();
    GUARD.get_or_init(|| std::sync::Mutex::new(ClockJumpGuard::new()))
}

/// [`ClockJumpGuard::check`] over the process-lifetime guard. Synchronous; the
/// lock is never held across an await.
fn check_clock(quarantine: Duration) -> ClockVerdict {
    let mut guard = match clock_guard().lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    guard.check(
        Instant::now(),
        Utc::now().timestamp_millis(),
        quarantine,
        CLOCK_SKEW_TOLERANCE,
    )
}

/// The ONE pass lock. [`tick_once`] holds it for a whole tick, and
/// `POST /terminals/{id}/graceful-exit` (`closing/on_request.rs`) for its one
/// pane, so no two passes judge or close at the same time, and none looks at a
/// pane in which another has an exit under way. Process-lifetime, like
/// [`clock_guard`], so a respawned loop shares it.
fn close_pass() -> &'static tokio::sync::Mutex<()> {
    static PASS: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    PASS.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Take [`close_pass`], waiting at most `wait`. `None` when another pass (the
/// tick, or another request) still held it after `wait`.
pub(crate) async fn acquire_close_pass(
    wait: Duration,
) -> Option<tokio::sync::MutexGuard<'static, ()>> {
    tokio::time::timeout(wait, close_pass().lock()).await.ok()
}

// ---------------------------------------------------------------------------
// The persisted stopped-by-drain set
// ---------------------------------------------------------------------------

/// Steward kinds this runner stopped BECAUSE of the drain, persisted so a
/// runner restarted mid-drain still knows what it owes on undrain (D6).
///
/// A plain sorted set of kind strings in one small JSON file beside the
/// lifecycle store, instance-scoped exactly like it. A read failure is an EMPTY
/// set, never an error: the worst case is a steward an operator restarts by
/// hand, whereas refusing to run on an unreadable file would wedge the whole
/// undrain path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoppedByDrain {
    kinds: BTreeSet<String>,
}

/// Where [`StoppedByDrain`] lives.
pub fn stopped_by_drain_path() -> std::path::PathBuf {
    crate::instance::scope_path(&qontinui_runner_lib::ambient::runner_dir_or_cwd())
        .join("wind-down-stopped-stewards.json")
}

impl StoppedByDrain {
    /// Load from `path`. An absent, unreadable or unparseable file is an empty
    /// set (see the type docs).
    pub fn load(path: &std::path::Path) -> Self {
        let kinds = std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<BTreeSet<String>>(&raw).ok())
            .unwrap_or_default();
        Self { kinds }
    }

    /// Persist to `path`, atomically. A write failure is logged, never fatal.
    pub fn save(&self, path: &std::path::Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let Ok(body) = serde_json::to_vec_pretty(&self.kinds) else {
            return;
        };
        if let Err(e) = crate::fs_atomic::atomic_write(path, &body) {
            warn!(path = %path.display(), error = %e, "wind_down_executor: could not persist the stopped-by-drain set");
        }
    }

    /// Record a kind. Returns `true` when it was not already recorded.
    pub fn insert(&mut self, kind: &str) -> bool {
        self.kinds.insert(kind.to_string())
    }

    /// Forget a kind. Returns `true` when it was there to forget.
    pub fn remove(&mut self, kind: &str) -> bool {
        self.kinds.remove(kind)
    }

    pub fn is_empty(&self) -> bool {
        self.kinds.is_empty()
    }

    pub fn kinds(&self) -> impl Iterator<Item = &str> {
        self.kinds.iter().map(String::as_str)
    }
}

// ---------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------

/// Start the wind-down executor. Runs under the shared task supervisor, so a
/// panicking tick respawns the loop instead of killing the feature until the
/// next runner restart.
pub fn start() {
    use crate::session::closing::switch;
    if !enabled() {
        info!("wind_down_executor: disabled by {ENABLE_ENV}=0 — a drained runner will not wind down on this machine, and finished sessions are listed but not closed");
    } else if switch::kill_switch_engaged() {
        info!(
            "wind_down_executor: {}=0 — finished sessions are listed on this machine, but do not close by themselves",
            switch::KILL_ENV
        );
    }
    tauri::async_runtime::spawn(async move {
        crate::mcp::task_supervisor::spawn_supervised_forever(
            "wind-down-executor",
            Duration::from_secs(5),
            Duration::from_secs(60),
            Duration::from_secs(120),
            run_loop,
        );
    });
    info!("wind_down_executor: started");
}

/// The loop body: boot-settle delay, then tick forever.
async fn run_loop() {
    tokio::time::sleep(BOOT_SETTLE_DELAY).await;
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut state = ExecutorState::default();
    loop {
        ticker.tick().await;
        tick_once(&mut state).await;
    }
}

/// What survives between ticks. The clock guard is deliberately NOT here — see
/// [`clock_guard`].
#[derive(Debug, Default)]
struct ExecutorState {
    /// Whether a drain has been seen that has not yet been undone. Deliberately
    /// NOT cleared by an `Unknown`: a drain that goes unreadable and then clear
    /// is still an undrain, and the stewards are still owed.
    was_drained: bool,
    /// Whether the durable stopped-by-drain set has been consulted yet. It
    /// answers a once-per-process question ("did a previous process leave an
    /// undrain owed?"), so reading the file on every 30 s tick would be a
    /// blocking filesystem call on a runtime worker for an answer that cannot
    /// change after the first look.
    inherited_checked: bool,
}

async fn tick_once(state: &mut ExecutorState) {
    let Some(app) = crate::tauri_app_handle::current() else {
        return; // headless / unit-test context
    };
    // The one pass lock, for the whole tick: a request about one pane waits
    // for it rather than judging beside this tick.
    let _pass = close_pass().lock().await;
    // Drain and role under ONE lock, so a fold between two reads cannot pair
    // them into an answer neither reading gives.
    let (drain, role) = crate::coord_drain_state::current_with_role();
    // `was_drained` is in-memory, so a runner RESTARTED mid-drain would forget
    // what it owes and the stewards the drain stopped would never come back.
    // The persisted set is the durable half of the same fact — consulted ONCE
    // per process, because it can only tell us about an obligation inherited
    // from a previous one.
    if !state.inherited_checked {
        state.inherited_checked = true;
        if !StoppedByDrain::load(&stopped_by_drain_path()).is_empty() {
            info!(
                "wind_down_executor: a previous process left stewards stopped by a drain — \
                 an undrain is owed"
            );
            state.was_drained = true;
        }
    }
    // S-3: the clock is compared on EVERY tick, not only on drained ones. The
    // tolerance is an ABSOLUTE 5 ms-scale bound, not a rate, so a reference left
    // behind by the last drained tick — days old on a runner that is rarely
    // drained — turns ordinary NTP slew, or an hour of laptop suspend (Linux
    // `Instant` is CLOCK_MONOTONIC and does not advance across it), into a
    // "jump" and quarantines wind-down for a full grace period at exactly the
    // moment a drain wants the runner to reach idle. Comparing every tick keeps
    // the interval at ~`TICK`, where 5 s of disagreement really is a step.
    // The verdict is only CONSULTED in the wind-down arm.
    let grace = wind_down::grace_from_env();
    let clock = check_clock(grace);
    // Logged HERE, at DETECTION, not where the verdict is consulted. S-3's
    // whole premise is that suspend and NTP slew are ordinary, so the jump is
    // usually detected on a `Nothing` or `Undrain` tick — and a log buried in
    // the wind-down arm would arm a full grace period of quarantine with
    // nothing at info level saying why. An operator would then watch a drained
    // runner refuse to wind down and have no thread to pull.
    if let ClockVerdict::Jumped { skew_ms } = clock {
        warn!(
            skew_ms,
            quarantine_s = grace.as_secs(),
            drain = crate::coord_drain_state::current().label(),
            "wind_down_executor: the wall clock stepped against the monotonic clock — \
             every idle window in play is untrustworthy, so wind-down is quarantined \
             for a full grace period"
        );
    }

    let action = hold_undrain_for_role(
        decide_tick(&drain, state.was_drained, Utc::now()),
        &drain,
        role,
    );
    // Finished sessions are looked after on every tick, whatever the drain state
    // says, and before the drain arm: a list of what is still open must be right
    // on a computer that closes nothing, too.
    let clock_ok = matches!(clock, ClockVerdict::Trustworthy);
    let tried = crate::session::closing::pass(&app, clock_ok).await;
    if !enabled() {
        return;
    }
    match action {
        TickAction::WindDown => {
            state.was_drained = true;
            match clock {
                ClockVerdict::Trustworthy => {
                    wind_down_once(&app, grace, drain_share_after(tried)).await
                }
                // Fail closed: no close is attempted on an idle window measured
                // across a clock step. Already logged at detection, above.
                ClockVerdict::Jumped { .. } => {}
                ClockVerdict::Quarantined => debug!(
                    "wind_down_executor: still within the post-clock-jump quarantine — no closes"
                ),
            }
        }
        // `undrain` reports what it could not restart, so a kind the drain
        // re-armed under is still owed and is retried on a later undrain.
        TickAction::Undrain => state.was_drained = undrain(&app).await,
        TickAction::Nothing => {}
    }
}

// ---------------------------------------------------------------------------
// The pure parts of a pass
// ---------------------------------------------------------------------------

/// PURE: which `(claude_session_id, terminal_id)` pairs a pass may close.
///
/// Four filters, each load-bearing:
/// * the verdict must be exactly `Eligible` — `NotYet`, `Ineligible` and
///   `Unknown` are all refusals, and a process with NO verdict at all (a nested
///   subagent) is not a candidate either;
/// * the pane's screen must not veto idle: `/exit` is typed only past that same
///   check, so such a close is always refused, and panes that keep their veto
///   would otherwise take the tick's whole budget on every tick;
/// * the process must resolve to a pane, because `graceful_exit` targets a pane;
/// * ONE candidate per pane, since two top-level `claude` processes attributed
///   to the same terminal would spend two of the tick's budget slots on one
///   close and the second would fail on a pane that is already gone.
pub fn select_candidates(
    processes: &[LiveClaudeProcess],
    observed: &wind_down_observer::ObservedInputs,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for proc in processes {
        // A nested subagent is never a candidate. The observer already leaves
        // its verdict `None`, so this is belt and braces — but the function
        // ADVERTISES the property, and a doc that only a collaborator enforces
        // is the defect class this module keeps finding.
        if proc.nested_under_claude {
            continue;
        }
        if !proc
            .wind_down
            .as_ref()
            .is_some_and(|view| view.is_eligible() && !view.screen_vetoes_exit)
        {
            continue;
        }
        let Some(session_id) = proc.session_id.clone() else {
            continue;
        };
        let Some(terminal_id) = observed.terminal_for(&session_id).map(str::to_string) else {
            continue;
        };
        if out.iter().any(|(_, tid)| tid == &terminal_id) {
            continue;
        }
        out.push((session_id, terminal_id));
    }
    out
}

/// PURE: the word an outcome is recorded on the lifecycle record as, or `None`
/// when the executor cannot honestly claim anything happened to the session.
pub fn outcome_word(outcome: &GracefulExitOutcome) -> Option<&'static str> {
    match outcome {
        GracefulExitOutcome::Exited { .. } => Some(WIND_DOWN_CLOSED),
        GracefulExitOutcome::ExitStuck { .. } => Some(WIND_DOWN_EXIT_STUCK),
        GracefulExitOutcome::CloseRefused { .. } => Some(WIND_DOWN_CLOSE_REFUSED),
        GracefulExitOutcome::CloseOutcomeUnknown { .. } => Some(WIND_DOWN_CLOSE_UNKNOWN),
        // `Refused` and `WriteFailed` are NOT non-events: `/exit` may already
        // have been typed into the pane, and where the refusal's Ctrl-U
        // recovery fired it cleared the whole input line. An unattended closer
        // that touched an operator's pane and recorded nothing would be the
        // worst of both. Recorded.
        GracefulExitOutcome::Refused { .. } | GracefulExitOutcome::WriteFailed { .. } => {
            Some(WIND_DOWN_NOT_ATTEMPTED)
        }
        // Nothing was typed here either, and it IS recorded: every close of a
        // live session by the drain arm lands here, and it is the one
        // read-back that the close-authority gate works on this box.
        GracefulExitOutcome::NoCloseAuthority { .. } => Some(WIND_DOWN_NO_CLOSE_AUTHORITY),
        // These two return before anything is typed, so nothing happened to the
        // session and nothing is claimed.
        GracefulExitOutcome::NoLiveClaude | GracefulExitOutcome::ProbeUnavailable { .. } => None,
    }
}

/// PURE: did `claude` leave the pane? This, and not "the tab closed", is what a
/// steward restart is owed on ([`close_batch`]).
pub fn claude_left(outcome: &GracefulExitOutcome) -> bool {
    matches!(
        outcome,
        GracefulExitOutcome::Exited { .. }
            | GracefulExitOutcome::CloseRefused { .. }
            | GracefulExitOutcome::CloseOutcomeUnknown { .. }
    )
}

/// PURE: did this exit attempt POSITIVELY OBSERVE a `claude` in the pane?
///
/// The steward registry needs to know that a pane was once occupied, and the
/// only other thing that could tell it is a process probe driven by an HTTP
/// request, which an unattended runner never receives.
///
/// This reads the evidence the exit already gathered rather than re-deriving
/// it: seven of the nine outcomes carry `claude_pids`, and a NON-EMPTY list is
/// the pids `drive_graceful_exit` actually saw. `NoLiveClaude` (looked, found none) and
/// `ProbeUnavailable` (could not look) carry none, and both correctly answer
/// false — the second because "could not look" is never evidence.
///
/// An exhaustive `match` rather than `matches!` deliberately: a new outcome
/// variant must be classified here by the compiler, not silently default to
/// "no claude was ever here", which is the answer that loses a steward.
pub fn claude_was_observed(outcome: &GracefulExitOutcome) -> bool {
    match outcome {
        GracefulExitOutcome::Exited { claude_pids, .. }
        | GracefulExitOutcome::ExitStuck { claude_pids, .. }
        | GracefulExitOutcome::Refused { claude_pids, .. }
        | GracefulExitOutcome::WriteFailed { claude_pids, .. }
        | GracefulExitOutcome::CloseRefused { claude_pids, .. }
        | GracefulExitOutcome::CloseOutcomeUnknown { claude_pids, .. }
        // The authority refusal comes AFTER the probe found the `claude`, so
        // its pids are the same positive evidence.
        | GracefulExitOutcome::NoCloseAuthority { claude_pids } => !claude_pids.is_empty(),
        GracefulExitOutcome::NoLiveClaude | GracefulExitOutcome::ProbeUnavailable { .. } => false,
    }
}

/// Add `kind` to the persisted stopped-by-drain set. Off the runtime worker
/// (N-2): the store is small but `std::fs` is blocking, and this runs inside
/// the executor's async tick.
async fn record_stopped_by_drain(kind: String) {
    // The `JoinError` is REPORTED, not discarded. This module's own doctrine is
    // that under-recording a stopped steward is permanent, so a panic in the
    // task that does the recording is the loudest thing that can happen here —
    // `let _ =` would convert it into silence.
    let named = kind.clone();
    if let Err(e) = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        let path = stopped_by_drain_path();
        let mut set = StoppedByDrain::load(&path);
        if set.insert(&kind) {
            set.save(&path);
            info!(steward = %kind, "wind_down_executor: recorded stopped_by_drain");
        }
    })
    .await
    {
        warn!(steward = %named, error = %e, "wind_down_executor: recording stopped_by_drain DIED — this steward may not be restarted on undrain");
    }
}

/// Read the persisted set off the runtime worker (N-2).
async fn load_stopped_by_drain() -> StoppedByDrain {
    match qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(|| {
        StoppedByDrain::load(&stopped_by_drain_path())
    })
    .await
    {
        Ok(set) => set,
        Err(e) => {
            // An empty set is the same answer an absent file gives, so the
            // undrain simply restarts nothing — but SAY so, because here it
            // means "could not look", not "nothing was stopped".
            warn!(error = %e, "wind_down_executor: reading the stopped-by-drain set DIED — treating it as empty for this tick");
            StoppedByDrain::default()
        }
    }
}

/// Persist the set off the runtime worker (N-2).
async fn save_stopped_by_drain(set: StoppedByDrain) {
    if let Err(e) = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        set.save(&stopped_by_drain_path());
    })
    .await
    {
        warn!(error = %e, "wind_down_executor: persisting the stopped-by-drain set DIED — a kind may be restarted twice, or not at all, after a restart");
    }
}

/// One wind-down pass: observe, then close what is eligible.
async fn wind_down_once(app: &tauri::AppHandle, grace: Duration, share: DrainShare) {
    use tauri::Manager;

    if share.budget == 0 {
        debug!(
            "wind_down_executor: the closer of finished sessions spent this tick's close budget, so the drain arm waits for the next tick"
        );
        return;
    }

    let fresh = wind_down_observer::fresh_pass(
        app,
        grace,
        crate::session::claude_activity::RecordDepth::WindDown,
        wind_down_observer::RecordReadLane::Executor,
        None,
    )
    .await;
    let Some(pass) = fresh.pass.as_ref() else {
        debug!(
            unknowns = ?fresh.unknowns,
            "wind_down_executor: no census this tick — nothing is eligible, nothing closed"
        );
        return;
    };
    // An incomplete census (a process the session registry could not settle
    // may be a live `claude`) is not safe to act on: close nothing this tick.
    // An undecided census was already logged once by `fresh_pass`
    // (`CENSUS_UNDECIDED_LOG`, naming this arm's consequence too).
    if !fresh.unknowns.is_empty() {
        debug!(
            unknowns = ?fresh.unknowns,
            "wind_down_executor: census incomplete this tick — nothing closed"
        );
        return;
    }
    let Some(manager) = app
        .try_state::<Arc<TerminalManager>>()
        .map(|s| s.inner().clone())
    else {
        return;
    };
    let store = app
        .try_state::<Arc<SessionLifecycleStore>>()
        .map(|s| s.inner().clone());

    let screen_held = pass
        .report
        .terminal_hosted
        .iter()
        .filter_map(|proc| proc.wind_down.as_ref())
        .filter(|view| view.is_eligible() && view.screen_vetoes_exit)
        .count();
    if screen_held > 0 {
        debug!(
            screen_held,
            "wind_down_executor: eligible sessions not attempted — their screens do not read \
             idle, so `/exit` would be refused (see windDown.idleEvidence)"
        );
    }
    let mut candidates = select_candidates(&pass.report.terminal_hosted, &fresh.observed);
    candidates.retain(|(session_id, _)| !share.skip.contains(session_id));
    candidates.truncate(share.budget);

    if candidates.is_empty() {
        return;
    }
    info!(
        eligible = candidates.len(),
        budget = share.budget,
        "wind_down_executor: the device is drained — closing eligible sessions"
    );

    let effects = LiveCloseEffects {
        app,
        grace,
        manager,
        store,
        observed: &fresh.observed,
        pass,
    };
    close_batch(candidates, &effects).await;
}

/// Who asks a session to leave ([`wind_down_exit`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseArm {
    /// The drain arm: while coord holds this device drained.
    Drain,
    /// The closer of finished sessions ([`crate::session::closing`]).
    FinishedClose,
}

impl CloseArm {
    /// The word recorded as the lifecycle record's `wind_down_arm`.
    pub fn word(self) -> &'static str {
        match self {
            CloseArm::Drain => WIND_DOWN_ARM_DRAIN,
            CloseArm::FinishedClose => WIND_DOWN_ARM_FINISHED_CLOSE,
        }
    }
}

/// What one candidate's turn came to, so that a test can read a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateOutcome {
    /// A graceful exit RAN. Whether it closed the pane is
    /// [`GracefulExitOutcome`]'s to say.
    Attempted,
    /// `graceful_exit` could not even start (the pane was gone from the
    /// manager, say). Nothing was typed.
    ExitNotStarted,
    /// It was no longer eligible when its turn came. Nothing was typed at it.
    NoLongerEligible,
    /// The drain lifted before its turn. This candidate and every later one
    /// were left alone, so this is always the LAST element.
    DrainLifted,
}

/// What [`close_batch`] asks of the world and does to it. It is a trait so that
/// a test can see the order of the steps and what they skip.
#[async_trait::async_trait]
trait CloseEffects {
    /// Does coord still hold this device drained?
    fn still_drained(&self) -> bool;
    /// Observe ONE candidate again. `None` when the session or its pane is gone,
    /// or could not be observed.
    async fn recheck(&self, session_id: &str, terminal_id: &str)
        -> Option<wind_down::WindDownView>;
    /// Ask the pane to leave. `Err` when the exit could not START at all.
    ///
    /// Not named `close`: the kill-path test forbids `.close(` in this file.
    async fn wind_down_one(
        &self,
        session_id: &str,
        terminal_id: &str,
    ) -> Result<GracefulExitOutcome, String>;
    /// What kind of session this pane holds, and for a steward which kind.
    fn session_kind(&self, terminal_id: &str) -> SessionKind;
    fn steward_kind(&self, terminal_id: &str) -> Option<String>;
    /// Write the outcome on the session's lifecycle record.
    fn record_outcome(&self, session_id: &str, outcome: &GracefulExitOutcome);
    /// Latch [`crate::mcp::steward::StewardMeta::claude_seen`].
    fn record_claude_seen(&self, terminal_id: &str);
    /// This steward kind is owed a restart on undrain.
    async fn record_stopped_by_drain(&self, kind: &str);
}

/// Close up to [`MAX_CLOSES_PER_TICK`] eligible sessions of a drained device.
///
/// Each close can wait a full [`EXIT_DEADLINE`], so the last one can start
/// minutes after the pass that allowed it. What allows a close is therefore read
/// again before each one:
///
/// * Is the device still drained? If not, the rest of the batch is left alone.
/// * Is THIS session still eligible? While the others were being closed its
///   operator may have come back, typed a prompt and got the answer. The pane is
///   at an empty prompt again, so the primitive would type into it, although its
///   grace period has only just begun. No answer keeps the pane. Only the FIRST
///   candidate is not asked again: its verdict is the pass's, milliseconds old.
async fn close_batch<E: CloseEffects + Sync>(
    candidates: Vec<(String, String)>,
    effects: &E,
) -> Vec<CandidateOutcome> {
    let mut outcomes = Vec::new();
    for (index, (session_id, terminal_id)) in
        candidates.into_iter().take(MAX_CLOSES_PER_TICK).enumerate()
    {
        if !effects.still_drained() {
            info!("wind_down_executor: the drain lifted mid-batch — stopping this pass");
            outcomes.push(CandidateOutcome::DrainLifted);
            return outcomes;
        }
        if index > 0 {
            let view = effects.recheck(&session_id, &terminal_id).await;
            if !view.as_ref().is_some_and(|view| view.is_eligible()) {
                info!(
                    session_id = %session_id,
                    terminal_id = %terminal_id,
                    verdict = view.as_ref().map_or("gone", |v| v.eligibility),
                    reason = view.as_ref().and_then(|v| v.reason).unwrap_or("-"),
                    "wind_down_executor: no longer eligible when its turn came — not closed"
                );
                outcomes.push(CandidateOutcome::NoLongerEligible);
                continue;
            }
        }
        let outcome = match effects.wind_down_one(&session_id, &terminal_id).await {
            Ok(outcome) => outcome,
            Err(e) => {
                warn!(session_id = %session_id, terminal_id = %terminal_id, error = %e, "wind_down_executor: graceful exit could not start");
                outcomes.push(CandidateOutcome::ExitNotStarted);
                continue;
            }
        };
        effects.record_outcome(&session_id, &outcome);

        // Positive proof that a `claude` lived in this pane. The steward registry
        // needs it, and on a computer nobody looks at nothing else would tell it.
        if claude_was_observed(&outcome) {
            effects.record_claude_seen(&terminal_id);
        }

        // A steward the drain STOPPED is owed a restart on undrain, also when its
        // tab did not close: `CloseRefused` and `CloseOutcomeUnknown` come only
        // after its `claude` has left. Forgetting one of these would leave the
        // steward down for good; remembering one too many costs a benign
        // `NotNeeded` from `restart_after_drain`.
        if effects.session_kind(&terminal_id) == SessionKind::Steward && claude_left(&outcome) {
            if let Some(kind) = effects.steward_kind(&terminal_id) {
                effects.record_stopped_by_drain(&kind).await;
            }
        }
        outcomes.push(CandidateOutcome::Attempted);
    }
    outcomes
}

/// The ONE way a session is asked to leave, for both arms:
/// `TerminalManager::graceful_exit`, then the log line for what it answered. It
/// is also the ONE maker of a close authority for a finished session.
///
/// `guard` is the proof that the closer of finished sessions has just decided to
/// close this session in this pane. A proof for another session or pane, or one
/// presented by the drain arm, is refused (`Err`) before anything is typed. The
/// authority is made from it at the one call of the primitive, which consumes
/// it. With `None`, which is all the drain arm has, the primitive refuses
/// `no_close_authority` as soon as it finds a live `claude`. A pane whose
/// `claude` has left answers `NoLiveClaude` either way.
///
/// An authority allows an attempt and never forces one. The primitive still
/// refuses a nested `claude`, a child process that `exempt` does not leave out, a
/// screen that is not at an empty prompt, and an `/exit` it cannot confirm.
pub(crate) async fn wind_down_exit(
    manager: &Arc<TerminalManager>,
    arm: CloseArm,
    session_id: &str,
    terminal_id: &str,
    kind: SessionKind,
    exempt: ChildExemptions,
    guard: Option<GuardClose>,
) -> Result<GracefulExitOutcome, String> {
    if let Some(proof) = &guard {
        if arm != CloseArm::FinishedClose {
            return Err(format!(
                "refused: a proof was presented under the {} arm, which presents none",
                arm.word()
            ));
        }
        if proof.session_id() != session_id || proof.terminal_id() != terminal_id {
            return Err(format!(
                "refused: the proof is for session {} in pane {}, not for session {session_id} in pane {terminal_id}",
                proof.session_id(),
                proof.terminal_id()
            ));
        }
    }
    let outcome = manager
        .graceful_exit(
            terminal_id,
            EXIT_DEADLINE,
            guard.map(CloseAuthority::for_finished_close),
            exempt,
        )
        .await?;
    match &outcome {
        GracefulExitOutcome::Exited { .. } => {
            info!(session_id = %session_id, terminal_id = %terminal_id, ?kind, arm = arm.word(), "wind_down_executor: closed");
        }
        GracefulExitOutcome::NoCloseAuthority { claude_pids } => warn!(
            session_id = %session_id,
            terminal_id = %terminal_id,
            ?kind,
            arm = arm.word(),
            pids = ?claude_pids,
            outcome = WIND_DOWN_NO_CLOSE_AUTHORITY,
            "wind_down_executor: refused no_close_authority — a live claude is in the pane and \
             no close authority was presented; nothing typed, nothing closed, the session \
             is still running"
        ),
        other => {
            warn!(session_id = %session_id, terminal_id = %terminal_id, ?kind, arm = arm.word(), outcome = ?other, "wind_down_executor: not closed");
        }
    }
    Ok(outcome)
}

/// The shipped [`CloseEffects`]: the real drain state, the real observer, and
/// `TerminalManager::graceful_exit`.
struct LiveCloseEffects<'a> {
    app: &'a tauri::AppHandle,
    grace: Duration,
    manager: Arc<TerminalManager>,
    store: Option<Arc<SessionLifecycleStore>>,
    /// What the census that authorised the batch observed.
    observed: &'a wind_down_observer::ObservedInputs,
    /// That census — a batch is only ever started on a pass that has one.
    pass: &'a TrackingHealthPass,
}

#[async_trait::async_trait]
impl CloseEffects for LiveCloseEffects<'_> {
    fn still_drained(&self) -> bool {
        decide_tick(&crate::coord_drain_state::current(), false, Utc::now()) == TickAction::WindDown
    }

    async fn recheck(
        &self,
        session_id: &str,
        terminal_id: &str,
    ) -> Option<wind_down::WindDownView> {
        wind_down_observer::recheck(self.app, self.grace, session_id, terminal_id).await
    }

    async fn wind_down_one(
        &self,
        session_id: &str,
        terminal_id: &str,
    ) -> Result<GracefulExitOutcome, String> {
        let kind = self.observed.kind_for(terminal_id);
        let observation = self.observed.observation_for(terminal_id);
        let origin = self
            .pass
            .open_records
            .iter()
            .find(|r| r.claude_session_id == session_id)
            .and_then(|r| r.origin.clone());
        info!(
            session_id = %session_id,
            terminal_id = %terminal_id,
            ?kind,
            origin = origin.as_deref().unwrap_or("-"),
            steward_kind = self.steward_kind(terminal_id).as_deref().unwrap_or("-"),
            sideband = ?observation.sideband,
            grid = ?observation.grid,
            judged_at_ms = self.observed.now_ms,
            grace_s = self.grace.as_secs(),
            "wind_down_executor: graceful /exit — eligible past grace"
        );

        wind_down_exit(
            &self.manager,
            CloseArm::Drain,
            session_id,
            terminal_id,
            kind,
            ChildExemptions::none(),
            None,
        )
        .await
    }

    fn session_kind(&self, terminal_id: &str) -> SessionKind {
        self.observed.kind_for(terminal_id)
    }

    fn steward_kind(&self, terminal_id: &str) -> Option<String> {
        crate::mcp::steward::steward_kind_for_terminal(terminal_id)
    }

    fn record_outcome(&self, session_id: &str, outcome: &GracefulExitOutcome) {
        let (Some(word), Some(store)) = (outcome_word(outcome), &self.store) else {
            debug!(session_id = %session_id, ?outcome, "wind_down_executor: nothing recorded for this outcome");
            return;
        };
        store.set_wind_down_outcome(
            session_id,
            word,
            CloseArm::Drain.word(),
            Utc::now().timestamp_millis(),
        );
    }

    fn record_claude_seen(&self, terminal_id: &str) {
        crate::mcp::steward::record_claude_seen(terminal_id);
    }

    async fn record_stopped_by_drain(&self, kind: &str) {
        record_stopped_by_drain(kind.to_string()).await;
    }
}

/// The undrain half: restart exactly the stewards the drain stopped, and remove
/// each kind from the persisted set only once ITS OWN restart has reached a
/// terminal outcome.
///
/// Returns whether anything is STILL OWED, which the caller folds back into
/// `was_drained` so a kind left behind is retried on a later undrain rather
/// than silently dropped.
///
/// ## Why per-kind, and not "drain the set, then restart"
///
/// Draining it up front loses stewards two ways, and both are ordinary:
///
/// * the drain RE-ARMS between the undrain decision and a restart. The restart
///   is deferred by the gate (a 409 carrying a `DeferClass` code), the kind is
///   already out of the set, and nothing puts it back — the wind-down tick
///   cannot, because there is no tab left to close. The steward is gone until a
///   human notices. Here the kind stays in the set.
/// * the process DIES between the save and the restarts, losing every kind at
///   once. Here at most the one in flight is at risk.
///
/// A hard error (not a deferral) still removes the kind: that is a steward an
/// operator has to look at, and retrying it every 30 s forever — which is what
/// `was_drained` staying true would do — buries the message it needs to send.
///
/// The other two undrain obligations need no code here, and saying so is the
/// point of this comment rather than an omission:
///
/// * **deferred restore and resume** are parked on
///   `coord_drain_state::wait_until_allowed` (boot AI-session resume, workflow
///   startup resume) or re-run from the frontend's `coord-drain-state-changed`
///   subscription (terminal tab restore). All three are woken by the very state
///   change that produced this `Undrain`, so re-driving them here would double
///   them.
/// * **the looping supervisor** resumes by itself: its drain rewrite
///   (`looping_agent_supervisor::drain_rewrite`) stops turning `Spawn` into
///   `None` the moment the gate allows, and a tab this module closed is no
///   longer registered with the `TerminalManager`, so `resolve_live_session`
///   reports `Liveness::Dead` and `policy::decide` takes its self-heal arm. The
///   spawn is a `DeathRespawn` (`ever_spawned` is true for any tab wind-down
///   could have closed) and is backoff-gated, not cadence-gated.
async fn undrain(app: &tauri::AppHandle) -> bool {
    let mut set = load_stopped_by_drain().await;
    if set.is_empty() {
        info!("wind_down_executor: the drain lifted — nothing was stopped by it");
        return false;
    }
    let kinds: Vec<String> = set.kinds().map(str::to_string).collect();
    info!(
        ?kinds,
        "wind_down_executor: the drain lifted — restarting the stewards it stopped"
    );
    for kind in kinds {
        // Restarted on the roster's DEFAULTS: the mode and interval a stopped
        // steward was launched with are not persisted (the metadata store is
        // in-memory and the close removed the row), so reconstructing them
        // would be invention. An operator who launched a non-default mode over
        // the API relaunches it the same way.
        let outcome = crate::mcp::steward::restart_after_drain(app.clone(), &kind).await;
        let settled = match &outcome {
            Ok(crate::mcp::steward::RestartOutcome::Started) => {
                info!(steward = %kind, "wind_down_executor: restarted");
                true
            }
            Ok(crate::mcp::steward::RestartOutcome::NotNeeded(why)) => {
                info!(steward = %kind, "wind_down_executor: no restart needed — {why}");
                true
            }
            // The one arm that is NOT settled: the drain re-armed, so this kind
            // is still owed and stays in the set for a later undrain.
            Ok(crate::mcp::steward::RestartOutcome::Deferred(why)) => {
                info!(steward = %kind, "wind_down_executor: restart deferred by the drain, still owed — {why}");
                false
            }
            Err(e) => {
                warn!(steward = %kind, error = %e, "wind_down_executor: could not restart the steward the drain stopped — it needs an operator");
                true
            }
        };
        if settled && set.remove(&kind) {
            // Persisted per kind, so a crash costs at most the one in flight.
            save_stopped_by_drain(set.clone()).await;
        }
    }
    let still_owed = !set.is_empty();
    if still_owed {
        info!(
            owed = ?set.kinds().collect::<Vec<_>>(),
            "wind_down_executor: stewards still owed a restart — retried on a later undrain"
        );
    }
    still_owed
}

#[cfg(test)]
mod tests;
