//! What a STOPPING runner does about its continuations, launches and condition
//! checks (plan
//! `2027-01-01-a-stopping-runner-reports-living-gate-continuations-as-ended`).
//!
//! - **It takes nothing for dead.** `TerminalManager::close_all` sets its stop
//!   mark and then empties the session map in one step. In a handoff restart
//!   the holder panes that stood in that map are only let go and live on. From
//!   then on a terminal the manager does not hold is UNKNOWN, and nothing is
//!   reported about it ([`take_dead_continuations`]).
//! - **It starts nothing.** From the moment the app begins to quit
//!   ([`runner_stopping`]) no continuation is claimed, and a start that is still
//!   waiting ends ([`until_stopping`]), so its work is delivered again.
//! - **It says what became of a start it had already made.** Let go to its
//!   holder: started. Ended by the stop: a failed start, recorded in the form
//!   coord's retry reads ([`stopping_start`], [`RUNNER_STOPPING_HEAD`]).

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};

use super::{
    continuation_sessions, lock_recover, release_local_dispatch_claim, report_condition_run_failed,
    seam_error, spawn_failed_body, spool_undelivered_report, ConditionCheckPayload, ConsumeTarget,
    ExitedContinuation, SpawnPhase, SpawnRefusal, DEFERRED_LOAD_REASON_PREFIX,
};
use crate::session::closeout_spool::CloseoutSpool;
use crate::terminal::session::TerminalSession;
use crate::terminal::{CloseMode, TerminalManager};

/// The head of every record this runner writes about a start it gave up
/// because it is stopping. A wire value: a coord that has
/// `continuation_spawn_retry::RUNNER_STOPPING_HEAD` (the same plan, Phase 5)
/// reads it at the front of a gate's `spawn_failed: ` detail and dispatches the
/// gate again. An older coord does not know the head: it raises one alert about
/// the gate and does not retry it.
pub(super) const RUNNER_STOPPING_HEAD: &str = "runner_stopping:";

/// The same cause as a deferral stamp, for a gate whose claim never left this
/// host and is therefore left unclaimed.
pub(super) const RUNNER_STOPPING_STAMP: &str = "runner_stopping";

/// The whole reason of a launch given up before its first process, behind
/// [`DEFERRED_LOAD_REASON_PREFIX`].
const LAUNCH_GIVEN_UP: &str = "runner_stopping:before_start";

/// How often a waiting start looks whether the runner is stopping. It polls: a
/// signal handler may set the quit mark, and a plain atomic wakes nobody.
const STOP_LOOK_INTERVAL: Duration = Duration::from_millis(250);

