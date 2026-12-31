Lane `qontinui/qontinui-runner/auto-1` batch 1: 2 released plan range(s), rebased onto `main` b8b0345924de.

Plan: 2026-12-26-structured-crash-resume-and-interrupt-race phases: 1,2
Plan: 2026-12-26-crash-restart-replay-ordering-gaps phases: 1,2

Resolves-Followup: 430a48f9-4a20-4b42-87d1-8e2bfbc639d4

## Per-plan review (D7)

| Plan | Commits (by trailer, after rebase) | Review finding id | Verification banner | Released |
|---|---|---|---|---|
| `2026-12-26-structured-crash-resume-and-interrupt-race` | 4 commit(s) carrying `Plan: 2026-12-26-structured-crash-resume-and-interrupt-race` | `review-arm:9a4bdfab-a249-4584-ae7d-73d528a2e512@e042f88ec3258bd208e91c50a1ba30283358fc18` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=7 tests_ran=22296 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=84` | 2026-12-26T14:19:42Z at `e042f88ec325` |
| `2026-12-26-crash-restart-replay-ordering-gaps` | 5 commit(s) carrying `Plan: 2026-12-26-crash-restart-replay-ordering-gaps` | `review-arm:f5a3d8bd-c9a4-4ed7-9d60-219e4bdb80f8@82c19fc79f19a84faf4d054ec8754635608515d0` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=8 tests_ran=22316 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=462` | 2026-12-28T03:13:08Z at `82c19fc79f19` |

## Rebase proof (D4 step 2)

The closer rebased the batch by hand. Every commit is still there, in order, with its author and message. These changed, and were reviewed as `review-arm:c0cac16d-7d31-4635-8021-d712096d85c2@eb7f62eecf06071bde2191d166d00a8cfb4be53a`:

- fix: record and resume a structured session whose process crashed
- refactor(failure-recovery): move the in-place resume and the tests into files of their own

Every difference from a plain rebase, and the test that would fail if it were wrong (all texts and answers: `refs/lanes/auto-1/resolved/1`):

