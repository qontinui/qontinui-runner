//! What the exit of a stream-json session's child reports.
//!
//! Plan `2026-12-26-structured-crash-resume-and-interrupt-race`, Phase 1. The
//! waiter thread `ClaudeSession::spawn` starts for every structured session
//! observes how the child ended ([`ExitObservation`]) and [`decide`] says what
//! that exit is: something somebody asked for, a failure the CLI or the stream
//! already named, or a crash. A crash is reported as
//! [`FailureSignal::Exit`], which the one recovery table resumes under the same
//! session id.
//!
//! A missed resume costs one manual restart, while a wrong one undoes the
//! operator's stop, so every doubtful observation withholds the restart.

use std::process::ExitStatus;
use std::sync::Mutex;

use super::failure::{last_nonempty_line, FailureSignal};
use super::session_lifecycle_store::{RecordUnknown, SessionLifecycleStore};
use crate::claude_session::SessionState;

/// How waiting for the child ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildExit {
    /// The child is gone. `code` is `None` when a signal ended it.
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
    },
    /// Waiting failed, so the child may still be running.
    WaitFailed,
}

impl From<ExitStatus> for ChildExit {
    fn from(status: ExitStatus) -> Self {
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&status);
        #[cfg(not(unix))]
        let signal = None;
        ChildExit::Exited {
            code: status.code(),
            signal,
        }
    }
}

/// What the AI pid tracker said about the child when it exited. Every stop path
/// takes the pid out of the tracker before it signals the process, so a missing
/// pid means a stop was requested (the convention is stated at
/// `AppState::ai_pid_tracker`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PidTracking {
    /// This session has no tracker; it is stopped through `close()`.
    Untracked,
    /// The pid was still there: nobody asked for a stop.
    StillTracked,
    /// A stop path had already taken it out.
    StopRequested,
    /// The tracker's lock was poisoned, so whether a stop was requested is
    /// unknown.
    Unreadable,
}

/// Take `pid` out of the tracker and say whether it was still there, under one
/// lock so a stop cannot fall between the question and the removal.
pub fn untrack_exited_pid(tracker: Option<&Mutex<Vec<u32>>>, pid: u32) -> PidTracking {
    let Some(tracker) = tracker else {
        return PidTracking::Untracked;
    };
    let (mut pids, readable) = match tracker.lock() {
        Ok(pids) => (pids, true),
        Err(poisoned) => (poisoned.into_inner(), false),
    };
    let was_tracked = pids.contains(&pid);
    pids.retain(|&p| p != pid);
    match (readable, was_tracked) {
        (false, _) => PidTracking::Unreadable,
        (true, true) => PidTracking::StillTracked,
        (true, false) => PidTracking::StopRequested,
    }
}

/// Whether the session with this id had declared its work finished, or `None`
/// when that cannot be read. One without a lifecycle row, such as a chat, was
/// never marked. That holds after a damaged store file was loaded too, or no
/// chat would be resumed until somebody deletes the store's `.degraded` marker.
pub fn had_finished(store: Option<&SessionLifecycleStore>, session_id: &str) -> Option<bool> {
    match store?.get_checked(session_id) {
        Ok(row) => Some(row.is_some_and(|row| row.finished_at.is_some())),
        Err(RecordUnknown::Degraded(_)) => Some(false),
        Err(RecordUnknown::Poisoned) => None,
    }
}

/// Everything the waiter saw about one exit.
#[derive(Debug, Clone)]
pub struct ExitObservation {
    pub child: ChildExit,
    /// The session state the moment the exit was seen.
    pub state_at_exit: SessionState,
    /// The state again, just before the waiter closes the session: the child
    /// can exit before the stdout thread has handled its last `result`.
    pub state_before_close: SessionState,
    /// Whether the runner still held the child's stdin open, read before the
    /// waiter closes it itself.
    pub stdin_open: bool,
    /// Whether the session had declared its work finished ([`had_finished`]).
    pub had_finished: Option<bool>,
    pub pid_tracking: PidTracking,
    /// The caller that started the session recovers it itself
    /// (`ClaudeSession::mark_recovery_owned_by_caller`).
    pub recovery_owned_by_caller: bool,
    /// The operator asked to interrupt the last turn, even if the interrupt
    /// never reached the CLI.
    pub interrupt_requested: bool,
    /// The classifier recognises `stderr`, or a typed failure frame came just
    /// before the exit (`failure_recovery::structured_exit_is_named`).
    pub failure_is_named: bool,
    pub stderr: String,
}

