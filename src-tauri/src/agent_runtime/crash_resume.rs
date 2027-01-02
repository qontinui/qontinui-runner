//! The registration of a gate continuation whose `claude` crashed, held while
//! the runner resumes the session in place.
//!
//! coord accepts ONE `spawned → work_*` move per dispatch and never delivers a
//! crashed continuation again. So the crash must not be reported while a
//! resume may still bring the session back: [`lift_for_crash_resume`] takes the
//! registration off the dead pane BEFORE its exit hook runs, and the resume's
//! result decides who answers the gate — the resumed session
//! ([`CrashHandoff::moved_to`]) or one `work_unreported` with the facts of the
//! original exit ([`CrashHandoff::report_unresumed`]).
//!
//! The anchor stays reserved meanwhile, as it does across an account migration
//! ([`super::take_continuation_registration`]).

use super::*;
use crate::terminal::respawn_liveness::OwedSettle;

/// How long a listed, exited pane still counts as live for the continuation
/// guard and reaper ([`pane_counts_as_live`]): far longer than the waiter needs
/// from its exit snapshot to the lift, far shorter than any backstop.
const EXIT_SETTLE_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether a LISTED pane counts as live for the continuation registry.
///
/// The PTY waiter clears `alive`, freezes the exit snapshot, decides the crash
/// recovery (which may lift the registration) and only then runs the exit hook.
/// A reaper pass inside that window would report a crash the runner is about to
/// resume. So a pane with no snapshot yet, or a fresh one, is not dead yet; a
/// pane whose exit nobody reported is reaped at the first pass after the grace.
pub(super) fn pane_counts_as_live(alive: bool, since_exit: Option<std::time::Duration>) -> bool {
    alive || since_exit.is_none_or(|since| since < EXIT_SETTLE_GRACE)
}

/// Whether the exit `code` of the continuation registered on `terminal_id` was
/// somebody's decision rather than a crash — the class the outcome report gives
/// it ([`WorkExit::Closed`]). `false` for a pane that hosts no continuation.
pub(crate) fn continuation_ended_on_purpose(terminal_id: &str, code: Option<i32>) -> bool {
    hosts_live_continuation(terminal_id)
        && WorkExit::classify(Some(crate::terminal::session::PaneExitFacts {
            code,
            // A requested close never reaches the crash recovery.
            close_requested: false,
        })) == WorkExit::Closed
}

/// The exit code the waiter recorded for `terminal_id`; `None` when it recorded
/// none or the pane is gone.
pub(crate) fn pane_exit_code(terminal_id: &str) -> Option<i32> {
    pane_exit_facts(terminal_id).and_then(|(facts, _)| facts.code)
}

/// What was taken off the crashed pane.
struct Lifted {
    session: ContinuationSession,
    reservation: AnchorReservation,
    /// The `work_unreported` detail of the ORIGINAL exit.
    detail: String,
}

/// A crashed continuation's registration, owed to exactly one of
/// [`Self::moved_to`] and [`Self::report_unresumed`].
#[must_use = "a lifted continuation must be moved or reported"]
pub(crate) struct CrashHandoff {
    owed: OwedSettle<Lifted>,
    gate_identity: Option<crate::commands::terminal::GateIdentity>,
}

/// The one report a continuation that could not be resumed owes coord.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Unresumed {
    /// `None` for a continuation with no gate (a work-unit dispatch).
    pub(super) gate: Option<ExitedGate>,
    pub(super) consuming_device_id: Option<uuid::Uuid>,
    terminal_id: String,
    pub(super) detail: String,
}

/// Lift the registration off a pane whose `claude` just crashed and will be
/// resumed. `None` when the pane hosts no continuation.
///
/// Must run on the PTY waiter's own thread, before its exit hook: afterwards
/// the hook finds no registration and posts nothing.
///
/// A handoff dropped unsettled (the resume's task panicked or was aborted) asks
/// the store where `session_id` runs now: it is moved there, or reported when
/// no new pane has it.
pub(crate) fn lift_for_crash_resume(terminal_id: &str, session_id: &str) -> Option<CrashHandoff> {
    let (dead, session_id) = (terminal_id.to_string(), session_id.to_string());
    lift_with(terminal_id, pane_exit_facts(terminal_id), move || {
        use tauri::Manager;
        let app = crate::tauri_app_handle::current()?;
        let store = app.try_state::<std::sync::Arc<
            crate::session::session_lifecycle_store::SessionLifecycleStore,
        >>()?;
        store
            .get(&session_id)
            .filter(|row| row.state == "open" && row.terminal_id != dead)
            .map(|row| row.terminal_id)
    })
}