#[cfg(test)]
thread_local! {
    static STOPPING_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Has this runner begun to stop? Every stop that runs a teardown sets the quit
/// mark first, some seconds before the terminals are let go or killed, and
/// nothing takes it back. An immediate process exit sets no mark and leaves no
/// time to ask for one. A device drain is NOT a stop: a drained runner may live on for days.
pub(super) fn runner_stopping() -> bool {
    #[cfg(test)]
    if STOPPING_FOR_TEST.get() {
        return true;
    }
    crate::commands::terminal_windows::is_app_quitting()
}

/// Test seam: code on this thread sees a stopping runner until this drops. The
/// real quit mark is for the process and for good, so no test sets it.
#[cfg(test)]
pub(super) struct StoppingForTest(());

#[cfg(test)]
impl StoppingForTest {
    pub(super) fn begin() -> Self {
        STOPPING_FOR_TEST.set(true);
        Self(())
    }
}

#[cfg(test)]
impl Drop for StoppingForTest {
    fn drop(&mut self) {
        STOPPING_FOR_TEST.set(false);
    }
}

/// Leave a continuation this runner has not claimed to the next one: free the
/// local claim and say nothing to coord. No `continuation-deferred` stamp, for
/// the reason the boot deferral gives (one stamp per gate and hour, and this
/// one would hide the next real reason).
pub(super) fn leave_for_the_next_runner(consume_target: ConsumeTarget) {
    release_local_dispatch_claim(consume_target);
    match consume_target {
        ConsumeTarget::None => warn!(
            "agent_runtime: a continuation without a gate or dispatch id arrived while this \
             runner is stopping and is NOT started; coord keeps no row for it, so nothing \
             delivers it again"
        ),
        ConsumeTarget::Gate(..) | ConsumeTarget::Dispatch(_) => info!(
            "agent_runtime: continuation not claimed: this runner is stopping — row left \
             pending for the next runner's first pass (consume_target={consume_target:?})"
        ),
    }
}

/// How far a start has come: whether something exists that a stop must not
/// abandon. Shared between the start, which marks it, and [`until_stopping`].
#[derive(Clone, Default)]
pub(super) struct StartProgress(Arc<AtomicBool>);

impl StartProgress {
    /// A terminal or process is about to be created: a running create cannot be
    /// taken back, so from here on the start runs to its own result.
    pub(super) fn begun(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// That attempt is over and nothing of it runs: the start only waits again.
    pub(super) fn waiting(&self) {
        self.0.store(false, Ordering::SeqCst);
    }

    fn has_begun(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Run `start` to its result, unless `stopping()` turns true while nothing of
/// it exists yet: then `start` is dropped where it waits and the answer is
/// `None`. A runner that is already stopping does not run it at all.
///
/// Start and look share one task, so nothing can begin between the look that
/// ends a start and its end.
pub(super) async fn until_stopping<F: Future>(
    stopping: impl Fn() -> bool,
    progress: &StartProgress,
    start: F,
) -> Option<F::Output> {
    if stopping() {
        return None;
    }
    // Boxed: a start is a large future, and every frame above would hold it.
    let mut start = Box::pin(start);
    loop {
        tokio::select! {
            biased;
            done = &mut start => return Some(done),
            () = tokio::time::sleep(STOP_LOOK_INTERVAL) => {
                if !progress.has_begun() && stopping() {
                    return None;
                }
            }
        }
    }
}

/// One step of a coord launch under [`until_stopping`]. `None`: this runner is
/// stopping, the launch has no process, and coord is told to offer it again.
///
/// The report goes straight into the disk spool, because the process ends
/// within seconds; the `CoordSync` drain of this runner or of the next one
/// delivers it. A step that was just posting a failure of its own may be
/// reported twice; coord then offers the launch once more.
pub(super) async fn launch_step<F: Future>(
    agent_id: uuid::Uuid,
    progress: &StartProgress,
    spool: Option<&CloseoutSpool>,
    step: F,
) -> Option<F::Output> {
    let done = until_stopping(runner_stopping, progress, step).await;
    if done.is_none() {
        let reason = format!("{DEFERRED_LOAD_REASON_PREFIX}{LAUNCH_GIVEN_UP}");
        info!("agent_runtime: launch agent_id={agent_id} given up, NOT launched — {reason}");
        let body = spawn_failed_body(&reason, None, 0, None, SpawnPhase::Blocked);
        spool_undelivered_report(agent_id, &body, 0, spool);
    }
    done
}

/// Aborts a task when dropped. A launch's heartbeat runs beside the launch, and
/// a launch that is given up is dropped: without this its claim would be renewed
/// until the process ends. What a dropped launch had put on disk stays there.
pub(super) struct AbortOnDrop(pub(super) tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A condition check's start under [`until_stopping`]. `None`: this runner is
/// stopping, the check has no terminal, and its run is reported as failed.
/// Nothing else ends that run: the frame is not delivered again, and coord ages
/// no `running` row out. The caller has already dropped a frame meant for
/// another device. A check the agent registry would have vetoed is reported
/// too: a stopping runner does not get as far as asking.
pub(super) async fn condition_check_step<F: Future>(
    payload: &ConditionCheckPayload,
    progress: &StartProgress,
    start: F,
) -> Option<F::Output> {
    let done = until_stopping(runner_stopping, progress, start).await;
    if done.is_none() {
        report_condition_run_failed(
            payload,
            format!(
                "spawn_failed: condition-check {RUNNER_STOPPING_HEAD} the runner began to stop \
                 before the check's terminal was opened"
            ),
        )
        .await;
    }
    done
}

/// The error of a claimed start this runner gave up, or whose terminal its stop
/// ended. Its text leads with [`RUNNER_STOPPING_HEAD`], where coord looks for
/// it. Typed, so a gate whose claim was never sent is left unclaimed instead.
pub(super) fn refusal(what: &str) -> anyhow::Error {
    seam_error(
        format!("{RUNNER_STOPPING_HEAD} {what}"),
        Some(SpawnRefusal::RunnerStopping),
    )
}

/// [`refusal`] for a start that had nothing running yet. A frame that came
/// without an id has no row on coord, so this line is all that is left of it.
pub(super) fn given_up(consume_target: ConsumeTarget, what: &str) -> anyhow::Error {
    if matches!(consume_target, ConsumeTarget::None) {
        warn!(
            "agent_runtime: a continuation without a gate or dispatch id is given up ({what}); \
             coord keeps no row for it, so nothing delivers it again"
        );
    }
    refusal(what)
}

/// What the start watch last saw of a pane, once the manager is stopping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PaneSeen {
    /// Its waiter has recorded the process's exit code: the stop killed it, or
    /// it exited by itself. Not `has_really_exited()`, which the runner's own
    /// close already answers with yes BEFORE it kills.
    pub(super) ended: bool,
    /// Its process belongs to a PTY holder, which a handoff lets go of instead
    /// of killing. A holder that lives inside the runner's own service group
    /// still ends with the runner. Such a start counts as started too: the next
    /// runner finds the session's record and reports how it ended.
    pub(super) in_holder: bool,
}

impl PaneSeen {
    pub(super) fn of(pane: &TerminalSession) -> Self {
        Self {
            ended: pane
                .exit_snapshot()
                .is_some_and(|(exit, _)| exit.code.is_some()),
            in_holder: pane.is_holder_backed(),
        }
    }
}

/// [`stopping_start`]'s answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StoppingStart {
    /// No stop has begun: the watch judges as ever.
    NotStopping,
    /// The pane was let go to its holder: it counts as started.
    LetGo,
    /// The pane has ended and no turn was recorded: starting it again repeats
    /// no work.
    Ended,
    /// The stop will kill the pane and has not done it yet. Until then it may
    /// still record its first turn, and the next runner would resume it while
    /// coord starts the gate again: two sessions. So nothing is said yet, and
    /// nothing at all when the process ends first: for a kill whose exit code
    /// never arrives, or a terminal created after the manager was emptied, the
    /// next runner's report about the session is the only one.
    Undecided,
}

/// PURE: what a start that has shown no transcript comes to while the manager
/// stops in `stop`. `pane` is the watch's last look at it, `None` when the
/// manager had already emptied its map at the first one.
pub(super) fn stopping_start(stop: Option<CloseMode>, pane: Option<PaneSeen>) -> StoppingStart {
    let Some(mode) = stop else {
        return StoppingStart::NotStopping;
    };
    match (mode, pane) {
        (_, Some(PaneSeen { ended: true, .. })) => StoppingStart::Ended,
        (
            CloseMode::Handoff,
            None
            | Some(PaneSeen {
                in_holder: true, ..
            }),
        ) => StoppingStart::LetGo,
        (CloseMode::Handoff, Some(_)) | (CloseMode::Kill, _) => StoppingStart::Undecided,
    }
}

/// Has a session that STARTED ended by now? `pty_alive` is the start watch's own
/// last word. The manager's map is read first and its stop second, so a pane
/// the stop let go is not taken for one that exited.
pub(super) fn started_has_ended(
    manager: &TerminalManager,
    terminal_id: &str,
    pty_alive: bool,
) -> bool {
    let pane = manager.get(terminal_id);
    !pty_alive || !pane_may_run(pane.as_deref(), None, manager.stop_mode())
}

/// May this pane's process still run? `held` is what the manager's map answered
/// and `stop` what its stop mode answered AFTER that: `close_all` sets the mode
/// before it empties the map, so a pane the stop took out is never read as one
/// that was closed.
///
/// Without a stop a missing pane was closed. During one, only the waiter's own
/// record says that a process ended, read from `held` or from the handle the
/// caller kept (`last_seen`); with neither, nothing says so.
pub(super) fn pane_may_run(
    held: Option<&TerminalSession>,
    last_seen: Option<&TerminalSession>,
    stop: Option<CloseMode>,
) -> bool {
    match stop {
        None => held.is_some_and(|pane| !pane.has_really_exited()),
        Some(_) => held
            .or(last_seen)
            .is_none_or(|pane| pane.exit_snapshot().is_none()),
    }
}

/// The app's terminal manager; `None` without a Tauri runtime (headless, unit
/// tests).
pub(super) fn current_terminal_manager() -> Option<Arc<TerminalManager>> {
    let app = crate::tauri_app_handle::current()?;
    tauri::Manager::try_state::<Arc<TerminalManager>>(&app).map(|s| s.inner().clone())
}

/// Take every registration whose terminal is no longer live out of the
/// registry and return them, for the caller to report.
///
/// **Never runs `is_live` under the registry lock.** `is_live` reaches into
/// Tauri-managed state (`live_terminal_predicate` → `try_state` →
/// `TerminalManager::is_alive()`) — the highest-probability
/// panic-while-holding-the-lock site. Instead: snapshot the terminal ids under
/// the lock, RELEASE, evaluate liveness on the snapshot, then re-acquire and
/// remove the dead ids. An entry registered between snapshot and re-acquire is
/// simply not liveness-tested this round (it is freshly spawned, i.e. live);
/// an entry removed concurrently makes the removal a no-op.
///
/// `stopping` is asked AFTER the liveness readings. `close_all` stores its mark
/// before it empties the map, so a "not there" that the stop caused is always
/// followed by `stopping() == true`; asked before, a stop that begins between
/// the two would slip through. A stopping runner takes nothing: entry, anchor
/// and dispatch episode stay as they are, and the next runner's lifecycle
/// record says what became of the session.
pub(super) fn take_dead_continuations(
    is_live: &dyn Fn(&str) -> bool,
    stopping: &dyn Fn() -> bool,
) -> Vec<ExitedContinuation> {
    let ids: Vec<String> = lock_recover(continuation_sessions(), "continuation_sessions")
        .live
        .keys()
        .cloned()
        .collect();
    // Lock released — evaluate liveness on the snapshot only.
    let dead: Vec<String> = ids.into_iter().filter(|tid| !is_live(tid)).collect();
    if dead.is_empty() {
        return Vec::new();
    }
    if stopping() {
        info!(
            "agent_runtime: {} registered continuation(s) read as not running and are left as \
             unknown — this runner is stopping and has let go of its terminals, which may live \
             on in their holders; nothing is removed or reported",
            dead.len()
        );
        return Vec::new();
    }
    // Only `live` is reaped: a pending anchor has no terminal to test and is
    // released by the dispatch that holds it (`AnchorReservation`).
    let mut registry = lock_recover(continuation_sessions(), "continuation_sessions");
    dead.iter()
        .filter_map(|tid| registry.live.remove(tid))
        .map(ExitedContinuation::left_live)
        .collect()
}