/// Why a session is restarted, which decides what the restart sends into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartCause {
    /// A failure with a name of its own (a quota, a rate limit): the turn it
    /// stopped is tried again, unless the operator had stopped it first.
    NamedFailure { turn_interrupted: bool },
    /// The process died for no stated reason. Only a turn that was running is
    /// continued.
    Crash { turn_in_progress: bool },
}

const MAY_BE_RUNNING: &str = "its process may still be running";

/// What to report for one exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitReport {
    pub signal: FailureSignal,
    pub cause: RestartCause,
    /// Why this session must not be restarted, although its exit is recorded.
    pub refusal: Option<&'static str>,
}

/// What an exit is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitDecision {
    /// Not a failure, and why.
    Nothing(&'static str),
    Report(ExitReport),
}

/// The first question every restart asks: `refusal` is the exit's own
/// ([`ExitReport::refusal`]), `otherwise` whether anything else speaks against it.
pub fn restart_allowed(
    refusal: Option<&'static str>,
    otherwise: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    match refusal {
        Some(why) => Err(why.to_string()),
        None => otherwise(),
    }
}

/// The decision table of the plan's Design decision 2, first matching row wins.
/// Pure.
pub fn decide(seen: &ExitObservation) -> ExitDecision {
    use ExitDecision::{Nothing, Report};
    let either = |wanted: &[SessionState]| {
        wanted.contains(&seen.state_at_exit) || wanted.contains(&seen.state_before_close)
    };

    // Rows 1 and 2: a close, a worktree promotion or a stop owns this exit.
    if either(&[
        SessionState::Closed,
        SessionState::Closing,
        SessionState::Promoting,
    ]) {
        return Nothing("the session was being closed or moved");
    }
    if seen.pid_tracking == PidTracking::StopRequested {
        return Nothing("a stop was requested");
    }

    let interrupting = either(&[SessionState::Interrupting]);
    let turn_in_progress = seen.state_before_close == SessionState::Processing;

    // Row 3: a failure with a name keeps its own policy. It still never
    // restarts beside a process that may be alive (two would share one
    // conversation), nor runs a turn the operator stopped.
    if seen.failure_is_named {
        return Report(ExitReport {
            signal: FailureSignal::Stderr(seen.stderr.clone()),
            cause: RestartCause::NamedFailure {
                turn_interrupted: interrupting || seen.interrupt_requested,
            },
            refusal: (seen.child == ChildExit::WaitFailed).then_some(MAY_BE_RUNNING),
        });
    }

    // Row 4: `spawn` hands this error to its caller.
    if either(&[SessionState::Created, SessionState::Initializing]) {
        return Nothing("the session never started");
    }
    let (code, signal) = match seen.child {
        ChildExit::Exited { code, signal } => (code, signal),
        ChildExit::WaitFailed => return Nothing(MAY_BE_RUNNING),
    };
    if code == Some(0) {
        return Nothing("the process exited normally");
    }
    // Row 7: closing stdin is how the runner asks the CLI to exit.
    if !seen.stdin_open {
        return Nothing("the runner had asked the process to exit");
    }

    // Rows 8 to 11: a crash. A turn whose interrupt could not be sent, because
    // the CLI had just died, was stopped all the same.
    let refusal = if interrupting || (seen.interrupt_requested && turn_in_progress) {
        Some("its turn had just been interrupted")
    } else if seen.pid_tracking == PidTracking::Unreadable {
        Some("whether it was stopped on purpose could not be read")
    } else if seen.recovery_owned_by_caller {
        Some("the work that started this session handles its failures itself")
    } else {
        match seen.had_finished {
            // Nobody waits for it. A terminal session is left alone too
            // (`failure_recovery::plan_for`).
            Some(true) => Some("the session had finished"),
            Some(false) => None,
            None => Some("whether it had finished could not be read"),
        }
    };
    Report(ExitReport {
        signal: FailureSignal::Exit { code, signal },
        cause: RestartCause::Crash { turn_in_progress },
        refusal,
    })
}

