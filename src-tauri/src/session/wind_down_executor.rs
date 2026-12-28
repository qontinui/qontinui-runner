//! Wind-down EXECUTOR — the tick that actually closes finished, idle
//! sessions: a drained runner's (plan `2026-09-13-drained-runner-never-reaches-idle`,
//! Phase 4; design decisions D4, D5, D6), and — through the `finished_close`
//! arm — any runner's finished terminal sessions, with no drain at all (plan
//! `2026-10-03-finished-runner-sessions-close-their-window-without-a-drain`).
//!
//! Phase 1 built the two halves and wired neither: the pure verdict
//! ([`qontinui_runner_lib::wind_down::eligibility`]) and the closing primitive
//! (`TerminalManager::graceful_exit`). This module is what joins them, and it
//! is the ONLY place in the runner that closes a session for wind-down.
//!
//! ## Two arms, one tick, one budget
//!
//! [`decide_tick`] picks exactly ONE action per tick. A drained tick runs both
//! close passes ([`tick_passes`]), the guarded `finished_close` pass first, and
//! the drain arm gets only what that pass left of the ONE budget
//! ([`drain_share_after`]), so together they never attempt more than
//! [`MAX_CLOSES_PER_TICK`] closes in one tick. They also share the
//! [`ClockJumpGuard`] quarantine and the one `graceful_exit` call below.
//!
//! * **The drain arm** ([`TickAction::WindDown`]) — while drained, described
//!   in the next section, unchanged by the second arm.
//! * **The `finished_close` arm** ([`TickAction::FinishedClose`]) — on every
//!   tick that is not a drain and owes no undrain (`Clear` or `NotEnrolled`;
//!   `Unknown` is still `Nothing`). It considers `Eligible` TERMINAL sessions
//!   only — looping agents and stewards stay drain-only — and closes one only
//!   when `wind_down::custody_gate` also answers `Clean` for every worktree the
//!   session touched, read fresh by git probes (`wind_down_observer::
//!   gather_custody`). Its switch, cadence and candidate filter live in
//!   [`crate::session::finished_close`]: Settings `on` / `shadow` / `off`,
//!   overridden off by `QONTINUI_FINISHED_SESSION_CLOSE=0`, and a census at
//!   most every `max(TICK, grace / 4)` — none at all while the lifecycle store
//!   holds no open terminal record. Each close's outcome is recorded with
//!   `wind_down_arm: finished_close`.
//!
//! ## What the drain arm does
//!
//! Every [`TICK`], and **only while [`CoordDrainState::Drained`]**:
//!
//! * **Terminal-hosted sessions** — `Eligible` past grace → `graceful_exit`.
//!   The outcome (`closed` / `exit_stuck` / `close_refused`) is recorded on the
//!   lifecycle record, and each close is logged with the session id, the
//!   record's origin and the eligibility inputs the verdict was reached on.
//! * **Looping agents** — the idle-past-grace tab → `graceful_exit` (D6). The
//!   loop DEFINITION is untouched, so the supervisor brings the agent back by
//!   itself once the drain lifts; nothing here re-registers it. The spawn it
//!   makes is a `DeathRespawn`, not a `FirstSpawn` — `looping_agent::policy`
//!   picks `FirstSpawn` only while `ever_spawned` is false, which no tab this
//!   module could have closed satisfies — and it is backoff-gated.
//! * **Stewards** — idle-past-grace → `graceful_exit`, and the kind goes into
//!   the persisted `stopped_by_drain` set ([`StoppedByDrain`]).
//!
//! On the transition back to a state that ALLOWS autonomous spawns, the tick
//! restarts exactly the `stopped_by_drain` kinds and clears the set. The
//! deferred boot restore and resume need nothing from this module: Phase 3 left
//! them parked on `coord_drain_state::wait_until_allowed`, which the same state
//! change wakes, and the looping supervisor resumes `FirstSpawn` by itself once
//! its drain rewrite stops firing.
//!
//! **`Unknown` does NEITHER.** It is not a drain (so nothing is wound down) and
//! it is not an undrain (so nothing is restarted). A state that could not be
//! read is not evidence for either action — served policy
//! `verification-and-evidence` `unknown-must-not-render-as-a-default`.
//!
//! ## What this module must never do
//!
//! It reaches a pane through `TerminalManager::graceful_exit` and through
//! nothing else. `TerminalManager::close` — the kill path every other closer
//! uses — is not called from here, so no `io.kill` can land on a live `claude`
//! (D5). [`tests::the_executor_never_reaches_a_kill_path`] pins that by
//! scanning this file's own source.
//!
//! ## A bare shell left by a refused close (review S-1, related lead)
//!
//! `CloseRefused` and `CloseOutcomeUnknown` are reached only AFTER `claude` is
//! gone, so they leave a pane holding a bare shell, still registered with the
//! `TerminalManager`. Two consumers read that pane as ALIVE, and they are worth
//! knowing about because neither is this module's to fix:
//!
//! * **Stewards** — fixed, but NOT here alone, and the first attempt to fix it
//!   here alone did nothing. Recording `stopped_by_drain` on "`claude` left"
//!   rather than "the tab closed" is necessary and was not sufficient: the
//!   undrain restart still hit `find_running_steward`, which keyed on the
//!   SHELL's `is_alive`, still answered `running: true` for the emptied pane,
//!   and returned a 409 carrying no `DeferClass` code — so the kind read as the
//!   benign "already running" family, was settled out of the set, and the
//!   steward stayed down with a log line claiming no restart was needed. The
//!   real fix is `mcp::steward::steward_pane_is_running`, which asks whether a
//!   `claude` lives in the pane. Both halves are required: without the
//!   recording the kind is never owed, without the liveness change the restart
//!   is refused.
//! * **Looping agents** — `looping_agent_supervisor::resolve_live_session`
//!   derives `Liveness` from whether the terminal id is still REGISTERED with
//!   the manager, never from whether a `claude` lives in it, so `tab_alive` is
//!   true for that bare shell. `looping_agent::policy::decide` therefore skips
//!   its `DeathRespawn` arm and takes the live-tab arm: on the next idle tick
//!   past grace it emits `Nudge`, which types a journal prompt into a shell
//!   that will never answer, and increments `cycles_since_relaunch` doing it.
//!   A `Relaunch` (context-low, or the K-cycle budget) self-heals, because it
//!   closes the tab before respawning — so the agent recovers at the next
//!   relaunch cadence rather than staying wedged forever. **Not fixed here:**
//!   the honest fix is in that supervisor's own liveness resolution, which is
//!   outside this plan, and the failure is bounded and observable (the
//!   lifecycle record carries `close_refused` / `close_unknown`). Recorded as a
//!   follow-up rather than patched from a neighbouring module.
//!
//! ## Hazard 1: the grace window is WALL-CLOCK
//!
//! Every clock the verdict folds is wall-clock: the transcript's last message
//! time (stamped by Claude Code, another process), the sideband's
//! `set_at_ms`, the screen-quiet floor's `observed_at_ms`
//! (`chrono::Utc::now()` in `TerminalSession::observe_screen_quiet`), coord's
//! `finished_at`, and `eligibility`'s own `now_ms`. A forward step of ≥ grace
//! — an NTP correction, a laptop resume — therefore inflates every one of
//! those ages at once and promotes a pane to `Eligible` without it having been
//! idle that long; a backward step freezes the floor. Phase 1 could tolerate
//! this because it only reported.
//!
//! **Chosen: DETECT AND REJECT, not a monotonic interval.** A monotonic grace
//! interval is not available here, because two of the three clocks the window
//! is built from are not ours to convert — coord's `finished_at` arrives as a
//! wall-clock instant over the wire, and a pane's screen-quiet floor is carried
//! across observations as wall-clock millis. Re-basing them on `Instant` would mean
//! re-deriving instants we never measured. So the executor measures the SKEW
//! instead ([`ClockJumpGuard`]): each tick it compares the monotonic elapsed
//! time against the wall-clock delta, and a disagreement past
//! [`CLOCK_SKEW_TOLERANCE`] quarantines wind-down for a full grace period —
//! long enough for every idle window in play to have been re-established under
//! a trustworthy clock. It fails CLOSED in both directions: a jump forwards or
//! backwards stops closes, never starts them.
//!
//! ## Hazard 2: the relaunch window at the close
//!
//! Closed one level down, in `TerminalManager::graceful_exit`, which re-proves
//! the pane clear immediately before removing it and refuses otherwise — see
//! `terminal::graceful_exit::CloseTabResult`. A refusal arrives here as
//! [`WIND_DOWN_CLOSE_REFUSED`] and is recorded like any other outcome.
//!
//! ## Only a guard `Close` can close a live session (R0a)
//!
//! Plan `2026-10-28-one-session-lifecycle-authority`, Phase 14: the primitive
//! requires a close authority once it finds a live `claude`. Plan
//! `2026-11-16-finished-close-mints-its-close-authority-from-the-served-close-conditions`,
//! Phase 2, makes exactly one caller able to present one: the `finished_close`
//! arm, and only for a candidate the close guard
//! ([`finished_close_guard::judge`]) answered `Close` for in the same
//! iteration of [`close_batch`]. The token ([`finished_close_guard::GuardClose`],
//! not the authority) is the only thing that flows through [`close_batch`] and
//! [`CloseEffects::wind_down_one`]. [`wind_down_exit`] checks that its ids are
//! the close's, then mints the authority immediately before its one
//! `graceful_exit(` call. The drain arm hands it `None`, so every drain close of
//! a live session is refused before a byte is typed. Each refusal is logged
//! `no_close_authority` and recorded as [`WIND_DOWN_NO_CLOSE_AUTHORITY`].
//! Lifecycle Phase 93 later replaces the guard's body with `decide()`.
//!
//! Both arms still run their eligibility, custody and budget logic in full,
//! and a pane whose `claude` has already left is still handled as
//! `NoLiveClaude`. An authority admits a close ATTEMPT, never forces one: the
//! primitive's own refusals (a nested `claude`, a child process, a screen not at
//! an empty prompt, the echo confirmation, the gone-probes) still stand.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use tracing::{debug, info, warn};

use crate::coord_drain_state::CoordDrainState;
use crate::session::finished_close::{self, PassPlan, SkipReason};
use crate::session::finished_close_guard::{self, GuardClose, GuardInputs, GuardVerdict};
use crate::session::session_lifecycle_store::{
    SessionLifecycleStore, WIND_DOWN_ARM_DRAIN, WIND_DOWN_ARM_FINISHED_CLOSE, WIND_DOWN_CLOSED,
    WIND_DOWN_CLOSE_REFUSED, WIND_DOWN_CLOSE_UNKNOWN, WIND_DOWN_EXIT_STUCK,
    WIND_DOWN_NOT_ATTEMPTED, WIND_DOWN_NO_CLOSE_AUTHORITY,
};
use crate::session::tracking_health::{LiveClaudeProcess, TrackingHealthPass};
use crate::session::transcript_facts::TranscriptFacts;
use crate::session::wind_down_observer::{
    self, CustodyProbe, GitCustodyProbe, OwnershipRead, SessionCustodyContext,
};
use crate::settings::FinishedSessionClose;
use crate::terminal::close_authority::CloseAuthority;
use crate::terminal::graceful_exit::{ChildExemptions, GracefulExitOutcome};
use crate::terminal::TerminalManager;
use qontinui_runner_lib::wind_down::{
    self, CustodyVerdict, ObligationsUnknown, ObligationsVerdict, SessionKind,
};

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
/// not trusted (hazard 1). Generous enough for timer granularity and a late
/// tick — lateness moves BOTH clocks — and far below the 10 min grace.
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

/// What one tick should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickAction {
    /// Drained: look for eligible sessions and close them (the drain arm).
    WindDown,
    /// Autonomous spawns are allowed again after a drain: restart what the
    /// drain stopped.
    Undrain,
    /// Not drained, nothing owed: the `finished_close` arm may close finished,
    /// custody-clean terminal sessions (its own switch and cadence decide
    /// whether it actually looks — see [`finished_close::plan_pass`]).
    FinishedClose,
    /// Do nothing at all — the action for `Unknown`.
    Nothing,
}

/// Which passes one tick runs, from its [`TickAction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TickPasses {
    /// The guarded `finished_close` pass ([`finished_close_once`]), still
    /// subject to its own switch and cadence ([`finished_close::plan_pass`]).
    pub finished_close: bool,
    /// The drain arm ([`wind_down_once`]).
    pub drain: bool,
    /// Restart what a drain stopped ([`undrain`]).
    pub undrain: bool,
}

/// PURE: the passes a tick runs.
///
/// A DRAINED tick runs the guarded `finished_close` pass as well as the drain
/// arm (plan
/// `2026-11-16-finished-close-mints-its-close-authority-from-the-served-close-conditions`,
/// Phase 3), so a drain is relieved through the same close guard: the drain
/// arm itself still presents no close authority, and the guarded arm closes
/// the qualifying finished terminal sessions. The `finished_close` pass runs
/// FIRST on such a tick, so a qualifying session is judged by the guard before
/// the drain arm reaches it. The two passes share ONE per-tick budget: the
/// drain arm closes at most what the guarded batch left of
/// [`MAX_CLOSES_PER_TICK`], and never a session that batch already judged this
/// tick ([`drain_share_after`]). `Undrain` and `Nothing` (the `Unknown` drain
/// state) run neither close pass.
pub fn tick_passes(action: TickAction) -> TickPasses {
    match action {
        TickAction::WindDown => TickPasses {
            finished_close: true,
            drain: true,
            undrain: false,
        },
        TickAction::FinishedClose => TickPasses {
            finished_close: true,
            ..TickPasses::default()
        },
        TickAction::Undrain => TickPasses {
            undrain: true,
            ..TickPasses::default()
        },
        TickAction::Nothing => TickPasses::default(),
    }
}

/// What the drain arm may still do on a tick whose guarded `finished_close`
/// pass already ran: the rest of the ONE per-tick budget, and the sessions it
/// must skip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DrainShare {
    /// Close attempts left for the drain arm this tick.
    pub budget: usize,
    /// `claude` session ids the guarded batch already judged this tick. The
    /// drain arm does not re-attempt them: the guard's verdict (held, unknown,
    /// or a close it made) stands for the tick.
    pub skip: BTreeSet<String>,
}