| Item | Kind | Plan | File | Commit | Test |
|---|---|---|---|---|---|
| `f10fc6c9ce91d158` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `5288cca91517` | src-tauri/src/session/structured_exit.rs::the_waiter_asks_whether_the_session_had_finished (pins that the waiter passes this 'lifecycle', so the crate does not  |
| `49846ec4983d21e4` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `5288cca91517` | src-tauri/src/session/structured_exit.rs::the_waiter_asks_whether_the_session_had_finished (fails when the question is gone, when it is asked with another store |
| `322a6e68479712f2` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/session/failure_recovery.rs` | `5288cca91517` | none: a doc comment; the behaviour it states is covered by src-tauri/src/session/structured_exit.rs::a_crash_does_not_bring_back_a_finished_session |
| `b2071279f502df04` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/session/failure_recovery.rs` | `5288cca91517` | src-tauri/src/session/failure_recovery/tests.rs::a_typed_failure_names_the_exit_that_follows_it (does not compile without the line, E0063; up to commit 4 the te |
| `425d416ed761cb6f` | conflict | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/session/mod.rs` | `5288cca91517` | src-tauri/src/commands/doctor.rs::a_doctor_stop_marks_the_exit_as_requested (imports session::structured_exit, so it does not compile without the declaration; t |
| `02f5da9a3bbb60e1` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/session/structured_exit.rs` | `5288cca91517` | src-tauri/src/session/structured_exit.rs::an_unreadable_finished_mark_withholds_the_restart (the module does not compile when either name is missing) |
| `80ff4e99231797f0` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/session/structured_exit.rs` | `5288cca91517` | src-tauri/src/session/structured_exit.rs::a_crash_does_not_bring_back_a_finished_session and src-tauri/src/session/structured_exit.rs::an_unreadable_finished_ma |
| `3a6a68d0fdd048dd` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/session/structured_exit.rs` | `5288cca91517` | src-tauri/src/session/structured_exit.rs::a_crash_does_not_bring_back_a_finished_session and src-tauri/src/session/failure_recovery/tests.rs::a_typed_failure_na |
| `c5cf28dfd25ac7f6` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/session/structured_exit.rs` | `5288cca91517` | src-tauri/src/session/structured_exit.rs::a_crash_does_not_bring_back_a_finished_session and src-tauri/src/session/structured_exit.rs::an_unreadable_finished_ma |
| `94e9f73e8cf98391` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/session/structured_exit.rs` | `5288cca91517` | src-tauri/src/session/structured_exit.rs::a_crash_does_not_bring_back_a_finished_session (does not compile without the import) |
| `3649a6315f2c4fd8` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/session/structured_exit.rs` | `5288cca91517` | src-tauri/src/session/structured_exit.rs::an_unrecognised_crash_is_resumed_once (fails when the fixture says 'Some(true)' or 'None') |
| `0d6c59459e41dbc7` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/session/structured_exit.rs` | `5288cca91517` | src-tauri/src/session/structured_exit.rs::a_crash_does_not_bring_back_a_finished_session, src-tauri/src/session/structured_exit.rs::an_unreadable_finished_mark_ |
| `a4939770e0cd4332` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery.rs` | `c858359d276b` | src-tauri/src/session/failure_recovery/tests.rs::a_crash_resume_stands_down_for_another_owner_of_the_session |
| `4b295ac599d5edf5` | conflict | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery.rs` | `c858359d276b` | src-tauri/src/session/failure_recovery/tests.rs::a_waiting_crash_resume_yields_to_the_operator |
| `7c86f2b95a5edbfd` | conflict | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery.rs` | `c858359d276b` | src-tauri/src/session/failure_recovery/tests.rs::a_crash_resume_stands_down_for_another_owner_of_the_session and src-tauri/src/session/failure_recovery/tests.rs |
| `d475cf6192399d33` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery/resume_in_place.rs` | `c858359d276b` | src-tauri/src/session/failure_recovery/tests.rs::a_waiting_crash_resume_yields_to_the_operator (asserts the text) and src-tauri/src/session/failure_recovery/tes |
| `d802d517eab5f87d` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery/resume_in_place.rs` | `c858359d276b` | none: a doc comment; the check it describes is covered by src-tauri/src/session/failure_recovery/tests.rs::a_waiting_crash_resume_yields_to_the_operator |
| `c223c69d652fb84d` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery/resume_in_place.rs` | `c858359d276b` | src-tauri/src/session/failure_recovery/tests.rs::a_waiting_crash_resume_yields_to_the_operator |
| `f349b1e2b686ebbe` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery/tests.rs` | `c858359d276b` | src-tauri/src/session/failure_recovery/tests.rs::a_typed_failure_names_the_exit_that_follows_it (does not compile without the line, E0063, as at the earlier hea |
| `fa216430c1a31074` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery/tests.rs` | `c858359d276b` | src-tauri/src/session/failure_recovery/tests.rs::a_crash_resume_stands_down_for_another_owner_of_the_session |
| `2cd326b00a918a8c` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery/tests.rs` | `c858359d276b` | src-tauri/src/session/failure_recovery/tests.rs::a_waiting_crash_resume_yields_to_the_operator |

Full verification of this tree: `ci-wait: run 53018294384 of commit eb7f62eecf06071bde2191d166d00a8cfb4be53a: the required jobs succeeded, rust tests_ran=24299`

`git range-diff 75b054dc3c6b..3610ce74260e b8b0345924de..eb7f62eecf06`:

```
 1:  ada2154c7 !  1:  5288cca91 fix: record and resume a structured session whose process crashed
    @@ Commit message
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
         Rebased-By: f5a3d8bd-c9a4-4ed7-9d60-219e4bdb80f8
         Rebased-By: 7de5aacf-09b8-413f-8de4-11938854da16
    +    Rebased-By: c0cac16d-7d31-4635-8021-d712096d85c2
     
      ## src-tauri/src/claude_session/dispatcher.rs ##
     @@ src-tauri/src/claude_session/dispatcher.rs: mod tests {
    @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
     +            let provider = qontinui_runner_lib::cli_profile::claude::ID;
     +            let recovery_owned_by_caller = recovery_owned_for_waiter.load(Ordering::SeqCst);
     +            let last_stderr = last_stderr_line(&stderr_output);
    ++            let lifecycle = tauri::Manager::try_state::<
    ++                Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>,
    ++            >(&app_handle_for_waiter);
     +            let decision = decide(&ExitObservation {
     +                child: child_exit,
     +                state_at_exit,
     +                state_before_close,
     +                stdin_open,
    ++                had_finished: crate::session::structured_exit::had_finished(
    ++                    lifecycle.as_deref().map(|store| &**store),
    ++                    &session_id_for_waiter,
    ++                ),
     +                pid_tracking,
     +                recovery_owned_by_caller,
     +                failure_is_named: crate::session::failure_recovery::structured_exit_is_named(
    @@ src-tauri/src/session/failure_recovery.rs
      //! | `backoff_then_retry` | none: the CLI's TUI owns its own retry, and the runner holds the account (no rotation) | in-place restart on the SAME account after [`backoff_delay`] |
      //! | `handoff_new_session` | `terminal::context_watcher`'s trigger (its flag, threshold and once-per-session debounce apply) | none: the lane has no handoff machinery, so the failure is stated as manual |
     -//! | `resume_same_id` | respawn `--resume <id>` on the same account, claimed, paced and proven like every other mover ([`resume_in_place`]; Claude only, never a gate continuation) | in-place restart on the same account, once a failure is recorded: a child that exits with stderr the classifier does not recognise and no typed failure before it records none, and is not restarted |
    -+//! | `resume_same_id` | respawn `--resume <id>` on the same account, claimed, paced and proven like every other mover ([`resume_in_place`]; Claude only, never a gate continuation) | in-place restart on the same account, resuming the CLI's own conversation where this machine holds it. [`super::structured_exit`] decides which exits are crashes; one after an interrupt, or of a session whose caller recovers it, is recorded but stated as manual |
    ++//! | `resume_same_id` | respawn `--resume <id>` on the same account, claimed, paced and proven like every other mover ([`resume_in_place`]; Claude only, never a gate continuation) | in-place restart on the same account, resuming the CLI's own conversation where this machine holds it. [`super::structured_exit`] decides which exits are crashes; one after an interrupt, of a session that had finished, or of one whose caller recovers it, is recorded but stated as manual |
      //! | `never` (and the two unproduced policies) | none | none |
      //!
      //! Every automatic restart is bounded per session over a rolling window:
    @@ src-tauri/src/session/failure_recovery.rs: mod tests {
     +            state_at_exit: SessionState::Ready,
     +            state_before_close: SessionState::Ready,
     +            stdin_open: true,
    ++            had_finished: Some(false),
     +            pid_tracking: PidTracking::StillTracked,
     +            recovery_owned_by_caller: false,
     +            failure_is_named: true,
    @@ src-tauri/src/session/mod.rs
     @@ src-tauri/src/session/mod.rs: pub mod launch_consumed_spool; // Undelivered launch-ledger `consumed` acks spoo
      pub mod spawn_report_spool; // Undelivered `spawn-failed` reports spooled to the session outbox and replayed by the CoordSync drain (plan 2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling, Phase 6)
      pub mod stop_reason; // "Why did my session stop?" — the typed answer behind GET /sessions/{id}/stop-reason (plan 2026-09-20-the-published-product-works-without-knowing-a-development-environment-exists, C5)
    - pub mod stray_wait; // Tells a wait loop that can never end from work, so a finished session it holds can close (plan 2026-10-23-finished-sessions-stay-busy-behind-background-wait-loops-that-can-never-exit, Phase 4)
    + pub mod stray_wait; // Tells a wait loop that can never end from work, so the census does not call a finished session busy because of one (plan 2026-10-23-finished-sessions-stay-busy-behind-background-wait-loops-that-can-never-exit, Phase 4)
     +pub mod structured_exit; // Decides what the exit of a stream-json session's child reports: a stop, a named failure, or a crash to resume (plan 2026-12-26-structured-crash-resume-and-interrupt-race, Phase 1)
      pub mod terminal_door_key; // Door-scoped keys derived from a terminal's per-spawn secret (beside permission_accept's grant registry): how a loopback request proves WHICH terminal it comes from (plan 2026-11-05-transcript-bind-refuses-a-hosted-session-whose-only-key-is-the-workdir-nonce, Phase 2)
      pub mod tracking_health;
    @@ src-tauri/src/session/structured_exit.rs (new)
     +use std::sync::Mutex;
     +
     +use super::failure::{last_nonempty_line, FailureSignal};
    ++use super::session_lifecycle_store::{RecordUnknown, SessionLifecycleStore};
     +use crate::claude_session::SessionState;
     +
     +/// How waiting for the child ended.
    @@ src-tauri/src/session/structured_exit.rs (new)
     +    }
     +}
     +
    ++/// Whether the session with this id had declared its work finished, or `None`
    ++/// when that cannot be read. One without a lifecycle row, such as a chat, was
    ++/// never marked. That holds after a damaged store file was loaded too, or no
    ++/// chat would be resumed until somebody deletes the store's `.degraded` marker.
    ++pub fn had_finished(store: Option<&SessionLifecycleStore>, session_id: &str) -> Option<bool> {
    ++    match store?.get_checked(session_id) {
    ++        Ok(row) => Some(row.is_some_and(|row| row.finished_at.is_some())),
    ++        Err(RecordUnknown::Degraded(_)) => Some(false),
    ++        Err(RecordUnknown::Poisoned) => None,
    ++    }
    ++}
    ++
     +/// Everything the waiter saw about one exit.
     +#[derive(Debug, Clone)]
     +pub struct ExitObservation {
    @@ src-tauri/src/session/structured_exit.rs (new)
     +    /// Whether the runner still held the child's stdin open, read before the
     +    /// waiter closes it itself.
     +    pub stdin_open: bool,
    ++    /// Whether the session had declared its work finished ([`had_finished`]).
    ++    pub had_finished: Option<bool>,
     +    pub pid_tracking: PidTracking,
     +    /// The caller that started the session recovers it itself
     +    /// (`ClaudeSession::mark_recovery_owned_by_caller`).
    @@ src-tauri/src/session/structured_exit.rs (new)
     +    } else if seen.recovery_owned_by_caller {
     +        Some("the work that started this session handles its failures itself")
     +    } else {
    -+        None
    ++        match seen.had_finished {
    ++            // Nobody waits for it. A terminal session is left alone too
    ++            // (`failure_recovery::plan_for`).
    ++            Some(true) => Some("the session had finished"),
    ++            Some(false) => None,
    ++            None => Some("whether it had finished could not be read"),
    ++        }
     +    };
     +    Report(ExitReport {
     +        signal: FailureSignal::Exit { code, signal },
    @@ src-tauri/src/session/structured_exit.rs (new)
     +    use crate::session::failure_recovery::{
     +        active, report_then, structured_exit_is_named, RecoveryTarget, StructuredRestart,
     +    };
    ++    use crate::session::session_lifecycle_store::test_open_record;
     +    use qontinui_types::cli_session::{FailureKind, RecoveryPolicy, SessionFailure};
     +    use std::sync::Arc;
     +
    @@ src-tauri/src/session/structured_exit.rs (new)
     +            state_at_exit: SessionState::Processing,
     +            state_before_close: SessionState::Processing,
     +            stdin_open: true,
    ++            had_finished: Some(false),
     +            pid_tracking: PidTracking::Untracked,
     +            recovery_owned_by_caller: false,
     +            failure_is_named: false,
    @@ src-tauri/src/session/structured_exit.rs (new)
     +        }
     +    }
     +
    ++    /// A session that had finished is not brought back, whichever lane it ran in.
    ++    #[test]
    ++    fn a_crash_does_not_bring_back_a_finished_session() {
    ++        let key = "se-finished";
    ++        let dir = tempfile::tempdir().unwrap();
    ++        let store = SessionLifecycleStore::open(dir.path().join("sessions.json")).unwrap();
    ++        let crash = || ExitObservation {
    ++            had_finished: had_finished(Some(&store), key),
    ++            ..mid_turn_crash()
    ++        };
    ++        assert_eq!(crash().had_finished, Some(false), "a chat has no row");
    ++        store.record_open(test_open_record(key));
    ++        assert_eq!(crash().had_finished, Some(false), "still at work");
    ++
    ++        store.set_finished(key, true, None).unwrap();
    ++        assert_recorded_only(key, crash(), "the session had finished");
    ++
    ++        store.set_finished(key, false, None).unwrap();
    ++        assert_eq!(crash().had_finished, Some(false), "the mark was taken back");
    ++    }
    ++
    ++    /// Doubt withholds the restart, as with the pid tracker. A damaged store file
    ++    /// alone does not: a chat has no row that it could have lost.
    ++    #[test]
    ++    fn an_unreadable_finished_mark_withholds_the_restart() {
    ++        let key = "se-mark-unreadable";
    ++        let dir = tempfile::tempdir().unwrap();
    ++        let path = dir.path().join("sessions.json");
    ++        std::fs::write(&path, "[]").unwrap();
    ++        let store = SessionLifecycleStore::open(path).unwrap();
    ++        assert!(store.is_load_degraded());
    ++        assert_eq!(had_finished(Some(&store), key), Some(false));
    ++
    ++        store.poison_for_test();
    ++        let seen = ExitObservation {
    ++            had_finished: had_finished(Some(&store), key),
    ++            ..mid_turn_crash()
    ++        };
    ++        assert_recorded_only(key, seen, "whether it had finished could not be read");
    ++        assert_eq!(had_finished(None, key), None);
    ++    }
    ++
    ++    /// The waiter needs a running app, so what it asks is read from its source.
    ++    #[test]
    ++    fn the_waiter_asks_whether_the_session_had_finished() {
    ++        let src = include_str!("../claude_session/session.rs");
    ++        let seen = src.split_once("decide(&ExitObservation {").unwrap().1;
    ++        let seen = seen.split_once("});").unwrap().0;
    ++        let seen: String = seen.split_whitespace().collect();
    ++        let asks = "had_finished:crate::session::structured_exit::had_finished(\
    ++                    lifecycle.as_deref().map(|store|&**store),&session_id_for_waiter,),";
    ++        assert!(seen.contains(asks), "{seen}");
    ++    }
    ++
     +    #[test]
     +    fn an_unreadable_pid_tracker_withholds_the_restart() {
     +        let seen = ExitObservation {
 2:  1763db9fa !  2:  b26e7c081 fix(claude-session): an interrupt can no longer race a turn or its result
    @@ Commit message
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
         Rebased-By: f5a3d8bd-c9a4-4ed7-9d60-219e4bdb80f8
         Rebased-By: 7de5aacf-09b8-413f-8de4-11938854da16
    +    Rebased-By: c0cac16d-7d31-4635-8021-d712096d85c2
     
      ## src-tauri/src/claude_session/dispatcher.rs ##
     @@
 3:  0f9032169 !  3:  f33f33c90 fix(claude-session): a restart loses no message and revives no stopped turn
    @@ Commit message
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
         Rebased-By: f5a3d8bd-c9a4-4ed7-9d60-219e4bdb80f8
         Rebased-By: 7de5aacf-09b8-413f-8de4-11938854da16
    +    Rebased-By: c0cac16d-7d31-4635-8021-d712096d85c2
     
      ## src-tauri/src/claude_session/dispatcher.rs ##
     @@ src-tauri/src/claude_session/dispatcher.rs: pub fn observe_frame(
    @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
              let recovery_owned_for_waiter = recovery_owned_by_caller.clone();
      
     @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
    -                 stdin_open,
    +                 ),
                      pid_tracking,
                      recovery_owned_by_caller,
     +                interrupt_requested: turns_for_waiter.take_interrupt_request(),
    @@ src-tauri/src/commands/doctor.rs: mod tests {
     
      ## src-tauri/src/session/failure_recovery.rs ##
     @@ src-tauri/src/session/failure_recovery.rs: mod tests {
    -             stdin_open: true,
    +             had_finished: Some(false),
                  pid_tracking: PidTracking::StillTracked,
                  recovery_owned_by_caller: false,
     +            interrupt_requested: false,
    @@ src-tauri/src/session/structured_exit.rs: pub fn decide(seen: &ExitObservation)
          })
      }
     @@ src-tauri/src/session/structured_exit.rs: mod tests {
    -             stdin_open: true,
    +             had_finished: Some(false),
                  pid_tracking: PidTracking::Untracked,
                  recovery_owned_by_caller: false,
     +            interrupt_requested: false,
 4:  c9728ae62 !  4:  855bc8489 fix(claude-session): a restart tells its texts apart by origin, not by words
    @@ Commit message
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
         Rebased-By: f5a3d8bd-c9a4-4ed7-9d60-219e4bdb80f8
         Rebased-By: 7de5aacf-09b8-413f-8de4-11938854da16
    +    Rebased-By: c0cac16d-7d31-4635-8021-d712096d85c2
     
      ## src-tauri/src/claude_session/dispatcher.rs ##
     @@ src-tauri/src/claude_session/dispatcher.rs: pub fn unsuccessful_but_not_failed(
 5:  5459b2786 !  5:  c858359d2 refactor(failure-recovery): move the in-place resume and the tests into files of their own
    @@ Commit message
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
         Rebased-By: f5a3d8bd-c9a4-4ed7-9d60-219e4bdb80f8
         Rebased-By: 7de5aacf-09b8-413f-8de4-11938854da16
    +    Rebased-By: c0cac16d-7d31-4635-8021-d712096d85c2
     
      ## src-tauri/src/runner_close_sites.txt ##
     @@ src-tauri/src/runner_close_sites.txt: terminal/respawn_liveness.rs | retire | exempt | a pane superseded by the pane t
    @@ src-tauri/src/session/failure_recovery.rs: use tracing::{info, warn};
     +
     +use resume_in_place::{
     +    resume_in_place, resume_in_place_supported, take_resume_slot, RESUME_CAP, RESUME_WINDOW,
    ++    SESSION_HAD_FINISHED,
     +};
     +
      /// The Tauri event (and WS channel) every failure notice travels on.
    @@ src-tauri/src/session/failure_recovery.rs: fn take_slot(
     -    Ok(())
     -}
     -
    +-/// Why a finished session is not brought back after a crash.
    +-const SESSION_HAD_FINISHED: &str = "the session had finished";
    +-
     -/// Why a crash resume that waited must not spawn after all: the operator
    --/// closed the session, or it already runs in another pane. `None` when its row
    +-/// closed the session, it had finished its work, or it already runs in another
    +-/// pane. `None` when its row
     -/// still describes the pane that died (open on it, or closed by its death).
     -///
     -/// `dead_pane_listed`: the dead pane is still in the terminal manager. An
    @@ src-tauri/src/session/failure_recovery.rs: fn take_slot(
     -    let Some(row) = store.get(&record.claude_session_id) else {
     -        return Some("the session's record is gone");
     -    };
    +-    // Nobody waits for a finished session, and its tab was about to be closed.
    +-    // Every other mover leaves it alone too.
    +-    if row.finished_at.is_some() {
    +-        return Some(SESSION_HAD_FINISHED);
    +-    }
     -    if row.state == "open" {
     -        return (row.terminal_id != record.terminal_id)
     -            .then_some("the session already runs in another pane");
    @@ src-tauri/src/session/failure_recovery.rs: fn take_slot(
     -            state_at_exit: SessionState::Ready,
     -            state_before_close: SessionState::Ready,
     -            stdin_open: true,
    +-            had_finished: Some(false),
     -            pid_tracking: PidTracking::StillTracked,
     -            recovery_owned_by_caller: false,
     -            interrupt_requested: false,
    @@ src-tauri/src/session/failure_recovery.rs: fn take_slot(
     -        ));
     -        crate::agent_runtime::deregister_continuation_for_test(&term);
     -        assert!(matches!(plan_for(&target, &f, now), Plan::PtyResume(_)));
    +-
    +-        // One that had finished is not announced as coming back.
    +-        store.set_finished(&sid, true, None).unwrap();
    +-        let finished = RecoveryTarget::Pty {
    +-            terminal_id: term,
    +-            record: store.get(&sid).map(Box::new),
    +-        };
    +-        assert!(matches!(
    +-            plan_for(&finished, &f, now),
    +-            Plan::Declined(why) if why == SESSION_HAD_FINISHED
    +-        ));
     -    }
     -
     -    fn open_claude_row(
    @@ src-tauri/src/session/failure_recovery.rs: fn take_slot(
     -            None,
     -            "the pane's own death does not cancel its resume"
     -        );
    +-        // A session that had finished has nothing to come back for.
    +-        store.set_finished("sess", true, None).unwrap();
    +-        assert_eq!(
    +-            resume_overtaken(&store, &record, true),
    +-            Some("the session had finished")
    +-        );
    +-        store.set_finished("sess", false, None).unwrap();
    +-        assert_eq!(resume_overtaken(&store, &record, true), None);
     -        // The operator closes the dead tab: the row's reason stays `pty-exit`.
     -        store.record_close_checked("sess", Some("dead"), CLOSE_REASON_EXPLICIT);
     -        assert_eq!(resume_overtaken(&store, &record, true), None);
    @@ src-tauri/src/session/failure_recovery/resume_in_place.rs (new)
     +    Ok(())
     +}
     +
    ++/// Why a finished session is not brought back after a crash.
    ++pub(super) const SESSION_HAD_FINISHED: &str = "the session had finished";
    ++
     +/// Why a crash resume that waited must not spawn after all: the operator
    -+/// closed the session, or it already runs in another pane. `None` when its row
    ++/// closed the session, it had finished its work, or it already runs in another
    ++/// pane. `None` when its row
     +/// still describes the pane that died (open on it, or closed by its death).
     +///
     +/// `dead_pane_listed`: the dead pane is still in the terminal manager. An
    @@ src-tauri/src/session/failure_recovery/resume_in_place.rs (new)
     +    let Some(row) = store.get(&record.claude_session_id) else {
     +        return Some("the session's record is gone");
     +    };
    ++    // Nobody waits for a finished session, and its tab was about to be closed.
    ++    // Every other mover leaves it alone too.
    ++    if row.finished_at.is_some() {
    ++        return Some(SESSION_HAD_FINISHED);
    ++    }
     +    if row.state == "open" {
     +        return (row.terminal_id != record.terminal_id)
     +            .then_some("the session already runs in another pane");
    @@ src-tauri/src/session/failure_recovery/tests.rs (new)
     +        state_at_exit: SessionState::Ready,
     +        state_before_close: SessionState::Ready,
     +        stdin_open: true,
    ++        had_finished: Some(false),
     +        pid_tracking: PidTracking::StillTracked,
     +        recovery_owned_by_caller: false,
     +        interrupt_requested: false,
    @@ src-tauri/src/session/failure_recovery/tests.rs (new)
     +    ));
     +    crate::agent_runtime::deregister_continuation_for_test(&term);
     +    assert!(matches!(plan_for(&target, &f, now), Plan::PtyResume(_)));
    ++
    ++    // One that had finished is not announced as coming back.
    ++    store.set_finished(&sid, true, None).unwrap();
    ++    let finished = RecoveryTarget::Pty {
    ++        terminal_id: term,
    ++        record: store.get(&sid).map(Box::new),
    ++    };
    ++    assert!(matches!(
    ++        plan_for(&finished, &f, now),
    ++        Plan::Declined(why) if why == SESSION_HAD_FINISHED
    ++    ));
     +}
     +
     +fn open_claude_row(
    @@ src-tauri/src/session/failure_recovery/tests.rs (new)
     +        None,
     +        "the pane's own death does not cancel its resume"
     +    );
    ++    // A session that had finished has nothing to come back for.
    ++    store.set_finished("sess", true, None).unwrap();
    ++    assert_eq!(
    ++        resume_in_place::resume_overtaken(&store, &record, true),
    ++        Some("the session had finished")
    ++    );
    ++    store.set_finished("sess", false, None).unwrap();
    ++    assert_eq!(
    ++        resume_in_place::resume_overtaken(&store, &record, true),
    ++        None
    ++    );
     +    // The operator closes the dead tab: the row's reason stays `pty-exit`.
     +    store.record_close_checked("sess", Some("dead"), CLOSE_REASON_EXPLICIT);
     +    assert_eq!(
 6:  a52f783df !  6:  fe93a0bc4 test(spawn-sites): skip a test module that has a file of its own
    @@ Commit message
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
         Rebased-By: f5a3d8bd-c9a4-4ed7-9d60-219e4bdb80f8
         Rebased-By: 7de5aacf-09b8-413f-8de4-11938854da16
    +    Rebased-By: c0cac16d-7d31-4635-8021-d712096d85c2
     
      ## src-tauri/src/runner_close_sites.rs ##
     @@ src-tauri/src/runner_close_sites.rs: fn prepare_all(sources: &Sources) -> Vec<Prepared> {
 7:  ec17acd0a !  7:  e20a0c3be refactor(claude-session): move the session tests into files of their own
    @@ Commit message
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
         Rebased-By: f5a3d8bd-c9a4-4ed7-9d60-219e4bdb80f8
         Rebased-By: 7de5aacf-09b8-413f-8de4-11938854da16
    +    Rebased-By: c0cac16d-7d31-4635-8021-d712096d85c2
     
      ## src-tauri/src/claude_session/permission.rs ##
     @@ src-tauri/src/claude_session/permission.rs: mod tests {
 8:  09d61e0d4 !  8:  ea40c2489 fix: never delete a worktree to make room for a new one
    @@ Commit message
         Session-Id: f5a3d8bd-c9a4-4ed7-9d60-219e4bdb80f8
         Session-Name: resume-unit-4dc6e4bb-lane-lease-8b281810
         Rebased-By: 7de5aacf-09b8-413f-8de4-11938854da16
    +    Rebased-By: c0cac16d-7d31-4635-8021-d712096d85c2
     
      ## src-tauri/src/claude_session/session.rs ##
     @@ src-tauri/src/claude_session/session.rs: struct StructuredLaneRestart {
 9:  3610ce742 !  9:  eb7f62eec fix(spawn-sites): keep path-attribute fixtures out of a file that names a script
    @@ Commit message
         Plan: 2026-12-26-crash-restart-replay-ordering-gaps phases: 2
         Session-Id: 7de5aacf-09b8-413f-8de4-11938854da16
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
    +    Rebased-By: c0cac16d-7d31-4635-8021-d712096d85c2
     
      ## src-tauri/src/runner_spawn_sites.rs ##
     @@ src-tauri/src/runner_spawn_sites.rs: use std::path::{Path, PathBuf};
```