/// The last thing the child said on stderr, short enough for a log line: an
/// unfamiliar message found there can be added to the failure taxonomy.
pub fn last_stderr_line(stderr: &str) -> String {
    let line = last_nonempty_line(stderr).unwrap_or_default();
    crate::str_utils::truncate_str(&line, 500).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::failure_recovery::{
        active, report_then, structured_exit_is_named, RecoveryTarget, StructuredRestart,
    };
    use crate::session::session_lifecycle_store::test_open_record;
    use qontinui_types::cli_session::{FailureKind, RecoveryPolicy, SessionFailure};
    use std::sync::Arc;

    const CRASHED: ChildExit = ChildExit::Exited {
        code: Some(1),
        signal: None,
    };

    fn provider() -> &'static str {
        qontinui_runner_lib::cli_profile::claude::ID
    }

    /// A crash in the middle of a turn; each test changes what its row is about.
    fn mid_turn_crash() -> ExitObservation {
        ExitObservation {
            child: CRASHED,
            state_at_exit: SessionState::Processing,
            state_before_close: SessionState::Processing,
            stdin_open: true,
            had_finished: Some(false),
            pid_tracking: PidTracking::Untracked,
            recovery_owned_by_caller: false,
            interrupt_requested: false,
            failure_is_named: false,
            stderr: String::new(),
        }
    }

    /// The session's restart, counted instead of carried out.
    struct Counting {
        refusal: Option<&'static str>,
        rotations: Arc<Mutex<Vec<bool>>>,
    }

    impl StructuredRestart for Counting {
        fn still_wanted(&self) -> Result<(), String> {
            restart_allowed(self.refusal, || Ok(()))
        }
        fn restart(&self, rotate: bool) -> Result<(), String> {
            self.rotations.lock().unwrap().push(rotate);
            Ok(())
        }
    }

    /// Judge and report one exit the way the waiter does: the failure as first
    /// announced, and one entry per restart (whether it rotated the account).
    fn judge(key: &str, seen: ExitObservation) -> (Option<SessionFailure>, Vec<bool>) {
        let seen = ExitObservation {
            failure_is_named: structured_exit_is_named(key, provider(), &seen.stderr),
            ..seen
        };
        let rotations = Arc::new(Mutex::new(Vec::new()));
        let mut announced = None;
        if let ExitDecision::Report(report) = decide(&seen) {
            let restart = Arc::new(Counting {
                refusal: report.refusal,
                rotations: rotations.clone(),
            });
            let target = RecoveryTarget::Structured {
                session_id: key.to_string(),
                restart,
            };
            report_then(target, provider(), None, report.signal, |failure| {
                announced = Some(failure.clone());
            });
        }
        let rotations = rotations.lock().unwrap().clone();
        (announced, rotations)
    }

    fn details(failure: &SessionFailure) -> &str {
        failure.details.as_deref().unwrap_or_default()
    }

    /// Row 10, the gap this module closes: a crash whose stderr says nothing
    /// the classifier knows is recorded and restarted, once, on its account.
    #[test]
    fn an_unrecognised_crash_is_resumed_once() {
        let killed = ChildExit::Exited {
            code: None,
            signal: Some(9),
        };
        let cases = [
            ("se-boom", CRASHED, "boom", "exit code 1"),
            ("se-silent", CRASHED, "", "exit code 1"),
            ("se-killed", killed, "", "killed by signal 9"),
        ];
        for (key, child, stderr, reason) in cases {
            let (failure, restarts) = judge(
                key,
                ExitObservation {
                    child,
                    stderr: stderr.into(),
                    ..mid_turn_crash()
                },
            );
            let failure = failure.unwrap_or_else(|| panic!("{key}: nothing was recorded"));
            assert_eq!(failure.kind, FailureKind::ProcessExited, "{key}");
            assert_eq!(failure.reason.as_deref(), Some(reason), "{key}");
            assert_eq!(
                failure.recovery_policy,
                RecoveryPolicy::ResumeSameId,
                "{key}"
            );
            assert_eq!(restarts, [false], "{key}: one restart, same account");
        }
    }

    /// Row 11: the restart is told no turn was running, so it sends none
    /// (`restored_conversation::an_idle_restart_starts_no_turn`).
    #[test]
    fn an_idle_crash_restarts_without_sending_a_turn() {
        // The last `result` may be handled only after the exit was seen, so
        // the later state is the one that counts.
        for state_at_exit in [SessionState::Ready, SessionState::Processing] {
            let seen = ExitObservation {
                state_at_exit,
                state_before_close: SessionState::Ready,
                ..mid_turn_crash()
            };
            let ExitDecision::Report(report) = decide(&seen) else {
                panic!("an idle crash is reported");
            };
            assert_eq!(
                report.cause,
                RestartCause::Crash {
                    turn_in_progress: false
                }
            );
            assert_eq!(report.refusal, None);
        }
        let idle = ExitObservation {
            state_at_exit: SessionState::Ready,
            state_before_close: SessionState::Ready,
            ..mid_turn_crash()
        };
        assert_eq!(judge("se-idle", idle).1, [false]);
    }

    /// A refused crash is recorded, stated as manual from its first
    /// announcement, restarts nothing and spends no restart slot.
    fn assert_recorded_only(key: &str, refused: ExitObservation, why: &str) {
        for _ in 0..5 {
            let (failure, restarts) = judge(key, refused.clone());
            let failure = failure.expect("recorded");
            assert_eq!(failure.kind, FailureKind::ProcessExited);
            assert_eq!(failure.recovery_policy, RecoveryPolicy::Never);
            assert!(details(&failure).contains(why), "{}", details(&failure));
            assert!(restarts.is_empty());
        }
        assert_eq!(active(key).len(), 1, "one failure on record");
        assert_eq!(
            judge(key, mid_turn_crash()).1,
            [false],
            "a later crash still has its restart slot"
        );
    }

    /// Row 8: a turn the operator stopped is not started again.
    #[test]
    fn a_crash_after_an_interrupted_turn_does_not_revive_it() {
        use SessionState::{Interrupting, Processing, Ready};
        for (key, first, second) in [
            ("se-interrupt-both", Interrupting, Interrupting),
            ("se-interrupt-first", Interrupting, Ready),
            ("se-interrupt-second", Processing, Interrupting),
        ] {
            let seen = ExitObservation {
                state_at_exit: first,
                state_before_close: second,
                ..mid_turn_crash()
            };
            assert_recorded_only(key, seen, "interrupted");
        }
        // The interrupt was asked for but never reached the CLI.
        let unsent = ExitObservation {
            interrupt_requested: true,
            ..mid_turn_crash()
        };
        assert_recorded_only("se-interrupt-unsent", unsent, "interrupted");
        // Its turn had ended, so there is nothing to revive.
        let idle = ExitObservation {
            interrupt_requested: true,
            state_before_close: SessionState::Ready,
            ..mid_turn_crash()
        };
        assert_eq!(judge("se-interrupt-earlier", idle).1, [false]);
    }

    /// Row 9, for both kinds of caller: the conductor's workers have no pid
    /// tracker, a workflow phase's session has one.
    #[test]
    fn a_crash_its_caller_recovers_is_only_recorded() {
        for (key, pid_tracking) in [
            ("se-owned-worker", PidTracking::Untracked),
            ("se-owned-phase", PidTracking::StillTracked),
        ] {
            let seen = ExitObservation {
                pid_tracking,
                recovery_owned_by_caller: true,
                ..mid_turn_crash()
            };
            assert_recorded_only(key, seen, "handles its failures itself");
        }
    }

    /// A session that had finished is not brought back, whichever lane it ran in.
    #[test]
    fn a_crash_does_not_bring_back_a_finished_session() {
        let key = "se-finished";
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("sessions.json")).unwrap();
        let crash = || ExitObservation {
            had_finished: had_finished(Some(&store), key),
            ..mid_turn_crash()
        };
        assert_eq!(crash().had_finished, Some(false), "a chat has no row");
        store.record_open(test_open_record(key));
        assert_eq!(crash().had_finished, Some(false), "still at work");

        store.set_finished(key, true, None).unwrap();
        assert_recorded_only(key, crash(), "the session had finished");

        store.set_finished(key, false, None).unwrap();
        assert_eq!(crash().had_finished, Some(false), "the mark was taken back");
    }

    /// Doubt withholds the restart, as with the pid tracker. A damaged store file
    /// alone does not: a chat has no row that it could have lost.
    #[test]
    fn an_unreadable_finished_mark_withholds_the_restart() {
        let key = "se-mark-unreadable";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        std::fs::write(&path, "[]").unwrap();
        let store = SessionLifecycleStore::open(path).unwrap();
        assert!(store.is_load_degraded());
        assert_eq!(had_finished(Some(&store), key), Some(false));

        store.poison_for_test();
        let seen = ExitObservation {
            had_finished: had_finished(Some(&store), key),
            ..mid_turn_crash()
        };
        assert_recorded_only(key, seen, "whether it had finished could not be read");
        assert_eq!(had_finished(None, key), None);
    }

    /// The waiter needs a running app, so what it asks is read from its source.
    #[test]
    fn the_waiter_asks_whether_the_session_had_finished() {
        let src = include_str!("../claude_session/session.rs");
        let seen = src.split_once("decide(&ExitObservation {").unwrap().1;
        let seen = seen.split_once("});").unwrap().0;
        let seen: String = seen.split_whitespace().collect();
        let asks = "had_finished:crate::session::structured_exit::had_finished(\
                    lifecycle.as_deref().map(|store|&**store),&session_id_for_waiter,),";
        assert!(seen.contains(asks), "{seen}");
    }

    #[test]
    fn an_unreadable_pid_tracker_withholds_the_restart() {
        let seen = ExitObservation {
            pid_tracking: PidTracking::Unreadable,
            ..mid_turn_crash()
        };
        assert_recorded_only("se-unreadable", seen, "could not be read");
    }

    /// Rows 1, 2, 4, 5, 6 and 7: nothing is recorded, nothing restarted.
    #[test]
    fn an_exit_that_is_no_failure_reports_nothing() {
        let crash = mid_turn_crash;
        let mut rows = vec![
            (
                "row 2: a stop took the pid out",
                ExitObservation {
                    pid_tracking: PidTracking::StopRequested,
                    ..crash()
                },
            ),
            (
                "row 5: exit code 0",
                ExitObservation {
                    child: ChildExit::Exited {
                        code: Some(0),
                        signal: None,
                    },
                    ..crash()
                },
            ),
            (
                "row 6: the wait failed",
                ExitObservation {
                    child: ChildExit::WaitFailed,
                    ..crash()
                },
            ),
            (
                "row 7: the runner closed stdin",
                ExitObservation {
                    stdin_open: false,
                    ..crash()
                },
            ),
        ];
        // Rows 1 and 4, at either read.
        for state in [
            SessionState::Closed,
            SessionState::Closing,
            SessionState::Promoting,
            SessionState::Created,
            SessionState::Initializing,
        ] {
            rows.push((
                "rows 1 and 4, first read",
                ExitObservation {
                    state_at_exit: state,
                    ..crash()
                },
            ));
            rows.push((
                "rows 1 and 4, second read",
                ExitObservation {
                    state_before_close: state,
                    ..crash()
                },
            ));
        }
        for (row, seen) in rows {
            assert_eq!(judge("se-nothing", seen.clone()), (None, vec![]), "{row}");
            assert!(matches!(decide(&seen), ExitDecision::Nothing(_)), "{row}");
        }
        assert!(active("se-nothing").is_empty());
    }

    /// Row 3: a failure with a name keeps its own policy, whatever else is
    /// true of the exit — except that a stop or a close still wins.
    #[test]
    fn a_recognised_failure_keeps_its_own_policy() {
        let quota = || ExitObservation {
            stderr: "You've hit your session limit · resets 3pm".into(),
            ..mid_turn_crash()
        };
        let (failure, restarts) = judge("se-quota", quota());
        assert_eq!(failure.expect("recorded").kind, FailureKind::QuotaExhausted);
        assert_eq!(restarts, [true], "on another account, as before");

        // Rows 7 and 9 speak only for a crash with no name; row 8 keeps the
        // recovery and only sends no turn.
        for (key, seen) in [
            (
                "se-quota-stdin",
                ExitObservation {
                    stdin_open: false,
                    ..quota()
                },
            ),
            (
                "se-quota-interrupted",
                ExitObservation {
                    state_at_exit: SessionState::Interrupting,
                    ..quota()
                },
            ),
            (
                "se-quota-owned",
                ExitObservation {
                    recovery_owned_by_caller: true,
                    ..quota()
                },
            ),
        ] {
            assert_eq!(judge(key, seen).1, [true], "{key}");
        }

        for (interrupted, seen) in [
            (false, quota()),
            (
                true,
                ExitObservation {
                    state_at_exit: SessionState::Interrupting,
                    ..quota()
                },
            ),
            (
                true,
                ExitObservation {
                    state_before_close: SessionState::Interrupting,
                    ..quota()
                },
            ),
            (
                true,
                ExitObservation {
                    interrupt_requested: true,
                    ..quota()
                },
            ),
        ] {
            let named = ExitObservation {
                failure_is_named: true,
                ..seen
            };
            let ExitDecision::Report(report) = decide(&named) else {
                panic!("a quota exit is reported");
            };
            assert_eq!(
                report.cause,
                RestartCause::NamedFailure {
                    turn_interrupted: interrupted
                }
            );
        }

        // The child may be alive: recorded under its name, not restarted.
        let (failure, restarts) = judge(
            "se-quota-wait-failed",
            ExitObservation {
                child: ChildExit::WaitFailed,
                ..quota()
            },
        );
        let failure = failure.expect("recorded");
        assert_eq!(failure.kind, FailureKind::QuotaExhausted);
        assert_eq!(failure.recovery_policy, RecoveryPolicy::Never);
        assert!(details(&failure).contains("may still be running"));
        assert!(restarts.is_empty());

        for stopped in [
            ExitObservation {
                pid_tracking: PidTracking::StopRequested,
                ..quota()
            },
            ExitObservation {
                state_at_exit: SessionState::Closed,
                ..quota()
            },
        ] {
            assert_eq!(judge("se-quota-stopped", stopped), (None, vec![]));
        }
    }

    /// A session that keeps dying is restarted three times, then left alone
    /// with a failure that promises nothing.
    #[test]
    fn a_crash_loop_stops_at_the_restart_cap() {
        let key = "se-loop";
        for _ in 0..3 {
            assert_eq!(judge(key, mid_turn_crash()).1, [false]);
        }
        let (failure, restarts) = judge(key, mid_turn_crash());
        assert!(restarts.is_empty(), "the cap is spent");
        assert_eq!(
            failure.expect("recorded").recovery_policy,
            RecoveryPolicy::Never
        );
        let left = active(key);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].recovery_policy, RecoveryPolicy::Never);
        assert!(details(&left[0]).contains("no automatic action"));
    }

    #[test]
    fn untracking_says_whether_a_stop_came_first() {
        assert_eq!(untrack_exited_pid(None, 7), PidTracking::Untracked);

        let tracker = Mutex::new(vec![7, 8]);
        assert_eq!(
            untrack_exited_pid(Some(&tracker), 7),
            PidTracking::StillTracked
        );
        assert_eq!(*tracker.lock().unwrap(), [8]);
        assert_eq!(
            untrack_exited_pid(Some(&tracker), 7),
            PidTracking::StopRequested
        );

        let poisoned = Arc::new(Mutex::new(vec![7]));
        let holder = poisoned.clone();
        let _ = std::thread::spawn(move || {
            let _held = holder.lock().unwrap();
            panic!("poison the tracker");
        })
        .join();
        assert_eq!(
            untrack_exited_pid(Some(&poisoned), 7),
            PidTracking::Unreadable
        );
        let left = poisoned.lock().unwrap_or_else(|p| p.into_inner());
        assert!(left.is_empty(), "the dead pid is gone either way");
    }

    #[test]
    fn the_logged_stderr_line_is_the_last_one_with_text() {
        assert_eq!(last_stderr_line("first\n  the cause  \n\n"), "the cause");
        assert_eq!(last_stderr_line(""), "");
    }
}