/// A `Shadowed` outcome is charged too: under `shadow` the guarded batch
/// still judged that session this tick, and the drain arm presents no close
/// authority (plan D3), so leaving it to the drain would change nothing but
/// the lifecycle record's `wind_down_arm`.
///
/// PURE: the drain arm's share of a tick after the guarded pass reported
/// `guarded` (`None` when it did not run). Every candidate the guarded batch
/// took, whatever its outcome, spent one slot of [`MAX_CLOSES_PER_TICK`].
pub(crate) fn drain_share_after(guarded: Option<&FinishedCloseTick>) -> DrainShare {
    match guarded {
        Some(FinishedCloseTick::Ran {
            batched, outcomes, ..
        }) => DrainShare {
            budget: MAX_CLOSES_PER_TICK.saturating_sub(outcomes.len()),
            skip: batched.iter().cloned().collect(),
        },
        _ => DrainShare {
            budget: MAX_CLOSES_PER_TICK,
            skip: BTreeSet::new(),
        },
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
/// stopped is owed a restart — and once nothing is owed, both are ticks the
/// `finished_close` arm may use. An owed undrain goes first; the arm waits a
/// tick. `Unknown` is neither a drain nor an undrain, and does nothing: an
/// unreadable state is not evidence for any action, including the arm's.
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
        (true, false) => TickAction::FinishedClose,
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

/// Wall-clock jump detector (hazard 1). Monotonic time is the reference;
/// wall-clock time is the thing under suspicion.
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

impl ClockVerdict {
    pub fn trustworthy(self) -> bool {
        matches!(self, ClockVerdict::Trustworthy)
    }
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

    /// What [`Self::check`] WOULD answer now, without recording anything: the
    /// reference stays where the last tick put it and no quarantine is armed
    /// or cleared. For a mid-batch admission, which must refuse on a step the
    /// tick has not seen yet without becoming a second place that detects —
    /// and silently arms — a quarantine.
    pub fn peek(&self, mono: Instant, wall_ms: i64, tolerance: Duration) -> ClockVerdict {
        if let Some(skew_ms) = self.skew_past_tolerance(mono, wall_ms, tolerance) {
            return ClockVerdict::Jumped { skew_ms };
        }
        match self.quarantine_until {
            Some(until) if mono < until => ClockVerdict::Quarantined,
            _ => ClockVerdict::Trustworthy,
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

/// [`ClockJumpGuard::peek`] over the process-lifetime guard — the
/// non-mutating read a mid-batch admission uses.
fn peek_clock() -> ClockVerdict {
    let guard = match clock_guard().lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    guard.peek(
        Instant::now(),
        Utc::now().timestamp_millis(),
        CLOCK_SKEW_TOLERANCE,
    )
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

/// How long [`close_one_now`] waits for a wind-down pass already in flight
/// (the tick, or another request) before it answers `busy`. A pass that is
/// closing can hold the close pass for minutes (each close may wait a full
/// [`EXIT_DEADLINE`]); the caller is told so rather than held that long.
pub(crate) const CLOSE_NOW_LOCK_WAIT: Duration = Duration::from_secs(30);

/// The ONE pass lock. [`tick_once`] holds it for a whole tick and
/// [`close_one_now`] for its one-pane pass, so no two passes (the tick's, or a
/// request's) judge or close at the same time, and none re-checks a pane
/// against an exit another has in flight. Process-lifetime, like
/// [`clock_guard`], so a respawned loop shares it.
fn close_pass() -> &'static tokio::sync::Mutex<()> {
    static PASS: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    PASS.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Take [`close_pass`], waiting at most `wait`. `None` when another pass (the
/// tick, or another request) still held it after `wait`.
async fn acquire_close_pass(wait: Duration) -> Option<tokio::sync::MutexGuard<'static, ()>> {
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
    if !enabled() {
        info!("wind_down_executor: disabled by {ENABLE_ENV}=0 — a drained runner will not wind down, and no finished session is closed, on this machine");
        return;
    }
    if finished_close::kill_switch_engaged() {
        info!(
            "wind_down_executor: the finished_close arm is disabled by {}=0 — finished sessions close only under a drain on this machine",
            finished_close::KILL_ENV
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
    /// When the `finished_close` arm last ran a census — the cadence input to
    /// [`finished_close::plan_pass`]. In-memory on purpose: a respawned loop
    /// simply looks on its first eligible tick.
    finished_close_last_census: Option<Instant>,
    /// When the `finished_close` arm last read each candidate's obligations,
    /// so its per-pass read budget goes to the longest-unread first.
    finished_close_obligations_read: ObligationsReadLog,
}

async fn tick_once(state: &mut ExecutorState) {
    let Some(app) = crate::tauri_app_handle::current() else {
        return; // headless / unit-test context
    };
    // The one pass lock, for the whole tick: an on-demand pass
    // ([`close_one_now`]) waits for it rather than judging beside this one.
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
    let passes = tick_passes(action);
    let guarded = if passes.finished_close {
        Some(
            finished_close_once(
                &app,
                grace,
                clock,
                &mut state.finished_close_last_census,
                &mut state.finished_close_obligations_read,
            )
            .await,
        )
    } else {
        None
    };
    if passes.undrain {
        // `undrain` reports what it could not restart, so a kind the drain
        // re-armed under is still owed and is retried on a later undrain.
        state.was_drained = undrain(&app).await;
    }
    if passes.drain {
        state.was_drained = true;
        match clock {
            ClockVerdict::Trustworthy => {
                wind_down_once(&app, grace, drain_share_after(guarded.as_ref())).await
            }
            // Hazard 1. Fail closed: no close is attempted on an idle
            // window measured across a clock step. Already logged at
            // detection, above.
            ClockVerdict::Jumped { .. } => {}
            ClockVerdict::Quarantined => debug!(
                "wind_down_executor: still within the post-clock-jump quarantine — no closes"
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// The two pure halves of a pass (extracted so they can be tested directly —
// the invariants they carry are the ones this module, not Phase 1, owns)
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
        // Nothing was typed here either, and it IS recorded. It is the
        // refusal of a close this executor attempted on a live session without
        // an authority, and the one read-back that the close-authority gate
        // (R0a) is armed on this box: a drain-arm close of a live session, and
        // a `finished_close` close the guard did not answer `Close` for, land
        // here.
        GracefulExitOutcome::NoCloseAuthority { .. } => Some(WIND_DOWN_NO_CLOSE_AUTHORITY),
        // These two return before anything is typed, so nothing happened to the
        // session and nothing is claimed.
        GracefulExitOutcome::NoLiveClaude | GracefulExitOutcome::ProbeUnavailable { .. } => None,
    }
}

/// PURE: must this candidate's verdict be re-established before it is closed?
///
/// * **Drain arm** — only the FIRST candidate is exempt: its verdict comes from
///   the pass that just ran, milliseconds old, with nothing having elapsed
///   since. Every later one can be minutes stale (see the call site).
/// * **`finished_close`** — EVERY candidate, the first included, and the
///   custody verdict with it. Its first candidate's verdicts are not
///   milliseconds old: the custody probes for every candidate ran between the
///   census and the first close, each bounded only by its git timeout. And the
///   cost is not the drain arm's: this arm runs on every runner, not on one
///   being quiesced, so a stale verdict here closes an operator's window.
pub fn recheck_is_owed(arm: CloseArm, index: usize) -> bool {
    arm == CloseArm::FinishedClose || index > 0
}

/// PURE: may this candidate be closed, given what the re-check found?
///
/// `view` is `None` both when no re-check was owed and when one ran and found
/// the session gone — which the caller distinguishes, and which this does not
/// need to: it is FAIL-CLOSED for every index that owes a re-check. Only an
/// index that owes none, or a re-check that came back `Eligible`, admits.
///
/// Extracted and tested as a function because the mutations that matter are
/// invisible otherwise: deleting the re-check, or weakening its condition to
/// an index no batch reaches, is green across the whole suite and walks past
/// the kill-path tripwire, which forbids literals and pins nothing positive.
///
/// For [`CloseArm::FinishedClose`] the fresh verdict must ALSO still be for a
/// [`SessionKind::Terminal`] session: a pane that became a looping agent or a
/// steward since the census is drain-only, and its eligibility no longer
/// requires `finished`.
pub fn recheck_admits(arm: CloseArm, index: usize, view: Option<&wind_down::WindDownView>) -> bool {
    if !recheck_is_owed(arm, index) {
        return true;
    }
    view.is_some_and(|v| {
        v.is_eligible() && (arm != CloseArm::FinishedClose || v.kind == SessionKind::Terminal)
    })
}

/// PURE: did `claude` leave the pane? See the `stopped_by_drain` comment in
/// [`wind_down_once`] for why this, and not "the tab closed", is the predicate
/// a steward restart is owed on.
pub fn claude_left(outcome: &GracefulExitOutcome) -> bool {
    matches!(
        outcome,
        GracefulExitOutcome::Exited { .. }
            | GracefulExitOutcome::CloseRefused { .. }
            | GracefulExitOutcome::CloseOutcomeUnknown { .. }
    )
}

/// PURE: does a close under `arm` record strays to present as child
/// exemptions? Only [`CloseArm::FinishedClose`], and only while
/// [`STRAY_EXEMPTION_ADMITTED`] is true.
fn records_strays(arm: CloseArm) -> bool {
    records_strays_when(arm, STRAY_EXEMPTION_ADMITTED)
}

/// [`records_strays`] with the constant as a parameter, so a test can also
/// judge the arm as it will be once a served clause admits strays.
fn records_strays_when(arm: CloseArm, stray_exemption_admitted: bool) -> bool {
    arm == CloseArm::FinishedClose && stray_exemption_admitted
}

/// PURE: the `claude` pids a close of `session_id` under `arm` records strays
/// under: the panes the pass discounted a stray from, and only when the arm
/// records strays at all ([`records_strays`]). Empty means no `/proc` walk.
fn stray_claudes(
    arm: CloseArm,
    terminal_hosted: &[LiveClaudeProcess],
    session_id: &str,
) -> Vec<u32> {
    stray_claudes_when(records_strays(arm), terminal_hosted, session_id)
}

/// [`stray_claudes`] with the arm's verdict as a parameter (see
/// [`records_strays_when`]).
fn stray_claudes_when(
    records: bool,
    terminal_hosted: &[LiveClaudeProcess],
    session_id: &str,
) -> Vec<u32> {
    if !records {
        return Vec::new();
    }
    terminal_hosted
        .iter()
        .filter(|p| p.session_id.as_deref() == Some(session_id) && p.stray_wait_shells > 0)
        .map(|p| p.pid)
        .collect()
}

/// PURE: the child exemptions a close presents for the strays it `recorded`.
/// None at all unless it records strays ([`records_strays`]).
fn stray_exemptions(
    presents_strays: bool,
    recorded: &[crate::session::stray_wait::RecordedStray],
) -> ChildExemptions {
    if presents_strays {
        ChildExemptions::from_strays(recorded.to_vec())
    } else {
        ChildExemptions::none()
    }
}

/// PURE: the child-gate policy `arm`'s close presents: `strays` (see
/// [`stray_exemptions`]), and for the `finished_close` arm ALSO the
/// [`ChildExemption::ShimOrPump`](crate::terminal::graceful_exit::ChildExemption::ShimOrPump)
/// class — the session's own MCP shim, judged afresh by `classify_child` at the
/// probe (plan `2026-11-04-runner-finished-close-closes-nothing-on-any-box`,
/// Phase 2b). The drain arm presents nothing: every one of its children counts.
fn arm_exemptions(arm: CloseArm, strays: ChildExemptions) -> ChildExemptions {
    match arm {
        CloseArm::FinishedClose => strays.with_shim_or_pump(),
        CloseArm::Drain => strays,
    }
}

/// Exit a pane, ending the stray wait loops it leaves behind.
///
/// A stray background shell leads its own session and group, so no pane exit
/// reaches it. It was discounted to let this session close, and left alone it would
/// run on for ever with nothing left to report it. So: record it FIRST, while it is
/// still under its `claude`; and end it only once `claude` is gone, because a shell
/// it still owns is its own to end.
///
/// `exit` is handed the strays just recorded, so the graceful exit's child gate
/// can leave out exactly those it re-proves stray (plan
/// `2026-11-08-wind-down-exempts-proven-strays-from-graceful-exit-child-refusal`,
/// D1). Nothing is ended before the exit: an exemption only stops a stray from
/// COUNTING while `claude` is alive.
async fn exit_ending_strays<Strays, ExitFut, EndFut>(
    record: impl std::future::Future<Output = Strays>,
    exit: impl FnOnce(&Strays) -> ExitFut,
    end: impl FnOnce(Strays) -> EndFut,
    mut log: impl FnMut(&str),
) -> Result<GracefulExitOutcome, String>
where
    ExitFut: std::future::Future<Output = Result<GracefulExitOutcome, String>>,
    EndFut: std::future::Future<Output = Vec<String>>,
{
    let strays = record.await;
    let outcome = exit(&strays).await?;
    if claude_left(&outcome) {
        for line in end(strays).await {
            log(&line);
        }
    }
    Ok(outcome)
}

/// PURE: did this exit attempt POSITIVELY OBSERVE a `claude` in the pane?
///
/// B4-1's evidence. The steward registry needs to know a pane was once
/// occupied, and until now the only thing that could tell it was a process
/// probe driven by an HTTP request — which an unattended runner never
/// receives, so the fact went unrecorded on exactly the boxes this plan is
/// about.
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
            "wind_down_executor: the guarded finished_close batch spent this tick's close budget, so the drain arm waits for the next tick"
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
        workspace_root: None,
        probe: GitCustodyProbe::default(),
        pass_ownership: None,
        publish_guards: true,
    };
    close_batch(CloseArm::Drain, candidates, &effects).await;
}

/// What judging one candidate's custody established: the verdict, and every
/// worktree path the gather covered ([`wind_down::CustodyInputs::covered`]) —
/// the set [`judge_obligations`] holds coord's `worktrees` block against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CustodyJudged {
    pub verdict: CustodyVerdict,
    pub covered: Vec<String>,
    /// How each coord ledger path was resolved, for `/restart-readiness`
    /// `windDown.custody.worktrees` (reporting only).
    pub resolutions: Vec<wind_down::WorktreeResolution>,
}

impl From<CustodyVerdict> for CustodyJudged {
    /// A verdict with nothing covered — what a test double answers. Its
    /// obligations cross-check then admits only a body whose `worktrees`
    /// block is empty.
    fn from(verdict: CustodyVerdict) -> Self {
        Self {
            verdict,
            covered: Vec::new(),
            resolutions: Vec::new(),
        }
    }
}

/// The custody verdict for one candidate of the `finished_close` arm: its
/// attributed worktrees from `ownership`, every member probed fresh through
/// `probe` (D2b, D2c). Shared by the pass and by the per-close re-check, so
/// the two can never judge custody two different ways.
pub(crate) async fn judge_custody<P: CustodyProbe + ?Sized>(
    probe: &P,
    context: &SessionCustodyContext,
    ownership: &OwnershipRead,
    workspace_root: Option<&Path>,
    session_id: &str,
) -> CustodyJudged {
    let attributed =
        wind_down_observer::attributed_worktrees(ownership, session_id, workspace_root);
    let inputs = wind_down_observer::gather_custody(probe, context, attributed, session_id).await;
    let verdict = wind_down::custody_gate(&inputs);
    debug!(
        session_id = %session_id,
        session_dir = inputs.session_dir.as_deref().unwrap_or("-"),
        members = inputs.members.len(),
        custody = %finished_close::describe(&verdict),
        "wind_down_executor: finished_close custody judged"
    );
    CustodyJudged {
        verdict,
        covered: inputs.covered,
        resolutions: inputs.resolutions,
    }
}

/// coord's obligations answer for one candidate, as read — the raw body, or
/// why the read failed. ONE read serves both the obligations gate and (from
/// Phase 1 of plan
/// `2026-11-16-finished-close-mints-its-close-authority-from-the-served-close-conditions`)
/// the close guard's first-verdict hold, so the two can never judge two
/// different answers.
pub(crate) type ObligationsRead = Result<serde_json::Value, String>;

/// The obligations verdict for one candidate of the `finished_close` arm,
/// judged from coord's `coord_session_obligations` read for it. This is the
/// REMOTE half of `closeable`; the local half is [`judge_custody`]. The ONE
/// production judge: the pass and the per-close re-check both hand it the raw
/// read their world/effects made, so a test double supplies a coord body and
/// this function still runs. A read that fails in any way is UNKNOWN, which
/// never closes (plan
/// `2026-10-18-a-finished-session-is-safe-to-close-when-nothing-lives-only-in-it-and-coord-owns-whether-its-watchers-work`,
/// Phase 6).
///
/// Two rules, in order:
///
/// 1. [`wind_down::obligations_gate`] over the body.
/// 2. Only for a `Watched` answer: every worktree coord's `worktrees` block
///    attributes to the session must be one the custody gate COVERED
///    (`covered`, from [`CustodyJudged`]). One it did not is
///    `Unknown(WorktreeNotProbed)` — coord saying the session owns a tree that
///    no probe looked at is not evidence the tree is clean (#2981 review
///    concern 3; [`wind_down_observer::first_uncovered_coord_worktree`]).
pub(crate) fn judge_obligations(read: &ObligationsRead, covered: &[String]) -> ObligationsVerdict {
    let verdict = wind_down::obligations_gate(read);
    if !verdict.is_watched() {
        return verdict;
    }
    match read
        .as_ref()
        .ok()
        .and_then(|doc| wind_down_observer::first_uncovered_coord_worktree(doc, covered))
    {
        Some(worktree) => {
            ObligationsVerdict::Unknown(ObligationsUnknown::WorktreeNotProbed { worktree })
        }
        None => verdict,
    }
}

/// How many obligations READS one `finished_close` pass may make. Each read
/// can wait out [`wind_down_observer::OBLIGATIONS_REQUEST_TIMEOUT`], and a
/// custody-clean session whose obligations stay unwatched is re-read on every
/// pass, so without a cap a box holding many such sessions would spend minutes
/// of every pass on serial coord reads (#2981 review concern 4). Twice the
/// batch budget leaves room for the unwatched ones ahead of a full batch; a
/// candidate past the cap is `Unknown(Deferred)` this pass, never watched.
pub const OBLIGATIONS_READS_PER_PASS: usize = MAX_CLOSES_PER_TICK * 2;

/// `claude_session_id` → when a `finished_close` pass last spent one of its
/// [`OBLIGATIONS_READS_PER_PASS`] on it.
pub(crate) type ObligationsReadLog = std::collections::HashMap<String, Instant>;

/// PURE: the candidates in the order a pass judges them — never-read first,
/// then the longest ago, ties in census order. The census order is stable, so
/// without this the same first sessions, unwatched pass after pass, would
/// spend the whole read budget every time and everything behind them would
/// stay `obligations_deferred` for good. Sessions that are no longer
/// candidates are dropped from the log.
fn longest_unread_first(
    mut candidates: Vec<(String, String)>,
    log: &mut ObligationsReadLog,
) -> Vec<(String, String)> {
    log.retain(|session, _| candidates.iter().any(|(s, _)| s == session));
    // `None` sorts before every `Some`; `sort_by_key` is stable.
    candidates.sort_by_key(|(session, _)| log.get(session).copied());
    candidates
}

/// Everything ONE `finished_close` tick reads from, or does to, the world —
/// the seam that makes [`finished_close_tick`] testable end to end. The
/// shipped implementation is [`LiveFinishedCloseWorld`].
#[async_trait::async_trait]
pub(crate) trait FinishedCloseWorld: Sync {
    /// One census: the processes it judged and what it observed.
    type Pass: Send + Sync;

    /// The arm's switch, as [`finished_close::current_mode`] resolves it.
    fn mode(&self) -> FinishedSessionClose;
    /// Whether this world judges the pane `terminal_id` at all: every pane for
    /// the tick's world, exactly one for [`close_one_now`]'s.
    fn admits_terminal(&self, _terminal_id: &str) -> bool {
        true
    }
    /// Whether a close batch's close-guard verdicts REPLACE the set
    /// `/restart-readiness` serves. [`finished_close_tick`] reads it and hands
    /// it to [`Self::close_clean`]. The tick's world does; [`OnePaneWorld`]
    /// does not, so one pane's batch never erases every other pane's verdicts.
    fn publishes_guards(&self) -> bool {
        true
    }
    /// How many open terminal records the lifecycle store holds.
    fn open_terminal_records(&self) -> usize;
    /// Run one census. `None` when the terminal plane could not be determined.
    async fn census(&self) -> Option<Self::Pass>;
    /// The census's top-level processes and observations.
    fn census_view<'p>(
        &self,
        pass: &'p Self::Pass,
    ) -> (
        &'p [LiveClaudeProcess],
        &'p wind_down_observer::ObservedInputs,
    );
    /// coord's keyed attributed-worktree read for exactly
    /// `claude_session_ids`, made once per pass; an id it did not answer is
    /// UNKNOWN.
    async fn ownership(&self, claude_session_ids: &[String]) -> OwnershipRead;
    /// The root a relative ledger path is anchored on.
    fn workspace_root(&self) -> Option<PathBuf>;
    /// What is known about one candidate before probing.
    fn custody_context(
        &self,
        pass: &Self::Pass,
        session_id: &str,
        terminal_id: &str,
    ) -> SessionCustodyContext;
    /// The custody probe.
    fn probe(&self) -> &dyn CustodyProbe;
    /// Publish this pass's custody verdicts for `/restart-readiness`, stamped
    /// with the time the pass started.
    fn publish_custody(&self, verdicts: &[(String, CustodyVerdict)], judged_at_ms: i64);
    /// Attach how each ledger path was resolved to the verdicts
    /// [`Self::publish_custody`] just published. Reporting only, so a world
    /// with nothing to report keeps the no-op default.
    fn publish_custody_resolutions(
        &self,
        _resolutions: &[(String, Vec<wind_down::WorktreeResolution>)],
    ) {
    }
    /// Publish the close guard's verdicts for `/restart-readiness` — called
    /// with an empty set on every pass that runs no close batch, so a verdict
    /// never outlives the pass that reached it.
    fn publish_close_guards(&self, views: &[(String, wind_down::CloseGuardView)]);
    /// The REMOTE half of `closeable` for one candidate: coord's obligations
    /// read, as read (judged by [`judge_obligations`]). Asked only for a
    /// candidate whose custody was clean, and at most
    /// [`OBLIGATIONS_READS_PER_PASS`] times per pass.
    async fn obligations(&self, claude_session_id: &str) -> ObligationsRead;
    /// Publish this pass's obligations verdicts for `/restart-readiness`,
    /// stamped as the custody ones are.
    fn publish_obligations(&self, verdicts: &[(String, ObligationsVerdict)], judged_at_ms: i64);
    /// Run [`close_batch`] for the `finished_close` arm over `clean`, through
    /// this world's [`CloseEffects`]. `ownership` is the pass's own read,
    /// made at `ownership_read_at`, which the per-close custody re-check may
    /// reuse (see [`OWNERSHIP_REUSE_MAX_AGE`]). `publish_guards` is
    /// [`Self::publishes_guards`] as the tick read it: whether the batch's
    /// close-guard verdicts replace the published set. `None` when there is no
    /// pane manager to close anything through.
    async fn close_clean(
        &self,
        pass: &Self::Pass,
        clean: Vec<(String, String)>,
        workspace_root: Option<PathBuf>,
        ownership: &OwnershipRead,
        ownership_read_at: Instant,
        publish_guards: bool,
    ) -> Option<Vec<CandidateOutcome>>;
}

/// What one [`finished_close_tick`] did — returned so the tick is assertable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FinishedCloseTick {
    /// No census ran ([`finished_close::plan_pass`] said why).
    Skipped(SkipReason),
    /// A census was attempted and could not determine the terminal plane.
    NoCensus,
    /// The census ran. `judged` is every custody verdict reached, in order;
    /// `obligations` is every obligations verdict reached, which is only for
    /// the candidates whose custody was clean; `outcomes` is the close batch
    /// over the ones that were both. `batched` is the session ids handed to
    /// that batch, in order (the drain arm's skip set on a drained tick).
    Ran {
        judged: Vec<(String, CustodyVerdict)>,
        batched: Vec<String>,
        obligations: Vec<(String, ObligationsVerdict)>,
        outcomes: Vec<CandidateOutcome>,
    },
}

/// ONE `finished_close` tick (plan
/// `2026-10-03-finished-runner-sessions-close-their-window-without-a-drain`),
/// generic over [`FinishedCloseWorld`] so the whole path — plan, census,
/// candidate filter, custody gate, publication and close batch — is exercised
/// by tests exactly as `tick_once` runs it.
///
/// 1. [`finished_close::plan_pass`] decides whether to look at all: the
///    switch, the clock, the cadence, and NO census while the lifecycle store
///    holds no open terminal record. A switched-off arm clears what it
///    published, because it judges nothing.
/// 2. The census's `Eligible` TERMINAL sessions are the candidates.
/// 3. The ownership read is made once and shared; custody is judged per
///    candidate, in order, and probing STOPS once [`MAX_CLOSES_PER_TICK`]
///    candidates are in hand that are both custody-clean and obligations-watched
///    — no batch can close more.
///
///    A candidate whose custody is clean is then judged on its OBLIGATIONS:
///    every item coord's `coord_session_obligations` attributes to it must be
///    watched, and a read that fails is UNKNOWN. That is the remote half of
///    `closeable`; the two halves are one conjunction and neither stands in for
///    the other. Once one read fails, the rest of the pass does not repeat it
///    (each would wait out the same deadline): they are UNKNOWN too. And no
///    pass makes more than [`OBLIGATIONS_READS_PER_PASS`] reads: past that,
///    a candidate is UNKNOWN (`obligations_deferred`) until a later pass,
///    which starts with the longest-unread ([`longest_unread_first`]).
/// 4. Every verdict reached is published (replacing the previous pass's),
///    and ONLY the candidates that are both go to the SAME [`close_batch`] the
///    drain arm uses — which re-checks eligibility, custody and obligations
///    again immediately before each close.
pub(crate) async fn finished_close_tick<W: FinishedCloseWorld>(
    world: &W,
    clock: ClockVerdict,
    last_census: &mut Option<Instant>,
    obligations_read_log: &mut ObligationsReadLog,
    now: Instant,
    grace: Duration,
) -> FinishedCloseTick {
    // The verdicts are stamped with the time this pass STARTED, before any of
    // its reads: a turn that lands while the pass probes git and reads coord is
    // then newer than the verdict, never covered by it.
    let judged_at_ms = Utc::now().timestamp_millis();
    let shadow = match finished_close::plan_pass(
        world.mode(),
        clock,
        *last_census,
        now,
        grace,
        world.open_terminal_records(),
    ) {
        PassPlan::Census { shadow } => shadow,
        PassPlan::Skip(SkipReason::Off) => {
            world.publish_custody(&[], judged_at_ms);
            world.publish_obligations(&[], judged_at_ms);
            world.publish_close_guards(&[]);
            return FinishedCloseTick::Skipped(SkipReason::Off);
        }
        PassPlan::Skip(reason) => {
            debug!(
                ?reason,
                "wind_down_executor: finished_close skipped this tick"
            );
            return FinishedCloseTick::Skipped(reason);
        }
    };
    *last_census = Some(now);
    let Some(pass) = world.census().await else {
        debug!("wind_down_executor: finished_close has no census this tick — nothing closed");
        // Nothing was judged this tick, so no earlier batch's guard verdicts
        // may stay published as current (review A6).
        world.publish_close_guards(&[]);
        return FinishedCloseTick::NoCensus;
    };
    let candidates: Vec<(String, String)> = {
        let (processes, observed) = world.census_view(&pass);
        finished_close::select_finished_close_candidates(processes, observed)
            .into_iter()
            .filter(|(_, terminal_id)| world.admits_terminal(terminal_id))
            .collect()
    };
    if candidates.is_empty() {
        world.publish_custody(&[], judged_at_ms);
        world.publish_obligations(&[], judged_at_ms);
        world.publish_close_guards(&[]);
        return FinishedCloseTick::Ran {
            judged: Vec::new(),
            batched: Vec::new(),
            obligations: Vec::new(),
            outcomes: Vec::new(),
        };
    }

    let candidates = longest_unread_first(candidates, obligations_read_log);
    let candidate_ids: Vec<String> = candidates.iter().map(|(s, _)| s.clone()).collect();
    let ownership = world.ownership(&candidate_ids).await;
    let ownership_read_at = Instant::now();
    let workspace_root = world.workspace_root();
    let mut judged: Vec<(String, CustodyVerdict)> = Vec::new();
    let mut resolutions_judged: Vec<(String, Vec<wind_down::WorktreeResolution>)> = Vec::new();
    let mut obligations_judged: Vec<(String, ObligationsVerdict)> = Vec::new();
    let mut clean: Vec<(String, String)> = Vec::new();
    // Set by the first obligations read of this pass that could not be made.
    let mut obligations_down: Option<String> = None;
    let mut obligations_reads = 0usize;
    let mut cap_logged = false;
    for (session_id, terminal_id) in candidates {
        if clean.len() >= MAX_CLOSES_PER_TICK {
            break;
        }
        let context = world.custody_context(&pass, &session_id, &terminal_id);
        let CustodyJudged {
            verdict,
            covered,
            resolutions,
        } = judge_custody(
            world.probe(),
            &context,
            &ownership,
            workspace_root.as_deref(),
            &session_id,
        )
        .await;
        if verdict.is_clean() {
            let obligations = if let Some(why) = &obligations_down {
                ObligationsVerdict::unreadable(format!(
                    "not re-read: an earlier read this pass failed ({why})"
                ))
            } else if obligations_reads >= OBLIGATIONS_READS_PER_PASS {
                if !cap_logged {
                    cap_logged = true;
                    info!(
                        cap = OBLIGATIONS_READS_PER_PASS,
                        "wind_down_executor: finished_close spent its obligations-read budget \
                         for this pass — the remaining custody-clean candidates are UNKNOWN \
                         until a later pass"
                    );
                }
                ObligationsVerdict::Unknown(ObligationsUnknown::Deferred {
                    detail: format!(
                        "this pass already made {OBLIGATIONS_READS_PER_PASS} obligations reads"
                    ),
                })
            } else {
                obligations_reads += 1;
                // Stamped whatever the answer, so a read that fails goes to the
                // back too instead of failing first in every pass.
                obligations_read_log.insert(session_id.clone(), Instant::now());
                let read = world.obligations(&session_id).await;
                let judged = judge_obligations(&read, &covered);
                if let ObligationsVerdict::Unknown(ObligationsUnknown::Unreadable { detail }) =
                    &judged
                {
                    obligations_down = Some(detail.clone());
                }
                judged
            };
            if obligations.is_watched() {
                clean.push((session_id.clone(), terminal_id));
            } else {
                info!(
                    session_id = %session_id,
                    terminal_id = %terminal_id,
                    obligations = %finished_close::describe_obligations(&obligations),
                    "wind_down_executor: finished, idle past grace and custody-clean, but its obligations are not all watched — not closed"
                );
            }
            obligations_judged.push((session_id.clone(), obligations));
        } else {
            info!(
                session_id = %session_id,
                terminal_id = %terminal_id,
                custody = %finished_close::describe(&verdict),
                "wind_down_executor: finished and idle past grace, but custody is not clean — not closed"
            );
        }
        resolutions_judged.push((session_id.clone(), resolutions));
        judged.push((session_id, verdict));
    }
    world.publish_custody(&judged, judged_at_ms);
    world.publish_custody_resolutions(&resolutions_judged);
    world.publish_obligations(&obligations_judged, judged_at_ms);

    if clean.is_empty() {
        world.publish_close_guards(&[]);
        return FinishedCloseTick::Ran {
            judged,
            batched: Vec::new(),
            obligations: obligations_judged,
            outcomes: Vec::new(),
        };
    }
    info!(
        clean = clean.len(),
        budget = MAX_CLOSES_PER_TICK,
        shadow,
        "wind_down_executor: finished_close — closing finished, custody-clean, obligations-watched sessions"
    );
    let batched: Vec<String> = clean
        .iter()
        .take(MAX_CLOSES_PER_TICK)
        .map(|(s, _)| s.clone())
        .collect();
    let outcomes = match world
        .close_clean(
            &pass,
            clean,
            workspace_root,
            &ownership,
            ownership_read_at,
            world.publishes_guards(),
        )
        .await
    {
        Some(outcomes) => outcomes,
        None => {
            // No batch ran (the pane manager is gone): nothing was judged, so
            // no earlier batch's verdicts may stay published (review A6).
            world.publish_close_guards(&[]);
            Vec::new()
        }
    };
    FinishedCloseTick::Ran {
        judged,
        batched,
        obligations: obligations_judged,
        outcomes,
    }
}

/// The `finished_close` arm's census, as the live world holds it.
struct LiveCensus {
    pass: TrackingHealthPass,
    observed: wind_down_observer::ObservedInputs,
}

/// The shipped [`FinishedCloseWorld`]: the runner's own stores, observer,
/// coord, git and `TerminalManager`.
struct LiveFinishedCloseWorld<'a> {
    app: &'a tauri::AppHandle,
    grace: Duration,
    probe: GitCustodyProbe,
}

#[async_trait::async_trait]
impl FinishedCloseWorld for LiveFinishedCloseWorld<'_> {
    type Pass = LiveCensus;

    fn mode(&self) -> FinishedSessionClose {
        finished_close::current_mode()
    }

    fn open_terminal_records(&self) -> usize {
        use tauri::Manager;
        self.app
            .try_state::<Arc<SessionLifecycleStore>>()
            .map_or(0, |store| store.open_records().len())
    }

    async fn census(&self) -> Option<LiveCensus> {
        let fresh = wind_down_observer::fresh_pass(
            self.app,
            self.grace,
            crate::session::claude_activity::RecordDepth::WindDown,
            wind_down_observer::RecordReadLane::Executor,
            None,
        )
        .await;
        // Incomplete — no table, or a process the session registry could not
        // settle — is no census: the arm closes nothing on it.
        if !fresh.unknowns.is_empty() {
            debug!(unknowns = ?fresh.unknowns, "wind_down_executor: finished_close census incomplete");
            return None;
        }
        let observed = fresh.observed;
        // `classify_child` is judged inside the pass itself
        // (`tracking_health::compute`), so the candidates below already read
        // each finished session's children through it.
        fresh.pass.map(|pass| LiveCensus { pass, observed })
    }

    fn census_view<'p>(
        &self,
        pass: &'p LiveCensus,
    ) -> (
        &'p [LiveClaudeProcess],
        &'p wind_down_observer::ObservedInputs,
    ) {
        (&pass.pass.report.terminal_hosted, &pass.observed)
    }

    async fn ownership(&self, claude_session_ids: &[String]) -> OwnershipRead {
        wind_down_observer::fetch_ownership(claude_session_ids).await
    }

    fn workspace_root(&self) -> Option<PathBuf> {
        crate::workspace_paths::workspace_root_readonly()
    }

    fn custody_context(
        &self,
        pass: &LiveCensus,
        session_id: &str,
        terminal_id: &str,
    ) -> SessionCustodyContext {
        wind_down_observer::custody_context(self.app, &pass.pass, session_id, terminal_id)
    }

    fn probe(&self) -> &dyn CustodyProbe {
        &self.probe
    }

    fn publish_custody(&self, verdicts: &[(String, CustodyVerdict)], judged_at_ms: i64) {
        finished_close::publish_custody(verdicts, judged_at_ms);
    }

    fn publish_custody_resolutions(
        &self,
        resolutions: &[(String, Vec<wind_down::WorktreeResolution>)],
    ) {
        finished_close::publish_custody_resolutions(resolutions);
    }

    async fn obligations(&self, claude_session_id: &str) -> ObligationsRead {
        wind_down_observer::fetch_obligations(claude_session_id).await
    }

    fn publish_obligations(&self, verdicts: &[(String, ObligationsVerdict)], judged_at_ms: i64) {
        finished_close::publish_obligations(verdicts, judged_at_ms);
    }

    fn publish_close_guards(&self, views: &[(String, wind_down::CloseGuardView)]) {
        finished_close::publish_close_guards(views);
    }

    async fn close_clean(
        &self,
        pass: &LiveCensus,
        clean: Vec<(String, String)>,
        workspace_root: Option<PathBuf>,
        ownership: &OwnershipRead,
        ownership_read_at: Instant,
        publish_guards: bool,
    ) -> Option<Vec<CandidateOutcome>> {
        use tauri::Manager;
        let manager = self
            .app
            .try_state::<Arc<TerminalManager>>()
            .map(|s| s.inner().clone())?;
        let store = self
            .app
            .try_state::<Arc<SessionLifecycleStore>>()
            .map(|s| s.inner().clone());
        let effects = LiveCloseEffects {
            app: self.app,
            grace: self.grace,
            manager,
            store,
            observed: &pass.observed,
            pass: &pass.pass,
            workspace_root,
            probe: self.probe,
            pass_ownership: Some((ownership, ownership_read_at)),
            publish_guards,
        };
        Some(close_batch(CloseArm::FinishedClose, clean, &effects).await)
    }
}

/// The thin `AppHandle` shell `tick_once` calls: everything it does is
/// [`finished_close_tick`] over the live world.
async fn finished_close_once(
    app: &tauri::AppHandle,
    grace: Duration,
    clock: ClockVerdict,
    last_census: &mut Option<Instant>,
    obligations_read_log: &mut ObligationsReadLog,
) -> FinishedCloseTick {
    let world = LiveFinishedCloseWorld {
        app,
        grace,
        probe: GitCustodyProbe::default(),
    };
    finished_close_tick(
        &world,
        clock,
        last_census,
        obligations_read_log,
        Instant::now(),
        grace,
    )
    .await
}

/// [`close_one_now`]'s world: another world (the live one, in production),
/// narrowed to ONE pane and publishing nothing. The tick's world publishes
/// each pass's verdicts by REPLACING the sets `/restart-readiness` serves, so
/// a one-pane pass that published would erase every other pane's verdicts
/// until the next census. So every publication is a no-op here (the custody
/// resolutions by the trait's default), and it answers `false` to
/// [`FinishedCloseWorld::publishes_guards`], which keeps the close batch's own
/// guard verdicts unpublished too. Every read is the inner world's.
struct OnePaneWorld<'a, W> {
    inner: W,
    terminal_id: &'a str,
}

#[async_trait::async_trait]
impl<W: FinishedCloseWorld> FinishedCloseWorld for OnePaneWorld<'_, W> {
    type Pass = W::Pass;

    fn mode(&self) -> FinishedSessionClose {
        self.inner.mode()
    }

    fn admits_terminal(&self, terminal_id: &str) -> bool {
        terminal_id == self.terminal_id
    }

    fn publishes_guards(&self) -> bool {
        false
    }

    fn open_terminal_records(&self) -> usize {
        self.inner.open_terminal_records()
    }

    async fn census(&self) -> Option<Self::Pass> {
        self.inner.census().await
    }

    fn census_view<'p>(
        &self,
        pass: &'p Self::Pass,
    ) -> (
        &'p [LiveClaudeProcess],
        &'p wind_down_observer::ObservedInputs,
    ) {
        self.inner.census_view(pass)
    }

    async fn ownership(&self, claude_session_ids: &[String]) -> OwnershipRead {
        self.inner.ownership(claude_session_ids).await
    }

    fn workspace_root(&self) -> Option<PathBuf> {
        self.inner.workspace_root()
    }

    fn custody_context(
        &self,
        pass: &Self::Pass,
        session_id: &str,
        terminal_id: &str,
    ) -> SessionCustodyContext {
        self.inner.custody_context(pass, session_id, terminal_id)
    }

    fn probe(&self) -> &dyn CustodyProbe {
        self.inner.probe()
    }

    fn publish_custody(&self, _verdicts: &[(String, CustodyVerdict)], _judged_at_ms: i64) {}

    fn publish_close_guards(&self, _views: &[(String, wind_down::CloseGuardView)]) {}

    async fn obligations(&self, claude_session_id: &str) -> ObligationsRead {
        self.inner.obligations(claude_session_id).await
    }

    fn publish_obligations(&self, _verdicts: &[(String, ObligationsVerdict)], _judged_at_ms: i64) {}

    async fn close_clean(
        &self,
        pass: &Self::Pass,
        clean: Vec<(String, String)>,
        workspace_root: Option<PathBuf>,
        ownership: &OwnershipRead,
        ownership_read_at: Instant,
        publish_guards: bool,
    ) -> Option<Vec<CandidateOutcome>> {
        self.inner
            .close_clean(
                pass,
                clean,
                workspace_root,
                ownership,
                ownership_read_at,
                publish_guards,
            )
            .await
    }
}

/// What [`close_one_now`]'s pass came to, as one word on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CloseNowResult {
    /// The guard answered `Close`, `/exit` was typed and the pane closed: the
    /// close recorded `closed` (`windDownOutcome`).
    Closed,
    /// The pane holds a finished session idle past its grace, and something
    /// stopped the close: its custody, its obligations, the close guard, the
    /// arm's switch, or the graceful exit itself.
    NotClosed,
    /// The census found no closable candidate in this pane: no finished
    /// session idle past its grace, or one whose screen the turn-complete
    /// heuristic still reads busy — `/restart-readiness`
    /// `windDown.idleEvidence` then names the clause.
    NotACandidate,
    /// No census ran. `reason` is the arm's (`off`, `clock_untrusted`,
    /// `no_open_terminal_record`), or `drain_unknown` / `executor_disabled`
    /// for a pass the tick would not run either.
    Skipped,
    /// The census could not determine the terminal plane.
    NoCensus,
    /// A wind-down pass (the tick or another request) held the close pass for
    /// [`CLOSE_NOW_LOCK_WAIT`]; nothing was judged.
    Busy,
}

impl CloseNowResult {
    /// The word serde writes for this result, for the log.
    pub(crate) fn word(self) -> &'static str {
        match self {
            CloseNowResult::Closed => "closed",
            CloseNowResult::NotClosed => "not_closed",
            CloseNowResult::NotACandidate => "not_a_candidate",
            CloseNowResult::Skipped => "skipped",
            CloseNowResult::NoCensus => "no_census",
            CloseNowResult::Busy => "busy",
        }
    }
}

/// What [`close_one_now`] answers: its `result` ([`CloseNowResult`]), and what
/// the pass found, which comes from two different reads.
///
/// * `custody` and `obligations` are the PASS's verdicts, reached when its
///   census judged the pane. A pane they stop never reaches the close batch,
///   so `candidateOutcome` is then absent.
/// * `candidateOutcome` is the close batch's answer, from the re-checks made
///   immediately before the close and from the close guard. So it can name a
///   condition the pass found met: `custody_not_clean` beside a `custody` of
///   `clean` means the re-check no longer answered clean.
/// * `windDownOutcome` is the outcome word the attempted close recorded
///   (`closed`, `exit_stuck`, ...), as [`CloseEffects::record_outcome`]
///   returned it: absent when no close was attempted, or the attempt recorded
///   none.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloseNowReply {
    pub terminal_id: String,
    pub result: CloseNowResult,
    pub reason: Option<&'static str>,
    pub claude_session_id: Option<String>,
    pub custody: Option<String>,
    pub obligations: Option<String>,
    pub candidate_outcome: Option<&'static str>,
    pub wind_down_outcome: Option<&'static str>,
}

impl CloseNowReply {
    /// A reply with only its result and reason: no verdict about the pane was
    /// reached.
    pub(crate) fn bare(
        terminal_id: &str,
        result: CloseNowResult,
        reason: Option<&'static str>,
    ) -> Self {
        Self {
            terminal_id: terminal_id.to_string(),
            result,
            reason,
            claude_session_id: None,
            custody: None,
            obligations: None,
            candidate_outcome: None,
            wind_down_outcome: None,
        }
    }
}

/// The word [`close_one_now`] reports for a skipped pass.
fn skip_word(reason: SkipReason) -> &'static str {
    match reason {
        SkipReason::Off => "off",
        SkipReason::ClockUntrusted => "clock_untrusted",
        SkipReason::NotDue => "not_due",
        SkipReason::NoOpenTerminalRecord => "no_open_terminal_record",
    }
}

/// PURE: [`close_one_now`]'s answer from its one-pane tick. `closed` only when
/// the attempted close recorded `closed`: `Attempted` alone claims no close.
pub(crate) fn close_now_reply(terminal_id: &str, tick: &FinishedCloseTick) -> CloseNowReply {
    let (judged, obligations, outcomes) = match tick {
        FinishedCloseTick::Skipped(reason) => {
            return CloseNowReply::bare(
                terminal_id,
                CloseNowResult::Skipped,
                Some(skip_word(*reason)),
            )
        }
        FinishedCloseTick::NoCensus => {
            return CloseNowReply::bare(terminal_id, CloseNowResult::NoCensus, None)
        }
        FinishedCloseTick::Ran {
            judged,
            obligations,
            outcomes,
            ..
        } => (judged, obligations, outcomes),
    };
    let Some((session_id, custody)) = judged.first() else {
        return CloseNowReply::bare(terminal_id, CloseNowResult::NotACandidate, None);
    };
    let outcome = outcomes.first().copied();
    let wind_down_outcome = match outcome {
        Some(CandidateOutcome::Attempted { recorded }) => recorded,
        _ => None,
    };
    CloseNowReply {
        terminal_id: terminal_id.to_string(),
        result: if wind_down_outcome == Some(WIND_DOWN_CLOSED) {
            CloseNowResult::Closed
        } else {
            CloseNowResult::NotClosed
        },
        reason: None,
        claude_session_id: Some(session_id.clone()),
        custody: Some(finished_close::describe(custody)),
        obligations: obligations
            .iter()
            .find(|(s, _)| s == session_id)
            .map(|(_, v)| finished_close::describe_obligations(v)),
        candidate_outcome: outcome.map(CandidateOutcome::word),
        wind_down_outcome,
    }
}

/// One `finished_close` pass over ONE pane, now: the production graceful-exit
/// door (`POST /terminals/{id}/graceful-exit`, plan
/// `2026-10-01-overlord-session-supervisor-classifies-stops-and-absorbs-avoidable-escalations`
/// Phase 6).
///
/// Not a second closer. It runs [`finished_close_tick`] (the arm's census,
/// candidate filter, custody and obligations judgement, and the close batch
/// whose guard mints the one close authority) over a world that admits only
/// `terminal_id` and publishes nothing ([`OnePaneWorld`]). Every close
/// condition is read at the close, the full grace included, exactly as on the
/// tick: the door changes WHEN a pane is judged, never WHETHER it qualifies.
///
/// It runs wherever the arm could run (executor enabled, drain state
/// readable). Unlike the tick, it does not wait for the boot settle, an owed
/// undrain, or a role that holds that undrain. The census cadence is not
/// consulted, since a census is what the caller asked for, and the clock is
/// PEEKED, never checked, so the door neither moves the clock guard's
/// reference nor arms its quarantine.
///
/// Every request is logged once at INFO, naming the door and what it
/// answered, so a close the door made can be told from one the tick made.
pub(crate) async fn close_one_now(app: &tauri::AppHandle, terminal_id: &str) -> CloseNowReply {
    let reply = one_pane_pass(app, terminal_id).await;
    info!(
        door = "POST /terminals/{id}/graceful-exit",
        terminal_id = %terminal_id,
        result = reply.result.word(),
        reason = reply.reason.unwrap_or("-"),
        claude_session_id = reply.claude_session_id.as_deref().unwrap_or("-"),
        candidate_outcome = reply.candidate_outcome.unwrap_or("-"),
        wind_down_outcome = reply.wind_down_outcome.unwrap_or("-"),
        "wind_down_executor: a finished_close pass over one pane, on request"
    );
    reply
}

/// [`close_one_now`]'s pass, before it is logged.
async fn one_pane_pass(app: &tauri::AppHandle, terminal_id: &str) -> CloseNowReply {
    if !enabled() {
        return CloseNowReply::bare(
            terminal_id,
            CloseNowResult::Skipped,
            Some("executor_disabled"),
        );
    }
    let Some(_pass) = acquire_close_pass(CLOSE_NOW_LOCK_WAIT).await else {
        return CloseNowReply::bare(terminal_id, CloseNowResult::Busy, None);
    };
    let drain = crate::coord_drain_state::current();
    if !tick_passes(decide_tick(&drain, false, Utc::now())).finished_close {
        return CloseNowReply::bare(terminal_id, CloseNowResult::Skipped, Some("drain_unknown"));
    }
    let grace = wind_down::grace_from_env();
    let world = OnePaneWorld {
        inner: LiveFinishedCloseWorld {
            app,
            grace,
            probe: GitCustodyProbe::default(),
        },
        terminal_id,
    };
    let mut last_census = None;
    let tick = finished_close_tick(
        &world,
        peek_clock(),
        &mut last_census,
        // One pane, one read: the arm's own rotation is not touched.
        &mut ObligationsReadLog::new(),
        Instant::now(),
        grace,
    )
    .await;
    close_now_reply(terminal_id, &tick)
}

/// Which arm a [`close_batch`] runs for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseArm {
    /// The drain arm: closes while coord holds this device drained.
    Drain,
    /// The `finished_close` arm: closes finished, custody-clean terminal
    /// sessions with no drain.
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

/// Whether the arm still admits closes, re-read before EACH candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// Close the candidate.
    Close,
    /// Judge the candidate in full but only log that it would be closed —
    /// the `finished_close` arm's `shadow` mode.
    Shadow,
    /// The arm no longer applies: the drain lifted, or the `finished_close`
    /// switch went off or the clock became untrustworthy. Abandon the batch.
    Withdrawn,
}

/// PURE: the `finished_close` arm's admission from its switch and the clock.
/// An untrustworthy clock withdraws even a shadow pass: its idle windows are
/// exactly what the quarantine says not to believe.
pub fn finished_close_admission(mode: FinishedSessionClose, clock_trustworthy: bool) -> Admission {
    match (mode, clock_trustworthy) {
        (FinishedSessionClose::Off, _) | (_, false) => Admission::Withdrawn,
        (FinishedSessionClose::Shadow, true) => Admission::Shadow,
        (FinishedSessionClose::On, true) => Admission::Close,
    }
}

/// What one candidate's turn came to. Returned rather than only logged so a
/// batch is assertable — see [`close_batch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CandidateOutcome {
    /// A graceful exit RAN. Whether it closed the pane is
    /// [`GracefulExitOutcome`]'s to say — `ExitStuck` and `CloseRefused` are
    /// both ordinary — so this deliberately does not claim one. It used to be
    /// spelled `Closed`, which was a lie on both of those and on the arm
    /// below. `recorded` is the outcome word the batch recorded for it, as
    /// [`CloseEffects::record_outcome`] returned it (`closed` when the exit
    /// closed the pane); `None` when it recorded none.
    Attempted { recorded: Option<&'static str> },
    /// `graceful_exit` could not even start (the pane was gone from the
    /// manager, say). Nothing was typed.
    ExitNotStarted,
    /// Re-observation no longer admitted it (B1). Nothing was typed at it.
    NoLongerEligible,
    /// `finished_close` only: the custody re-check no longer answered
    /// `Clean`. Nothing was typed at it.
    CustodyNotClean,
    /// `finished_close` only: the obligations re-check no longer answered
    /// `Watched` — an item is unwatched, or coord could not say. Nothing was
    /// typed at it.
    ObligationsNotWatched,
    /// `finished_close` only: the close guard held the close on an input
    /// beyond eligibility, custody and obligations — a PR head with no first
    /// CI verdict, a revival after the finish, or an undelivered message — or
    /// could not determine one. Nothing was typed at it.
    GuardHeld,
    /// `finished_close` in `shadow`: every check passed and the close was
    /// logged, not made. Nothing was typed at it.
    Shadowed,
    /// The arm withdrew before its turn — the drain lifted, or the
    /// `finished_close` switch went off or the clock stepped. This candidate
    /// and every later one were abandoned, so this is always the LAST element.
    ArmWithdrawn,
}

impl CandidateOutcome {
    /// The word [`close_one_now`] reports for this outcome.
    pub(crate) fn word(self) -> &'static str {
        match self {
            CandidateOutcome::Attempted { .. } => "attempted",
            CandidateOutcome::ExitNotStarted => "exit_not_started",
            CandidateOutcome::NoLongerEligible => "no_longer_eligible",
            CandidateOutcome::CustodyNotClean => "custody_not_clean",
            CandidateOutcome::ObligationsNotWatched => "obligations_not_watched",
            CandidateOutcome::GuardHeld => "guard_held",
            CandidateOutcome::Shadowed => "shadowed",
            CandidateOutcome::ArmWithdrawn => "arm_withdrawn",
        }
    }
}