fn lift_with(
    terminal_id: &str,
    exit: Option<(crate::terminal::session::PaneExitFacts, std::time::Instant)>,
    new_host: impl FnOnce() -> Option<String> + Send + 'static,
) -> Option<CrashHandoff> {
    let (session, reservation) = lock_recover(continuation_sessions(), "continuation_sessions")
        .take_live_reserving_anchor(terminal_id)?;
    let detail = continuation_exit_detail(&session, exit.map(|(f, _)| f), exit.map(|(_, at)| at));
    let gate_identity = crate::terminal::account_migration::carried_gate_identity_for(
        &CarriedContinuation::from(session.clone()),
        load_local_device_id(),
    );
    Some(CrashHandoff {
        owed: OwedSettle::new(
            Some(Lifted {
                session,
                reservation,
                detail,
            }),
            move |lifted| match new_host() {
                Some(host) => lifted.register_on(&host),
                None => lifted.give_up().post(),
            },
        ),
        gate_identity,
    })
}

impl CrashHandoff {
    /// The gate the resumed session is spawned to answer.
    pub(crate) fn gate_identity(&self) -> Option<crate::commands::terminal::GateIdentity> {
        self.gate_identity
    }

    /// The session runs again in `new_terminal_id`: it is the continuation now.
    pub(crate) fn moved_to(self, new_terminal_id: &str) {
        self.owed
            .settle(|lifted| lifted.register_on(new_terminal_id));
    }

    /// The session could not be resumed: report its original exit, once, and
    /// free its anchor and its slot, as the exit hook would have.
    pub(crate) fn report_unresumed(self) {
        self.owed.settle(|lifted| lifted.give_up().post());
    }
}

impl Lifted {
    fn register_on(self, terminal_id: &str) {
        let mut carried = CarriedContinuation::from(self.session);
        // The resumed pane runs `claude` as its direct child.
        carried.shell_hosted = false;
        restore_continuation_registration(terminal_id.to_string(), carried, self.reservation);
    }

    /// The session is lost: what to report, with the anchor freed.
    fn give_up(self) -> Unresumed {
        // The episode leaves the book BEFORE the anchor is free, so a fresh
        // claim of the same gate cannot lend this report its own.
        let exited = ExitedContinuation::left_live(self.session);
        drop(self.reservation);
        Unresumed {
            gate: exited.report_to(),
            consuming_device_id: outcome_device_for(&exited.session, None),
            terminal_id: exited.session.terminal_id.clone(),
            detail: self.detail,
        }
    }
}

impl Unresumed {
    fn post(self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            warn!(
                terminal_id = %self.terminal_id,
                gate = ?self.gate,
                "agent_runtime: no runtime to report an unresumed continuation on"
            );
            return;
        };
        let local_device_id = load_local_device_id();
        if let Some(device_id) = self.consuming_device_id.or(local_device_id) {
            spawn_work_unreported_fallback(
                &handle,
                self.gate,
                device_id,
                &self.terminal_id,
                self.detail,
            );
        }
        if let Some(device_id) = local_device_id {
            request_pending_replay(device_id, ReplayTrigger::CapacityFreed, &handle);
        }
    }
}

#[cfg(test)]
impl CrashHandoff {
    fn give_up_for_test(self) -> Unresumed {
        let mut unresumed = None;
        self.owed
            .settle(|lifted| unresumed = Some(lifted.give_up()));
        unresumed.expect("a handoff owes a report")
    }
}

/// A crashed continuation for `gate_id`, through the lift and the give-up, for
/// the tests that post the report.
#[cfg(test)]
pub(super) fn unresumed_for_test(gate_id: uuid::Uuid, code: i32, episode: &str) -> Unresumed {
    let _registry = CONTINUATION_REGISTRY_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let terminal_id = format!("crash-{gate_id}");
    register_continuation_session_with_device(
        terminal_id.clone(),
        None,
        None,
        Some(gate_id),
        Some(uuid::Uuid::new_v4()),
    );
    crate::session::continuation_outcome_outbox::remember_episode(gate_id, Some(episode));
    let facts = crate::terminal::session::PaneExitFacts {
        code: Some(code),
        close_requested: false,
    };
    lift_with(
        &terminal_id,
        Some((facts, std::time::Instant::now())),
        || None,
    )
    .expect("a registered continuation")
    .give_up_for_test()
}

#[cfg(test)]
#[path = "crash_resume_tests.rs"]
mod tests;