/// Everything [`close_batch`] does to the world, behind a trait.
///
/// The per-candidate preconditions are **sequencing**, not computation, and
/// sequencing is exactly what the pure helpers around it cannot pin: with
/// `recheck_is_owed` and `recheck_admits` tested in isolation, deleting the
/// block that CALLS them stayed green across the whole suite. Injecting the
/// effects is what makes "index 0 is not re-checked, index 1 is, and a
/// `NotYet` answer skips the close" an assertion instead of a comment.
#[async_trait::async_trait]
pub(crate) trait CloseEffects {
    /// (a) Does `arm` still admit closes? For the drain arm: is the device
    /// still drained. For `finished_close`: is its switch still not `off`,
    /// and is the clock still trustworthy.
    fn arm_still_admitted(&self, arm: CloseArm) -> Admission;
    /// (b) Re-observe ONE candidate. `None` when the session or its pane is
    /// gone, or could not be observed — both fail closed.
    async fn recheck(&self, session_id: &str, terminal_id: &str)
        -> Option<wind_down::WindDownView>;
    /// (c) `finished_close` only: re-judge ONE candidate's custody, fresh.
    async fn recheck_custody(&self, session_id: &str, terminal_id: &str) -> CustodyJudged;
    /// (d) `finished_close` only: re-read ONE candidate's obligations from
    /// coord, fresh, as read. The remote half of `closeable` — read FIRST,
    /// because it is the slow one (up to 45 s), so the local re-checks sit
    /// next to the close; [`close_batch`] judges it with [`judge_obligations`].
    async fn recheck_obligations(&self, session_id: &str) -> ObligationsRead;
    /// (e) `finished_close` only: coord's undelivered messages for this
    /// device, each attributed to the session it is for where the runner can
    /// tell — the close guard's condition-2 "no undelivered message" input.
    async fn undelivered_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<finished_close_guard::PendingMessage>, String>;
    /// (f) `finished_close` only: the newest transcript copy's facts, read
    /// deep enough to reach `finished_at_ms` — the guard's revival input.
    async fn transcript_facts(
        &self,
        session_id: &str,
        finished_at_ms: Option<i64>,
    ) -> Result<TranscriptFacts, String>;
    /// `finished_close` only: publish the batch's close-guard verdicts.
    fn publish_close_guards(&self, views: &[(String, wind_down::CloseGuardView)]);
    /// `finished_close` in `shadow`: log that this candidate WOULD be closed,
    /// with the inputs it was judged on — `custody` is the verdict the
    /// re-check just reached, not the pass's.
    fn would_close(&self, session_id: &str, terminal_id: &str, custody: Option<&CustodyVerdict>);
    /// Ask the pane to leave. `Err` when the exit could not START at all.
    ///
    /// Deliberately NOT named `close`: the kill-path tripwire forbids the bare
    /// token `.close(` anywhere in this module's executable lines, receiver-
    /// agnostic, and a trait method spelled that way would have put one there
    /// — which is the tripwire working, not a false positive. This module
    /// never closes a pane; it asks for a graceful exit and the exit closes it.
    ///
    /// `arm` is the arm closing it: only [`CloseArm::FinishedClose`] may record
    /// strays and present them as child exemptions, and only while
    /// [`STRAY_EXEMPTION_ADMITTED`] is true.
    ///
    /// `guard` is the close guard's `Close` token for exactly this candidate,
    /// or `None`. It is the TOKEN that flows here, never the authority: the one
    /// authority is minted from it inside [`wind_down_exit`], at the one call of
    /// the primitive. `None` for the drain arm, and for any `finished_close`
    /// candidate the guard did not answer `Close` for.
    async fn wind_down_one(
        &self,
        arm: CloseArm,
        session_id: &str,
        terminal_id: &str,
        guard: Option<GuardClose>,
    ) -> Result<GracefulExitOutcome, String>;
    /// What kind of session this pane holds, and — for a steward — which kind
    /// of steward. Reads, not effects, but they come from the pass and the
    /// steward registry, so a test double supplies them.
    fn session_kind(&self, terminal_id: &str) -> SessionKind;
    fn steward_kind(&self, terminal_id: &str) -> Option<String>;
    /// Stamp the outcome, and the arm that produced it, on the session's
    /// lifecycle record. Returns the outcome word it handed the lifecycle
    /// store, or `None` when it handed none (an outcome with no word, or no
    /// store).
    fn record_outcome(
        &self,
        arm: CloseArm,
        session_id: &str,
        outcome: &GracefulExitOutcome,
    ) -> Option<&'static str>;
    /// Latch [`crate::mcp::steward::StewardMeta::claude_seen`] — B4-1's
    /// backend-owned writer.
    fn record_claude_seen(&self, terminal_id: &str);
    /// D6: this steward kind is owed a restart on undrain.
    async fn record_stopped_by_drain(&self, kind: &str);
}

/// Close up to [`MAX_CLOSES_PER_TICK`] candidates for `arm`, re-establishing
/// EVERY precondition before each one.
///
/// A batch is up to `MAX_CLOSES_PER_TICK` closes, each of which can wait a full
/// [`EXIT_DEADLINE`], so the last one can start minutes after the pass that
/// authorised it. Everything that authorises a close can have changed in those
/// minutes, and all of it is re-read:
///
/// * **The ARM.** "Only while `Drained`" would otherwise be false for every
///   close after the first — and for `finished_close`, so would "only while the
///   switch is on and the clock is trustworthy".
/// * **The ELIGIBILITY of THIS session.** The scenario: four sessions are
///   eligible, D is last; while A, B and C are being closed the operator
///   returns to D, types a prompt, `claude` works for 90 s, answers, and D is
///   back at an empty prompt. D's grid generation moved and its grace clock
///   restarted, so a re-observed verdict is `NotYet` for another full grace
///   period — but the frozen one still says `Eligible`, `exit_prompt_ready`
///   passes (the pane genuinely IS at an empty prompt), and the session is
///   closed out from under them. `drive_graceful_exit`'s own preamble catches a pane that is
///   BUSY at close time; it cannot catch one that was busy twenty seconds ago
///   and is momentarily quiet, which is precisely the state a grace period
///   exists to distinguish from idleness. Without this, two of this module's
///   four advertised invariants — "a `working` sideband resets the grace clock"
///   and "an unfinished idle terminal session is never closed" — would hold
///   only of a value read before the batch began.
///
///   For the drain arm, skipped for the FIRST candidate alone, whose verdict
///   is the pass that just ran, milliseconds old. For `finished_close` it is
///   owed by EVERY candidate — see [`recheck_is_owed`].
/// * **CUSTODY, for `finished_close`.** The same minutes are long enough for a
///   session's operator to come back and commit, or to leave a file behind,
///   so custody is re-judged fresh immediately before every close, the first
///   included. The drain arm never consults custody.
///
/// * **OBLIGATIONS, for `finished_close`.** The remote half of `closeable`:
///   coord's `coord_session_obligations` is read again before every close. A
///   gate can be withdrawn, or a watcher can die, in the minutes a batch takes;
///   an unreadable answer is UNKNOWN and never closes. The drain arm never
///   consults it.
///
/// **The order, for `finished_close`** (#2981 review concern 2): the coord
/// obligations read FIRST — it can take up to 45 s — and coord's undelivered
/// messages, then the eligibility and custody re-checks and the transcript
/// read, then the judgement of that read against what custody covered, then
/// the close. So the freshest LOCAL reads (is the session still idle and
/// finished, are its trees still clean, has it been revived) are the ones
/// nearest the `/exit`, and no eligibility answer is 45 s stale by the time it
/// is acted on.
///
/// **The close guard, for `finished_close`** (plan
/// `2026-11-16-finished-close-mints-its-close-authority-from-the-served-close-conditions`,
/// Phase 1): every input above is handed to
/// [`finished_close_guard::judge`], which also judges the first-verdict hold,
/// revival and undelivered messages. Its verdict is logged at INFO
/// (`close guard: would mint | held <reason> | unknown <reason>`, with every
/// input) and published as `windDown.closeGuard`, BEFORE the shadow branch, so
/// a shadow-mode arm logs it too. Anything but `Close` makes no close attempt.
/// A `Close` hands its [`GuardClose`] token, straight from the verdict and for
/// this candidate alone, to [`CloseEffects::wind_down_one`]; [`wind_down_exit`]
/// mints the close authority from it (plan Phase 2). The token is never kept
/// across candidates and never handed to the drain arm, and a shadow-mode arm
/// drops it unused. A `Held` or `Unknown` verdict produces no token, so nothing
/// can be minted for it.
///
/// In `shadow`, every one of those checks still runs, and the close is logged
/// instead of made. `graceful_exit`'s own refusals (a child process, a nested
/// `claude`, a screen not at an empty prompt) are not among them, so a logged
/// "would close" can still be refused under `on`.
pub(crate) async fn close_batch<E: CloseEffects + Sync>(
    arm: CloseArm,
    candidates: Vec<(String, String)>,
    effects: &E,
) -> Vec<CandidateOutcome> {
    let mut outcomes = Vec::new();
    let mut guard_views: Vec<(String, wind_down::CloseGuardView)> = Vec::new();
    for (index, (session_id, terminal_id)) in
        candidates.into_iter().take(MAX_CLOSES_PER_TICK).enumerate()
    {
        let mut admission = effects.arm_still_admitted(arm);
        if admission == Admission::Withdrawn {
            info!(
                arm = arm.word(),
                "wind_down_executor: the arm no longer applies mid-batch — stopping this pass"
            );
            outcomes.push(CandidateOutcome::ArmWithdrawn);
            if arm == CloseArm::FinishedClose {
                effects.publish_close_guards(&guard_views);
            }
            return outcomes;
        }
        let (custody, guard) = if arm == CloseArm::FinishedClose {
            // Every input read for THIS close, in the order above, then the
            // guard. Nothing past this point can be closed without it, and the
            // token it answers `Close` with is the only way to present a close
            // authority.
            let (verdict, arms, custody) =
                guard_one_close(effects, index, &session_id, &terminal_id).await;
            let judged_at_ms = Utc::now().timestamp_millis();
            log_guard(&session_id, &terminal_id, &verdict, &arms);
            guard_views.push((
                session_id.clone(),
                finished_close_guard::view(&verdict, &arms, judged_at_ms),
            ));
            match verdict {
                GuardVerdict::Close(token) => (custody, Some(token)),
                GuardVerdict::Held(r) | GuardVerdict::Unknown(r) => {
                    outcomes.push(outcome_for_guard_arm(r.arm));
                    continue;
                }
            }
        } else {
            let rechecked = if recheck_is_owed(arm, index) {
                effects.recheck(&session_id, &terminal_id).await
            } else {
                None
            };
            if !recheck_admits(arm, index, rechecked.as_ref()) {
                info!(
                    session_id = %session_id,
                    terminal_id = %terminal_id,
                    verdict = rechecked.as_ref().map_or("gone", |v| v.eligibility),
                    reason = rechecked.as_ref().and_then(|v| v.reason).unwrap_or("-"),
                    "wind_down_executor: no longer eligible when its turn came — not closed"
                );
                outcomes.push(CandidateOutcome::NoLongerEligible);
                continue;
            }
            (None, None)
        };
        if arm == CloseArm::FinishedClose {
            // The guard's reads can take most of a minute (coord obligations,
            // pending messages, custody probes, the transcript tail). Read the
            // arm's admission AGAIN so a switch turned off, or a clock that
            // left the window, during those reads still withdraws this close
            // rather than acting on the admission read before them.
            admission = effects.arm_still_admitted(arm);
            if admission == Admission::Withdrawn {
                info!(
                    arm = arm.word(),
                    "wind_down_executor: the arm no longer applies after the guard's reads — stopping this pass"
                );
                outcomes.push(CandidateOutcome::ArmWithdrawn);
                effects.publish_close_guards(&guard_views);
                return outcomes;
            }
        }
        if admission == Admission::Shadow {
            // The token is dropped unused: a shadow close mints nothing.
            effects.would_close(&session_id, &terminal_id, custody.as_ref());
            outcomes.push(CandidateOutcome::Shadowed);
            continue;
        }
        let outcome = match effects
            .wind_down_one(arm, &session_id, &terminal_id, guard)
            .await
        {
            Ok(outcome) => outcome,
            Err(e) => {
                warn!(session_id = %session_id, terminal_id = %terminal_id, error = %e, "wind_down_executor: graceful exit could not start");
                outcomes.push(CandidateOutcome::ExitNotStarted);
                continue;
            }
        };
        let recorded = effects.record_outcome(arm, &session_id, &outcome);

        // B4-1: POSITIVE PROOF that a `claude` lived in this pane, taken at the
        // exact moment the husk is created. Seven of the nine outcomes carry the
        // pids they saw, and `claude_was_observed` reads THAT rather than
        // re-deriving it — so the latch the steward registry needs is written
        // by this executor, which runs on a timer the runner owns, and not by
        // an HTTP probe that an unattended box never receives.
        if claude_was_observed(&outcome) {
            effects.record_claude_seen(&terminal_id);
        }

        // D6: a steward the drain STOPPED is owed a restart on undrain. The
        // predicate is "`claude` left", NOT "the tab closed" — `drive_graceful_exit` reaches
        // its close callback only after `GONE_PROBES_REQUIRED` consecutive gone
        // probes, so `CloseRefused` and `CloseOutcomeUnknown` both mean the
        // steward's `claude` is already gone and only the bare shell survives.
        // Recording just `Exited` left those as zombies: the pane reported
        // `running: true`, the kind was not in the set, undrain did not restart
        // it, a later start was refused 409, and the next tick could not retry
        // because a pane with no live `claude` never appears in
        // `terminal_hosted` again. Over-recording is cheap — the set is
        // idempotent and `restart_after_drain` answers a benign 409 with
        // `NotNeeded` — and under-recording is permanent.
        if arm == CloseArm::Drain
            && effects.session_kind(&terminal_id) == SessionKind::Steward
            && claude_left(&outcome)
        {
            if let Some(kind) = effects.steward_kind(&terminal_id) {
                effects.record_stopped_by_drain(&kind).await;
            }
        }
        outcomes.push(CandidateOutcome::Attempted { recorded });
    }
    if arm == CloseArm::FinishedClose {
        effects.publish_close_guards(&guard_views);
    }
    outcomes
}

/// Read every close-guard input for ONE `finished_close` candidate, in the
/// order [`close_batch`] documents, and judge it. Returns the verdict, every
/// arm's answer, and the re-checked custody verdict (for the shadow log).
///
/// The custody probe and the transcript read are skipped once the fresh
/// eligibility re-check does not admit the session: the guard's eligibility
/// arm already decides then, and the custody probes are the expensive part.
async fn guard_one_close<E: CloseEffects + Sync>(
    effects: &E,
    index: usize,
    session_id: &str,
    terminal_id: &str,
) -> (
    GuardVerdict,
    Vec<(&'static str, finished_close_guard::ArmVerdict)>,
    Option<CustodyVerdict>,
) {
    let obligations_read = effects.recheck_obligations(session_id).await;
    let messages = effects.undelivered_messages(session_id).await;
    let rechecked = effects.recheck(session_id, terminal_id).await;
    let admitted = recheck_admits(CloseArm::FinishedClose, index, rechecked.as_ref());
    let custody = if admitted {
        Some(effects.recheck_custody(session_id, terminal_id).await)
    } else {
        None
    };
    let covered = custody.as_ref().map_or(&[][..], |c| c.covered.as_slice());
    let obligations = judge_obligations(&obligations_read, covered);
    let transcript = if admitted {
        let stamp = rechecked.as_ref().and_then(|v| v.finished_at_ms);
        Some(effects.transcript_facts(session_id, stamp).await)
    } else {
        None
    };
    let custody = custody.map(|c| c.verdict);
    let inputs = GuardInputs {
        session_id,
        terminal_id,
        eligibility: rechecked.as_ref(),
        custody: custody.as_ref(),
        obligations: &obligations,
        obligations_body: obligations_read.as_ref().ok(),
        transcript: transcript.as_ref(),
        messages: &messages,
        now_ms: Utc::now().timestamp_millis(),
    };
    let (verdict, arms) = finished_close_guard::judge_with_arms(&inputs);
    (verdict, arms, custody)
}

/// The outcome a non-`Close` guard verdict is recorded as, by the arm that
/// decided it — so the three pre-guard outcomes keep their meaning.
fn outcome_for_guard_arm(arm: &str) -> CandidateOutcome {
    match arm {
        "eligibility" => CandidateOutcome::NoLongerEligible,
        "custody" => CandidateOutcome::CustodyNotClean,
        "obligations" => CandidateOutcome::ObligationsNotWatched,
        _ => CandidateOutcome::GuardHeld,
    }
}

/// The ONE INFO line per `finished_close` close attempt: the guard's verdict
/// with every input's verdict beside it.
fn log_guard(
    session_id: &str,
    terminal_id: &str,
    verdict: &GuardVerdict,
    arms: &[(&'static str, finished_close_guard::ArmVerdict)],
) {
    let inputs = finished_close_guard::describe_arms(arms);
    match verdict {
        GuardVerdict::Close(token) => info!(
            session_id = %token.session_id(),
            terminal_id = %token.terminal_id(),
            inputs = %inputs,
            "close guard: would mint"
        ),
        GuardVerdict::Held(r) => info!(
            session_id = %session_id,
            terminal_id = %terminal_id,
            arm = r.arm,
            detail = %r.detail,
            inputs = %inputs,
            "close guard: held {}",
            r.reason
        ),
        GuardVerdict::Unknown(r) => info!(
            session_id = %session_id,
            terminal_id = %terminal_id,
            arm = r.arm,
            detail = %r.detail,
            inputs = %inputs,
            "close guard: unknown {}",
            r.reason
        ),
    }
}

/// Does [`wind_down_exit`] present a close authority to the graceful exit?
/// `true`: it mints one, from the close guard's `Close` token, for the one
/// `finished_close` close that token was judged for, and presents `None` for
/// every other call (the drain arm, and any candidate the guard did not answer
/// `Close` for). A source tripwire pins the argument: the module's one
/// `graceful_exit(` call passes `guard.map(CloseAuthority::for_finished_close)`
/// exactly while this is `true`, and the source scan in `runner_close_sites.rs`
/// pins the one constructor and the one minter.
///
/// This constant no longer gates stray recording: that is
/// [`STRAY_EXEMPTION_ADMITTED`], which stays `false`.
pub const WIND_DOWN_PRESENTS_CLOSE_AUTHORITY: bool = true;

/// May the `finished_close` arm record the stray background shells a pane
/// leaves behind and present them to the graceful exit as child exemptions
/// (plan `2026-11-08-wind-down-exempts-proven-strays-from-graceful-exit-child-refusal`)?
/// `false`: served policy `finished-criteria` condition 2 admits only
/// `classify_child`'s shim or pump as a child that does not hold a session
/// open, and coord question `9b74628d` (whether a stray wait loop is admitted
/// too) is still open. Until a served clause admits strays, every stray counts
/// as a child, the primitive refuses the close, and no `/proc` walk is made.
///
/// Separate from [`WIND_DOWN_PRESENTS_CLOSE_AUTHORITY`] on purpose: presenting
/// an authority admits a close attempt and must not widen what the child gate
/// leaves out. Whoever flips this must first read the served clause.
pub const STRAY_EXEMPTION_ADMITTED: bool = false;

/// The ONE way this module reaches a pane: `TerminalManager::graceful_exit`,
/// then the log line for what it answered. It is also the ONE minter of a
/// close authority.
///
/// `guard` is the close guard's `Close` token for this candidate, or `None`.
/// With a token this fn first checks that it was judged for THIS session and
/// THIS pane and that the arm is [`CloseArm::FinishedClose`], and refuses
/// (`Err`, so nothing is typed and the candidate is recorded `ExitNotStarted`)
/// otherwise. It then mints the authority immediately before the one
/// `graceful_exit(` call, by consuming the token. With `None` the primitive is
/// handed no authority, so on any pane where the probe finds a live `claude` it
/// refuses `no_close_authority` before typing a byte: that is the drain arm,
/// whatever its eligibility verdict and custody gate said, and nothing in this
/// module can relax it, because the check lives in the primitive. A pane whose
/// `claude` is already gone still answers `NoLiveClaude`, untouched.
///
/// An authority admits a close attempt and never forces one. The primitive
/// still refuses a nested `claude`, a child process that is not exempt, a
/// screen not at an empty prompt, and an `/exit` it cannot confirm.
///
/// It is its own fn rather than inline in [`LiveCloseEffects`], so the per-arm
/// tests can enter through [`close_batch`] and reach THIS code, and the real
/// primitive beneath it, without an `AppHandle`. It is still the module's one
/// `graceful_exit` call, and the kill-path tripwire counts it.
///
/// `exempt` is the child-gate policy handed through to the primitive (plan
/// `2026-11-08-wind-down-exempts-proven-strays-from-graceful-exit-child-refusal`):
/// the `finished_close` arm's shim-or-pump class, plus recorded strays only
/// while [`STRAY_EXEMPTION_ADMITTED`]. An authority does not widen it.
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
                "refused: a close guard token was presented under the {} arm, which presents none",
                arm.word()
            ));
        }
        if proof.session_id() != session_id || proof.terminal_id() != terminal_id {
            return Err(format!(
                "refused: the close guard judged session {} in pane {}, not session {session_id} in pane {terminal_id}",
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
             no close authority was presented (the drain arm presents none, and the close \
             guard did not answer Close for this session); nothing typed, nothing closed, the \
             session is still running"
        ),
        other => {
            warn!(session_id = %session_id, terminal_id = %terminal_id, ?kind, arm = arm.word(), outcome = ?other, "wind_down_executor: not closed");
        }
    }
    Ok(outcome)
}

/// The shipped [`CloseEffects`] — the real drain state and switch, the real
/// observer, the real custody probes, and `TerminalManager::graceful_exit`.
struct LiveCloseEffects<'a> {
    app: &'a tauri::AppHandle,
    grace: Duration,
    manager: Arc<TerminalManager>,
    store: Option<Arc<SessionLifecycleStore>>,
    /// What the census that authorised the batch observed.
    observed: &'a wind_down_observer::ObservedInputs,
    /// That census — a batch is only ever started on a pass that has one.
    pass: &'a TrackingHealthPass,
    /// The workspace root a relative coord ledger path is anchored on —
    /// `finished_close` only; the drain arm never re-judges custody.
    workspace_root: Option<PathBuf>,
    /// The custody probe the per-close re-check runs.
    probe: GitCustodyProbe,
    /// `finished_close` only: the pass's own ownership read and when it was
    /// made, reused by the re-check while it is fresh enough.
    pass_ownership: Option<(&'a OwnershipRead, Instant)>,
    /// Whether [`CloseEffects::publish_close_guards`] replaces the published
    /// close-guard verdicts: what the world's
    /// [`FinishedCloseWorld::publishes_guards`] answered — `true` for the
    /// tick's batches, `false` for [`close_one_now`]'s one-pane batch.
    publish_guards: bool,
}

/// How old the pass's ownership read may be and still serve a per-close
/// custody re-check. A batch's later closes can start minutes after the pass
/// (each waits up to [`EXIT_DEADLINE`]); past this age the re-check reads
/// coord again rather than trust an allocation list that old. Within it, one
/// read serves the whole batch instead of four tenant-wide reads per close.
pub const OWNERSHIP_REUSE_MAX_AGE: Duration = Duration::from_secs(60);

/// PURE: may a re-check reuse an ownership read made at `read_at`?
///
/// The cost of reuse, stated: a worktree allocated to the session in the
/// (at most 60 s) since the read is invisible to a re-check that reuses it,
/// so its custody goes unjudged for that close. That is acceptable because
/// the same re-check also re-establishes ELIGIBILITY immediately before the
/// close — and allocating a worktree is work: a session doing it is not idle
/// past its grace period with no live children, so it fails that re-check
/// first. Past the age bound the read is fetched again, and a failed
/// re-fetch is Unknown.
pub fn ownership_reusable(read_at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(read_at) <= OWNERSHIP_REUSE_MAX_AGE
}

#[async_trait::async_trait]
impl CloseEffects for LiveCloseEffects<'_> {
    fn arm_still_admitted(&self, arm: CloseArm) -> Admission {
        match arm {
            CloseArm::Drain => {
                if decide_tick(&crate::coord_drain_state::current(), false, Utc::now())
                    == TickAction::WindDown
                {
                    Admission::Close
                } else {
                    Admission::Withdrawn
                }
            }
            // `peek`, not `check`: admission must not move the clock guard's
            // reference or arm its quarantine — detection, and its warning,
            // belong to `tick_once` alone.
            CloseArm::FinishedClose => {
                finished_close_admission(finished_close::current_mode(), peek_clock().trustworthy())
            }
        }
    }

    async fn recheck_custody(&self, session_id: &str, terminal_id: &str) -> CustodyJudged {
        let reused = self
            .pass_ownership
            .filter(|(_, read_at)| ownership_reusable(*read_at, Instant::now()))
            .map(|(read, _)| read);
        // A re-fetch that fails is an `Err`, which the gate reads as Unknown.
        let fetched;
        let ownership = match reused {
            Some(read) => read,
            None => {
                fetched = wind_down_observer::fetch_ownership(&[session_id.to_string()]).await;
                &fetched
            }
        };
        let context =
            wind_down_observer::custody_context(self.app, self.pass, session_id, terminal_id);
        judge_custody(
            &self.probe,
            &context,
            ownership,
            self.workspace_root.as_deref(),
            session_id,
        )
        .await
    }

    async fn recheck_obligations(&self, session_id: &str) -> ObligationsRead {
        wind_down_observer::fetch_obligations(session_id).await
    }

    async fn undelivered_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<finished_close_guard::PendingMessage>, String> {
        use tauri::Manager;
        // `to_session` is in coord's agent_sessions id space, which in production
        // IS the Claude session UUID (`claude_code_session_id`), so the Claude id
        // itself is the `session` filter. A non-UUID id sends no filter.
        let page = wind_down_observer::fetch_pending_messages(session_id).await?;
        let session_filtered = page.session_filter_applied;
        let rows = page.rows;
        // Attribution needs both resolvers. Without one, a row that IS for
        // this session could read as nobody's, so the read is refused instead.
        let Some(store) = self.store.as_ref() else {
            return Err(
                "the session lifecycle store is not available, so pending messages cannot be \
                 attributed"
                    .to_string(),
            );
        };
        let Some(registrar) = self
            .app
            .try_state::<Arc<crate::claude_session::coord_register::AiCoordRegistrar>>()
            .map(|r| r.inner().clone())
        else {
            return Err(
                "the coord session registrar is not available, so pending messages cannot be \
                 attributed"
                    .to_string(),
            );
        };
        Ok(rows
            .into_iter()
            .map(|(message_id, to_session)| {
                // The two resolutions by which the delivery poller reaches a
                // terminal session: a lifecycle record keyed by the id, else
                // coord's session UUID through the registrar's forward index.
                // Its third, a direct SDK session keyed by its task-run id, is
                // never a terminal pane, so a row only that arm would take
                // reads as no session this arm could close (`owner` `None`).
                let owner = store
                    .get(&to_session)
                    .map(|r| r.claude_session_id)
                    .or_else(|| {
                        let uuid = to_session.parse::<uuid::Uuid>().ok()?;
                        registrar.task_run_id_for(&uuid)
                    });
                finished_close_guard::PendingMessage {
                    message_id,
                    to_session,
                    owner,
                    session_filtered,
                }
            })
            .collect())
    }

    async fn transcript_facts(
        &self,
        session_id: &str,
        finished_at_ms: Option<i64>,
    ) -> Result<TranscriptFacts, String> {
        let session_id = session_id.to_string();
        tokio::task::spawn_blocking(move || {
            crate::session::transcript_facts::facts_for_session(
                &session_id,
                finished_at_ms,
                finished_close_guard::BAND_MS,
            )
        })
        .await
        .map_err(|e| format!("the transcript read did not complete: {e}"))?
    }

    fn publish_close_guards(&self, views: &[(String, wind_down::CloseGuardView)]) {
        if self.publish_guards {
            finished_close::publish_close_guards(views);
        }
    }

    fn would_close(&self, session_id: &str, terminal_id: &str, custody: Option<&CustodyVerdict>) {
        let observation = self.observed.observation_for(terminal_id);
        let custody = custody.map_or_else(|| "-".to_string(), finished_close::describe);
        info!(
            session_id = %session_id,
            terminal_id = %terminal_id,
            sideband = ?observation.sideband,
            grid = ?observation.grid,
            judged_at_ms = self.observed.now_ms,
            grace_s = self.grace.as_secs(),
            custody = %custody,
            "wind_down_executor: SHADOW — would close {session_id} (finished, idle past grace, re-checked custody {custody} and obligations; graceful_exit's process and screen checks not run); closing nothing"
        );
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
        arm: CloseArm,
        session_id: &str,
        terminal_id: &str,
        guard: Option<GuardClose>,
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

        // Only the panes the pass discounted a stray from: every other close reads
        // nothing extra. A shell not discounted there was work, and this close
        // would not have been admitted. And only for the `finished_close` arm,
        // the population the policy names, and only while a served clause admits
        // strays at all (`STRAY_EXEMPTION_ADMITTED`).
        let presents_strays = records_strays(arm);
        let claudes = stray_claudes(arm, &self.pass.report.terminal_hosted, session_id);
        let manager = &self.manager;
        exit_ending_strays(
            crate::session::stray_wait::record_strays(claudes),
            // The ONE way this module reaches a pane. Never `TerminalManager::close`.
            // `move`: the exit runs once, and it consumes the guard token.
            move |recorded: &Vec<crate::session::stray_wait::RecordedStray>| {
                wind_down_exit(
                    manager,
                    arm,
                    session_id,
                    terminal_id,
                    kind,
                    arm_exemptions(arm, stray_exemptions(presents_strays, recorded)),
                    guard,
                )
            },
            crate::session::stray_wait::end_strays,
            |line| info!(session_id = %session_id, terminal_id = %terminal_id, "wind_down_executor: {line}"),
        )
        .await
    }

    fn session_kind(&self, terminal_id: &str) -> SessionKind {
        self.observed.kind_for(terminal_id)
    }

    fn steward_kind(&self, terminal_id: &str) -> Option<String> {
        crate::mcp::steward::steward_kind_for_terminal(terminal_id)
    }

    fn record_outcome(
        &self,
        arm: CloseArm,
        session_id: &str,
        outcome: &GracefulExitOutcome,
    ) -> Option<&'static str> {
        match (outcome_word(outcome), &self.store) {
            (Some(word), Some(store)) => {
                store.set_wind_down_outcome(
                    session_id,
                    word,
                    arm.word(),
                    Utc::now().timestamp_millis(),
                );
                Some(word)
            }
            _ => {
                debug!(session_id = %session_id, ?outcome, "wind_down_executor: nothing recorded for this outcome");
                None
            }
        }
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
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn drained() -> CoordDrainState {
        CoordDrainState::Drained {
            until: None,
            reason: Some("rebuild".to_string()),
        }
    }

    fn unknown() -> CoordDrainState {
        CoordDrainState::Unknown {
            since: DateTime::<Utc>::UNIX_EPOCH,
            cause: "three missed heartbeats".to_string(),
        }
    }

    /// Review S1: an undrain under a closing dispatch role would retry every
    /// tick, because each steward restart it makes is deferred by the role. It
    /// is held instead, and every other action passes through untouched.
    #[test]
    fn an_undrain_is_held_while_the_dispatch_role_closes_the_agent_lane() {
        use crate::coord_drain_state::{CoordDrainState, DispatchRole};
        let clear = CoordDrainState::Clear;
        for role in [DispatchRole::CiNode, DispatchRole::Bench] {
            assert_eq!(
                hold_undrain_for_role(TickAction::Undrain, &clear, Some(role)),
                TickAction::Nothing
            );
            // A role never stops a wind-down: that is the drain's alone.
            assert_eq!(
                hold_undrain_for_role(TickAction::WindDown, &clear, Some(role)),
                TickAction::WindDown
            );
        }
        for role in [None, Some(DispatchRole::Workhorse)] {
            assert_eq!(
                hold_undrain_for_role(TickAction::Undrain, &clear, role),
                TickAction::Undrain
            );
        }
        assert_eq!(
            hold_undrain_for_role(TickAction::Nothing, &clear, Some(DispatchRole::CiNode)),
            TickAction::Nothing
        );
        // An unknown role defers the steward restarts too, so it holds as well,
        // and still never stops a wind-down.
        use crate::coord_drain_state::RoleReading;
        assert_eq!(
            hold_undrain_for_role(TickAction::Undrain, &clear, RoleReading::Unknown),
            TickAction::Nothing
        );
        assert_eq!(
            hold_undrain_for_role(TickAction::WindDown, &clear, RoleReading::Unknown),
            TickAction::WindDown
        );
        // Not enrolled: the gate ignores every reading, so the undrain runs.
        let not_enrolled = CoordDrainState::NotEnrolled { why: "x" };
        for role in [
            RoleReading::Unknown,
            RoleReading::Known(Some(DispatchRole::CiNode)),
        ] {
            assert_eq!(
                hold_undrain_for_role(TickAction::Undrain, &not_enrolled, role),
                TickAction::Undrain,
                "{role:?}"
            );
        }
    }

    // ── Invariant 1: no kill path from this module ───────────────────────

    /// The executable lines of one source file: the test half split off, and
    /// every comment line dropped — module docs and these tests both NAME the
    /// forbidden calls, so a scan over raw text could only ever fail.
    fn executable_lines(src: &str) -> String {
        src.split("#[cfg(test)]")
            .next()
            .expect("the module has a non-test half")
            .lines()
            .filter(|line| {
                let t = line.trim_start();
                !(t.starts_with("//") || t.starts_with("/*") || t.starts_with('*'))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The calls no wind-down module may reach.
    const KILL_PATH: [&str; 6] = [
        ".kill(",
        "io.kill",
        "close_with_deadline",
        "TerminalManager::close",
        // RECEIVER-AGNOSTIC. Naming `manager.close(` alone was the hole:
        // renaming the binding to `mgr` walked straight past it. These
        // modules legitimately call `.close(` on nothing at all, so the bare
        // method name is the right thing to forbid.
        ".close(",
        "taskkill",
    ];

    /// The module reaches a pane through `TerminalManager::graceful_exit` and
    /// nothing else. A future edit that reached for the kill path — directly,
    /// or through the ordinary `close` that calls it — fails here.
    ///
    /// A TRIPWIRE, not a proof. It is literal text matching over the executable lines of this
    /// file and of `finished_close.rs`, so a kill spelled some other way (a receiver bound
    /// to a new name, a helper in another module) walks past it. What makes the
    /// invariant structural is the code above — this module holds exactly one
    /// call that reaches a pane — and this test is what makes a careless edit
    /// to that fact noisy.
    #[test]
    fn the_executor_never_reaches_a_kill_path() {
        let executor = executable_lines(include_str!("wind_down_executor.rs"));
        // The `finished_close` arm's module holds its switch, cadence and
        // candidate filter. It must reach NO pane at all — not even through
        // the graceful exit, whose one call lives in the executor.
        let finished_close = executable_lines(include_str!("finished_close.rs"));
        for (name, body) in [
            ("wind_down_executor", &executor),
            ("finished_close", &finished_close),
        ] {
            for forbidden in KILL_PATH {
                assert!(
                    !body.contains(forbidden),
                    "{name} reaches `{forbidden}` — D5 forbids wind-down from killing a live \
                     claude; the only close it may use is TerminalManager::graceful_exit"
                );
            }
        }
        assert!(
            !finished_close.contains("graceful_exit("),
            "finished_close reaches a pane — the one graceful_exit call belongs to the executor"
        );
        assert!(
            executor.contains("graceful_exit(") && executor.contains("EXIT_DEADLINE"),
            "the one permitted close call is gone from the executor's EXECUTABLE \
             lines — this test is now vacuous"
        );
        assert_eq!(
            executor.matches(".graceful_exit(").count(),
            1,
            "the executor reaches a pane through exactly ONE graceful_exit call"
        );
        // ...and the strip itself must not have eaten either module: a filter
        // bug that returned nothing would pass every forbidden-literal check.
        for (name, body) in [
            ("wind_down_executor", &executor),
            ("finished_close", &finished_close),
        ] {
            assert!(
                body.len() > 2_000,
                "the comment strip left {} bytes of {name} — the scan is vacuous",
                body.len()
            );
        }
    }

    // ── Invariant 4: `Unknown` performs no action ────────────────────────

    #[test]
    fn unknown_performs_no_action_in_either_direction() {
        let now = Utc::now();
        // Not a wind-down...
        assert_eq!(
            decide_tick(&unknown(), false, now),
            TickAction::Nothing,
            "an unreadable drain state must not wind anything down"
        );
        // ...and not an undrain either, even with a drain outstanding.
        assert_eq!(
            decide_tick(&unknown(), true, now),
            TickAction::Nothing,
            "an unreadable drain state must not restart anything"
        );
    }

    #[test]
    fn a_drain_that_goes_unknown_and_then_clear_is_still_an_undrain() {
        let now = Utc::now();
        let mut was_drained = false;
        for (state, expected) in [
            (drained(), TickAction::WindDown),
            (unknown(), TickAction::Nothing),
            (CoordDrainState::Clear, TickAction::Undrain),
            (CoordDrainState::Clear, TickAction::FinishedClose),
        ] {
            let action = decide_tick(&state, was_drained, now);
            assert_eq!(
                action, expected,
                "{state:?} with owes_undrain={was_drained}"
            );
            match action {
                TickAction::WindDown => was_drained = true,
                TickAction::Undrain => was_drained = false,
                TickAction::FinishedClose | TickAction::Nothing => {}
            }
        }
    }

    #[test]
    fn an_expired_drain_reads_as_allowing_exactly_as_the_spawn_gate_does() {
        let now = Utc::now();
        let expired = CoordDrainState::Drained {
            until: Some(now - chrono::Duration::seconds(1)),
            reason: None,
        };
        let live = CoordDrainState::Drained {
            until: Some(now + chrono::Duration::seconds(60)),
            reason: None,
        };
        assert_eq!(decide_tick(&expired, true, now), TickAction::Undrain);
        assert_eq!(decide_tick(&expired, false, now), TickAction::FinishedClose);
        assert_eq!(decide_tick(&live, false, now), TickAction::WindDown);
        // ...and the spawn gate agrees about the same two states.
        assert!(crate::coord_drain_state::gate_for_at(
            &expired,
            crate::coord_drain_state::SpawnOrigin::LoopingAgent,
            now
        )
        .allows());
        assert!(!crate::coord_drain_state::gate_for_at(
            &live,
            crate::coord_drain_state::SpawnOrigin::LoopingAgent,
            now
        )
        .allows());
    }

    #[test]
    fn not_enrolled_is_an_undrain_not_a_wind_down() {
        let now = Utc::now();
        let not_enrolled = CoordDrainState::NotEnrolled {
            why: "no machine.json",
        };
        assert_eq!(decide_tick(&not_enrolled, true, now), TickAction::Undrain);
        assert_eq!(
            decide_tick(&not_enrolled, false, now),
            TickAction::FinishedClose
        );
    }

    // ── Hazard 1: the wall-clock guard ───────────────────────────────────

    const TOL: Duration = CLOCK_SKEW_TOLERANCE;

    #[test]
    fn a_forward_wall_clock_step_quarantines_wind_down_for_a_grace_period() {
        let grace = Duration::from_secs(600);
        let mut guard = ClockJumpGuard::new();
        let t0 = Instant::now();
        // First tick establishes the reference.
        assert_eq!(
            guard.check(t0, 1_000_000, grace, TOL),
            ClockVerdict::Trustworthy
        );
        // A normal tick: both clocks advanced 30 s.
        assert_eq!(
            guard.check(t0 + TICK, 1_030_000, grace, TOL),
            ClockVerdict::Trustworthy
        );
        // An hour of wall clock across one 30 s tick — an NTP step or a resume.
        let jumped = guard.check(t0 + TICK * 2, 1_030_000 + 30_000 + 3_600_000, grace, TOL);
        assert_eq!(jumped, ClockVerdict::Jumped { skew_ms: 3_600_000 });
        // ...and the next ordinary tick is still refused.
        assert_eq!(
            guard.check(t0 + TICK * 3, 1_030_000 + 60_000 + 3_600_000, grace, TOL),
            ClockVerdict::Quarantined
        );
        // Past the quarantine it recovers.
        assert_eq!(
            guard.check(
                t0 + TICK * 2 + grace + TICK,
                1_030_000 + 30_000 + 3_600_000 + grace.as_millis() as i64 + 30_000,
                grace,
                TOL
            ),
            ClockVerdict::Trustworthy
        );
    }

    #[test]
    fn a_backward_wall_clock_step_is_refused_too() {
        let grace = Duration::from_secs(600);
        let mut guard = ClockJumpGuard::new();
        let t0 = Instant::now();
        guard.check(t0, 1_000_000, grace, TOL);
        assert_eq!(
            guard.check(t0 + TICK, 1_000_000 + 30_000 - 600_000, grace, TOL),
            ClockVerdict::Jumped { skew_ms: -600_000 }
        );
    }

    #[test]
    fn a_late_tick_is_not_a_clock_jump() {
        // Lateness moves BOTH clocks, so the skew stays ~0 however late the
        // tick is. Without this the executor would quarantine itself on any
        // loaded box.
        let grace = Duration::from_secs(600);
        let mut guard = ClockJumpGuard::new();
        let t0 = Instant::now();
        guard.check(t0, 1_000_000, grace, TOL);
        assert_eq!(
            guard.check(
                t0 + Duration::from_secs(900),
                1_000_000 + 900_000 + 200,
                grace,
                TOL
            ),
            ClockVerdict::Trustworthy
        );
    }

    /// The tolerance boundary is exclusive on `>`, so a skew EQUAL to it still
    /// passes and one millisecond more does not. Exercised at a value other
    /// than the shipped constant, which is only possible because the parameter
    /// exists.
    #[test]
    fn the_skew_tolerance_boundary_is_exact() {
        let grace = Duration::from_secs(600);
        let tol = Duration::from_millis(1_000);
        let t0 = Instant::now();

        let mut at = ClockJumpGuard::new();
        at.check(t0, 0, grace, tol);
        assert_eq!(
            at.check(t0 + TICK, 30_000 + 1_000, grace, tol),
            ClockVerdict::Trustworthy
        );

        let mut over = ClockJumpGuard::new();
        over.check(t0, 0, grace, tol);
        assert_eq!(
            over.check(t0 + TICK, 30_000 + 1_001, grace, tol),
            ClockVerdict::Jumped { skew_ms: 1_001 }
        );
    }

    /// Review item 5: `peek` answers what `check` would, and moves nothing.
    #[test]
    fn peek_reports_a_jump_and_a_quarantine_without_mutating_the_guard() {
        let grace = Duration::from_secs(600);
        let t0 = Instant::now();
        let mut guard = ClockJumpGuard::new();
        assert_eq!(
            guard.peek(t0, 0, TOL),
            ClockVerdict::Trustworthy,
            "no reference yet"
        );
        guard.check(t0, 0, grace, TOL);
        // A step the tick has not seen yet: peek refuses...
        assert_eq!(
            guard.peek(t0 + TICK, 30_000 + 60_000, TOL),
            ClockVerdict::Jumped { skew_ms: 60_000 }
        );
        // ...without arming a quarantine or moving the reference.
        assert_eq!(guard.quarantine_until, None);
        assert_eq!(guard.last, Some((t0, 0)));
        assert_eq!(
            guard.peek(t0 + TICK, 30_000, TOL),
            ClockVerdict::Trustworthy
        );
        // Under a quarantine `check` armed, peek reports it and does not clear it.
        guard.check(t0 + TICK, 30_000 + 60_000, grace, TOL);
        assert_eq!(
            guard.peek(t0 + TICK * 2, 60_000 + 60_000, TOL),
            ClockVerdict::Quarantined
        );
        assert!(guard.quarantine_until.is_some());
    }

    /// A live quarantine must survive a supervised respawn, which is exactly
    /// what holding the guard in the loop's own state would have lost.
    #[test]
    fn the_clock_guard_is_process_lifetime_not_per_run() {
        // Two `check_clock` calls through the shared guard establish a
        // reference the second call can be judged against — an accessor over a
        // per-run value could not do that at all.
        let grace = Duration::from_secs(600);
        assert!(check_clock(grace).trustworthy());
        assert!(
            clock_guard().lock().unwrap().last.is_some(),
            "the shared guard did not retain its reference"
        );
        // The loop's own state must not carry one.
        let state = ExecutorState::default();
        assert!(!state.was_drained);
        assert!(!state.inherited_checked);
    }

    // ── The persisted stopped-by-drain set ───────────────────────────────

    #[test]
    fn the_stopped_by_drain_set_round_trips_and_an_unreadable_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wind-down-stopped-stewards.json");
        assert!(StoppedByDrain::load(&path).is_empty(), "absent file");

        let mut set = StoppedByDrain::load(&path);
        assert!(set.insert("merge-train"));
        assert!(!set.insert("merge-train"), "idempotent per kind");
        assert!(set.insert("cleanup"));
        set.save(&path);

        let reloaded = StoppedByDrain::load(&path);
        assert_eq!(
            reloaded.kinds().collect::<Vec<_>>(),
            vec!["cleanup", "merge-train"]
        );

        std::fs::write(&path, b"not json").unwrap();
        assert!(
            StoppedByDrain::load(&path).is_empty(),
            "an unparseable file is an empty set, never an error"
        );
    }

    /// A runner restarted mid-drain has `was_drained: false` in memory, but the
    /// persisted set still names what it owes — and that is what
    /// [`tick_once`] folds into `owes_undrain`, so the stewards come back.
    #[test]
    fn a_non_empty_persisted_set_is_itself_an_owed_undrain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wind-down-stopped-stewards.json");
        let mut set = StoppedByDrain::default();
        set.insert("merge-train");
        set.save(&path);

        // What a freshly started process sees: nothing in memory...
        let in_memory = false;
        // ...and the durable half.
        let owes = in_memory || !StoppedByDrain::load(&path).is_empty();
        assert!(owes);
        assert_eq!(
            decide_tick(&CoordDrainState::Clear, owes, Utc::now()),
            TickAction::Undrain
        );
    }

    /// S-2: a kind leaves the set ONE AT A TIME, after its own restart settled.
    /// The all-or-nothing `drain_all` this replaced lost every kind to a crash
    /// between the save and the restarts, and lost a deferred one permanently.
    #[test]
    fn a_kind_leaves_the_set_one_at_a_time() {
        let mut set = StoppedByDrain::default();
        set.insert("dev-ops");
        set.insert("merge-train");
        assert!(set.remove("dev-ops"));
        assert!(!set.remove("dev-ops"), "removing twice is a no-op");
        assert_eq!(set.kinds().collect::<Vec<_>>(), vec!["merge-train"]);
        assert!(!set.is_empty(), "the undeferred kind is still owed");
        assert!(set.remove("merge-train"));
        assert!(set.is_empty());
    }

    // ── S-4: the two pure halves of a pass, tested directly ─────────────
    //
    // Invariants 2 and 3 below are Phase-1 properties re-asserted at the seam:
    // no mutation confined to THIS module can make either fail. These are the
    // ones this module owns, and each of them fails on a mutation that would
    // otherwise close a session it must not.

    fn candidate_proc(
        pid: u32,
        session_id: Option<&str>,
        verdict: Option<&str>,
        nested: bool,
    ) -> LiveClaudeProcess {
        LiveClaudeProcess {
            pid,
            parent_pid: None,
            image: Some("claude".to_string()),
            age_s: Some(60),
            cwd: None,
            has_live_children: Some(false),
            nested_under_claude: nested,
            session_id: session_id.map(str::to_string),
            session_status: Some("finished".to_string()),
            session_status_since: None,
            blocks_restart: false,
            wind_down: verdict.map(|eligibility| wind_down::WindDownView {
                eligibility: match eligibility {
                    "eligible" => "eligible",
                    "not_yet" => "not_yet",
                    "ineligible" => "ineligible",
                    _ => "unknown",
                },
                since: None,
                until: None,
                reason: None,
                idle_evidence: None,
                screen_vetoes_exit: false,
                kind: SessionKind::Terminal,
                custody: None,
                obligations: None,
                close_guard: None,
                finished_at_ms: None,
            }),
            stray_wait_shells: 0,
        }
    }

    fn observed_with(pairs: &[(&str, &str)]) -> wind_down_observer::ObservedInputs {
        wind_down_observer::ObservedInputs {
            terminal_by_session: pairs
                .iter()
                .map(|(s, t)| (s.to_string(), t.to_string()))
                .collect(),
            looping_registry_resolved: true,
            ..Default::default()
        }
    }

    /// Only an `Eligible` verdict is a candidate — the mutation that deletes
    /// the filter, and the one that weakens it to "has a verdict at all", both
    /// close sessions the grace period is still protecting.
    #[test]
    fn only_an_eligible_verdict_is_a_candidate() {
        let observed = observed_with(&[
            ("s-ok", "t1"),
            ("s-not-yet", "t2"),
            ("s-inel", "t3"),
            ("s-unk", "t4"),
        ]);
        let processes = vec![
            candidate_proc(1, Some("s-ok"), Some("eligible"), false),
            candidate_proc(2, Some("s-not-yet"), Some("not_yet"), false),
            candidate_proc(3, Some("s-inel"), Some("ineligible"), false),
            candidate_proc(4, Some("s-unk"), Some("unknown"), false),
        ];
        assert_eq!(
            select_candidates(&processes, &observed),
            vec![("s-ok".to_string(), "t1".to_string())]
        );
    }

    /// Panes whose screen vetoes idle can never be exited, so they must not
    /// take the close slots of the ones behind them.
    #[test]
    fn panes_whose_screen_vetoes_the_exit_take_no_close_slot() {
        let names: Vec<(String, String)> = (0..=MAX_CLOSES_PER_TICK)
            .map(|i| (format!("s{i}"), format!("t{i}")))
            .collect();
        let pairs: Vec<(&str, &str)> = names
            .iter()
            .map(|(s, t)| (s.as_str(), t.as_str()))
            .collect();
        let observed = observed_with(&pairs);
        let processes: Vec<LiveClaudeProcess> = pairs
            .iter()
            .enumerate()
            .map(|(i, (s, _))| {
                let pid = u32::try_from(i).unwrap() + 1;
                let mut proc = candidate_proc(pid, Some(s), Some("eligible"), false);
                if let Some(view) = proc.wind_down.as_mut() {
                    view.screen_vetoes_exit = i < MAX_CLOSES_PER_TICK;
                }
                proc
            })
            .collect();
        assert_eq!(
            select_candidates(&processes, &observed),
            vec![names[MAX_CLOSES_PER_TICK].clone()]
        );
    }

    /// S-A: the per-close re-check, as a property rather than a code shape.
    /// Deleting the re-check or weakening it to an index no batch reaches is
    /// what this catches — both are green across every other test.
    #[test]
    fn only_the_first_candidate_skips_the_recheck_and_every_other_fails_closed() {
        let eligible = wind_down::WindDownView {
            eligibility: "eligible",
            since: Some(1),
            until: None,
            reason: None,
            idle_evidence: None,
            screen_vetoes_exit: false,
            kind: SessionKind::Terminal,
            custody: None,
            obligations: None,
            close_guard: None,
            finished_at_ms: None,
        };
        let not_yet = wind_down::WindDownView {
            eligibility: "not_yet",
            since: Some(1),
            until: Some(2),
            reason: None,
            idle_evidence: None,
            screen_vetoes_exit: false,
            kind: SessionKind::Terminal,
            custody: None,
            obligations: None,
            close_guard: None,
            finished_at_ms: None,
        };

        // Drain arm: index 0 owes nothing — its verdict is the pass that just ran.
        assert!(!recheck_is_owed(CloseArm::Drain, 0));
        assert!(recheck_admits(CloseArm::Drain, 0, None));

        // Every later drain index owes one, and EVERY finished_close index does
        // — and NOTHING but a fresh `Eligible` admits: not a stale verdict, not
        // a missing one.
        let owing = (1..8)
            .map(|i| (CloseArm::Drain, i))
            .chain((0..8).map(|i| (CloseArm::FinishedClose, i)));
        for (arm, index) in owing {
            assert!(
                recheck_is_owed(arm, index),
                "{arm:?} index {index} must owe a re-check"
            );
            assert!(
                !recheck_admits(arm, index, None),
                "{arm:?} index {index}: a session the re-check could not find must not be closed"
            );
            assert!(
                !recheck_admits(arm, index, Some(&not_yet)),
                "{arm:?} index {index}: a session whose grace clock restarted must not be closed"
            );
            assert!(
                recheck_admits(arm, index, Some(&eligible)),
                "{arm:?} index {index}"
            );
        }
    }

    /// The mutation the reviewer named: weakening the condition to an index no
    /// batch reaches must not silently restore per-tick behaviour.
    #[test]
    fn every_index_a_batch_can_reach_owes_a_recheck_except_the_first() {
        let owed: Vec<bool> = (0..MAX_CLOSES_PER_TICK)
            .map(|i| recheck_is_owed(CloseArm::Drain, i))
            .collect();
        // Built from the constant, not written out: a hardcoded vector fails on
        // any change to `MAX_CLOSES_PER_TICK`, including a correct one, while
        // pinning nothing this does not.
        let expected: Vec<bool> = std::iter::once(false)
            .chain(std::iter::repeat(true))
            .take(MAX_CLOSES_PER_TICK)
            .collect();
        assert_eq!(
            owed, expected,
            "with MAX_CLOSES_PER_TICK = {MAX_CLOSES_PER_TICK}, exactly the first \
             candidate may skip the re-check"
        );
    }

    // ── The close batch, at its call site ──────────────────────────────────
    //
    // S3-2: the pure helpers `recheck_is_owed` / `recheck_admits` stay green if
    // the block that CALLS them is deleted outright. S4-2: so did the D6
    // steward recording, while the seam sat above it. These drive
    // [`close_batch`] with a recording double whose seam is BELOW
    // `graceful_exit`, so the wiring — the order, the skips, and the two
    // records — is what is asserted.

    /// A [`CloseEffects`] that records every call and answers from a script.
    struct RecordingEffects {
        /// `arm_still_admitted` answers by index of call: `admissions[n]`,
        /// then the last value forever.
        admissions: Vec<Admission>,
        /// What `recheck` answers, by terminal id. Absent = `None` (gone).
        verdicts: HashMap<String, wind_down::WindDownView>,
        /// What `recheck_custody` answers, by terminal id. Absent = `Clean`.
        custody: HashMap<String, CustodyVerdict>,
        /// What `recheck_obligations` answers, by terminal id. Absent = a
        /// watched body ([`watched_read`]).
        obligations: HashMap<String, ObligationsRead>,
        /// What `wind_down_one` answers, by terminal id. Absent = `Exited`
        /// with one pid — the ordinary case.
        outcomes: HashMap<String, Result<GracefulExitOutcome, String>>,
        /// Which terminals hold a steward, and of which kind.
        stewards: HashMap<String, String>,
        /// What `undelivered_messages` answers, by terminal id. Absent = none.
        messages: HashMap<String, Result<Vec<finished_close_guard::PendingMessage>, String>>,
        /// What `transcript_facts` answers, by terminal id. Absent =
        /// [`quiet_facts`], nothing after the finish.
        transcripts: HashMap<String, Result<TranscriptFacts, String>>,
        /// Every set of close-guard verdicts published, in order.
        guards: std::sync::Mutex<Vec<Vec<(String, wind_down::CloseGuardView)>>>,
        /// Whether `publish_close_guards` keeps what it is handed: the
        /// `publish_guards` switch [`LiveCloseEffects`] carries. `true` unless
        /// a [`FakeWorld`] batch is run with `publish_guards` false.
        publish_guards: std::sync::atomic::AtomicBool,
        /// What every `wind_down_one` was handed: the arm, the terminal, and
        /// the `(session, terminal)` the close guard token was judged for.
        tokens: std::sync::Mutex<Vec<SeenToken>>,
        calls: std::sync::Mutex<Vec<String>>,
        admission_calls: std::sync::atomic::AtomicUsize,
    }

    /// One `wind_down_one` call: the arm, the terminal id, and the token's ids.
    type SeenToken = (CloseArm, String, Option<(String, String)>);

    /// The ids a guard token was judged for.
    fn token_ids(guard: &Option<GuardClose>) -> Option<(String, String)> {
        guard
            .as_ref()
            .map(|g| (g.session_id().to_string(), g.terminal_id().to_string()))
    }

    impl RecordingEffects {
        fn new() -> Self {
            Self {
                admissions: vec![Admission::Close],
                verdicts: HashMap::new(),
                custody: HashMap::new(),
                obligations: HashMap::new(),
                outcomes: HashMap::new(),
                stewards: HashMap::new(),
                messages: HashMap::new(),
                transcripts: HashMap::new(),
                guards: std::sync::Mutex::new(Vec::new()),
                publish_guards: std::sync::atomic::AtomicBool::new(true),
                tokens: std::sync::Mutex::new(Vec::new()),
                calls: std::sync::Mutex::new(Vec::new()),
                admission_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
        fn tokens(&self) -> Vec<SeenToken> {
            self.tokens.lock().unwrap().clone()
        }
        fn messages(
            mut self,
            terminal_id: &str,
            read: Result<Vec<finished_close_guard::PendingMessage>, String>,
        ) -> Self {
            self.messages.insert(terminal_id.to_string(), read);
            self
        }
        fn transcript(mut self, terminal_id: &str, read: Result<TranscriptFacts, String>) -> Self {
            self.transcripts.insert(terminal_id.to_string(), read);
            self
        }
        /// The verdict words of every published guard set, flattened.
        fn guard_words(&self) -> Vec<(String, &'static str, Option<&'static str>)> {
            self.guards
                .lock()
                .unwrap()
                .iter()
                .flatten()
                .map(|(s, v)| (s.clone(), v.verdict, v.reason))
                .collect()
        }
        fn eligible(mut self, terminal_id: &str) -> Self {
            self.verdicts
                .insert(terminal_id.to_string(), view("eligible"));
            self
        }
        fn not_yet(mut self, terminal_id: &str) -> Self {
            self.verdicts
                .insert(terminal_id.to_string(), view("not_yet"));
            self
        }
        fn drained(mut self, script: &[bool]) -> Self {
            self.admissions = script
                .iter()
                .map(|&on| {
                    if on {
                        Admission::Close
                    } else {
                        Admission::Withdrawn
                    }
                })
                .collect();
            self
        }
        fn admissions(mut self, script: &[Admission]) -> Self {
            self.admissions = script.to_vec();
            self
        }
        fn custody(mut self, terminal_id: &str, verdict: CustodyVerdict) -> Self {
            self.custody.insert(terminal_id.to_string(), verdict);
            self
        }
        fn obligations(mut self, terminal_id: &str, read: ObligationsRead) -> Self {
            self.obligations.insert(terminal_id.to_string(), read);
            self
        }
        fn steward(mut self, terminal_id: &str, kind: &str) -> Self {
            self.stewards
                .insert(terminal_id.to_string(), kind.to_string());
            self
        }
        fn outcome(mut self, terminal_id: &str, outcome: GracefulExitOutcome) -> Self {
            self.outcomes.insert(terminal_id.to_string(), Ok(outcome));
            self
        }
        fn exit_fails(mut self, terminal_id: &str) -> Self {
            self.outcomes
                .insert(terminal_id.to_string(), Err("no such pane".to_string()));
            self
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn log(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }

    /// coord's finish stamp in every double's re-check view.
    const FINISHED_AT_MS: i64 = 1_000;

    fn view(eligibility: &'static str) -> wind_down::WindDownView {
        wind_down::WindDownView {
            eligibility,
            since: Some(1),
            until: None,
            reason: None,
            idle_evidence: None,
            screen_vetoes_exit: false,
            kind: SessionKind::Terminal,
            custody: None,
            obligations: None,
            close_guard: None,
            finished_at_ms: Some(FINISHED_AT_MS),
        }
    }

    /// A transcript with nothing after [`FINISHED_AT_MS`]: prompted and its
    /// turn opened at -60 000, answered at 500, the whole file read.
    fn quiet_facts() -> TranscriptFacts {
        TranscriptFacts {
            last_prompt_ms: Some(-60_000),
            last_turn_open_ms: Some(-60_000),
            last_asst_ms: Some(500),
            window_floor_ms: Some(-60_000),
            whole_file: true,
        }
    }

    /// Recorded before the exit, handed to the exit exactly as recorded, ended
    /// after it, and only when `claude` left.
    #[tokio::test]
    async fn strays_are_recorded_before_the_exit_and_ended_only_after_claude_left() {
        let run = |outcome: Result<GracefulExitOutcome, String>| async move {
            let order = std::cell::RefCell::new(Vec::new());
            let lines = std::cell::RefCell::new(Vec::new());
            let handed = std::cell::RefCell::new(None);
            let result = exit_ending_strays(
                async {
                    order.borrow_mut().push("record");
                    vec![7u32, 9]
                },
                |strays: &Vec<u32>| {
                    order.borrow_mut().push("exit");
                    *handed.borrow_mut() = Some(strays.clone());
                    async { outcome }
                },
                |strays: Vec<u32>| {
                    order.borrow_mut().push("end");
                    async move { vec![format!("ended {strays:?}")] }
                },
                |line| lines.borrow_mut().push(line.to_string()),
            )
            .await;
            (
                result.is_ok(),
                order.into_inner(),
                handed.into_inner(),
                lines.into_inner(),
            )
        };
        assert_eq!(
            run(Ok(exited())).await,
            (
                true,
                vec!["record", "exit", "end"],
                Some(vec![7, 9]),
                vec!["ended [7, 9]".to_string()]
            )
        );
        // `claude` is still there: every shell under it is still its own.
        let stuck = GracefulExitOutcome::ExitStuck {
            waited_ms: 10,
            claude_pids: vec![42],
            last_probe_unreadable: false,
        };
        assert_eq!(
            run(Ok(stuck)).await,
            (true, vec!["record", "exit"], Some(vec![7, 9]), vec![])
        );
        assert_eq!(
            run(Err("no such pane".to_string())).await,
            (false, vec!["record", "exit"], Some(vec![7, 9]), vec![])
        );
    }

    /// D4 and D3: strays are recorded and presented ONLY for `finished_close`,
    /// and only while a served clause admits strays
    /// (`STRAY_EXEMPTION_ADMITTED`, which is false). Presenting a close
    /// authority is a different constant and does not turn it on, so no arm
    /// records anything and every exit presents no stray exemption.
    #[test]
    fn only_an_authorized_finished_close_records_or_presents_strays() {
        let stray = crate::session::stray_wait::RecordedStray {
            pid: 7,
            start: 1,
            argv: vec!["bash".to_string()],
            class: "a".to_string(),
        };
        assert!(
            !records_strays(CloseArm::Drain),
            "the drain arm never records"
        );
        assert!(
            !STRAY_EXEMPTION_ADMITTED,
            "served finished-criteria condition 2 (coord question 9b74628d) has not admitted strays"
        );
        assert!(
            WIND_DOWN_PRESENTS_CLOSE_AUTHORITY,
            "the finished_close arm presents a close authority"
        );
        assert_eq!(
            records_strays(CloseArm::FinishedClose),
            STRAY_EXEMPTION_ADMITTED,
            "finished_close records exactly when a served clause admits strays, whether or not \
             the exit presents an authority"
        );
        assert!(!records_strays(CloseArm::FinishedClose));
        assert!(stray_exemptions(false, std::slice::from_ref(&stray)).is_empty());
        assert_eq!(
            stray_exemptions(true, std::slice::from_ref(&stray)),
            ChildExemptions::from_strays(vec![stray.clone()])
        );

        // A pass that DID discount strays: this session's pane (pid 10) holds
        // two, another session's pane (pid 20) one, and a pane of this session
        // with none (pid 30) is not walked.
        let mut mine = candidate_proc(10, Some("s1"), Some("eligible"), false);
        mine.stray_wait_shells = 2;
        let mut theirs = candidate_proc(20, Some("s2"), Some("eligible"), false);
        theirs.stray_wait_shells = 1;
        let quiet = candidate_proc(30, Some("s1"), Some("eligible"), false);
        let hosted = vec![mine, theirs, quiet];

        // Production: the drain arm never walks, and neither does
        // finished_close while no served clause admits strays — although its
        // exit now presents a close authority.
        assert!(stray_claudes(CloseArm::Drain, &hosted, "s1").is_empty());
        assert!(
            stray_claudes(CloseArm::FinishedClose, &hosted, "s1").is_empty(),
            "while strays are not admitted, finished_close records nothing"
        );

        // As it will be once a served clause admits strays: finished_close walks
        // exactly this session's stray-holding pane; the drain arm still never.
        assert!(!records_strays_when(CloseArm::Drain, true));
        assert!(!records_strays_when(CloseArm::FinishedClose, false));
        assert!(records_strays_when(CloseArm::FinishedClose, true));
        assert_eq!(
            stray_claudes_when(
                records_strays_when(CloseArm::FinishedClose, true),
                &hosted,
                "s1"
            ),
            vec![10]
        );
        assert!(
            stray_claudes_when(records_strays_when(CloseArm::Drain, true), &hosted, "s1")
                .is_empty()
        );

        // The live impl uses exactly these: the walk and the exemptions.
        let executor = executable_lines(include_str!("wind_down_executor.rs"));
        assert!(
            executor.contains("let presents_strays = records_strays(arm);")
                && executor.contains(
                    "let claudes = stray_claudes(arm, &self.pass.report.terminal_hosted, session_id);"
                )
                && executor.contains("record_strays(claudes)")
                && executor.contains("stray_exemptions(presents_strays, recorded)"),
            "LiveCloseEffects::wind_down_one no longer gates the stray walk on records_strays"
        );
    }

    /// Phase 2b: ONLY the `finished_close` arm's close asks the child gate to
    /// leave out a proven shim, whatever strays it also presents; the drain arm
    /// presents nothing, so every child counts for it.
    #[test]
    fn only_the_finished_close_arm_presents_the_shim_exemption() {
        let drain = arm_exemptions(CloseArm::Drain, ChildExemptions::none());
        assert!(drain.is_empty(), "the drain arm presents no exemption");
        let finished = arm_exemptions(CloseArm::FinishedClose, ChildExemptions::none());
        assert_eq!(finished, ChildExemptions::none().with_shim_or_pump());
        assert!(!finished.is_empty());
        // Beside strays, and never twice.
        let stray = crate::session::stray_wait::RecordedStray {
            pid: 7,
            start: 1,
            argv: vec!["bash".to_string()],
            class: "a".to_string(),
        };
        let both = arm_exemptions(
            CloseArm::FinishedClose,
            ChildExemptions::from_strays(vec![stray.clone()]),
        );
        assert_eq!(
            both,
            ChildExemptions::from_strays(vec![stray.clone()]).with_shim_or_pump()
        );
        assert_eq!(both.clone().with_shim_or_pump(), both);
        assert_eq!(
            arm_exemptions(
                CloseArm::Drain,
                ChildExemptions::from_strays(vec![stray.clone()])
            ),
            ChildExemptions::from_strays(vec![stray])
        );
        // The live impl and the one graceful_exit call pass it through.
        let executor = executable_lines(include_str!("wind_down_executor.rs"));
        assert!(
            executor.contains("arm_exemptions(arm, stray_exemptions(presents_strays, recorded))"),
            "LiveCloseEffects::wind_down_one no longer builds its policy through arm_exemptions"
        );
    }

    /// D4's tripwire: the module's ONE `graceful_exit(` call presents an
    /// authority exactly when [`WIND_DOWN_PRESENTS_CLOSE_AUTHORITY`] says so,
    /// and the authority is `guard.map(CloseAuthority::for_finished_close)`:
    /// minted from the close guard's token, once, at that call. Handing
    /// `wind_down_exit` an authority any other way without changing the
    /// constant, or flipping it without handing one, is red; so is a second
    /// mint anywhere in the module's executable lines.
    #[test]
    fn the_one_graceful_exit_call_passes_the_guard_minted_authority_exactly_when_one_is_presented()
    {
        let executor = executable_lines(include_str!("wind_down_executor.rs"));
        let calls: Vec<&str> = executor.split(".graceful_exit(").skip(1).collect();
        assert_eq!(calls.len(), 1, "exactly one graceful_exit call");
        // The call's arguments, up to its closing parenthesis.
        let mut depth = 1usize;
        let mut end = None;
        for (i, c) in calls[0].char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let args: Vec<String> = calls[0]
            .get(..end.expect("the call closes"))
            .expect("a char boundary")
            .split(',')
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
            .collect();
        assert_eq!(
            args.len(),
            4,
            "graceful_exit(id, deadline, authority, exemptions): {args:?}"
        );
        assert_eq!(
            args[2] == "guard.map(CloseAuthority::for_finished_close)",
            WIND_DOWN_PRESENTS_CLOSE_AUTHORITY,
            "the authority argument is `{}` while WIND_DOWN_PRESENTS_CLOSE_AUTHORITY is {}",
            args[2],
            WIND_DOWN_PRESENTS_CLOSE_AUTHORITY
        );
        assert!(
            args[2] == "None" || args[2] == "guard.map(CloseAuthority::for_finished_close)",
            "the authority argument may only be `None` or the guard-minted one: {}",
            args[2]
        );
        assert_eq!(
            executor
                .matches("CloseAuthority::for_finished_close")
                .count(),
            1,
            "the executor mints a close authority exactly once, at its one graceful_exit call"
        );
        // The token, not the authority, is what flows through the batch driver and
        // the trait: the type is named nowhere in either, and the drain arm's
        // branch of `close_batch` hands `wind_down_one` no token.
        for (name, body) in [
            (
                "close_batch",
                fn_body(&executor, "pub(crate) async fn close_batch<"),
            ),
            (
                "CloseEffects",
                fn_body(&executor, "pub(crate) trait CloseEffects {"),
            ),
        ] {
            assert!(
                !body.contains("CloseAuthority"),
                "{name} names CloseAuthority — only the token may flow through it"
            );
        }
        let batch = fn_body(&executor, "pub(crate) async fn close_batch<");
        assert!(
            batch.contains("(None, None)")
                && batch.contains("GuardVerdict::Close(token) => (custody, Some(token))"),
            "close_batch no longer keeps the token only on the guard's Close arm and passes none \
             on the drain arm"
        );
    }

    /// The text of the item that opens with `head`, up to the next line that
    /// starts a top-level item (a line that begins in column 0 with `}`).
    fn fn_body<'a>(executable: &'a str, head: &str) -> &'a str {
        let start = executable
            .find(head)
            .unwrap_or_else(|| panic!("`{head}` is gone from the executor"));
        // `str::get` rather than indexing: both offsets come from `find`, so
        // they sit on char boundaries, but `clippy::string_slice` is denied.
        let rest = executable
            .get(start..)
            .expect("`find` returns a char boundary");
        let end = rest.find("\n}\n").map_or(rest.len(), |i| i + 3);
        rest.get(..end).expect("`find` returns a char boundary")
    }

    fn exited() -> GracefulExitOutcome {
        GracefulExitOutcome::Exited {
            waited_ms: 10,
            claude_pids: vec![42],
        }
    }

    /// An attempted close whose exit reached `Exited`, so the batch recorded
    /// `closed` for it: what every close through [`RecordingEffects`] comes to
    /// unless a test scripts another outcome.
    const ATTEMPTED_CLOSED: CandidateOutcome = CandidateOutcome::Attempted {
        recorded: Some(WIND_DOWN_CLOSED),
    };

    #[async_trait::async_trait]
    impl CloseEffects for RecordingEffects {
        fn arm_still_admitted(&self, arm: CloseArm) -> Admission {
            self.log(format!("admitted?:{}", arm.word()));
            let n = self
                .admission_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            *self
                .admissions
                .get(n)
                .unwrap_or(self.admissions.last().unwrap())
        }
        async fn recheck_custody(&self, _session_id: &str, terminal_id: &str) -> CustodyJudged {
            self.log(format!("custody:{terminal_id}"));
            self.custody
                .get(terminal_id)
                .cloned()
                .unwrap_or(CustodyVerdict::Clean)
                .into()
        }
        async fn recheck_obligations(&self, session_id: &str) -> ObligationsRead {
            // Keyed by terminal id in the script, and `s-<t>` is the session id
            // of terminal `<t>` everywhere this double is used.
            let terminal_id = session_id.strip_prefix("s-").unwrap_or(session_id);
            self.log(format!("obligations:{terminal_id}"));
            self.obligations
                .get(terminal_id)
                .cloned()
                .unwrap_or_else(watched_read)
        }
        async fn undelivered_messages(
            &self,
            session_id: &str,
        ) -> Result<Vec<finished_close_guard::PendingMessage>, String> {
            let terminal_id = session_id.strip_prefix("s-").unwrap_or(session_id);
            self.log(format!("messages:{terminal_id}"));
            self.messages
                .get(terminal_id)
                .cloned()
                .unwrap_or_else(|| Ok(Vec::new()))
        }
        async fn transcript_facts(
            &self,
            session_id: &str,
            finished_at_ms: Option<i64>,
        ) -> Result<TranscriptFacts, String> {
            let terminal_id = session_id.strip_prefix("s-").unwrap_or(session_id);
            assert_eq!(
                finished_at_ms,
                Some(FINISHED_AT_MS),
                "the stamp is the per-close re-check's"
            );
            self.log(format!("transcript:{terminal_id}"));
            self.transcripts
                .get(terminal_id)
                .cloned()
                .unwrap_or_else(|| Ok(quiet_facts()))
        }
        fn publish_close_guards(&self, views: &[(String, wind_down::CloseGuardView)]) {
            if self
                .publish_guards
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                self.guards.lock().unwrap().push(views.to_vec());
            }
        }
        fn would_close(
            &self,
            _session_id: &str,
            terminal_id: &str,
            custody: Option<&CustodyVerdict>,
        ) {
            self.log(format!(
                "would_close:{terminal_id}:{}",
                custody.map_or("-", CustodyVerdict::as_str)
            ));
        }
        async fn recheck(
            &self,
            _session_id: &str,
            terminal_id: &str,
        ) -> Option<wind_down::WindDownView> {
            self.log(format!("recheck:{terminal_id}"));
            self.verdicts.get(terminal_id).cloned()
        }
        async fn wind_down_one(
            &self,
            arm: CloseArm,
            _session_id: &str,
            terminal_id: &str,
            guard: Option<GuardClose>,
        ) -> Result<GracefulExitOutcome, String> {
            self.log(format!("exit:{terminal_id}"));
            self.tokens
                .lock()
                .unwrap()
                .push((arm, terminal_id.to_string(), token_ids(&guard)));
            match self.outcomes.get(terminal_id) {
                Some(Ok(outcome)) => Ok(outcome.clone()),
                Some(Err(e)) => Err(e.clone()),
                None => Ok(exited()),
            }
        }
        fn session_kind(&self, terminal_id: &str) -> SessionKind {
            if self.stewards.contains_key(terminal_id) {
                SessionKind::Steward
            } else {
                SessionKind::Terminal
            }
        }
        fn steward_kind(&self, terminal_id: &str) -> Option<String> {
            self.stewards.get(terminal_id).cloned()
        }
        fn record_outcome(
            &self,
            arm: CloseArm,
            session_id: &str,
            outcome: &GracefulExitOutcome,
        ) -> Option<&'static str> {
            self.log(format!("record_outcome:{session_id}:{}", arm.word()));
            outcome_word(outcome)
        }
        fn record_claude_seen(&self, terminal_id: &str) {
            self.log(format!("claude_seen:{terminal_id}"));
        }
        async fn record_stopped_by_drain(&self, kind: &str) {
            self.log(format!("stopped_by_drain:{kind}"));
        }
    }

    fn batch(ids: &[&str]) -> Vec<(String, String)> {
        ids.iter()
            .map(|t| (format!("s-{t}"), (*t).to_string()))
            .collect()
    }

    /// B1 AT THE CALL SITE. The first candidate is closed on the pass's own
    /// verdict; every later one is re-observed FIRST, and the close happens
    /// only if that answer admits it.
    ///
    /// Deleting the re-check block from [`close_batch`] fails here on the call
    /// ORDER, which no pure-helper test can see.
    #[tokio::test]
    async fn the_first_candidate_is_closed_unrechecked_and_the_rest_are_rechecked_first() {
        let effects = RecordingEffects::new().eligible("t2").eligible("t3");
        let outcomes = close_batch(CloseArm::Drain, batch(&["t1", "t2", "t3"]), &effects).await;

        let order: Vec<String> = effects
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("recheck:") || c.starts_with("exit:"))
            .collect();
        assert_eq!(
            order,
            vec![
                // No `recheck:t1` — index 0 is exempt, and only index 0.
                "exit:t1",
                "recheck:t2",
                "exit:t2",
                "recheck:t3",
                "exit:t3",
            ],
            "every candidate after the first must be re-observed BEFORE it is closed"
        );
        assert_eq!(outcomes, vec![ATTEMPTED_CLOSED; 3]);
    }

    /// The scenario B1 exists for: the operator came back to D while A was
    /// being closed. A re-check that answers `NotYet` must skip the close and
    /// keep going — not close it, and not abandon the batch.
    #[tokio::test]
    async fn a_candidate_whose_grace_clock_restarted_is_skipped_not_closed() {
        let effects = RecordingEffects::new().not_yet("t2").eligible("t3");
        let outcomes = close_batch(CloseArm::Drain, batch(&["t1", "t2", "t3"]), &effects).await;

        assert!(
            !effects.calls().contains(&"exit:t2".to_string()),
            "t2 was re-observed and must NOT have been closed"
        );
        assert_eq!(
            outcomes,
            vec![
                ATTEMPTED_CLOSED,
                CandidateOutcome::NoLongerEligible,
                ATTEMPTED_CLOSED
            ]
        );
    }

    /// FAIL CLOSED. A re-check that cannot find the session answers `None`, and
    /// `None` must never be read as "nothing changed".
    #[tokio::test]
    async fn a_candidate_the_recheck_cannot_find_is_not_closed() {
        let effects = RecordingEffects::new();
        let outcomes = close_batch(CloseArm::Drain, batch(&["t1", "t2"]), &effects).await;

        assert!(!effects.calls().contains(&"exit:t2".to_string()));
        assert_eq!(
            outcomes,
            vec![ATTEMPTED_CLOSED, CandidateOutcome::NoLongerEligible]
        );
    }

    /// "Only while `Drained`" is a per-CLOSE property, not a per-tick one: a
    /// batch can run for minutes. The drain lifting mid-batch abandons every
    /// remaining candidate.
    #[tokio::test]
    async fn the_drain_lifting_mid_batch_stops_the_pass() {
        let effects = RecordingEffects::new()
            .drained(&[true, false])
            .eligible("t2")
            .eligible("t3");
        let outcomes = close_batch(CloseArm::Drain, batch(&["t1", "t2", "t3"]), &effects).await;

        assert!(
            !effects.calls().iter().any(|c| c.ends_with(":t2")),
            "t2 must not even be re-observed once the drain has lifted"
        );
        assert_eq!(
            outcomes,
            vec![ATTEMPTED_CLOSED, CandidateOutcome::ArmWithdrawn]
        );
    }

    /// S5 (thundering herd): the per-tick budget is applied by the batch, so a
    /// census with fifty eligible sessions closes four and leaves the rest to
    /// the next tick.
    #[tokio::test]
    async fn the_batch_never_exceeds_the_per_tick_budget() {
        let ids: Vec<String> = (0..12).map(|i| format!("t{i}")).collect();
        let mut effects = RecordingEffects::new();
        for id in &ids {
            effects = effects.eligible(id);
        }
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let outcomes = close_batch(CloseArm::Drain, batch(&refs), &effects).await;

        assert_eq!(outcomes.len(), MAX_CLOSES_PER_TICK);
        assert_eq!(
            effects
                .calls()
                .iter()
                .filter(|c| c.starts_with("exit:"))
                .count(),
            MAX_CLOSES_PER_TICK
        );
    }

    /// S4-2: D6, at the call site. A steward whose `claude` left is recorded as
    /// owed a restart — and a plain terminal session is NOT.
    ///
    /// The seam used to sit above this, so deleting the whole
    /// `if kind == Steward && claude_left(..)` block left every batch test
    /// green. It does not now.
    #[tokio::test]
    async fn a_steward_whose_claude_left_is_recorded_as_owed_a_restart() {
        let effects = RecordingEffects::new()
            .steward("t1", "merge-train")
            .eligible("t2");
        close_batch(CloseArm::Drain, batch(&["t1", "t2"]), &effects).await;

        let calls = effects.calls();
        assert!(
            calls.contains(&"stopped_by_drain:merge-train".to_string()),
            "the steward kind must be owed a restart on undrain: {calls:?}"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.starts_with("stopped_by_drain:"))
                .count(),
            1,
            "t2 is an ordinary terminal session and owes nothing: {calls:?}"
        );
    }

    /// D6's predicate is "`claude` left", not "the tab closed". A refused close
    /// is reached only AFTER `claude` is gone, so it owes the restart too —
    /// recording only `Exited` is what left those stewards down.
    #[tokio::test]
    async fn a_steward_whose_close_was_refused_still_owes_a_restart() {
        let effects = RecordingEffects::new().steward("t1", "dev-ops").outcome(
            "t1",
            GracefulExitOutcome::CloseRefused {
                waited_ms: 10,
                claude_pids: vec![7],
                reason: "pane not provably clear".to_string(),
            },
        );
        close_batch(CloseArm::Drain, batch(&["t1"]), &effects).await;

        assert!(effects
            .calls()
            .contains(&"stopped_by_drain:dev-ops".to_string()));
    }

    /// B4-1 AT THE CALL SITE. The latch the steward registry depends on is
    /// written by THIS executor, from evidence the exit already gathered — not
    /// by an HTTP probe an unattended runner never receives.
    ///
    /// This is the test that fails if the `record_claude_seen` call is deleted,
    /// and the scenario it stands for is the whole plan's: a drained runner
    /// nobody is watching.
    #[tokio::test]
    async fn an_exit_that_saw_a_claude_latches_it_on_the_steward_registry() {
        let effects = RecordingEffects::new().steward("t1", "merge-train");
        close_batch(CloseArm::Drain, batch(&["t1"]), &effects).await;

        assert!(
            effects.calls().contains(&"claude_seen:t1".to_string()),
            "a graceful exit carrying claude_pids is proof the pane was occupied"
        );
    }

    /// ...and an exit that saw NOTHING must not latch it. `NoLiveClaude` is
    /// "looked, found none"; latching on it would mark a pane occupied that
    /// never was, which is how a pane that is merely starting gets reaped.
    #[tokio::test]
    async fn an_exit_that_saw_no_claude_latches_nothing() {
        let effects = RecordingEffects::new()
            .steward("t1", "merge-train")
            .outcome("t1", GracefulExitOutcome::NoLiveClaude);
        close_batch(CloseArm::Drain, batch(&["t1"]), &effects).await;

        let calls = effects.calls();
        assert!(
            !calls.iter().any(|c| c.starts_with("claude_seen:")),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.starts_with("stopped_by_drain:")),
            "and nothing left, so nothing is owed: {calls:?}"
        );
    }

    /// S4-3: an exit that could not START is not an attempt at anything. The
    /// enum used to call this `Closed`.
    #[tokio::test]
    async fn an_exit_that_could_not_start_is_not_reported_as_attempted() {
        let effects = RecordingEffects::new().exit_fails("t1").eligible("t2");
        let outcomes = close_batch(CloseArm::Drain, batch(&["t1", "t2"]), &effects).await;

        assert_eq!(
            outcomes,
            vec![CandidateOutcome::ExitNotStarted, ATTEMPTED_CLOSED]
        );
        let calls = effects.calls();
        assert!(
            !calls.iter().any(|c| c.starts_with("record_outcome:s-t1")),
            "nothing happened to that session, so nothing is stamped on it: {calls:?}"
        );
        assert!(
            !calls.contains(&"claude_seen:t1".to_string()),
            "an exit that never started gathered no evidence to latch: {calls:?}"
        );
        // Scoped to t1 deliberately: t2's exit DID run and DID see a claude, so
        // it latches. An `any(starts_with("claude_seen:"))` here would be
        // asserting that the batch stops after a failed exit, which is a
        // different (and wrong) claim.
        assert!(calls.contains(&"claude_seen:t2".to_string()));
    }

    // ── R0a: neither arm closes a live session without a close authority ──

    /// A [`CloseEffects`] that admits everything and scripts every read, but
    /// whose EXIT is the production [`wind_down_exit`], run against a real
    /// `TerminalManager`. Through it, a test enters an arm's own batch driver
    /// ([`close_batch`]) and reaches the real primitive.
    ///
    /// Every close-guard input answers `ok` unless a test sets it, so a
    /// `finished_close` candidate reaches a guard `Close` by default.
    struct ManagerEffects {
        manager: Arc<TerminalManager>,
        recorded: std::sync::Mutex<Vec<(CloseArm, String, Option<&'static str>)>>,
        outcomes: std::sync::Mutex<Vec<GracefulExitOutcome>>,
        claude_seen: std::sync::Mutex<Vec<String>>,
        /// The `(session, terminal)` ids of the guard token each
        /// `wind_down_one` was handed (`None`: it was handed no token).
        tokens: std::sync::Mutex<Vec<Option<(String, String)>>>,
        /// The guard's inputs, as the re-checks answer them.
        view: Option<wind_down::WindDownView>,
        custody: CustodyVerdict,
        obligations: ObligationsRead,
        messages: Result<Vec<finished_close_guard::PendingMessage>, String>,
        transcript: Result<TranscriptFacts, String>,
        /// The strays the close recorded, handed to the exit's child gate.
        strays: Vec<crate::session::stray_wait::RecordedStray>,
    }

    impl ManagerEffects {
        fn new(manager: Arc<TerminalManager>) -> Self {
            Self {
                manager,
                recorded: std::sync::Mutex::default(),
                outcomes: std::sync::Mutex::default(),
                claude_seen: std::sync::Mutex::default(),
                tokens: std::sync::Mutex::default(),
                view: Some(finished_and_idle()),
                custody: CustodyVerdict::Clean,
                obligations: watched_read(),
                messages: Ok(Vec::new()),
                transcript: Ok(quiet_facts()),
                strays: Vec::new(),
            }
        }
    }

    /// The re-check verdict of a coord-FINISHED terminal session that is idle
    /// past grace. For a terminal session, `eligibility` answers `eligible` only
    /// when coord reads it `finished` (rule 5), so this is the session the
    /// `finished_close` arm exists to close.
    fn finished_and_idle() -> wind_down::WindDownView {
        view("eligible")
    }

    #[async_trait::async_trait]
    impl CloseEffects for ManagerEffects {
        fn arm_still_admitted(&self, _arm: CloseArm) -> Admission {
            Admission::Close
        }
        async fn recheck(
            &self,
            _session_id: &str,
            _terminal_id: &str,
        ) -> Option<wind_down::WindDownView> {
            self.view.clone()
        }
        async fn recheck_custody(&self, _session_id: &str, _terminal_id: &str) -> CustodyJudged {
            self.custody.clone().into()
        }
        async fn recheck_obligations(&self, _session_id: &str) -> ObligationsRead {
            self.obligations.clone()
        }
        async fn undelivered_messages(
            &self,
            _session_id: &str,
        ) -> Result<Vec<finished_close_guard::PendingMessage>, String> {
            self.messages.clone()
        }
        async fn transcript_facts(
            &self,
            _session_id: &str,
            _finished_at_ms: Option<i64>,
        ) -> Result<TranscriptFacts, String> {
            self.transcript.clone()
        }
        fn publish_close_guards(&self, _views: &[(String, wind_down::CloseGuardView)]) {}
        fn would_close(&self, _session_id: &str, terminal_id: &str, _: Option<&CustodyVerdict>) {
            panic!("admission is Close, never Shadow: would_close({terminal_id})");
        }
        async fn wind_down_one(
            &self,
            arm: CloseArm,
            session_id: &str,
            terminal_id: &str,
            guard: Option<GuardClose>,
        ) -> Result<GracefulExitOutcome, String> {
            self.tokens.lock().unwrap().push(token_ids(&guard));
            wind_down_exit(
                &self.manager,
                arm,
                session_id,
                terminal_id,
                SessionKind::Terminal,
                arm_exemptions(arm, stray_exemptions(records_strays(arm), &self.strays)),
                guard,
            )
            .await
        }
        fn session_kind(&self, _terminal_id: &str) -> SessionKind {
            SessionKind::Terminal
        }
        fn steward_kind(&self, _terminal_id: &str) -> Option<String> {
            None
        }
        fn record_outcome(
            &self,
            arm: CloseArm,
            session_id: &str,
            outcome: &GracefulExitOutcome,
        ) -> Option<&'static str> {
            let word = outcome_word(outcome);
            self.recorded
                .lock()
                .unwrap()
                .push((arm, session_id.to_string(), word));
            self.outcomes.lock().unwrap().push(outcome.clone());
            word
        }
        fn record_claude_seen(&self, terminal_id: &str) {
            self.claude_seen
                .lock()
                .unwrap()
                .push(terminal_id.to_string());
        }
        async fn record_stopped_by_drain(&self, kind: &str) {
            panic!("a terminal session owes no steward restart: {kind}");
        }
    }

    /// R0a for one arm. The session is coord-finished, eligible past grace and
    /// custody-clean. Its pane holds ONE live `claude` with ZERO children, at
    /// an empty prompt that would accept `/exit`. That is exactly the session
    /// the arm exists to close.
    ///
    /// The arm reaches the real primitive through its own batch driver and the
    /// production [`wind_down_exit`], and is REFUSED `no_close_authority`:
    /// nothing typed, nothing killed, the pane still registered. The refusal is
    /// recorded under the arm's word, and the probe's evidence still latches
    /// `claude_seen`. `effects` scripts the guard's inputs, so a `finished_close`
    /// caller can be the one the guard did not answer `Close` for.
    async fn assert_arm_is_refused_without_a_close_authority(arm: CloseArm) {
        let pane = crate::terminal::session::tests::live_claude_pane();
        let manager = Arc::new(TerminalManager::new());
        manager.insert_for_test("t-finished", pane.session.clone());
        let effects = ManagerEffects::new(manager.clone());

        let outcomes = close_batch(
            arm,
            vec![("s-finished".to_string(), "t-finished".to_string())],
            &effects,
        )
        .await;
        assert_eq!(
            *effects.tokens.lock().unwrap(),
            vec![None],
            "{arm:?}: the exit was handed a guard token it was not entitled to"
        );

        assert_eq!(
            outcomes,
            vec![CandidateOutcome::Attempted {
                recorded: Some(WIND_DOWN_NO_CLOSE_AUTHORITY)
            }],
            "{arm:?}"
        );
        assert_eq!(
            *effects.outcomes.lock().unwrap(),
            vec![GracefulExitOutcome::NoCloseAuthority {
                claude_pids: pane.claude_pids.clone()
            }],
            "{arm:?}"
        );
        assert_eq!(
            *effects.recorded.lock().unwrap(),
            vec![(
                arm,
                "s-finished".to_string(),
                Some(WIND_DOWN_NO_CLOSE_AUTHORITY)
            )],
            "{arm:?}: the refusal is recorded on the lifecycle record, under the arm"
        );
        assert!(
            pane.typed().is_empty(),
            "{arm:?}: a byte reached a live claude without a close authority"
        );
        assert_eq!(pane.kills(), 0, "{arm:?}");
        assert!(
            manager.get("t-finished").is_some(),
            "{arm:?}: a refused close must leave the pane registered"
        );
        assert_eq!(
            *effects.claude_seen.lock().unwrap(),
            vec!["t-finished".to_string()],
            "{arm:?}: the refusal's pids are positive evidence a claude was there"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_drain_arm_is_refused_no_close_authority_on_a_finished_session_with_zero_children()
    {
        assert_arm_is_refused_without_a_close_authority(CloseArm::Drain).await;
    }

    /// The scripted `claude` of `pane` leaves as soon as `/exit` has been typed
    /// into it, which is what lets the real primitive run to `Exited`. Gives up
    /// after ten virtual seconds without `/exit`, so a close that never types it
    /// fails its test instead of hanging it.
    async fn claude_leaves_once_exit_is_typed(
        pane: &crate::terminal::session::tests::ScriptedPane,
    ) {
        for _ in 0..1_000 {
            if pane.typed().ends_with(b"/exit\r") {
                pane.claude_leaves();
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// runner#2426's arm (default `On`, no drain needed), on a session its
    /// guard answers `Close` for: the same pane the drain arm is refused on is
    /// ADMITTED, because the arm mints its authority from the guard's token.
    /// `/exit` is typed, the exit is not refused `no_close_authority`, and the
    /// token it was handed was judged for exactly this session and pane.
    ///
    /// The scripted `claude` leaves once `/exit` is typed, so the real primitive
    /// runs to `Exited` and removes the pane.
    #[tokio::test(start_paused = true)]
    async fn a_guard_close_on_a_finished_session_with_zero_children_reaches_exited() {
        let pane = crate::terminal::session::tests::live_claude_pane();
        let manager = Arc::new(TerminalManager::new());
        manager.insert_for_test("t-finished", pane.session.clone());
        let effects = ManagerEffects::new(manager.clone());

        let leaves = claude_leaves_once_exit_is_typed(&pane);
        let (outcomes, ()) = tokio::join!(
            close_batch(
                CloseArm::FinishedClose,
                vec![("s-finished".to_string(), "t-finished".to_string())],
                &effects,
            ),
            leaves
        );

        assert_eq!(outcomes, vec![ATTEMPTED_CLOSED]);
        assert_eq!(
            *effects.tokens.lock().unwrap(),
            vec![Some(("s-finished".to_string(), "t-finished".to_string()))],
            "the token was judged for this session and this pane"
        );
        let outcomes = effects.outcomes.lock().unwrap().clone();
        assert!(
            matches!(outcomes.as_slice(), [GracefulExitOutcome::Exited { .. }]),
            "a guard Close on a childless live claude must reach Exited: {outcomes:?}"
        );
        assert_eq!(pane.typed(), b"/exit\r");
        assert_eq!(
            *effects.recorded.lock().unwrap(),
            vec![(
                CloseArm::FinishedClose,
                "s-finished".to_string(),
                Some(WIND_DOWN_CLOSED)
            )]
        );
        assert!(
            manager.get("t-finished").is_none(),
            "an exited pane is removed"
        );
    }

    /// Every guard cell that is not `ok` — each arm held, each arm unknown —
    /// produces NO token, so the real primitive is never reached for it:
    /// nothing is typed, nothing is killed, no exit result is recorded, and
    /// the pane stays registered. A mutation that hands the exit a token for a
    /// `Held` or `Unknown` verdict types `/exit` into the pane and turns this
    /// red.
    #[tokio::test(start_paused = true)]
    async fn no_held_or_unknown_guard_cell_reaches_the_primitive_or_types_anything() {
        use finished_close_guard::PendingMessage;
        type Cell = (&'static str, fn(&mut ManagerEffects));
        let cells: Vec<Cell> = vec![
            ("eligibility held", |e| e.view = Some(view("not_yet"))),
            ("eligibility unknown", |e| e.view = None),
            ("custody held", |e| {
                e.custody = CustodyVerdict::Dirty(CustodyDirty::Uncommitted {
                    path: "/ws/a".to_string(),
                })
            }),
            ("custody unknown", |e| {
                e.custody = CustodyVerdict::Unknown(CustodyUnknown::ProbeFailed {
                    path: "/ws/b".to_string(),
                    detail: "git status timed out".to_string(),
                })
            }),
            ("obligations held", |e| e.obligations = unwatched()),
            ("obligations unknown", |e| {
                e.obligations = Err("coord unreachable".to_string())
            }),
            ("first_verdict held", |e| e.obligations = pr_waiting_on_ci()),
            ("revival held", |e| {
                e.transcript = Ok(TranscriptFacts {
                    last_prompt_ms: Some(FINISHED_AT_MS + 60_000),
                    ..quiet_facts()
                })
            }),
            ("revival unknown", |e| {
                e.transcript = Err("no transcript".to_string())
            }),
            ("undelivered_messages held", |e| {
                e.messages = Ok(vec![PendingMessage {
                    message_id: "m1".to_string(),
                    to_session: "s-t-finished".to_string(),
                    owner: Some("s-t-finished".to_string()),
                    session_filtered: false,
                }])
            }),
            ("undelivered_messages unknown", |e| {
                e.messages = Err("coord unreachable".to_string())
            }),
        ];
        for (name, set) in cells {
            let pane = crate::terminal::session::tests::live_claude_pane();
            let manager = Arc::new(TerminalManager::new());
            manager.insert_for_test("t-finished", pane.session.clone());
            let mut effects = ManagerEffects::new(manager.clone());
            set(&mut effects);

            let outcomes = close_batch(
                CloseArm::FinishedClose,
                vec![("s-t-finished".to_string(), "t-finished".to_string())],
                &effects,
            )
            .await;

            assert_eq!(outcomes.len(), 1, "{name}");
            assert!(
                !matches!(outcomes[0], CandidateOutcome::Attempted { .. }),
                "{name}: closed"
            );
            assert!(
                effects.tokens.lock().unwrap().is_empty(),
                "{name}: wind_down_one was called, so a token could have reached the exit"
            );
            assert!(
                effects.outcomes.lock().unwrap().is_empty(),
                "{name}: the primitive was reached"
            );
            assert!(pane.typed().is_empty(), "{name}: typed into a live claude");
            assert_eq!(pane.kills(), 0, "{name}");
            assert!(manager.get("t-finished").is_some(), "{name}");
        }
    }

    /// The primitive's own refusals stand under a guard `Close`: an authority
    /// admits a close attempt, never forces one. A pane whose only child is a
    /// recorded stray still reaches `Refused` for that child, because no served
    /// clause admits strays ([`STRAY_EXEMPTION_ADMITTED`]) and so none is
    /// presented, although the exit now presents a close authority.
    #[tokio::test(start_paused = true)]
    async fn a_pane_whose_only_child_is_a_recorded_stray_is_refused_under_a_guard_close() {
        const CHILD: u32 = 5151;
        let pane = crate::terminal::session::tests::live_claude_pane_with_child(CHILD);
        let manager = Arc::new(TerminalManager::new());
        manager.insert_for_test("t-finished", pane.session.clone());
        let mut effects = ManagerEffects::new(manager.clone());
        effects.strays = vec![crate::session::stray_wait::RecordedStray {
            pid: CHILD,
            start: 1,
            argv: vec!["bash".to_string()],
            class: "a".to_string(),
        }];

        let outcomes = close_batch(
            CloseArm::FinishedClose,
            vec![("s-finished".to_string(), "t-finished".to_string())],
            &effects,
        )
        .await;

        assert_eq!(
            outcomes,
            vec![CandidateOutcome::Attempted {
                recorded: Some(WIND_DOWN_NOT_ATTEMPTED)
            }]
        );
        assert_eq!(
            *effects.tokens.lock().unwrap(),
            vec![Some(("s-finished".to_string(), "t-finished".to_string()))],
            "the guard answered Close, so the exit was handed the token"
        );
        match effects.outcomes.lock().unwrap().as_slice() {
            [GracefulExitOutcome::Refused { reason, .. }] => assert_eq!(
                reason, "the claude process has 1 child process(es) attached",
                "the recorded stray still counts as a child"
            ),
            other => panic!("expected the child refusal, got {other:?}"),
        }
        assert!(pane.typed().is_empty(), "typed into a live claude");
        assert_eq!(pane.kills(), 0);
        assert!(manager.get("t-finished").is_some());
    }

    /// `wind_down_exit` mints only for the close its token was judged for, and
    /// only under the `finished_close` arm. Each refusal is an `Err` before the
    /// primitive is reached: nothing typed, nothing killed, the pane registered.
    /// And with no token a `finished_close` close is refused `no_close_authority`
    /// like every other caller.
    #[tokio::test(start_paused = true)]
    async fn wind_down_exit_refuses_a_token_for_another_close_or_under_the_drain_arm() {
        async fn exit(
            manager: &Arc<TerminalManager>,
            arm: CloseArm,
            guard: Option<GuardClose>,
        ) -> Result<GracefulExitOutcome, String> {
            wind_down_exit(
                manager,
                arm,
                "s-finished",
                "t-finished",
                SessionKind::Terminal,
                ChildExemptions::none(),
                guard,
            )
            .await
        }
        let cases: Vec<(&str, CloseArm, Option<GuardClose>)> = vec![
            (
                "a token judged for another session",
                CloseArm::FinishedClose,
                Some(GuardClose::for_test("s-other", "t-finished")),
            ),
            (
                "a token judged for another pane",
                CloseArm::FinishedClose,
                Some(GuardClose::for_test("s-finished", "t-other")),
            ),
            (
                "a token presented under the drain arm",
                CloseArm::Drain,
                Some(GuardClose::for_test("s-finished", "t-finished")),
            ),
        ];
        for (name, arm, guard) in cases {
            let pane = crate::terminal::session::tests::live_claude_pane();
            let manager = Arc::new(TerminalManager::new());
            manager.insert_for_test("t-finished", pane.session.clone());
            let refused = exit(&manager, arm, guard).await;
            assert!(
                refused.as_ref().is_err_and(|e| e.starts_with("refused:")),
                "{name}: {refused:?}"
            );
            assert!(pane.typed().is_empty(), "{name}: typed into a live claude");
            assert_eq!(pane.kills(), 0, "{name}");
            assert!(manager.get("t-finished").is_some(), "{name}");
        }

        // No token: a finished_close close the guard did not answer Close for.
        let pane = crate::terminal::session::tests::live_claude_pane();
        let manager = Arc::new(TerminalManager::new());
        manager.insert_for_test("t-finished", pane.session.clone());
        let outcome = exit(&manager, CloseArm::FinishedClose, None)
            .await
            .expect("the pane is registered");
        assert_eq!(
            outcome,
            GracefulExitOutcome::NoCloseAuthority {
                claude_pids: pane.claude_pids.clone()
            }
        );
        assert!(pane.typed().is_empty());

        // The matching token under the finished_close arm is admitted.
        let pane = crate::terminal::session::tests::live_claude_pane();
        let manager = Arc::new(TerminalManager::new());
        manager.insert_for_test("t-finished", pane.session.clone());
        let leaves = claude_leaves_once_exit_is_typed(&pane);
        let (admitted, ()) = tokio::join!(
            exit(
                &manager,
                CloseArm::FinishedClose,
                Some(GuardClose::for_test("s-finished", "t-finished")),
            ),
            leaves
        );
        assert!(
            matches!(admitted, Ok(GracefulExitOutcome::Exited { .. })),
            "{admitted:?}"
        );
    }

    /// `claude_was_observed` reads the pids the exit actually saw, so a variant
    /// that carries an EMPTY list is not evidence either.
    #[test]
    fn only_an_outcome_carrying_pids_is_evidence_a_claude_was_there() {
        assert!(claude_was_observed(&exited()));
        assert!(!claude_was_observed(&GracefulExitOutcome::NoLiveClaude));
        assert!(
            !claude_was_observed(&GracefulExitOutcome::ProbeUnavailable {
                detail: "unreadable".to_string()
            }),
            "could not look is never evidence"
        );
        assert!(
            !claude_was_observed(&GracefulExitOutcome::Exited {
                waited_ms: 1,
                claude_pids: vec![],
            }),
            "an empty pid list proves nothing, whatever the variant"
        );
        // `ExitStuck` means claude is STILL there — the strongest evidence of
        // all, and one `claude_left` deliberately excludes.
        let stuck = GracefulExitOutcome::ExitStuck {
            waited_ms: 1,
            claude_pids: vec![9],
            last_probe_unreadable: false,
        };
        assert!(claude_was_observed(&stuck));
        assert!(!claude_left(&stuck));
        // The close-authority refusal (R0a) comes after the probe FOUND the
        // claude, so its pids are evidence too, and the claude never left.
        let refused = GracefulExitOutcome::NoCloseAuthority {
            claude_pids: vec![9],
        };
        assert!(claude_was_observed(&refused));
        assert!(!claude_left(&refused));
    }

    /// N-4: the nested check is the function's own, not a collaborator's.
    #[test]
    fn a_nested_subagent_is_not_a_candidate_even_with_an_eligible_verdict() {
        let observed = observed_with(&[("s-nested", "t1")]);
        // An eligible verdict AND nested — the observer would not produce this,
        // which is exactly why the function must refuse it itself.
        let processes = vec![candidate_proc(1, Some("s-nested"), Some("eligible"), true)];
        assert!(select_candidates(&processes, &observed).is_empty());
    }

    /// A process with NO verdict is not a candidate either — that is how a
    /// nested subagent (and anything the observer could not judge) is excluded.
    /// `.is_some()` in place of `.is_eligible()` fails here.
    #[test]
    fn a_process_with_no_verdict_is_never_a_candidate() {
        let observed = observed_with(&[("s-nested", "t1")]);
        let processes = vec![candidate_proc(1, Some("s-nested"), None, true)];
        assert!(select_candidates(&processes, &observed).is_empty());
    }

    /// An eligible process the pass cannot resolve to a pane is skipped rather
    /// than closed against a guessed terminal.
    #[test]
    fn an_eligible_process_with_no_pane_is_skipped() {
        let processes = vec![
            candidate_proc(1, Some("s-unmapped"), Some("eligible"), false),
            candidate_proc(2, None, Some("eligible"), false),
        ];
        assert!(select_candidates(&processes, &observed_with(&[])).is_empty());
    }

    /// ONE candidate per PANE: two top-level `claude` processes attributed to
    /// the same terminal must not spend two of the tick's budget slots on one
    /// close, the second of which lands on a pane that is already gone.
    #[test]
    fn two_processes_on_one_pane_yield_one_candidate() {
        let observed = observed_with(&[("s-a", "t1"), ("s-b", "t1"), ("s-c", "t2")]);
        let processes = vec![
            candidate_proc(1, Some("s-a"), Some("eligible"), false),
            candidate_proc(2, Some("s-b"), Some("eligible"), false),
            candidate_proc(3, Some("s-c"), Some("eligible"), false),
        ];
        let got = select_candidates(&processes, &observed);
        assert_eq!(
            got,
            vec![
                ("s-a".to_string(), "t1".to_string()),
                ("s-c".to_string(), "t2".to_string())
            ],
            "the first process on a pane wins and the second is dropped"
        );
    }

    /// Every outcome maps to the word that is TRUE of it, and the two that
    /// happen before anything is typed claim nothing at all.
    #[test]
    fn every_outcome_maps_to_the_word_that_is_true_of_it() {
        use crate::session::session_lifecycle_store::{
            WIND_DOWN_CLOSED, WIND_DOWN_CLOSE_REFUSED, WIND_DOWN_CLOSE_UNKNOWN,
            WIND_DOWN_EXIT_STUCK, WIND_DOWN_NOT_ATTEMPTED,
        };
        let pids = vec![42];
        let cases: Vec<(GracefulExitOutcome, Option<&str>, bool)> = vec![
            (
                GracefulExitOutcome::Exited {
                    waited_ms: 1,
                    claude_pids: pids.clone(),
                },
                Some(WIND_DOWN_CLOSED),
                true,
            ),
            (
                GracefulExitOutcome::ExitStuck {
                    waited_ms: 1,
                    claude_pids: pids.clone(),
                    last_probe_unreadable: false,
                },
                Some(WIND_DOWN_EXIT_STUCK),
                // `claude` is STILL RUNNING: nothing was stopped, so nothing is
                // owed a restart.
                false,
            ),
            (
                GracefulExitOutcome::CloseRefused {
                    waited_ms: 1,
                    claude_pids: pids.clone(),
                    reason: "r".into(),
                },
                Some(WIND_DOWN_CLOSE_REFUSED),
                true,
            ),
            (
                GracefulExitOutcome::CloseOutcomeUnknown {
                    waited_ms: 1,
                    claude_pids: pids.clone(),
                    detail: "d".into(),
                },
                Some(WIND_DOWN_CLOSE_UNKNOWN),
                true,
            ),
            (
                GracefulExitOutcome::Refused {
                    reason: "r".into(),
                    claude_pids: pids.clone(),
                },
                Some(WIND_DOWN_NOT_ATTEMPTED),
                false,
            ),
            (
                GracefulExitOutcome::WriteFailed {
                    error: "e".into(),
                    claude_pids: pids.clone(),
                },
                Some(WIND_DOWN_NOT_ATTEMPTED),
                false,
            ),
            (
                GracefulExitOutcome::NoCloseAuthority {
                    claude_pids: pids.clone(),
                },
                Some(WIND_DOWN_NO_CLOSE_AUTHORITY),
                false,
            ),
            (GracefulExitOutcome::NoLiveClaude, None, false),
            (
                GracefulExitOutcome::ProbeUnavailable { detail: "d".into() },
                None,
                false,
            ),
        ];
        for (outcome, word, left) in cases {
            assert_eq!(outcome_word(&outcome), word, "word for {outcome:?}");
            assert_eq!(claude_left(&outcome), left, "claude_left for {outcome:?}");
        }
    }

    /// S-1: the predicate a steward restart is owed on is "`claude` left", not
    /// "the tab closed". `CloseRefused` and `CloseOutcomeUnknown` are reached
    /// only AFTER the gone probes, so the steward really is stopped even though
    /// its bare shell survives.
    #[test]
    fn a_refused_close_still_counts_as_the_steward_having_stopped() {
        assert!(claude_left(&GracefulExitOutcome::CloseRefused {
            waited_ms: 1,
            claude_pids: vec![42],
            reason: "a claude reappeared".into(),
        }));
        assert!(claude_left(&GracefulExitOutcome::CloseOutcomeUnknown {
            waited_ms: 1,
            claude_pids: vec![42],
            detail: "the close task died".into(),
        }));
        assert!(
            !claude_left(&GracefulExitOutcome::ExitStuck {
                waited_ms: 1,
                claude_pids: vec![42],
                last_probe_unreadable: false,
            }),
            "an exit-stuck steward is still running and is owed nothing"
        );
    }

    /// The lifecycle write this module makes. Absent record = no-op; present
    /// record takes the word and the instant; a later write supersedes.
    #[test]
    fn the_wind_down_outcome_is_recorded_on_the_record_it_names() {
        use crate::session::session_lifecycle_store::SessionLifecycleStore;

        let dir = tempfile::tempdir().unwrap();
        let store =
            SessionLifecycleStore::open(&dir.path().join("terminal-sessions.json")).unwrap();
        // An absent record is a no-op, not an error and not a new row.
        store.set_wind_down_outcome("missing", WIND_DOWN_CLOSED, WIND_DOWN_ARM_DRAIN, 10);
        assert!(store.get("missing").is_none());

        store.record_open(
            crate::session::session_lifecycle_store::TerminalSessionRecord {
                resume_flags: None,
                claude_session_id: "s1".to_string(),
                config_dir: None,
                working_dir: None,
                page_id: "default".to_string(),
                zone_index: 0,
                title: None,
                terminal_id: "t1".to_string(),
                opened_at: 1,
                last_seen_at: 2,
                state: "open".to_string(),
                closed_at: None,
                close_reason: None,
                provider: "claude".to_string(),
                lane: crate::session::session_lifecycle_store::SessionLane::Pty,
                origin: None,
                restore_pending_at: None,
                awaiting_account_since: None,
                confirmed_at: None,
                handle: None,
                account_label: None,
                account_wrapper: None,
                session_name: None,
                name_source: None,
                tenant_id: None,
                task_run_id: None,
                bypass_permissions: None,
                restored_from_boot_at: None,
                restore_tier: None,
                finished_at: None,
                wind_down_outcome: None,
                wind_down_at: None,
                wind_down_arm: None,
                finish_reason: None,
                finish_synced: false,
                finish_coord_session_id: None,
                finish_coord_readdressed: false,
                spawn_device_default: None,
                adopted_from: None,
                last_session_start_at: None,
                gate_id: None,
                gate_consuming_device_id: None,
                gate_bound_boot_ms: None,
                pane_native_terminal: None,
                gate_dispatched_at: None,
            },
        );
        assert!(store.get("s1").unwrap().wind_down_outcome.is_none());

        store.set_wind_down_outcome("s1", WIND_DOWN_EXIT_STUCK, WIND_DOWN_ARM_DRAIN, 111);
        let after = store.get("s1").unwrap();
        assert_eq!(
            after.wind_down_outcome.as_deref(),
            Some(WIND_DOWN_EXIT_STUCK)
        );
        assert_eq!(after.wind_down_at, Some(111));
        assert_eq!(after.wind_down_arm.as_deref(), Some(WIND_DOWN_ARM_DRAIN));
        // Orthogonal to `state`: an exit-stuck session is still open.
        assert_eq!(after.state, "open");

        store.set_wind_down_outcome("s1", WIND_DOWN_CLOSED, WIND_DOWN_ARM_FINISHED_CLOSE, 222);
        let later = store.get("s1").unwrap();
        assert_eq!(later.wind_down_outcome.as_deref(), Some(WIND_DOWN_CLOSED));
        assert_eq!(later.wind_down_at, Some(222));
        assert_eq!(
            later.wind_down_arm.as_deref(),
            Some(WIND_DOWN_ARM_FINISHED_CLOSE),
            "the arm is written with the outcome, so the two always describe the same act"
        );
    }

    // ── Invariants 2 and 3, over the pure verdict this executor acts on ──
    //
    // The executor closes exactly what `wind_down::eligibility` calls
    // `Eligible`, so these pin the property AT THE SEAM the executor reads:
    // the verdict a candidate must carry before `graceful_exit` is called.

    use qontinui_runner_lib::wind_down::{
        eligibility, Eligibility, EligibilityInputs, GridIdle, IneligibleReason, PromptScreen,
        RecordStatus, SessionRecord, Sideband, SidebandState, WorkStatus,
    };

    /// Claude Code's record says `idle`, last message at `at_ms`.
    fn idle_record(at_ms: i64) -> SessionRecord {
        SessionRecord {
            status: RecordStatus::Idle,
            last_message_ms: Some(at_ms),
        }
    }

    const GRACE: Duration = Duration::from_secs(600);
    const GRACE_MS: i64 = 600_000;

    fn closable(inputs: &EligibilityInputs, now_ms: i64) -> bool {
        matches!(eligibility(inputs, now_ms), Eligibility::Eligible { .. })
    }

    /// Invariant 2: a `working` sideband report restarts the grace clock, so a
    /// session that reported `working` cannot be closed until a full grace
    /// period has passed SINCE that report — not since it went idle.
    #[test]
    fn a_working_sideband_state_resets_the_grace_clock() {
        let idle_since = 1_000;
        let base = EligibilityInputs {
            kind: SessionKind::Terminal,
            work_status: WorkStatus::Finished,
            sideband: Sideband::NeverReported,
            grid: GridIdle::Idle {
                since_ms: idle_since,
            },
            prompt: PromptScreen::Ready,
            screen_quiet_since_ms: Some(idle_since),
            last_input_at_ms: None,
            record: idle_record(idle_since),
            has_live_children: Some(false),
            finished_at_ms: None,
            grace: GRACE,
        };
        // With no sideband report, grace runs from the idle window.
        assert!(closable(&base, idle_since + GRACE_MS));

        // A `working` report is an outright refusal while it stands...
        let working = EligibilityInputs {
            sideband: Sideband::Reported {
                state: SidebandState::Working,
                set_at_ms: idle_since + 1,
            },
            ..base
        };
        assert_eq!(
            eligibility(&working, i64::MAX),
            Eligibility::Ineligible {
                reason: IneligibleReason::SidebandWorking
            }
        );

        // ...and once it stops, the clock runs from the LAST report, not from
        // the old idle window: the moment that used to be eligible is not.
        let after_working = EligibilityInputs {
            sideband: Sideband::Reported {
                state: SidebandState::NotWorking,
                set_at_ms: idle_since + 300_000,
            },
            ..base
        };
        assert!(
            !closable(&after_working, idle_since + GRACE_MS),
            "the grace clock did not restart at the sideband report"
        );
        assert!(closable(&after_working, idle_since + 300_000 + GRACE_MS));
    }

    /// Invariant 3: an idle terminal session that is not `finished` is never
    /// closed — however long it has been idle, and whatever else holds.
    #[test]
    fn an_unfinished_idle_terminal_session_is_never_closed() {
        for work_status in [WorkStatus::NotFinished, WorkStatus::Unknown] {
            let inputs = EligibilityInputs {
                kind: SessionKind::Terminal,
                work_status,
                sideband: Sideband::NeverReported,
                grid: GridIdle::Idle { since_ms: 0 },
                prompt: PromptScreen::Ready,
                screen_quiet_since_ms: Some(0),
                last_input_at_ms: None,
                record: idle_record(0),
                has_live_children: Some(false),
                finished_at_ms: None,
                grace: GRACE,
            };
            assert!(
                !closable(&inputs, i64::MAX),
                "a terminal session with work_status={work_status:?} became closable"
            );
        }
        // And the exemption really is only for the two kinds D6 names.
        for kind in [SessionKind::Looping, SessionKind::Steward] {
            let inputs = EligibilityInputs {
                kind,
                work_status: WorkStatus::Unknown,
                sideband: Sideband::NeverReported,
                grid: GridIdle::Idle { since_ms: 0 },
                prompt: PromptScreen::Ready,
                screen_quiet_since_ms: Some(0),
                last_input_at_ms: None,
                record: idle_record(0),
                has_live_children: Some(false),
                finished_at_ms: None,
                grace: GRACE,
            };
            assert!(
                closable(&inputs, GRACE_MS),
                "{kind:?} never finishes by design and must still wind down"
            );
        }
    }

    // ── The `finished_close` arm (plan
    //    2026-10-03-finished-runner-sessions-close-their-window-without-a-drain) ──

    use crate::session::finished_close::{
        plan_pass, select_finished_close_candidates, PassPlan as FcPlan,
    };
    use qontinui_runner_lib::wind_down::{CustodyDirty, CustodyUnknown};

    /// A finished, idle terminal session's inputs, idle since t=0.
    fn finished_idle() -> EligibilityInputs {
        EligibilityInputs {
            kind: SessionKind::Terminal,
            work_status: WorkStatus::Finished,
            sideband: Sideband::NeverReported,
            grid: GridIdle::Idle { since_ms: 0 },
            prompt: PromptScreen::Ready,
            screen_quiet_since_ms: Some(0),
            last_input_at_ms: None,
            record: idle_record(0),
            has_live_children: Some(false),
            finished_at_ms: None,
            grace: GRACE,
        }
    }

    /// One top-level process carrying the verdict `inputs` reach at `now_ms`.
    fn judged(session_id: &str, inputs: &EligibilityInputs, now_ms: i64) -> LiveClaudeProcess {
        let mut proc = candidate_proc(1, Some(session_id), None, false);
        proc.wind_down = Some(wind_down::WindDownView::from_verdict(
            &eligibility(inputs, now_ms),
            inputs.kind,
            inputs.grid,
        ));
        proc
    }

    /// A pane the looping-agent registry could not classify resolves to
    /// `Terminal` — the one kind `finished_close` may close — so a pass whose
    /// registry did not answer considers nothing; and a re-check that finds the
    /// pane is no longer a `Terminal` session refuses the close on that arm
    /// while the drain arm still admits it.
    #[test]
    fn finished_close_never_closes_a_pane_whose_kind_is_unknown_or_changed() {
        let processes = vec![judged("s-t1", &finished_idle(), GRACE_MS)];
        let mut observed = observed_with(&[("s-t1", "t1")]);
        assert_eq!(
            select_finished_close_candidates(&processes, &observed).len(),
            1
        );
        observed.looping_registry_resolved = false;
        assert!(select_finished_close_candidates(&processes, &observed).is_empty());

        let looping_now = wind_down::WindDownView {
            eligibility: "eligible",
            since: Some(1),
            until: None,
            reason: None,
            idle_evidence: None,
            screen_vetoes_exit: false,
            kind: SessionKind::Looping,
            custody: None,
            obligations: None,
            close_guard: None,
            finished_at_ms: None,
        };
        for index in 0..4 {
            assert!(!recheck_admits(
                CloseArm::FinishedClose,
                index,
                Some(&looping_now)
            ));
        }
        assert!(recheck_admits(CloseArm::Drain, 1, Some(&looping_now)));
    }

    /// THE property: an eligible, finished, idle, custody-clean terminal
    /// session is closed — with no drain anywhere — and the record names the
    /// arm that closed it.
    #[tokio::test]
    async fn an_eligible_custody_clean_terminal_session_is_closed_with_no_drain() {
        let now = Utc::now();
        // Not drained, nothing owed: the tick is the finished_close arm's.
        assert_eq!(
            decide_tick(&CoordDrainState::Clear, false, now),
            TickAction::FinishedClose
        );
        assert_eq!(
            plan_pass(
                FinishedSessionClose::On,
                ClockVerdict::Trustworthy,
                None,
                Instant::now(),
                GRACE,
                1
            ),
            FcPlan::Census { shadow: false }
        );
        let processes = vec![judged("s-t1", &finished_idle(), GRACE_MS)];
        let candidates =
            select_finished_close_candidates(&processes, &observed_with(&[("s-t1", "t1")]));
        assert_eq!(candidates, vec![("s-t1".to_string(), "t1".to_string())]);

        let effects = RecordingEffects::new().eligible("t1");
        let outcomes = close_batch(CloseArm::FinishedClose, candidates, &effects).await;
        assert_eq!(outcomes, vec![ATTEMPTED_CLOSED]);
        let calls = effects.calls();
        assert!(calls.contains(&"exit:t1".to_string()), "{calls:?}");
        assert!(
            calls.contains(&"record_outcome:s-t1:finished_close".to_string()),
            "{calls:?}"
        );
    }

    /// Every single failing ELIGIBILITY input keeps a session out of the arm
    /// entirely. (The custody inputs — untracked, unpushed, a failed probe, a
    /// failed ownership read, no directory, a primary checkout, a captured or
    /// deferred slot — are pinned one each against `custody_gate` itself in
    /// `wind_down`'s tests, and through the gather in `wind_down_observer`'s;
    /// the no-upstream rule — clean when every commit is on a remote ref,
    /// unpushed otherwise — is pinned against a real git there.)
    #[test]
    fn each_single_failing_eligibility_input_is_never_a_finished_close_candidate() {
        let past_grace = GRACE_MS;
        let cases: Vec<(&str, EligibilityInputs, i64)> = vec![
            (
                "not finished",
                EligibilityInputs {
                    work_status: WorkStatus::NotFinished,
                    ..finished_idle()
                },
                past_grace,
            ),
            (
                "working",
                EligibilityInputs {
                    sideband: Sideband::Reported {
                        state: SidebandState::Working,
                        set_at_ms: 0,
                    },
                    ..finished_idle()
                },
                past_grace,
            ),
            // Since plan
            // 2026-10-23-wind-down-idle-check-mistakes-the-completed-turn-line-for-a-spinner
            // (D3) Claude Code's own record, not the grid heuristic, says
            // whether the session is working; the screen only vetoes.
            (
                "record busy",
                EligibilityInputs {
                    record: SessionRecord {
                        status: RecordStatus::Busy,
                        last_message_ms: Some(0),
                    },
                    ..finished_idle()
                },
                past_grace,
            ),
            (
                "record waiting",
                EligibilityInputs {
                    record: SessionRecord {
                        status: RecordStatus::Waiting,
                        last_message_ms: Some(0),
                    },
                    ..finished_idle()
                },
                past_grace,
            ),
            (
                "record shell",
                EligibilityInputs {
                    record: SessionRecord {
                        status: RecordStatus::Shell,
                        last_message_ms: Some(0),
                    },
                    ..finished_idle()
                },
                past_grace,
            ),
            (
                "record unknown",
                EligibilityInputs {
                    record: SessionRecord::UNKNOWN,
                    ..finished_idle()
                },
                past_grace,
            ),
            (
                "draft or dialog on screen",
                EligibilityInputs {
                    prompt: PromptScreen::NotReady,
                    ..finished_idle()
                },
                past_grace,
            ),
            (
                "screen changed inside grace",
                EligibilityInputs {
                    screen_quiet_since_ms: Some(1),
                    ..finished_idle()
                },
                past_grace,
            ),
            (
                "input written inside grace",
                EligibilityInputs {
                    last_input_at_ms: Some(1),
                    ..finished_idle()
                },
                past_grace,
            ),
            (
                "live children",
                EligibilityInputs {
                    has_live_children: Some(true),
                    ..finished_idle()
                },
                past_grace,
            ),
            ("inside grace", finished_idle(), GRACE_MS - 1),
        ];
        let observed = observed_with(&[("s", "t1")]);
        for (name, inputs, now_ms) in cases {
            let processes = vec![judged("s", &inputs, now_ms)];
            assert!(
                select_finished_close_candidates(&processes, &observed).is_empty(),
                "{name}: must never be a finished_close candidate"
            );
        }
        // ...and the base case is one, so the table is not vacuous.
        let processes = vec![judged("s", &finished_idle(), GRACE_MS)];
        assert_eq!(
            select_finished_close_candidates(&processes, &observed).len(),
            1
        );
    }

    /// D1: looping agents and stewards are never closed without a drain —
    /// even with an `Eligible` verdict the drain arm WOULD act on.
    #[test]
    fn looping_agents_and_stewards_are_never_finished_close_candidates() {
        let mut observed = observed_with(&[("s-loop", "t-loop"), ("s-stew", "t-stew")]);
        observed.looping_terminal_ids.insert("t-loop".to_string());
        observed.steward_terminal_ids.insert("t-stew".to_string());
        let processes = vec![
            candidate_proc(1, Some("s-loop"), Some("eligible"), false),
            candidate_proc(2, Some("s-stew"), Some("eligible"), false),
        ];
        assert_eq!(
            select_candidates(&processes, &observed).len(),
            2,
            "the drain arm would close both"
        );
        assert!(select_finished_close_candidates(&processes, &observed).is_empty());
    }

    /// The recheck re-applies custody for `finished_close`: a candidate whose
    /// custody went dirty (or unreadable) while earlier ones were being closed
    /// is skipped, not closed — and EVERY index, the first included, is
    /// re-checked for eligibility and custody immediately before its close.
    #[tokio::test]
    async fn a_later_candidate_whose_custody_is_no_longer_clean_is_not_closed() {
        let effects = RecordingEffects::new()
            .eligible("t1")
            .eligible("t2")
            .eligible("t3")
            .eligible("t4")
            .custody(
                "t2",
                CustodyVerdict::Dirty(CustodyDirty::Uncommitted {
                    path: "/ws/a".to_string(),
                }),
            )
            .custody(
                "t3",
                CustodyVerdict::Unknown(CustodyUnknown::ProbeFailed {
                    path: "/ws/b".to_string(),
                    detail: "git status timed out".to_string(),
                }),
            );
        let outcomes = close_batch(
            CloseArm::FinishedClose,
            batch(&["t1", "t2", "t3", "t4"]),
            &effects,
        )
        .await;
        let order: Vec<String> = effects
            .calls()
            .into_iter()
            .filter(|c| {
                c.starts_with("recheck:") || c.starts_with("custody:") || c.starts_with("exit:")
            })
            .collect();
        assert_eq!(
            order,
            vec![
                "recheck:t1",
                "custody:t1",
                "exit:t1",
                "recheck:t2",
                "custody:t2",
                "recheck:t3",
                "custody:t3",
                "recheck:t4",
                "custody:t4",
                "exit:t4",
            ]
        );
        assert_eq!(
            outcomes,
            vec![
                ATTEMPTED_CLOSED,
                CandidateOutcome::CustodyNotClean,
                CandidateOutcome::CustodyNotClean,
                ATTEMPTED_CLOSED,
            ]
        );
    }

    /// The drain arm's behaviour is unchanged: it never consults custody.
    #[tokio::test]
    async fn the_drain_arm_never_rechecks_custody() {
        let effects = RecordingEffects::new().eligible("t2").custody(
            "t2",
            CustodyVerdict::Dirty(CustodyDirty::Uncommitted {
                path: "/ws/a".to_string(),
            }),
        );
        let outcomes = close_batch(CloseArm::Drain, batch(&["t1", "t2"]), &effects).await;
        assert_eq!(outcomes, vec![ATTEMPTED_CLOSED; 2]);
        assert!(!effects.calls().iter().any(|c| c.starts_with("custody:")));
    }

    /// `shadow` closes NOTHING and logs a "would close" per candidate — after
    /// every check a real close would have made.
    #[tokio::test]
    async fn shadow_closes_nothing_and_logs_would_close() {
        let effects = RecordingEffects::new()
            .admissions(&[Admission::Shadow])
            .eligible("t1")
            .eligible("t2")
            .custody(
                "t2",
                CustodyVerdict::Dirty(CustodyDirty::Uncommitted {
                    path: "/ws/b".to_string(),
                }),
            );
        let outcomes = close_batch(CloseArm::FinishedClose, batch(&["t1", "t2"]), &effects).await;
        assert_eq!(
            outcomes,
            vec![
                CandidateOutcome::Shadowed,
                CandidateOutcome::CustodyNotClean
            ]
        );
        let calls = effects.calls();
        assert!(!calls.iter().any(|c| c.starts_with("exit:")), "{calls:?}");
        assert!(
            !calls.iter().any(|c| c.starts_with("record_outcome:")),
            "{calls:?}"
        );
        assert!(
            calls.contains(&"would_close:t1:clean".to_string()),
            "the logged custody is the re-check's own verdict: {calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.starts_with("would_close:t2")),
            "a shadow pass still re-judges custody, so it never claims it would close a \
             session whose re-check came back dirty: {calls:?}"
        );
    }

    /// `off`, the env kill switch, and a stepped clock all withdraw the arm —
    /// before the first close, or mid-batch.
    #[tokio::test]
    async fn off_the_kill_switch_and_an_untrusted_clock_withdraw_the_arm() {
        use crate::session::finished_close::effective_mode;
        assert_eq!(
            finished_close_admission(FinishedSessionClose::Off, true),
            Admission::Withdrawn
        );
        assert_eq!(
            finished_close_admission(effective_mode(FinishedSessionClose::On, Some("0")), true),
            Admission::Withdrawn
        );
        assert_eq!(
            finished_close_admission(FinishedSessionClose::On, false),
            Admission::Withdrawn
        );
        assert_eq!(
            finished_close_admission(FinishedSessionClose::Shadow, false),
            Admission::Withdrawn
        );
        assert_eq!(
            finished_close_admission(FinishedSessionClose::Shadow, true),
            Admission::Shadow
        );
        assert_eq!(
            finished_close_admission(FinishedSessionClose::On, true),
            Admission::Close
        );

        // `finished_close` reads the admission twice per candidate: before the
        // guard's reads and again after them.
        let effects = RecordingEffects::new()
            .admissions(&[Admission::Close, Admission::Close, Admission::Withdrawn])
            .eligible("t1")
            .eligible("t2");
        let outcomes = close_batch(CloseArm::FinishedClose, batch(&["t1", "t2"]), &effects).await;
        assert_eq!(
            outcomes,
            vec![ATTEMPTED_CLOSED, CandidateOutcome::ArmWithdrawn]
        );
        assert!(!effects.calls().contains(&"exit:t2".to_string()));
    }

    /// Review A1: the guard's reads can take most of a minute, so an arm
    /// switched off DURING them withdraws the close that was admitted before
    /// them — the admission is re-read after the guard, not carried across it.
    #[tokio::test]
    async fn an_arm_withdrawn_during_the_guards_reads_withdraws_that_close() {
        let effects = RecordingEffects::new()
            .admissions(&[Admission::Close, Admission::Withdrawn])
            .eligible("t1")
            .eligible("t2");
        let outcomes = close_batch(CloseArm::FinishedClose, batch(&["t1", "t2"]), &effects).await;
        assert_eq!(outcomes, vec![CandidateOutcome::ArmWithdrawn]);
        assert!(!effects.calls().contains(&"exit:t1".to_string()));
        assert!(!effects.calls().iter().any(|c| c.ends_with(":t2")));
    }

    /// Each arm's batch is capped at `MAX_CLOSES_PER_TICK`; a tick takes one
    /// action, and only a drained one runs both close passes (Phase 3 of plan
    /// `2026-11-16-…`), the guarded one first. The shared budget itself is
    /// pinned by `a_drained_tick_spends_one_budget_and_skips_what_the_guard_judged`.
    #[tokio::test]
    async fn each_batch_is_capped_and_a_drain_never_runs_without_the_guard() {
        let now = Utc::now();
        for state in [drained(), CoordDrainState::Clear, unknown()] {
            for owes in [false, true] {
                let passes = tick_passes(decide_tick(&state, owes, now));
                assert!(
                    !passes.drain || passes.finished_close,
                    "{state:?}/{owes}: a drain pass never runs without the guarded pass"
                );
            }
        }
        let ids: Vec<String> = (0..12).map(|i| format!("t{i}")).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        for arm in [CloseArm::Drain, CloseArm::FinishedClose] {
            let mut effects = RecordingEffects::new();
            for id in &ids {
                effects = effects.eligible(id);
            }
            close_batch(arm, batch(&refs), &effects).await;
            assert_eq!(
                effects
                    .calls()
                    .iter()
                    .filter(|c| c.starts_with("exit:"))
                    .count(),
                MAX_CLOSES_PER_TICK,
                "{arm:?}"
            );
        }
    }

    /// Review A2: on a drained tick the two passes spend ONE budget. The drain
    /// arm gets what the guarded batch left, and skips every session that
    /// batch judged; with no guarded batch it gets the whole budget.
    #[test]
    fn a_drained_tick_spends_one_budget_and_skips_what_the_guard_judged() {
        let none = drain_share_after(None);
        assert_eq!(none.budget, MAX_CLOSES_PER_TICK);
        assert!(none.skip.is_empty());
        assert_eq!(
            drain_share_after(Some(&FinishedCloseTick::NoCensus)).budget,
            MAX_CLOSES_PER_TICK
        );

        let ran = FinishedCloseTick::Ran {
            judged: Vec::new(),
            batched: vec!["s1".to_string(), "s2".to_string(), "s3".to_string()],
            obligations: Vec::new(),
            outcomes: vec![
                CandidateOutcome::GuardHeld,
                CandidateOutcome::Shadowed,
                ATTEMPTED_CLOSED,
            ],
        };
        let share = drain_share_after(Some(&ran));
        assert_eq!(share.budget, MAX_CLOSES_PER_TICK - 3);
        assert_eq!(
            share.skip,
            ["s1", "s2", "s3"].iter().map(|s| s.to_string()).collect()
        );

        let full = FinishedCloseTick::Ran {
            judged: Vec::new(),
            batched: Vec::new(),
            obligations: Vec::new(),
            outcomes: vec![CandidateOutcome::GuardHeld; MAX_CLOSES_PER_TICK + 1],
        };
        assert_eq!(drain_share_after(Some(&full)).budget, 0);
    }

    /// A steward a `finished_close` batch somehow reached is NOT recorded as
    /// owed a restart: that set is the drain's, and only the drain arm writes
    /// it.
    #[tokio::test]
    async fn only_the_drain_arm_records_stopped_by_drain() {
        let effects = RecordingEffects::new()
            .steward("t1", "merge-train")
            .eligible("t1");
        let outcomes = close_batch(CloseArm::FinishedClose, batch(&["t1"]), &effects).await;
        assert_eq!(outcomes, vec![ATTEMPTED_CLOSED], "the exit did run");
        assert!(!effects
            .calls()
            .iter()
            .any(|c| c.starts_with("stopped_by_drain:")));
    }

    /// `Unknown` is still nothing for BOTH arms.
    #[test]
    fn unknown_is_not_a_finished_close_tick() {
        for owes in [false, true] {
            assert_eq!(
                decide_tick(&unknown(), owes, Utc::now()),
                TickAction::Nothing
            );
        }
    }

    /// Phase 3: a DRAINED tick runs both the drain arm and the guarded
    /// `finished_close` pass; an `Unknown` drain state runs neither; a clear
    /// tick runs only the guarded pass; an owed undrain runs no close pass.
    #[test]
    fn a_drained_tick_runs_both_passes_and_an_unknown_one_runs_neither() {
        let now = Utc::now();
        let drained_tick = tick_passes(decide_tick(&drained(), false, now));
        assert_eq!(
            drained_tick,
            TickPasses {
                finished_close: true,
                drain: true,
                undrain: false
            }
        );
        for owes in [false, true] {
            assert_eq!(
                tick_passes(decide_tick(&unknown(), owes, now)),
                TickPasses::default(),
                "an unreadable drain state is evidence for no pass"
            );
        }
        assert_eq!(
            tick_passes(decide_tick(&CoordDrainState::Clear, false, now)),
            TickPasses {
                finished_close: true,
                ..TickPasses::default()
            }
        );
        assert_eq!(
            tick_passes(decide_tick(&CoordDrainState::Clear, true, now)),
            TickPasses {
                undrain: true,
                ..TickPasses::default()
            }
        );
        // `tick_once` dispatches through `tick_passes`, and runs the guarded
        // pass before the drain arm.
        let executor = executable_lines(include_str!("wind_down_executor.rs"));
        let dispatch = executor
            .find("let passes = tick_passes(action);")
            .expect("tick_once dispatches through tick_passes");
        let after_dispatch = executor.get(dispatch..).expect("a char boundary");
        let guarded = after_dispatch
            .find("if passes.finished_close {")
            .expect("the guarded pass");
        let drain = after_dispatch
            .find("if passes.drain {")
            .expect("the drain pass");
        assert!(guarded < drain, "the guarded pass runs first");
        // Review A2, round 2: the drain arm is handed the guarded pass's
        // result, and it applies both halves of its share.
        assert!(
            after_dispatch
                .contains("wind_down_once(&app, grace, drain_share_after(guarded.as_ref()))"),
            "tick_once hands the drain arm its share of the one budget"
        );
        assert!(
            executor
                .contains("candidates.retain(|(session_id, _)| !share.skip.contains(session_id));")
                && executor.contains("candidates.truncate(share.budget);"),
            "wind_down_once applies the skip set and the remaining budget"
        );
    }

    /// Review item 2: index 0 is re-checked too for `finished_close` — both
    /// eligibility and custody — and a first candidate whose custody went dirty
    /// at the re-check is not closed.
    #[tokio::test]
    async fn finished_close_rechecks_index_zero_and_skips_it_when_dirty_at_recheck() {
        let effects = RecordingEffects::new().eligible("t1").custody(
            "t1",
            CustodyVerdict::Dirty(CustodyDirty::Unpushed {
                path: "/ws/a".to_string(),
                ahead: 1,
            }),
        );
        let outcomes = close_batch(CloseArm::FinishedClose, batch(&["t1"]), &effects).await;
        assert_eq!(outcomes, vec![CandidateOutcome::CustodyNotClean]);
        let calls = effects.calls();
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.starts_with("recheck:") || c.starts_with("custody:"))
                .cloned()
                .collect::<Vec<_>>(),
            vec!["recheck:t1".to_string(), "custody:t1".to_string()]
        );
        assert!(!calls.contains(&"exit:t1".to_string()), "{calls:?}");

        // ...and an index 0 the eligibility re-check can no longer find is not
        // closed either (and its custody is never probed).
        let gone = RecordingEffects::new();
        let outcomes = close_batch(CloseArm::FinishedClose, batch(&["t1"]), &gone).await;
        assert_eq!(outcomes, vec![CandidateOutcome::NoLongerEligible]);
        assert!(!gone
            .calls()
            .iter()
            .any(|c| c.starts_with("custody:") || c.starts_with("exit:")));
    }

    // ── `finished_close_tick`, end to end through the world seam ─────────

    use crate::agent_worktree::custody::coord::CoordOwnership;
    use std::path::{Path, PathBuf};

    /// A custody probe over `/ws/<session id>` trees: every path is its own
    /// root, clean and pushed unless `states` says otherwise.
    #[derive(Default)]
    struct TreeProbe {
        states: HashMap<PathBuf, wind_down::MemberState>,
        probed: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl CustodyProbe for TreeProbe {
        async fn exists(&self, _path: &Path) -> Result<bool, String> {
            Ok(true)
        }
        async fn worktree_root(&self, dir: &Path) -> Result<Option<PathBuf>, String> {
            Ok(Some(dir.to_path_buf()))
        }
        async fn member_state(&self, root: &Path) -> wind_down::MemberState {
            self.probed.lock().unwrap().push(root.display().to_string());
            self.states
                .get(root)
                .cloned()
                .unwrap_or(wind_down::MemberState::Probed {
                    dirty: false,
                    ahead: 0,
                })
        }
        async fn slot_wip_state(&self, _root: &Path, _session_id: &str) -> Option<String> {
            None
        }
        async fn reaped_allocation_state(&self, root: &Path) -> wind_down::MemberState {
            // No transcript here names an allocation tree, so none is reaped.
            wind_down::MemberState::ProbeFailed(format!("{}: not scripted", root.display()))
        }
        async fn transcript_scan(
            &self,
            _session_id: &str,
        ) -> crate::session::transcript_trees::TranscriptScan {
            // Every session here sits in its own tree: its transcript is read
            // whole and names nothing beyond it.
            crate::session::transcript_trees::TranscriptScan {
                dirs: Vec::new(),
                read: wind_down::TranscriptRead {
                    incomplete: None,
                    write_call: None,
                },
            }
        }
    }

    /// A scripted [`FinishedCloseWorld`].
    struct FakeWorld {
        mode: FinishedSessionClose,
        open_records: usize,
        census: Option<(Vec<LiveClaudeProcess>, wind_down_observer::ObservedInputs)>,
        census_calls: std::sync::atomic::AtomicUsize,
        probe: TreeProbe,
        published: std::sync::Mutex<Vec<Vec<(String, CustodyVerdict)>>>,
        effects: RecordingEffects,
        /// When set, the ownership read answers exactly this instead of
        /// marking every candidate's coord session live.
        ownership_override: Option<OwnershipRead>,
        /// What the pass's obligations read answers, by SESSION id. Absent =
        /// a watched body ([`watched_read`]).
        obligations: HashMap<String, ObligationsRead>,
        /// Every session the pass read obligations for, in order.
        obligations_read: std::sync::Mutex<Vec<String>>,
        published_obligations: std::sync::Mutex<Vec<Vec<(String, ObligationsVerdict)>>>,
        /// Every publication's `judged_at_ms`, and when the first read was made.
        stamps: std::sync::Mutex<Vec<i64>>,
        first_read_ms: std::sync::Mutex<Option<i64>>,
    }

    impl FakeWorld {
        /// Finished, idle-past-grace terminal sessions `s-<t>` on panes `<t>`,
        /// with every effect's re-check admitting them.
        fn with_sessions(terminals: &[&str]) -> Self {
            let processes = terminals
                .iter()
                .map(|t| judged(&format!("s-{t}"), &finished_idle(), GRACE_MS))
                .collect();
            let pairs: Vec<(String, String)> = terminals
                .iter()
                .map(|t| (format!("s-{t}"), t.to_string()))
                .collect();
            let refs: Vec<(&str, &str)> = pairs
                .iter()
                .map(|(s, t)| (s.as_str(), t.as_str()))
                .collect();
            let mut effects = RecordingEffects::new();
            for t in terminals {
                effects = effects.eligible(t);
            }
            Self {
                mode: FinishedSessionClose::On,
                open_records: terminals.len(),
                census: Some((processes, observed_with(&refs))),
                census_calls: std::sync::atomic::AtomicUsize::new(0),
                probe: TreeProbe::default(),
                published: std::sync::Mutex::new(Vec::new()),
                effects,
                ownership_override: None,
                obligations: HashMap::new(),
                obligations_read: std::sync::Mutex::new(Vec::new()),
                published_obligations: std::sync::Mutex::new(Vec::new()),
                stamps: std::sync::Mutex::new(Vec::new()),
                first_read_ms: std::sync::Mutex::new(None),
            }
        }
        /// Script the pass's obligations answer for `session_id`.
        fn obligations(mut self, session_id: &str, read: ObligationsRead) -> Self {
            self.obligations.insert(session_id.to_string(), read);
            self
        }
        fn obligations_read(&self) -> Vec<String> {
            self.obligations_read.lock().unwrap().clone()
        }
        fn tree(mut self, session_id: &str, state: wind_down::MemberState) -> Self {
            self.probe
                .states
                .insert(PathBuf::from(format!("/ws/{session_id}")), state);
            self
        }
        fn census_calls(&self) -> usize {
            self.census_calls.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn exits(&self) -> Vec<String> {
            self.effects
                .calls()
                .into_iter()
                .filter(|c| c.starts_with("exit:"))
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl FinishedCloseWorld for FakeWorld {
        type Pass = (Vec<LiveClaudeProcess>, wind_down_observer::ObservedInputs);

        fn mode(&self) -> FinishedSessionClose {
            self.mode
        }
        fn open_terminal_records(&self) -> usize {
            self.open_records
        }
        async fn census(&self) -> Option<Self::Pass> {
            self.census_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(2));
            *self.first_read_ms.lock().unwrap() = Some(Utc::now().timestamp_millis());
            self.census.clone()
        }
        fn census_view<'p>(
            &self,
            pass: &'p Self::Pass,
        ) -> (
            &'p [LiveClaudeProcess],
            &'p wind_down_observer::ObservedInputs,
        ) {
            (&pass.0, &pass.1)
        }
        async fn ownership(&self, claude_session_ids: &[String]) -> OwnershipRead {
            if let Some(read) = &self.ownership_override {
                return read.clone();
            }
            // coord's keyed read answers every candidate with an entry of
            // its own that holds no rows.
            let mut index = CoordOwnership::default();
            index.record_coord_rows(
                claude_session_ids
                    .iter()
                    .map(|s| (s.clone(), format!("coord-{s}"))),
            );
            Ok(index)
        }
        fn workspace_root(&self) -> Option<PathBuf> {
            Some(PathBuf::from("/ws"))
        }
        fn custody_context(
            &self,
            _pass: &Self::Pass,
            session_id: &str,
            _terminal_id: &str,
        ) -> SessionCustodyContext {
            SessionCustodyContext {
                session_dir: Some(PathBuf::from(format!("/ws/{session_id}"))),
                isolated_worktrees: Ok(Vec::new()),
            }
        }
        fn probe(&self) -> &dyn CustodyProbe {
            &self.probe
        }
        fn publish_custody(&self, verdicts: &[(String, CustodyVerdict)], judged_at_ms: i64) {
            self.published.lock().unwrap().push(verdicts.to_vec());
            self.stamps.lock().unwrap().push(judged_at_ms);
        }
        async fn obligations(&self, claude_session_id: &str) -> ObligationsRead {
            self.obligations_read
                .lock()
                .unwrap()
                .push(claude_session_id.to_string());
            self.obligations
                .get(claude_session_id)
                .cloned()
                .unwrap_or_else(watched_read)
        }
        fn publish_obligations(
            &self,
            verdicts: &[(String, ObligationsVerdict)],
            judged_at_ms: i64,
        ) {
            self.stamps.lock().unwrap().push(judged_at_ms);
            self.published_obligations
                .lock()
                .unwrap()
                .push(verdicts.to_vec());
        }
        fn publish_close_guards(&self, views: &[(String, wind_down::CloseGuardView)]) {
            // The world's own publication, which no switch gates; only the
            // batch's goes through `publish_guards`, as in the live world.
            self.effects.guards.lock().unwrap().push(views.to_vec());
        }
        async fn close_clean(
            &self,
            _pass: &Self::Pass,
            clean: Vec<(String, String)>,
            _workspace_root: Option<PathBuf>,
            _ownership: &OwnershipRead,
            _ownership_read_at: Instant,
            publish_guards: bool,
        ) -> Option<Vec<CandidateOutcome>> {
            self.effects
                .publish_guards
                .store(publish_guards, std::sync::atomic::Ordering::SeqCst);
            Some(close_batch(CloseArm::FinishedClose, clean, &self.effects).await)
        }
    }

    async fn tick<W: FinishedCloseWorld>(world: &W) -> FinishedCloseTick {
        tick_with_log(world, &mut ObligationsReadLog::new()).await
    }

    /// One due pass over `world` that carries the obligations-read log on.
    async fn tick_with_log<W: FinishedCloseWorld>(
        world: &W,
        log: &mut ObligationsReadLog,
    ) -> FinishedCloseTick {
        let mut last = None;
        finished_close_tick(
            world,
            ClockVerdict::Trustworthy,
            &mut last,
            log,
            Instant::now(),
            GRACE,
        )
        .await
    }

    // ── The on-demand pass (`POST /terminals/{id}/graceful-exit`) ────────

    /// The door's world is the REAL [`OnePaneWorld`] around the tick's own
    /// world. It judges ONE pane: only `t2` is judged, read for obligations
    /// and closed, although `t1` and `t3` are just as finished. And it
    /// PUBLISHES NOTHING: after a pass that closed, no custody, obligations or
    /// close-guard set was published, from the pass or from its batch, so the
    /// sets `/restart-readiness` serves keep every other pane's verdicts. The
    /// same world unwrapped publishes all three, so these assertions can fail.
    /// A pane the world does not hold is no candidate at all.
    #[tokio::test]
    async fn the_door_world_judges_one_pane_and_publishes_nothing() {
        let world = OnePaneWorld {
            inner: FakeWorld::with_sessions(&["t1", "t2", "t3"]),
            terminal_id: "t2",
        };
        let FinishedCloseTick::Ran {
            judged,
            batched,
            obligations,
            outcomes,
        } = tick(&world).await
        else {
            panic!("a census ran");
        };
        let judged: Vec<&str> = judged.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(judged, vec!["s-t2"]);
        assert_eq!(batched, vec!["s-t2".to_string()]);
        assert_eq!(obligations.len(), 1);
        assert_eq!(outcomes, vec![ATTEMPTED_CLOSED]);
        let inner = &world.inner;
        assert_eq!(inner.obligations_read(), vec!["s-t2".to_string()]);
        assert_eq!(inner.exits(), vec!["exit:t2".to_string()]);
        assert!(
            inner.published.lock().unwrap().is_empty(),
            "custody verdicts were published"
        );
        assert!(
            inner.published_obligations.lock().unwrap().is_empty(),
            "obligations verdicts were published"
        );
        assert!(
            inner.effects.guards.lock().unwrap().is_empty(),
            "close-guard verdicts were published"
        );

        // The control: the tick's world, unwrapped, publishes all three.
        let tick_world = FakeWorld::with_sessions(&["t1", "t2", "t3"]);
        tick(&tick_world).await;
        assert!(!tick_world.published.lock().unwrap().is_empty());
        assert!(!tick_world.published_obligations.lock().unwrap().is_empty());
        assert!(!tick_world.effects.guards.lock().unwrap().is_empty());

        let absent = OnePaneWorld {
            inner: FakeWorld::with_sessions(&["t1", "t2"]),
            terminal_id: "t9",
        };
        let pass = tick(&absent).await;
        // No pane is a candidate, so the tick publishes on its world-level
        // paths. `OnePaneWorld` must swallow all three, or a
        // `not_a_candidate` request would erase the verdicts
        // `/restart-readiness` serves. `FakeWorld` records even an empty
        // publication, so a body that delegates fails here.
        assert!(absent.inner.published.lock().unwrap().is_empty());
        assert!(absent
            .inner
            .published_obligations
            .lock()
            .unwrap()
            .is_empty());
        assert!(absent.inner.effects.guards.lock().unwrap().is_empty());
        assert_eq!(
            pass,
            FinishedCloseTick::Ran {
                judged: Vec::new(),
                batched: Vec::new(),
                obligations: Vec::new(),
                outcomes: Vec::new(),
            }
        );
        assert!(absent.inner.exits().is_empty());
        assert!(absent.inner.obligations_read().is_empty());
        assert_eq!(
            close_now_reply("t9", &pass).result,
            CloseNowResult::NotACandidate
        );
    }

    fn ran(
        custody: CustodyVerdict,
        obligations: Option<ObligationsVerdict>,
        outcome: Option<CandidateOutcome>,
    ) -> FinishedCloseTick {
        FinishedCloseTick::Ran {
            judged: vec![("s-1".to_string(), custody)],
            batched: outcome.map(|_| vec!["s-1".to_string()]).unwrap_or_default(),
            obligations: obligations
                .map(|v| vec![("s-1".to_string(), v)])
                .unwrap_or_default(),
            outcomes: outcome.into_iter().collect(),
        }
    }

    /// Every arm of the door's answer. `closed` needs the attempted close to
    /// have recorded `closed`: one whose exit stuck, or that recorded nothing,
    /// is `not_closed`, and an outcome word comes only with an attempted
    /// close. `custody` and `obligations` are the pass's verdicts and
    /// `candidateOutcome` the batch's re-check, so the two can disagree.
    #[test]
    fn the_door_reports_each_tick_arm_as_one_result_word() {
        let skipped = close_now_reply(
            "t1",
            &FinishedCloseTick::Skipped(SkipReason::NoOpenTerminalRecord),
        );
        assert_eq!(
            (skipped.result, skipped.reason),
            (CloseNowResult::Skipped, Some("no_open_terminal_record"))
        );
        assert_eq!(
            close_now_reply("t1", &FinishedCloseTick::Skipped(SkipReason::Off)).reason,
            Some("off")
        );
        assert_eq!(
            close_now_reply("t1", &FinishedCloseTick::NoCensus).result,
            CloseNowResult::NoCensus
        );

        let watched = ObligationsVerdict::Watched { judged: 2 };
        let closed = close_now_reply(
            "t1",
            &ran(
                CustodyVerdict::Clean,
                Some(watched.clone()),
                Some(ATTEMPTED_CLOSED),
            ),
        );
        assert_eq!(closed.result, CloseNowResult::Closed);
        assert_eq!(closed.claude_session_id.as_deref(), Some("s-1"));
        assert_eq!(closed.candidate_outcome, Some("attempted"));
        assert_eq!(closed.wind_down_outcome, Some(WIND_DOWN_CLOSED));
        assert_eq!(closed.custody.as_deref(), Some("clean"));
        assert!(closed.obligations.is_some());

        for recorded in [Some(WIND_DOWN_EXIT_STUCK), None] {
            let reply = close_now_reply(
                "t1",
                &ran(
                    CustodyVerdict::Clean,
                    Some(watched.clone()),
                    Some(CandidateOutcome::Attempted { recorded }),
                ),
            );
            assert_eq!(reply.result, CloseNowResult::NotClosed, "{recorded:?}");
            assert_eq!(reply.wind_down_outcome, recorded);
        }

        let held = close_now_reply(
            "t1",
            &ran(
                CustodyVerdict::Clean,
                Some(watched.clone()),
                Some(CandidateOutcome::GuardHeld),
            ),
        );
        assert_eq!(held.result, CloseNowResult::NotClosed);
        assert_eq!(held.candidate_outcome, Some("guard_held"));
        assert_eq!(held.wind_down_outcome, None);

        // The pass found custody clean; the re-check before the close did not.
        let rechecked = close_now_reply(
            "t1",
            &ran(
                CustodyVerdict::Clean,
                Some(watched),
                Some(CandidateOutcome::CustodyNotClean),
            ),
        );
        assert_eq!(rechecked.result, CloseNowResult::NotClosed);
        assert_eq!(
            (rechecked.custody.as_deref(), rechecked.candidate_outcome),
            (Some("clean"), Some("custody_not_clean"))
        );

        let dirty = close_now_reply(
            "t1",
            &ran(
                CustodyVerdict::Dirty(CustodyDirty::Uncommitted {
                    path: "/ws/a".to_string(),
                }),
                None,
                None,
            ),
        );
        assert_eq!(dirty.result, CloseNowResult::NotClosed);
        assert_eq!(dirty.candidate_outcome, None);
        assert!(dirty
            .custody
            .as_deref()
            .is_some_and(|c| c.contains("/ws/a")));
        assert_eq!(dirty.obligations, None);
    }

    /// The result words on the wire are the ones the door has always sent,
    /// and the log names each result by the same word.
    #[test]
    fn each_result_is_one_word_on_the_wire_and_in_the_log() {
        for (result, word) in [
            (CloseNowResult::Closed, "closed"),
            (CloseNowResult::NotClosed, "not_closed"),
            (CloseNowResult::NotACandidate, "not_a_candidate"),
            (CloseNowResult::Skipped, "skipped"),
            (CloseNowResult::NoCensus, "no_census"),
            (CloseNowResult::Busy, "busy"),
        ] {
            assert_eq!(
                serde_json::to_value(result).unwrap(),
                serde_json::json!(word)
            );
            assert_eq!(result.word(), word);
        }
        let reply = serde_json::to_value(CloseNowReply::bare(
            "t1",
            CloseNowResult::NotACandidate,
            None,
        ))
        .unwrap();
        assert_eq!(reply["terminalId"], "t1");
        assert_eq!(reply["result"], "not_a_candidate");
    }

    /// The door never waits on another pass for long: while the pass lock is
    /// held (by the tick, or by another request) it answers `busy` after the
    /// wait, and takes the lock once it is free.
    #[tokio::test(start_paused = true)]
    async fn the_door_waits_for_a_running_pass_and_then_answers_busy() {
        let held = close_pass().lock().await;
        assert!(acquire_close_pass(CLOSE_NOW_LOCK_WAIT).await.is_none());
        drop(held);
        assert!(acquire_close_pass(CLOSE_NOW_LOCK_WAIT).await.is_some());
    }

    /// Both passes take the ONE pass lock and HOLD it: the tick for its whole
    /// body, the door's pass before it judges anything. A text check over the
    /// executable lines, like the kill-path tripwire: an edit that drops either
    /// lock, or binds it to `_` (which drops the guard at once), fails here.
    #[test]
    fn the_tick_and_the_door_take_the_one_pass_lock() {
        let executor = executable_lines(include_str!("wind_down_executor.rs"));
        // One top-level fn: from its signature to the next line that starts
        // in column 0 with a letter or `#` (the next item; a body's lines are
        // indented and its closing brace is not a letter).
        let body = |start: &str| -> String {
            let from = executor
                .find(start)
                .unwrap_or_else(|| panic!("`{start}` is gone"));
            // `str::get` rather than indexing: the offsets come from `find`
            // and `match_indices`, so they sit on char boundaries, but
            // `clippy::string_slice` is denied in test code too.
            let rest = executor
                .get(from..)
                .expect("`find` returns a char boundary");
            let end = rest
                .match_indices('\n')
                .map(|(i, _)| i + 1)
                .find(|&i| {
                    rest.get(i..)
                        .and_then(|s| s.chars().next())
                        .is_some_and(|c| c.is_ascii_alphabetic() || c == '#')
                })
                .unwrap_or(rest.len());
            rest.get(..end)
                .expect("`match_indices` returns a char boundary")
                .to_string()
        };
        let tick = body("async fn tick_once(");
        assert!(
            tick.contains("let _pass = close_pass().lock().await;"),
            "{tick}"
        );
        let door = body("pub(crate) async fn close_one_now(");
        assert!(
            door.contains("one_pane_pass(app, terminal_id).await"),
            "the door runs its pass through the locked one: {door}"
        );
        let pass = body("async fn one_pane_pass(");
        let locked = pass
            .find("let Some(_pass) = acquire_close_pass(CLOSE_NOW_LOCK_WAIT).await")
            .unwrap_or_else(|| panic!("the door's pass holds no pass lock: {pass}"));
        let judged = pass
            .find("finished_close_tick(")
            .expect("the door runs the arm's own pass");
        assert!(locked < judged, "the door takes the lock before it judges");
    }

    // ── A closed session's transcript and custody record survive ─────────

    /// The spellings of a deletion no module of the `finished_close` close
    /// path may make: a file removed, renamed or truncated, or a worktree
    /// removed or pruned. A session's transcript lives under the account
    /// config dir and its WIP custody record in its worktree's git dir; the
    /// close path touches neither, and this pins it.
    const DELETIONS: [&str; 8] = [
        "remove_file",
        "remove_dir",
        "fs::rename",
        "set_len",
        "File::create",
        "\"worktree\"",
        "worktree remove",
        "\"prune\"",
    ];

    fn deletions_in(body: &str) -> Vec<&'static str> {
        DELETIONS
            .iter()
            .copied()
            .filter(|d| body.contains(d))
            .collect()
    }

    /// A module's production half: everything before its column-0 test
    /// module, with comment lines dropped. Unlike [`executable_lines`], an
    /// item-level `#[cfg(test)]` (a test-only constructor or fixture) does not
    /// end it, so the whole production half is read: in `graceful_exit.rs` the
    /// first such attribute (a test-only constructor) sits a third of the way
    /// through it.
    fn production_half(src: &str) -> String {
        let end = src
            .match_indices("\n#[cfg(test)]\n")
            .map(|(i, m)| (i, i + m.len()))
            .find(|&(_, after)| {
                let next = src.get(after..).unwrap_or_default();
                ["mod ", "pub mod ", "pub(crate) mod "]
                    .iter()
                    .any(|m| next.starts_with(m))
            })
            .map_or(src.len(), |(i, _)| i);
        // `str::get` rather than indexing (`clippy::string_slice` is
        // denied): `match_indices` returns char boundaries.
        src.get(..end)
            .expect("`match_indices` returns a char boundary")
            .lines()
            .filter(|line| {
                let t = line.trim_start();
                !(t.starts_with("//") || t.starts_with("/*") || t.starts_with('*'))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Phase 6's acceptance, "a closed session's transcript and custody record
    /// survive the close", for the arm's own modules: none of them spells a
    /// file removal, rename or truncation, or a worktree removal or prune
    /// ([`DELETIONS`]). The scan reads each module's own source, not what the
    /// modules it calls do. Writes are not scanned: the one file these modules
    /// write is the executor's stopped-by-drain set, replaced whole through
    /// `crate::fs_atomic::atomic_write`, which is neither a transcript nor a
    /// custody record. The pane close they end in deletes exactly one thing,
    /// the pane's install-intercept shim dir; the test below pins its reach.
    #[test]
    fn the_close_path_deletes_no_transcript_and_no_custody_record() {
        // Each module with an item late in its production half: present only
        // when the strip kept the whole half, so the scan cannot pass on a
        // truncated read.
        for (name, src, late_item) in [
            (
                "wind_down_executor",
                include_str!("wind_down_executor.rs"),
                "pub(crate) async fn wind_down_exit(",
            ),
            (
                "wind_down_observer",
                include_str!("wind_down_observer.rs"),
                "async fn reaped_branch_commits(",
            ),
            (
                "finished_close",
                include_str!("finished_close.rs"),
                "pub fn describe(",
            ),
            (
                "finished_close_guard",
                include_str!("finished_close_guard.rs"),
                "pub fn describe_arms(",
            ),
            (
                "graceful_exit",
                include_str!("../terminal/graceful_exit.rs"),
                "fn millis(",
            ),
            (
                "close_authority",
                include_str!("../terminal/close_authority.rs"),
                "fn for_finished_close(",
            ),
            (
                "finished_close_door",
                include_str!("../mcp/finished_close_door.rs"),
                "pub fn routes(",
            ),
        ] {
            let body = production_half(src);
            assert!(
                body.contains(late_item),
                "{name}: the strip lost `{late_item}`"
            );
            assert_eq!(deletions_in(&body), Vec::<&str>::new(), "{name}");
        }
        // The scan is not vacuous: each forbidden spelling, planted in a
        // close-path module, is caught.
        let executor = production_half(include_str!("wind_down_executor.rs"));
        for planted in [
            "let _ = std::fs::remove_file(&transcript);",
            "let _ = std::fs::remove_dir_all(&worktree);",
            "git(&[\"worktree\", \"remove\", path]);",
        ] {
            let mutated = format!("{executor}\n{planted}");
            assert!(!deletions_in(&mutated).is_empty(), "{planted}");
        }
    }

    /// The pane close removes only the pane's own install-intercept shim dir:
    /// a sibling pane's shim dir, a transcript and a worktree's custody record
    /// beside it are untouched.
    #[test]
    fn the_pane_close_removes_only_its_own_shim_dir() {
        use crate::install_effects_producer::intercept::shim_materializer;
        let root = tempfile::tempdir().expect("tempdir");
        let base = root.path();
        let own = base.join("qontinui-shim-t1");
        let sibling = base.join("qontinui-shim-t2");
        let transcript = base.join("projects").join("ws").join("s-1.jsonl");
        let custody = base
            .join("wt")
            .join(".git")
            .join("qontinui-wip-custody.json");
        for dir in [&own, &sibling] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("git"), b"shim").unwrap();
        }
        for (file, bytes) in [
            (&transcript, &b"{\"type\":\"user\"}\n"[..]),
            (&custody, b"{}"),
        ] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, bytes).unwrap();
        }

        shim_materializer::cleanup(base, "t1");

        assert!(!own.exists(), "the pane's own shim dir is removed");
        assert!(sibling.join("git").exists());
        assert_eq!(
            std::fs::read(&transcript).unwrap(),
            b"{\"type\":\"user\"}\n"
        );
        assert_eq!(std::fs::read(&custody).unwrap(), b"{}");
    }

    /// THE ARMING TEST for review item 3: entered through
    /// `finished_close_tick`, the function `tick_once` → `finished_close_once`
    /// runs. A clean candidate reaches the close; a Dirty and an Unknown one
    /// NEVER reach `wind_down_one`, and every verdict is published.
    #[tokio::test]
    async fn finished_close_tick_closes_only_custody_clean_candidates() {
        let world = FakeWorld::with_sessions(&["t1", "t2", "t3"])
            .tree(
                "s-t2",
                wind_down::MemberState::Probed {
                    dirty: true,
                    ahead: 0,
                },
            )
            .tree(
                "s-t3",
                wind_down::MemberState::ProbeFailed("git status timed out".to_string()),
            );
        let report = tick(&world).await;

        assert_eq!(world.exits(), vec!["exit:t1".to_string()]);
        let FinishedCloseTick::Ran {
            judged, outcomes, ..
        } = report
        else {
            panic!("the census should have run: {report:?}");
        };
        assert_eq!(
            judged
                .iter()
                .map(|(s, v)| (s.as_str(), v.as_str()))
                .collect::<Vec<_>>(),
            vec![("s-t1", "clean"), ("s-t2", "dirty"), ("s-t3", "unknown")]
        );
        assert_eq!(outcomes, vec![ATTEMPTED_CLOSED]);
        assert_eq!(world.published.lock().unwrap().clone(), vec![judged]);
        assert!(world
            .effects
            .calls()
            .contains(&"record_outcome:s-t1:finished_close".to_string()));
    }

    #[tokio::test]
    async fn finished_close_tick_in_shadow_closes_nothing() {
        let mut world = FakeWorld::with_sessions(&["t1"]);
        world.mode = FinishedSessionClose::Shadow;
        world.effects = RecordingEffects::new()
            .eligible("t1")
            .admissions(&[Admission::Shadow]);
        let report = tick(&world).await;
        assert!(world.exits().is_empty(), "{:?}", world.effects.calls());
        assert!(world
            .effects
            .calls()
            .contains(&"would_close:t1:clean".to_string()));
        assert!(matches!(
            report,
            FinishedCloseTick::Ran { ref outcomes, .. } if outcomes == &[CandidateOutcome::Shadowed]
        ));
    }

    /// An empty lifecycle store does NO census, and an `off` arm does none
    /// either — and clears what it published while it was on.
    #[tokio::test]
    async fn finished_close_tick_with_an_empty_store_or_off_does_no_census() {
        let mut empty = FakeWorld::with_sessions(&["t1"]);
        empty.open_records = 0;
        assert_eq!(
            tick(&empty).await,
            FinishedCloseTick::Skipped(SkipReason::NoOpenTerminalRecord)
        );
        assert_eq!(empty.census_calls(), 0);
        assert!(empty.exits().is_empty());

        let mut off = FakeWorld::with_sessions(&["t1"]);
        off.mode = FinishedSessionClose::Off;
        assert_eq!(
            tick(&off).await,
            FinishedCloseTick::Skipped(SkipReason::Off)
        );
        assert_eq!(off.census_calls(), 0);
        assert_eq!(off.published.lock().unwrap().clone(), vec![Vec::new()]);
    }

    // ── The REMOTE half of `closeable`: coord's obligations ──────────────
    //
    // Plan `2026-10-18-a-finished-session-is-safe-to-close-when-nothing-lives-only-in-it-and-coord-owns-whether-its-watchers-work`,
    // Phase 6. Each test enters through `finished_close_tick`, the function
    // `tick_once` runs, so deleting the call that consults the obligations gate
    // fails here and not only in the pure gate's own tests.

    /// A coord obligations answer shaped like `session_obligations_core`'s:
    /// every tracked source `read`, `spawned_followup` `not_tracked`.
    fn obligations_body(
        prs: serde_json::Value,
        gates: serde_json::Value,
        worktrees: serde_json::Value,
    ) -> serde_json::Value {
        serde_json::json!({
            "claude_code_session_id": "11111111-1111-1111-1111-111111111111",
            "all_tracked_sources_read": true,
            "session_proven_in_tenant": true,
            "prs": {"coverage": "read", "items": prs, "truncated": false},
            "gates": {"coverage": "read", "items": gates, "truncated": false},
            "worktrees": {"coverage": "read", "items": worktrees, "truncated": false},
            "work_units": {"coverage": "read", "items": [], "truncated": false},
            "findings": {"coverage": "read", "items": [], "truncated": false},
            "spawned_followup": {"coverage": "not_tracked", "note": "n", "items": []},
        })
    }

    fn gate_obligation(verdict: &str) -> serde_json::Value {
        serde_json::json!({
            "item": {"gate_id": "g-1"}, "verdict": verdict,
            "reasons": ["the gate is muted"], "attribution": "proven",
        })
    }

    /// A body whose `n` gates are all watched, and which names no worktree.
    fn watched_n(n: usize) -> ObligationsRead {
        let gates: Vec<serde_json::Value> = (0..n).map(|_| gate_obligation("watched")).collect();
        Ok(obligations_body(
            serde_json::json!([]),
            serde_json::json!(gates),
            serde_json::json!([]),
        ))
    }

    /// The default the doubles answer: one watched gate, no worktree.
    fn watched_read() -> ObligationsRead {
        watched_n(1)
    }

    fn unwatched() -> ObligationsRead {
        Ok(obligations_body(
            serde_json::json!([]),
            serde_json::json!([gate_obligation("not_watched")]),
            serde_json::json!([]),
        ))
    }

    /// (a) A finished, idle session whose custody is clean AND whose every
    /// obligation is watched is closed.
    #[tokio::test]
    async fn a_finished_idle_session_with_watched_obligations_and_clean_custody_is_closed() {
        let world = FakeWorld::with_sessions(&["t1"]).obligations("s-t1", watched_n(3));
        let FinishedCloseTick::Ran {
            judged,
            obligations,
            outcomes,
            ..
        } = tick(&world).await
        else {
            panic!("the census should have run");
        };
        assert_eq!(world.exits(), vec!["exit:t1".to_string()]);
        assert_eq!(judged[0].1.as_str(), "clean");
        assert_eq!(obligations[0].1.as_str(), "watched");
        assert_eq!(outcomes, vec![ATTEMPTED_CLOSED]);
        assert_eq!(
            world.published_obligations.lock().unwrap().clone(),
            vec![obligations]
        );
    }

    /// (b) An unwatched obligation keeps a custody-clean session open, and the
    /// verdict is published for `/restart-readiness`.
    #[tokio::test]
    async fn an_unwatched_obligation_is_never_closed_over() {
        let world = FakeWorld::with_sessions(&["t1", "t2"]).obligations("s-t1", unwatched());
        let FinishedCloseTick::Ran {
            judged,
            obligations,
            outcomes,
            ..
        } = tick(&world).await
        else {
            panic!("the census should have run");
        };
        // t1 never reaches the batch; t2, watched, does.
        assert_eq!(world.exits(), vec!["exit:t2".to_string()]);
        assert_eq!(outcomes, vec![ATTEMPTED_CLOSED]);
        assert_eq!(judged.len(), 2);
        assert_eq!(
            obligations
                .iter()
                .map(|(s, v)| (s.as_str(), v.as_str()))
                .collect::<Vec<_>>(),
            vec![("s-t1", "unwatched"), ("s-t2", "watched")]
        );
        assert_eq!(obligations[0].1.reason(), Some("not_watched"));
    }

    /// (c) An obligations read that failed is UNKNOWN, and UNKNOWN never
    /// closes — the session is not "closeable by default" because coord did
    /// not answer.
    #[tokio::test]
    async fn an_unreadable_obligations_read_is_unknown_and_closes_nothing() {
        let world = FakeWorld::with_sessions(&["t1"])
            .obligations("s-t1", Err("GET …: operation timed out".to_string()));
        let FinishedCloseTick::Ran {
            obligations,
            outcomes,
            ..
        } = tick(&world).await
        else {
            panic!("the census should have run");
        };
        assert!(world.exits().is_empty(), "{:?}", world.effects.calls());
        assert!(outcomes.is_empty());
        assert_eq!(obligations[0].1.as_str(), "unknown");
        assert_eq!(obligations[0].1.reason(), Some("obligations_unreadable"));
        // The batch was never entered, so no re-check ran either.
        assert!(!world
            .effects
            .calls()
            .iter()
            .any(|c| c.starts_with("obligations:")));
    }

    /// (d) A dirty custody is still not eligible — and it never costs a coord
    /// read: the local half is asked first and gates the remote one.
    #[tokio::test]
    async fn dirty_custody_still_blocks_and_is_never_sent_to_coord() {
        let world = FakeWorld::with_sessions(&["t1", "t2"])
            .tree(
                "s-t1",
                wind_down::MemberState::Probed {
                    dirty: true,
                    ahead: 0,
                },
            )
            // Even a fully watched answer cannot rescue it.
            .obligations("s-t1", watched_n(9));
        let FinishedCloseTick::Ran {
            judged,
            obligations,
            ..
        } = tick(&world).await
        else {
            panic!("the census should have run");
        };
        assert_eq!(world.exits(), vec!["exit:t2".to_string()]);
        assert_eq!(judged[0].1.as_str(), "dirty");
        assert_eq!(world.obligations_read(), vec!["s-t2".to_string()]);
        assert_eq!(
            obligations
                .iter()
                .map(|(s, _)| s.as_str())
                .collect::<Vec<_>>(),
            vec!["s-t2"],
            "a dirty session carries no obligations verdict at all"
        );
    }

    /// One unreadable read is the coord door being down: the rest of the pass
    /// does not wait out the same deadline once per candidate. Each is UNKNOWN.
    #[tokio::test]
    async fn after_one_failed_obligations_read_the_pass_stops_asking() {
        let world = FakeWorld::with_sessions(&["t1", "t2", "t3"])
            .obligations("s-t1", Err("GET …: operation timed out".to_string()));
        let FinishedCloseTick::Ran { obligations, .. } = tick(&world).await else {
            panic!("the census should have run");
        };
        assert_eq!(world.obligations_read(), vec!["s-t1".to_string()]);
        assert_eq!(obligations.len(), 3);
        for (session, verdict) in &obligations {
            assert_eq!(
                verdict.reason(),
                Some("obligations_unreadable"),
                "{session}"
            );
        }
        assert!(obligations[1].1.detail().unwrap().contains("earlier read"));
        assert!(world.exits().is_empty());
    }

    /// The re-check at the batch: obligations that were watched when the pass
    /// read them but are not when the candidate's turn comes are not closed.
    #[tokio::test]
    async fn obligations_are_re_read_immediately_before_every_close() {
        let effects = RecordingEffects::new()
            .eligible("t1")
            .eligible("t2")
            .obligations("t2", unwatched());
        let outcomes = close_batch(CloseArm::FinishedClose, batch(&["t1", "t2"]), &effects).await;
        assert_eq!(
            outcomes,
            vec![ATTEMPTED_CLOSED, CandidateOutcome::ObligationsNotWatched]
        );
        let calls = effects.calls();
        assert!(calls.contains(&"exit:t1".to_string()), "{calls:?}");
        assert!(!calls.contains(&"exit:t2".to_string()), "{calls:?}");
        // #2981 review concern 2: the slow coord read comes FIRST, and the
        // local re-checks — eligibility, then custody — sit next to the close.
        let at = |needle: &str| calls.iter().position(|c| c == needle).unwrap();
        assert!(at("obligations:t1") < at("messages:t1"), "{calls:?}");
        assert!(at("messages:t1") < at("recheck:t1"), "{calls:?}");
        assert!(at("recheck:t1") < at("custody:t1"), "{calls:?}");
        assert!(at("custody:t1") < at("transcript:t1"), "{calls:?}");
        // Only the arm's local admission re-read (review A1) sits between the
        // last guard input and the exit.
        assert_eq!(
            at("exit:t1"),
            at("transcript:t1") + 2,
            "only local reads sit between the custody re-check and the exit: {calls:?}"
        );
        assert_eq!(
            calls[at("transcript:t1") + 1],
            "admitted?:finished_close",
            "{calls:?}"
        );

        // Unknown at the re-check is no better.
        let unknown = RecordingEffects::new()
            .eligible("t1")
            .obligations("t1", Err("503".to_string()));
        let outcomes = close_batch(CloseArm::FinishedClose, batch(&["t1"]), &unknown).await;
        assert_eq!(outcomes, vec![CandidateOutcome::ObligationsNotWatched]);
        assert!(!unknown.calls().contains(&"exit:t1".to_string()));
    }

    /// #2981 review concern 2: at the re-check the coord read is made FIRST,
    /// so dirty custody still blocks — after it — and the drain arm never
    /// consults obligations at all.
    #[tokio::test]
    async fn the_recheck_reads_obligations_first_and_never_for_the_drain() {
        let dirty = RecordingEffects::new().eligible("t1").custody(
            "t1",
            CustodyVerdict::Dirty(wind_down::CustodyDirty::Uncommitted {
                path: "/ws/a".to_string(),
            }),
        );
        let outcomes = close_batch(CloseArm::FinishedClose, batch(&["t1"]), &dirty).await;
        assert_eq!(outcomes, vec![CandidateOutcome::CustodyNotClean]);
        let calls: Vec<String> = dirty
            .calls()
            .into_iter()
            .filter(|c| !c.starts_with("admitted?:"))
            .collect();
        assert_eq!(
            calls,
            vec![
                "obligations:t1",
                "messages:t1",
                "recheck:t1",
                "custody:t1",
                "transcript:t1"
            ],
            "the coord reads precede the local re-checks"
        );

        let drain = RecordingEffects::new()
            .eligible("t1")
            .eligible("t2")
            .obligations("t1", unwatched());
        let outcomes = close_batch(CloseArm::Drain, batch(&["t1", "t2"]), &drain).await;
        assert_eq!(outcomes, vec![ATTEMPTED_CLOSED, ATTEMPTED_CLOSED]);
        assert!(!drain.calls().iter().any(|c| c.starts_with("obligations:")));
    }

    /// An off arm clears what it published, obligations included.
    #[tokio::test]
    async fn an_off_arm_clears_published_obligations() {
        let mut off = FakeWorld::with_sessions(&["t1"]);
        off.mode = FinishedSessionClose::Off;
        let _ = tick(&off).await;
        assert_eq!(
            off.published_obligations.lock().unwrap().clone(),
            vec![Vec::new()]
        );
    }

    // ── #2981 review concerns 3, 4 and 5 ─────────────────────────────────

    /// Concern 3: a worktree coord's obligations read attributes to the
    /// session that the custody gate did not cover makes a watched answer
    /// UNKNOWN; a covered one — exactly, or by coord's relative ledger path —
    /// does not; and a row with no path is never matched.
    #[test]
    fn a_coord_worktree_custody_did_not_probe_makes_watched_obligations_unknown() {
        let body = |path: serde_json::Value| -> ObligationsRead {
            Ok(obligations_body(
                serde_json::json!([]),
                serde_json::json!([gate_obligation("watched")]),
                serde_json::json!([{"agent_id": "a", "repo": "r", "branch": "b",
                                    "worktree_path": path, "status": "active",
                                    "attribution": "proven"}]),
            ))
        };
        let covered = vec!["/ws/agent-worktrees/a1/qontinui-runner".to_string()];

        let outside = judge_obligations(
            &body(serde_json::json!("/ws/agent-worktrees/zz/qontinui-runner")),
            &covered,
        );
        assert_eq!(outside.as_str(), "unknown");
        assert_eq!(outside.reason(), Some("worktree_not_probed"));
        assert!(outside.detail().unwrap().contains("zz"), "{outside:?}");

        for matched in [
            serde_json::json!("/ws/agent-worktrees/a1/qontinui-runner"),
            serde_json::json!("agent-worktrees/a1/qontinui-runner"),
            serde_json::json!("\\ws\\agent-worktrees\\a1\\qontinui-runner\\"),
        ] {
            assert!(
                judge_obligations(&body(matched.clone()), &covered).is_watched(),
                "{matched}"
            );
        }
        for absent in [
            serde_json::Value::Null,
            serde_json::json!(""),
            serde_json::json!(7),
        ] {
            assert_eq!(
                judge_obligations(&body(absent.clone()), &covered).reason(),
                Some("worktree_not_probed"),
                "{absent}"
            );
        }
        // Nothing covered at all (a double, or a gather that stopped early):
        // only an empty `worktrees` block is admitted.
        assert!(judge_obligations(&watched_read(), &[]).is_watched());
        assert_eq!(
            judge_obligations(
                &body(serde_json::json!("/ws/agent-worktrees/a1/qontinui-runner")),
                &[]
            )
            .reason(),
            Some("worktree_not_probed")
        );
        // It only ever withholds: an unwatched or unreadable answer keeps its
        // own, more specific verdict.
        assert_eq!(judge_obligations(&unwatched(), &[]).as_str(), "unwatched");
        assert_eq!(
            judge_obligations(&Err("503".to_string()), &covered).reason(),
            Some("obligations_unreadable")
        );
    }

    /// Concern 3 end to end: a candidate whose coord answer names a tree its
    /// custody gather never covered is not closed; one naming the tree custody
    /// probed (`/ws/<session>` in [`FakeWorld`]) is.
    #[tokio::test]
    async fn finished_close_tick_never_closes_over_a_coord_worktree_custody_did_not_probe() {
        let naming = |path: &str| -> ObligationsRead {
            Ok(obligations_body(
                serde_json::json!([]),
                serde_json::json!([]),
                serde_json::json!([{"worktree_path": path, "status": "active"}]),
            ))
        };
        let world = FakeWorld::with_sessions(&["t1", "t2"])
            .obligations("s-t1", naming("/ws/elsewhere"))
            .obligations("s-t2", naming("/ws/s-t2"));
        let FinishedCloseTick::Ran { obligations, .. } = tick(&world).await else {
            panic!("the census should have run");
        };
        assert_eq!(obligations[0].1.reason(), Some("worktree_not_probed"));
        assert!(obligations[1].1.is_watched(), "{obligations:?}");
        assert_eq!(world.exits(), vec!["exit:t2".to_string()]);
    }

    /// Concern 4: a pass makes at most [`OBLIGATIONS_READS_PER_PASS`] coord
    /// reads, however many custody-clean candidates stay unwatched; the rest
    /// are UNKNOWN (`obligations_deferred`), never watched.
    #[tokio::test]
    async fn a_pass_makes_at_most_its_budget_of_obligations_reads() {
        let ids: Vec<String> = (0..OBLIGATIONS_READS_PER_PASS + 3)
            .map(|i| format!("t{i}"))
            .collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut world = FakeWorld::with_sessions(&refs);
        for id in &ids {
            world = world.obligations(&format!("s-{id}"), unwatched());
        }
        let FinishedCloseTick::Ran { obligations, .. } = tick(&world).await else {
            panic!("the census should have run");
        };
        assert_eq!(world.obligations_read().len(), OBLIGATIONS_READS_PER_PASS);
        assert_eq!(obligations.len(), ids.len());
        assert!(obligations[..OBLIGATIONS_READS_PER_PASS]
            .iter()
            .all(|(_, v)| v.as_str() == "unwatched"));
        for (session, verdict) in &obligations[OBLIGATIONS_READS_PER_PASS..] {
            assert_eq!(verdict.reason(), Some("obligations_deferred"), "{session}");
        }
        assert!(world.exits().is_empty());
    }

    /// Both halves carry one stamp, taken before the pass's first read.
    #[tokio::test]
    async fn verdicts_are_stamped_with_the_start_of_the_pass() {
        let world = FakeWorld::with_sessions(&["t1"]);
        let _ = tick(&world).await;
        let stamps = world.stamps.lock().unwrap().clone();
        let first_read = world.first_read_ms.lock().unwrap().expect("a read");
        assert_eq!(stamps.len(), 2, "{stamps:?}");
        assert_eq!(stamps[0], stamps[1]);
        assert!(stamps[0] < first_read, "{} vs {first_read}", stamps[0]);
    }

    /// Sessions that stay unwatched do not keep the budget: the next pass
    /// reads the ones the last pass deferred, so a watched session behind a
    /// full budget of stuck ones is reached and closed.
    #[tokio::test]
    async fn a_later_pass_reads_the_sessions_the_last_one_deferred() {
        let ids: Vec<String> = (0..OBLIGATIONS_READS_PER_PASS + 1)
            .map(|i| format!("t{i}"))
            .collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut world = FakeWorld::with_sessions(&refs);
        for id in &ids[..OBLIGATIONS_READS_PER_PASS] {
            world = world.obligations(&format!("s-{id}"), unwatched());
        }
        let behind = format!("t{OBLIGATIONS_READS_PER_PASS}");
        let mut log = ObligationsReadLog::new();

        let _ = tick_with_log(&world, &mut log).await;
        assert!(!world.obligations_read().contains(&format!("s-{behind}")));
        assert!(world.exits().is_empty());

        let _ = tick_with_log(&world, &mut log).await;
        assert_eq!(world.exits(), vec![format!("exit:{behind}")]);
    }

    #[test]
    fn longest_unread_first_orders_by_last_read_and_forgets_the_gone() {
        let pair = |s: &str| (s.to_string(), format!("term-{s}"));
        let t0 = Instant::now();
        let mut log = ObligationsReadLog::from([
            ("a".to_string(), t0 + Duration::from_secs(2)),
            ("b".to_string(), t0 + Duration::from_secs(1)),
            ("gone".to_string(), t0),
        ]);
        let ordered =
            longest_unread_first(vec![pair("a"), pair("b"), pair("c"), pair("d")], &mut log);
        assert_eq!(ordered, vec![pair("c"), pair("d"), pair("b"), pair("a")]);
        assert!(!log.contains_key("gone"));
        assert_eq!(log.len(), 2);
    }

    /// Concern 5: the PRODUCTION judge — the one the live pass and the live
    /// re-check both run — over coord bodies shaped as `session_obligations_core`
    /// serves them (recorded shapes: a PR card's `facts`, a gate's `reasons`,
    /// `attribution`, `sources`). The doubles above supply a body, so this is
    /// the same function [`close_batch`] and [`finished_close_tick`] call.
    #[test]
    fn the_production_obligations_judge_over_recorded_coord_bodies() {
        let recorded = |prs: &str, gates: &str| -> serde_json::Value {
            let text = format!(
                r#"{{
                  "claude_code_session_id": "d30f7c5f-0000-4000-8000-000000000001",
                  "all_tracked_sources_read": true,
                  "session_windows": [{{"device_id": "d", "started_at": "2026-11-15T10:00:00Z", "closed_at": null}}],
                  "session_proven_in_tenant": true,
                  "prs": {{"coverage": "read", "items": {prs}, "count": 0, "truncated": false}},
                  "gates": {{"coverage": "read", "items": {gates}, "count": 0, "truncated": false}},
                  "worktrees": {{"coverage": "read", "items": [], "count": 0, "truncated": false}},
                  "work_units": {{"coverage": "read", "items": [], "count": 0, "truncated": false}},
                  "findings": {{"coverage": "read", "items": [], "count": 0, "truncated": false}},
                  "spawned_followup": {{"coverage": "not_tracked", "note": "coord records no spawned-follow-up edge", "items": []}},
                  "note": "Each source's coverage is read only when every query behind it ran."
                }}"#
            );
            serde_json::from_str(&text).expect("a recorded body parses")
        };
        // Phase 0's d30f7c5f shape: every gate retired, no PRs.
        let retired = r#"[{"item": {"gate_id": "6a771def-e097-40e5-96f4-0bddefcd3c34"}, "verdict": "retired",
                           "reasons": ["the gate cleared and its continuation reported work_completed"],
                           "facts": {"state": "cleared"}, "attribution": "proven"}]"#;
        let watched_pr = r#"[{"item": {"repo": "qontinui/qontinui-runner", "pr_number": 2981}, "verdict": "watched",
                              "reasons": ["CI is running"], "attribution": "proven", "sources": ["authored"],
                              "facts": {"repo": "qontinui/qontinui-runner", "pr_number": 2981, "pr_state": "open",
                                        "head_sha": "e605bb893", "confidence": "fresh", "checks": []}}]"#;
        let v = judge_obligations(&Ok(recorded(watched_pr, retired)), &[]);
        assert_eq!(v, ObligationsVerdict::Watched { judged: 2 });

        // Phase 0's 5472e347 shape: not_watched items whose attribution is
        // uncertain — UNKNOWN, never a definite owed word, never watched.
        let uncertain = r#"[{"item": {"gate_id": "7d2ddc08-11ec-4c8b-a019-44af6c128414"}, "verdict": "not_watched",
                             "reasons": ["no continuation and no live owner"], "attribution": "uncertain"}]"#;
        let v = judge_obligations(&Ok(recorded("[]", uncertain)), &[]);
        assert_eq!(v.reason(), Some("item_unknown"));
        assert!(
            v.detail().unwrap().contains("attribution uncertain"),
            "{v:?}"
        );

        // Phase 0's 9c869e35 shape: a proven not_watched item.
        let proven = uncertain.replace("\"uncertain\"", "\"proven\"");
        assert_eq!(
            judge_obligations(&Ok(recorded("[]", &proven)), &[]).as_str(),
            "unwatched"
        );

        // A degraded source: its list is not evidence of absence.
        let mut degraded = recorded("[]", retired);
        degraded["all_tracked_sources_read"] = serde_json::json!(false);
        degraded["gates"]["coverage"] = serde_json::json!("degraded");
        assert_eq!(
            judge_obligations(&Ok(degraded), &[]).reason(),
            Some("sources_not_read")
        );

        // The read ran as a tenant that cannot place the session: every list
        // is empty, and that is the absence of a session, not of obligations.
        let mut unproven = recorded("[]", "[]");
        unproven["session_proven_in_tenant"] = serde_json::json!(false);
        assert_eq!(
            judge_obligations(&Ok(unproven), &[]).reason(),
            Some("session_not_proven")
        );
    }

    // ── The close guard at its call site (plan 2026-11-16-…, Phase 1) ────

    fn pr_waiting_on_ci() -> ObligationsRead {
        Ok(obligations_body(
            serde_json::json!([{
                "item": {"repo": "o/r", "pr_number": 7}, "verdict": "watched",
                "attribution": "proven",
                "facts": {"pr_state": "open", "head_sha": "abc", "confidence": "fresh",
                          "checks": [{"name": "ci", "status": "in_progress",
                                      "conclusion": null, "coord_gate": false}]},
            }]),
            serde_json::json!([]),
            serde_json::json!([]),
        ))
    }

    /// Every non-`Close` guard verdict — a pending first verdict, a revival,
    /// an undelivered message, an unreadable transcript — stops the close
    /// BEFORE `wind_down_one`, and each verdict is published; a `Close`
    /// verdict reaches it.
    #[tokio::test]
    async fn a_non_close_guard_verdict_never_reaches_wind_down_one() {
        let effects = RecordingEffects::new()
            .eligible("t1")
            .eligible("t2")
            .eligible("t3")
            .eligible("t4")
            .obligations("t1", pr_waiting_on_ci())
            .transcript(
                "t2",
                Ok(TranscriptFacts {
                    last_prompt_ms: Some(FINISHED_AT_MS + 60_000),
                    ..quiet_facts()
                }),
            )
            .messages(
                "t3",
                Ok(vec![finished_close_guard::PendingMessage {
                    message_id: "m1".to_string(),
                    to_session: "s-t3".to_string(),
                    owner: Some("s-t3".to_string()),
                    session_filtered: false,
                }]),
            )
            .transcript("t4", Err("no transcript".to_string()));
        let outcomes = close_batch(
            CloseArm::FinishedClose,
            batch(&["t1", "t2", "t3", "t4"]),
            &effects,
        )
        .await;
        assert_eq!(outcomes, vec![CandidateOutcome::GuardHeld; 4]);
        assert!(
            !effects.calls().iter().any(|c| c.starts_with("exit:")),
            "{:?}",
            effects.calls()
        );
        assert_eq!(
            effects.guard_words(),
            vec![
                ("s-t1".to_string(), "held", Some("first_verdict_pending")),
                ("s-t2".to_string(), "held", Some("revived")),
                ("s-t3".to_string(), "held", Some("undelivered_message")),
                ("s-t4".to_string(), "unknown", Some("transcript_unreadable")),
            ]
        );

        assert!(
            effects.tokens().is_empty(),
            "no token reached an exit: {:?}",
            effects.tokens()
        );

        // Every input ok: the guard answers Close and the attempt proceeds,
        // handing the exit the token judged for exactly this candidate.
        let ok = RecordingEffects::new().eligible("t1");
        let outcomes = close_batch(CloseArm::FinishedClose, batch(&["t1"]), &ok).await;
        assert_eq!(outcomes, vec![ATTEMPTED_CLOSED]);
        assert!(ok.calls().contains(&"exit:t1".to_string()));
        assert_eq!(
            ok.tokens(),
            vec![(
                CloseArm::FinishedClose,
                "t1".to_string(),
                Some(("s-t1".to_string(), "t1".to_string()))
            )]
        );
        assert_eq!(
            ok.guard_words(),
            vec![("s-t1".to_string(), "would_mint", None)]
        );
    }

    /// The guard runs BEFORE the shadow branch: a shadow arm logs and
    /// publishes its verdict, and a held one is never "would close".
    #[tokio::test]
    async fn a_shadow_arm_still_judges_and_publishes_the_guard() {
        let effects = RecordingEffects::new()
            .admissions(&[Admission::Shadow])
            .eligible("t1")
            .eligible("t2")
            .obligations("t2", pr_waiting_on_ci());
        let outcomes = close_batch(CloseArm::FinishedClose, batch(&["t1", "t2"]), &effects).await;
        assert_eq!(
            outcomes,
            vec![CandidateOutcome::Shadowed, CandidateOutcome::GuardHeld]
        );
        assert!(!effects
            .calls()
            .iter()
            .any(|c| c.starts_with("would_close:t2")));
        assert_eq!(
            effects.guard_words(),
            vec![
                ("s-t1".to_string(), "would_mint", None),
                ("s-t2".to_string(), "held", Some("first_verdict_pending")),
            ]
        );
        assert!(
            effects.tokens().is_empty(),
            "a shadow close drops its token: nothing is handed to an exit"
        );
    }

    /// The token is per candidate: in a batch the middle candidate is held, and
    /// each exit is handed the token judged for its own session and pane — never
    /// another candidate's, never one for the held one.
    #[tokio::test]
    async fn each_exit_is_handed_the_token_of_its_own_candidate() {
        let effects = RecordingEffects::new()
            .eligible("t1")
            .eligible("t2")
            .eligible("t3")
            .obligations("t2", pr_waiting_on_ci());
        let outcomes = close_batch(
            CloseArm::FinishedClose,
            batch(&["t1", "t2", "t3"]),
            &effects,
        )
        .await;
        assert_eq!(
            outcomes,
            vec![
                ATTEMPTED_CLOSED,
                CandidateOutcome::GuardHeld,
                ATTEMPTED_CLOSED
            ]
        );
        assert_eq!(
            effects.tokens(),
            vec![
                (
                    CloseArm::FinishedClose,
                    "t1".to_string(),
                    Some(("s-t1".to_string(), "t1".to_string()))
                ),
                (
                    CloseArm::FinishedClose,
                    "t3".to_string(),
                    Some(("s-t3".to_string(), "t3".to_string()))
                ),
            ]
        );
    }

    /// The drain arm presents no token to any exit, whatever its eligibility.
    #[tokio::test]
    async fn the_drain_arm_hands_no_exit_a_token() {
        let effects = RecordingEffects::new().eligible("t2").eligible("t3");
        close_batch(CloseArm::Drain, batch(&["t1", "t2", "t3"]), &effects).await;
        assert_eq!(
            effects.tokens(),
            vec![
                (CloseArm::Drain, "t1".to_string(), None),
                (CloseArm::Drain, "t2".to_string(), None),
                (CloseArm::Drain, "t3".to_string(), None),
            ]
        );
    }

    /// The drain arm never consults the guard, and publishes nothing.
    #[tokio::test]
    async fn the_drain_arm_never_runs_the_guard() {
        let effects = RecordingEffects::new()
            .eligible("t2")
            .transcript("t1", Err("never read".to_string()));
        let outcomes = close_batch(CloseArm::Drain, batch(&["t1", "t2"]), &effects).await;
        assert_eq!(outcomes, vec![ATTEMPTED_CLOSED; 2]);
        assert!(!effects
            .calls()
            .iter()
            .any(|c| c.starts_with("transcript:") || c.starts_with("messages:")));
        assert!(effects.guards.lock().unwrap().is_empty());
    }

    /// Each deciding arm keeps the outcome it had before the guard existed.
    #[test]
    fn a_guard_verdict_is_recorded_as_the_outcome_of_its_deciding_arm() {
        assert_eq!(
            outcome_for_guard_arm("eligibility"),
            CandidateOutcome::NoLongerEligible
        );
        assert_eq!(
            outcome_for_guard_arm("custody"),
            CandidateOutcome::CustodyNotClean
        );
        assert_eq!(
            outcome_for_guard_arm("obligations"),
            CandidateOutcome::ObligationsNotWatched
        );
        for arm in ["first_verdict", "revival", "undelivered_messages"] {
            assert_eq!(
                outcome_for_guard_arm(arm),
                CandidateOutcome::GuardHeld,
                "{arm}"
            );
        }
    }

    /// Round-2 suggestion 6: the pass's ownership read serves the re-checks
    /// while it is at most a minute old, and not after.
    #[test]
    fn the_pass_ownership_read_is_reused_for_at_most_a_minute() {
        let t0 = Instant::now();
        assert!(ownership_reusable(t0, t0));
        assert!(ownership_reusable(t0, t0 + OWNERSHIP_REUSE_MAX_AGE));
        assert!(!ownership_reusable(
            t0,
            t0 + OWNERSHIP_REUSE_MAX_AGE + Duration::from_millis(1)
        ));
    }

    /// End to end: a candidate coord's keyed read did not answer is never
    /// closed, whatever its trees show.
    #[tokio::test]
    async fn finished_close_tick_never_closes_a_session_coords_keyed_read_did_not_answer() {
        // A valid read that answers no candidate: no entry of its own.
        let mut world = FakeWorld::with_sessions(&["t1"]);
        world.ownership_override = Some(Ok(CoordOwnership::default()));
        let FinishedCloseTick::Ran {
            judged, outcomes, ..
        } = tick(&world).await
        else {
            panic!("the census should have run");
        };
        assert_eq!(judged[0].1.reason(), Some("ownership_unreadable"));
        assert!(outcomes.is_empty());
        assert!(world.exits().is_empty());
    }

    /// Review item 9: custody probing stops once a batch's worth of clean
    /// candidates is in hand.
    #[tokio::test]
    async fn finished_close_tick_stops_probing_at_a_full_batch() {
        let ids: Vec<String> = (0..MAX_CLOSES_PER_TICK + 3)
            .map(|i| format!("t{i}"))
            .collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let world = FakeWorld::with_sessions(&refs);
        let FinishedCloseTick::Ran { judged, .. } = tick(&world).await else {
            panic!("the census should have run");
        };
        assert_eq!(judged.len(), MAX_CLOSES_PER_TICK);
        assert_eq!(
            world.probe.probed.lock().unwrap().len(),
            MAX_CLOSES_PER_TICK
        );
        assert_eq!(world.exits().len(), MAX_CLOSES_PER_TICK);
    }
}
