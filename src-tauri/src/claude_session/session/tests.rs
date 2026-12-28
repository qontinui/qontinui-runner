use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::claude_session::turn_start::test_support::{harness, typed};

#[test]
fn a_restart_claims_restored_context_only_when_it_replayed_one() {
    use crate::claude_session::outgoing::{LogCopy, Outgoing};
    use crate::claude_session::restored_conversation::{delivery, Conversation};
    use crate::claude_session::resume::{ConversationTurn, TurnRole};
    use crate::claude_session::turn_start::{CliHistory, Undelivered};
    use crate::session::structured_exit::RestartCause;
    let notice = |conversation: Conversation, cause| {
        let delivery = delivery(&conversation, cause, Undelivered::default(), &[]);
        super::restart_notice("a", &conversation, &delivery)
    };
    let history = || {
        Conversation::Replayed(vec![ConversationTurn {
            role: TurnRole::User,
            content: "history".into(),
        }])
    };
    let named = RestartCause::NamedFailure {
        turn_interrupted: false,
    };

    assert!(notice(history(), named).contains("context restored"));
    assert!(notice(Conversation::Resumed(None), named).contains("context restored"));
    let bare = notice(Conversation::Empty, named);
    assert!(bare.contains("account 'a'"), "{bare}");
    assert!(!bare.contains("context restored"), "{bare}");
    // No turn was running: the history waits for the operator's next message.
    let idle = RestartCause::Crash {
        turn_in_progress: false,
    };
    let waiting = notice(history(), idle);
    assert!(waiting.contains("with your next message"), "{waiting}");
    assert!(!waiting.contains("context restored"), "{waiting}");
    assert!(!waiting.contains("with your next one"), "{waiting}");
    // The CLI never read the only stored message, and the operator pressed
    // stop: the message waits, and the new process was given nothing.
    let told = |cause, undelivered, parked: &[String]| {
        let conversation = history();
        let delivery = delivery(&conversation, cause, undelivered, parked);
        super::restart_notice("a", &conversation, &delivery)
    };
    let unread = |interrupted| Undelivered {
        messages: vec![Outgoing::message("history", LogCopy::Stored)],
        interrupted,
        ..Undelivered::default()
    };
    let stopped = told(named, unread(true), &[]);
    assert!(stopped.contains("with your next message"), "{stopped}");
    assert!(stopped.contains("with your next one"), "{stopped}");
    assert!(!stopped.contains("context restored"), "{stopped}");
    // It still waits when the new process dies idle.
    let again = told(idle, Undelivered::default(), &["history".to_string()]);
    assert!(again.contains("with your next message"), "{again}");
    assert!(!again.contains("context restored"), "{again}");
    // Without the stop it was sent again.
    assert!(told(named, unread(false), &[]).contains("context restored"));
    // No stored conversation can be found, but the old process died before it
    // read the replay it was given: that one is still owed.
    let owed = |interrupted| {
        let replay = Undelivered {
            cli_history: CliHistory::Unread(vec![ConversationTurn {
                role: TurnRole::User,
                content: "history".into(),
            }]),
            interrupted,
            ..Undelivered::default()
        };
        let delivery = delivery(&Conversation::Empty, named, replay, &[]);
        super::restart_notice("a", &Conversation::Empty, &delivery)
    };
    assert!(owed(false).contains("context restored"));
    assert!(owed(true).contains("with your next message"));
}

/// The restart's `ready` must be the last thing a client hears of it.
#[test]
fn a_restart_announces_its_state_after_its_notice() {
    let src = include_str!("../session.rs");
    let body = src.split_once("\n    fn restart_in_place(").unwrap().1;
    let notice = body.find("restart_notice(&label").unwrap();
    let state = body.find("emit_session_state_ex(").unwrap();
    assert!(notice < state);
}

/// A deliberate close is Closed BEFORE the CLI's stdin closes, so a CLI
/// that exits on the EOF finds the waiter reading a deliberate close —
/// never a failure to recover from.
#[test]
fn close_marks_the_state_closed_before_the_cli_sees_eof() {
    use super::super::state::{SessionState, SessionStateTracker};
    let state = SessionStateTracker::new();
    let seen = Mutex::new(None);
    super::mark_closed_then_close_input(&state, || {
        *seen.lock().unwrap() = Some(state.get());
    });
    assert_eq!(*seen.lock().unwrap(), Some(SessionState::Closed));
}

/// A tracker mid-turn.
fn processing() -> super::super::state::SessionStateTracker {
    use super::super::state::{SessionState, SessionStateTracker};
    let state = SessionStateTracker::new();
    for s in [
        SessionState::Initializing,
        SessionState::Ready,
        SessionState::Processing,
    ] {
        state.transition(s).unwrap();
    }
    state
}

fn parked_broker() -> (
    Arc<crate::claude_session::permission::PermissionBroker>,
    Arc<crate::claude_session::permission::test_support::RecordingResponder>,
) {
    use crate::claude_session::permission::{test_support::broker, ControlHandling};
    let (b, out, _sink) = broker(
        crate::session::launch_spec::PermissionMode::Prompt,
        std::time::Duration::from_secs(60),
    );
    assert_eq!(
        b.handle_control_request(&write_request()),
        ControlHandling::Parked
    );
    (b, out)
}

fn write_request() -> crate::claude_protocol::types::CliControlRequest {
    write_request_named("req-1")
}

fn write_request_named(id: &str) -> crate::claude_protocol::types::CliControlRequest {
    let line = r#"{"type":"control_request","request_id":"ID","request":{"subtype":"can_use_tool","tool_name":"Write","input":{"file_path":"/w/a"},"tool_use_id":"t1"}}"#
            .replace("ID", id);
    crate::claude_protocol::codec::decode_message(&line)
        .unwrap()
        .as_control_request()
        .cloned()
        .unwrap()
}

/// The interrupted turn's `result` reaches the stdout thread, which handles
/// it as `dispatch_line` does.
fn the_interrupted_result_arrives(
    b: &crate::claude_session::permission::PermissionBroker,
    turns: &super::TurnStarter,
    state: &super::super::state::SessionStateTracker,
) -> super::dispatcher::FrameOutcome {
    use super::dispatcher::{observe_frame, release_interrupt_at_turn_end, FrameLedger};
    let line = r#"{"type":"result","subtype":"error_during_execution","is_error":true}"#;
    let frame = crate::claude_protocol::codec::decode_message(line).unwrap();
    let mut ledger = FrameLedger::new("session-test-interrupted-result");
    let outcome = observe_frame(&mut ledger, &frame, line.len(), state);
    if let Some(to) = outcome.transitioned_to {
        release_interrupt_at_turn_end(b, to);
    }
    if outcome.ready_for_next {
        turns.send_next();
    }
    outcome
}

/// The CLI can answer an interrupt before its write returns. That answer is
/// the interrupt's, not a failure, and the interrupt worked.
#[test]
fn a_result_arriving_during_the_interrupt_write_is_not_a_failure() {
    use super::super::state::SessionState;
    let (b, _out) = parked_broker();
    let state = processing();
    let h = harness(&state);
    let mut result = None;
    let sent = super::send_interrupt(&b, &h.turns, &state, || {
        result = Some(the_interrupted_result_arrives(&b, &h.turns, &state));
        Ok(())
    });
    let result = result.expect("the interrupt was written");
    assert!(result.turn_ended);
    assert_eq!(result.failure, None, "the runner asked for this turn end");
    assert_eq!(sent, Ok(()), "an interrupt that worked is a success");
    assert_eq!(state.get(), SessionState::Ready);
}

/// A message queued behind the interrupted turn waits for the interrupt to
/// be written, so the interrupt cannot stop the turn it starts.
#[test]
fn a_queued_message_is_sent_only_after_the_interrupt() {
    use super::super::state::SessionState;
    let (b, _out) = parked_broker();
    let state = processing();
    let h = harness(&state);
    assert_eq!(h.turns.send_or_queue(typed("next")), Ok(false));
    super::send_interrupt(&b, &h.turns, &state, || {
        let result = the_interrupted_result_arrives(&b, &h.turns, &state);
        assert_eq!(result.failure, None);
        h.wire.lock().unwrap().push("interrupt".to_string());
        Ok(())
    })
    .unwrap();
    assert_eq!(h.wire(), ["interrupt", "next"]);
    assert_eq!(state.get(), SessionState::Processing);
    assert_eq!(h.announced.load(Ordering::SeqCst), 1);
}

/// The turn ends during the write and the next one parks a request, under a
/// new id or the old one: only what the interrupt found parked is denied.
#[test]
fn a_turn_ending_during_the_write_denies_only_its_own_requests() {
    for (next_id, denied) in [("req-2", 1), ("req-1", 0)] {
        let (b, out) = parked_broker();
        let state = processing();
        let h = harness(&state);
        super::send_interrupt(&b, &h.turns, &state, || {
            the_interrupted_result_arrives(&b, &h.turns, &state);
            b.handle_control_request(&write_request_named(next_id));
            Ok(())
        })
        .unwrap();
        let pending = b.pending();
        assert_eq!(pending.len(), 1, "{next_id} is the next turn's");
        assert_eq!(pending[0].request_id, next_id);
        assert_eq!(out.lines().len(), denied, "{next_id}");
    }
}

/// Stop pressed between the exit and the restart is refused, because there is
/// no CLI to interrupt, but the restart then starts no turn. Pressed in an
/// idle session it means nothing.
#[test]
fn an_interrupt_of_a_dead_session_reaches_its_restart() {
    for dead in [true, false] {
        let tracker = processing();
        if dead {
            tracker.force_close();
        } else {
            tracker
                .transition(super::super::state::SessionState::Ready)
                .unwrap();
        }
        let h = harness(&tracker);
        let (b, _out) = parked_broker();
        let sent = super::send_interrupt(&b, &h.turns, &tracker, || panic!("no CLI"));
        assert!(sent.is_err());
        assert_eq!(h.turns.take_undelivered().interrupted, dead);
    }
}

/// The write fails after the turn ended: the state stays `Ready`, and an
/// interrupt begun since then keeps the broker.
#[test]
fn a_failed_write_after_the_turn_ended_undoes_nothing() {
    use super::super::state::SessionState;
    let (b, _out) = parked_broker();
    let state = processing();
    let h = harness(&state);
    let sent = super::send_interrupt(&b, &h.turns, &state, || {
        the_interrupted_result_arrives(&b, &h.turns, &state);
        assert!(b.begin_interrupt().is_some(), "a later interrupt");
        Err("broken pipe".into())
    });
    assert_eq!(sent, Err("broken pipe".to_string()));
    assert_eq!(state.get(), SessionState::Ready);
    assert!(b.begin_interrupt().is_none(), "still the later interrupt's");
}

/// However the write ends, turns can start again.
#[test]
fn every_way_out_of_an_interrupt_lets_turns_start_again() {
    let writes: [fn() -> Result<(), String>; 3] = [
        || Ok(()),
        || Err("broken pipe".into()),
        || panic!("the write panicked"),
    ];
    for write in writes {
        let (b, _out) = parked_broker();
        let state = processing();
        let h = harness(&state);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            super::send_interrupt(&b, &h.turns, &state, write)
        }));
        assert!(h.turns.hold().is_some());
    }
}

/// Interrupting a turn denies what is parked, after the interrupt is on the
/// wire and the state says so, and a request still arriving is not parked.
#[test]
fn an_interrupt_settles_parked_permission_requests() {
    use super::super::state::SessionState;
    let (b, out) = parked_broker();
    let state = processing();
    let h = harness(&state);
    super::send_interrupt(&b, &h.turns, &state, || {
        assert!(out.lines().is_empty(), "the interrupt goes out first");
        Ok(())
    })
    .unwrap();
    assert_eq!(state.get(), SessionState::Interrupting);
    assert!(b.pending().is_empty());
    assert_eq!(out.lines().len(), 1);
    b.handle_control_request(&write_request());
    assert!(b.pending().is_empty(), "a late request is not parked");
}

/// A second interrupt of the same turn sends nothing and does not release
/// the broker the first one holds.
#[test]
fn a_second_interrupt_does_not_release_the_first() {
    let (b, out) = parked_broker();
    let state = processing();
    let h = harness(&state);
    let second = || super::send_interrupt(&b, &h.turns, &state, || panic!("sent twice")).is_err();
    super::send_interrupt(&b, &h.turns, &state, || {
        // A second caller that also saw `Processing`.
        assert!(second());
        Ok(())
    })
    .unwrap();
    assert!(second());
    b.handle_control_request(&write_request());
    assert!(b.pending().is_empty(), "still interrupting");
    assert_eq!(out.lines().len(), 2, "both requests were denied");
}

/// An interrupt that never reached the CLI leaves the request answerable.
#[test]
fn an_unsent_interrupt_leaves_permission_requests_parked() {
    use super::super::state::SessionState;
    let (b, out) = parked_broker();
    let state = processing();
    let h = harness(&state);
    let sent = super::send_interrupt(&b, &h.turns, &state, || Err("broken pipe".into()));
    assert!(sent.is_err());
    assert!(
        h.turns.take_interrupt_request(),
        "the operator did stop this turn"
    );
    assert_eq!(state.get(), SessionState::Processing);
    assert_eq!(b.pending().len(), 1);
    assert!(out.lines().is_empty());
    b.respond(
        "req-1",
        crate::claude_session::permission::PermissionDecision::Allow {
            updated_input: None,
        },
    )
    .expect("still answerable");
}

/// The turn ended on its own first: nothing is sent, and the next turn's
/// requests park again.
#[test]
fn an_interrupt_that_finds_the_turn_over_releases_the_broker() {
    use super::super::state::SessionState;
    let (b, _out) = parked_broker();
    let state = processing();
    state.transition(SessionState::Ready).unwrap();
    let h = harness(&state);
    let sent = super::send_interrupt(&b, &h.turns, &state, || panic!("nothing to interrupt"));
    assert!(sent.is_err());
    b.handle_control_request(&write_request());
    assert_eq!(b.pending().len(), 1);
}

#[test]
fn commit_restart_replays_only_after_the_cas_succeeds() {
    use std::cell::RefCell;
    let log = RefCell::new(Vec::new());
    let r = super::commit_restart(
        || Ok(()),
        || {
            log.borrow_mut().push("cas");
            Err("closed".into())
        },
        || log.borrow_mut().push("replay"),
        || log.borrow_mut().push("abandon"),
    );
    assert!(r.is_err());
    assert_eq!(
        *log.borrow(),
        vec!["cas", "abandon"],
        "no turn for a closed session"
    );

    // Not wanted any more once the replacement had started.
    log.borrow_mut().clear();
    let stopping = super::commit_restart(
        || Err("the runner is shutting down".into()),
        || panic!("must not be registered"),
        || panic!("must not be sent anything"),
        || log.borrow_mut().push("abandon"),
    );
    assert!(stopping.is_err());
    assert_eq!(*log.borrow(), vec!["abandon"]);

    log.borrow_mut().clear();
    super::commit_restart(
        || Ok(()),
        || {
            log.borrow_mut().push("cas");
            Ok(())
        },
        || log.borrow_mut().push("replay"),
        || log.borrow_mut().push("abandon"),
    )
    .unwrap();
    assert_eq!(*log.borrow(), vec!["cas", "replay"]);
}

#[test]
fn restart_still_wanted_refuses_closed_replaced_and_draining() {
    use super::super::state::SessionStateTracker;
    let dead = SessionStateTracker::new();
    let other = SessionStateTracker::new();
    assert!(super::restart_verdict(false, None, &dead).is_err());
    assert!(super::restart_verdict(false, Some(&other), &dead).is_err());
    assert!(super::restart_verdict(true, Some(&dead.clone()), &dead).is_err());
    assert!(super::restart_verdict(false, Some(&dead.clone()), &dead).is_ok());
}

/// The text of `src` between `start` and the next `end`.
fn between<'a>(src: &'a str, start: &str, end: &str) -> &'a str {
    let body = src.split_once(start).unwrap_or_else(|| panic!("{start}")).1;
    body.split_once(end).unwrap_or_else(|| panic!("{end}")).0
}

/// The restart needs a running app, so its wiring is read from the source:
/// each guard the pieces are tested for is really asked, in this order.
#[test]
fn the_restart_asks_every_guard() {
    let src = include_str!("../session.rs");
    let wanted = between(
        src,
        concat!("fn still_", "wanted(&self) -> Result<(), String> {"),
        "\n    }\n",
    );
    assert!(wanted.contains("restart_allowed(self.refusal, || {"));

    let verdict = between(
        src,
        concat!("    fn restart_still_", "wanted("),
        "\n    }\n",
    );
    assert!(verdict.contains("drain::is_draining()"));
    assert!(verdict.contains("is_app_quitting()"));

    let restart = between(src, concat!("fn restart_in_", "place("), "\n    }\n");
    let steps = [
        ".hold()",
        "take_undelivered()",
        "restored_conversation::delivery(",
        "&sm.waiting_stored_texts(session_id)",
        "commit_restart(",
        "Self::restart_still_wanted(",
        "sm.replace_if(",
        "delivery.park(",
        "move_parked(&replaced.isolated_edit_ctx, &new_session.isolated_edit_ctx)",
        "hold.start(",
        "drop(hold)",
    ];
    // What the restart reads is noted while the dead session ran.
    let waiter = between(src, concat!("decide(&Exit", "Observation {"), "});");
    assert!(waiter.contains("turns_for_waiter.take_interrupt_request()"));
    let dispatch = between(
        include_str!("../dispatcher.rs"),
        "fn dispatch_line",
        "\n}\n",
    );
    assert!(dispatch.contains("settle_frame(ledger, &msg, line.len(), state_tracker, turns,"));

    let mut rest = restart;
    for step in steps {
        rest = rest
            .split_once(step)
            .unwrap_or_else(|| panic!("{step} is missing or out of order"))
            .1;
    }
}

/// Both callers that recover a session themselves say so right after the
/// spawn, before anything can see the session.
#[test]
fn callers_that_recover_a_session_say_so_before_it_is_used() {
    let phase = between(
        include_str!("../runner.rs"),
        "fn run_claude_session_interactive(",
        "\n}\n",
    );
    let worker = include_str!("../../orchestration_loop/ai_session_executor.rs");
    for (name, body, used) in [
        ("workflow phase", phase, "send_initial_prompt("),
        ("conductor worker", worker, ".register(&trid"),
    ] {
        let before_use = between(body, "ClaudeSession::spawn(", used);
        assert!(
            before_use.contains("session.mark_recovery_owned_by_caller();"),
            "{name}"
        );
    }
}

/// A restarted session keeps its worktree claim: what the dead session had
/// parked is moved, never dropped.
#[test]
fn a_restart_moves_the_parked_worktree_claim() {
    let claim = Arc::new(());
    let (dead, new) = (Mutex::new(Some(claim.clone())), Mutex::new(None));
    super::move_parked(&dead, &new);
    assert_eq!(Arc::strong_count(&claim), 2, "still held");
    assert!(dead.lock().unwrap().is_none());
    assert!(new.lock().unwrap().is_some());
    // Nothing parked replaces nothing.
    super::move_parked(&dead, &new);
    assert!(new.lock().unwrap().is_some());
}

#[test]
fn an_abandoned_restart_does_not_rotate_the_account() {
    let rotated = std::cell::Cell::new(false);
    let r = super::rotate_if_still_wanted(
        true,
        || Err("the session was closed".into()),
        || {
            rotated.set(true);
            Some(())
        },
    );
    assert!(r.is_err());
    assert!(!rotated.get(), "an abandoned restart must not rotate");
    assert!(super::rotate_if_still_wanted(true, || Ok(()), || Some(())).is_ok());
    assert!(super::rotate_if_still_wanted::<()>(true, || Ok(()), || None).is_err());
}

// =======================================================================
// Bidirectional stream-json spawn seam — production call-site coverage for
// the credential scrub (plan
// 2026-08-07-runner-context-visibility-and-session-env-secret-hygiene).
//
// `ClaudeSession::finalize_child_env` IS the env tail of
// `ClaudeSession::spawn` — deleting the `scrub_credential_env_std` call
// from it reddens this test. Highest consequence of the eight seams: this
// one runs bypassPermissions and persists a transcript.
// =======================================================================

#[test]
fn stream_json_session_finalize_child_env_scrubs_credential_values() {
    // console-ok: test-only file, never spawned
    let mut cmd = std::process::Command::new("dummy");
    // As the inherited process env would have supplied them.
    for name in crate::terminal::CREDENTIAL_VALUE_ENV_VARS {
        cmd.env(name, "hunter2");
    }

    super::ClaudeSession::finalize_child_env(
        &mut cmd,
        Some("/tmp/claude-config"),
        "session-under-test",
    );

    crate::terminal::assert_credentials_scrubbed_std(&cmd, "ClaudeSession::finalize_child_env");

    let envs: Vec<(String, Option<String>)> = cmd
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().to_string(),
                v.map(|v| v.to_string_lossy().to_string()),
            )
        })
        .collect();
    assert!(
        envs.iter()
            .any(|(k, v)| k == "CLAUDE_CONFIG_DIR" && v.as_deref() == Some("/tmp/claude-config")),
        "the resolved account pin must still be applied"
    );
    // Plan 2026-09-20-ai-session-handling-is-claude-shaped, Phase 8: the
    // CLI reports its own turn state only when asked (probe Q2), and the
    // credential scrub that runs after must not strip the request.
    assert!(
        envs.iter().any(
            |(k, v)| k == crate::claude_protocol::SESSION_STATE_EVENTS_ENV
                && v.as_deref() == Some("1")
        ),
        "the structured lane must ask the CLI for session_state_changed frames"
    );
}

/// The non-interactive git credential posture, asserted from the ONE shared
/// list so this seam cannot drift from the other seven. Removing the
/// `apply_non_interactive_git_env_*` call from the production function
/// reddens this test.
#[test]
fn stream_json_session_finalize_child_env_applies_non_interactive_git_posture() {
    // console-ok: test-only file, never spawned
    let mut cmd = std::process::Command::new("dummy");
    cmd.env("GIT_ASKPASS", "/some/gui/askpass");

    super::ClaudeSession::finalize_child_env(
        &mut cmd,
        Some("/tmp/claude-config"),
        "session-under-test",
    );

    crate::credential_helper::assert_non_interactive_git_posture_std(
        &cmd,
        "ClaudeSession::finalize_child_env",
    );
    crate::terminal::assert_python_utf8_default_std(&cmd, "ClaudeSession::finalize_child_env");
}

/// The `isolated_edit_ctx` slot on `ClaudeSession` is the worktree-isolation
/// Phase 3 (restart-resilience) fix for the `mem::forget` claim leak: a
/// resumed session OWNS its re-acquired `IsolatedEditContext` in this slot,
/// and `close()` (and `Drop`, since the field lives on the struct) clears
/// the slot so the context's own `Drop` runs — which stops the heartbeat
/// and releases the coord claim. This test pins the load-bearing mechanism:
/// taking the value out of the `Arc<Mutex<Option<_>>>` slot (exactly what
/// `close()` does via `slot.take()`) DROPS the held value. A real
/// `IsolatedEditContext` can't be exercised without a tokio runtime for its
/// fire-and-forget Drop tasks, so we stand in a drop-flagging sentinel held
/// in the same slot shape.
#[test]
fn clearing_isolated_edit_ctx_slot_drops_the_held_value() {
    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    // Same slot shape as `ClaudeSession::isolated_edit_ctx`.
    let slot: Arc<Mutex<Option<DropFlag>>> = Arc::new(Mutex::new(None));

    // Park the value (mirrors `set_isolated_edit_ctx` after resume).
    slot.lock().unwrap().replace(DropFlag(dropped.clone()));
    assert!(
        !dropped.load(Ordering::SeqCst),
        "held value must stay alive while parked on the session"
    );

    // Close path: `close()` does `slot.take()` to drop the context first
    // so the claim release fires ahead of the rest of teardown.
    let taken = slot.lock().unwrap().take();
    assert!(taken.is_some(), "slot held a value before close");
    drop(taken);
    assert!(
        dropped.load(Ordering::SeqCst),
        "clearing the slot must drop the held context (releasing the claim) — \
             NOT leak it the way mem::forget did"
    );
}

/// The typed spawn failure says which side of the CLI process an error
/// came from (plan
/// `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`):
/// only a pre-child failure may let a door remove its fresh tree.
#[test]
fn a_spawn_failure_carries_which_side_of_the_child_it_came_from() {
    let before = super::spawn_failure(false, "model gateway refused".to_string());
    assert!(!before.child_started);
    assert_eq!(before.message, "model gateway refused");
    assert!(super::spawn_failure(true, "init timeout".to_string()).child_started);
}

/// What `structured_exit::decide` judges by is what the child really did.
#[cfg(unix)]
#[test]
fn wait_for_child_says_how_the_child_ended() {
    use crate::session::structured_exit::ChildExit;
    let exited = |code, signal| ChildExit::Exited { code, signal };
    for (script, ended) in [
        ("exit 0", exited(Some(0), None)),
        ("exit 3", exited(Some(3), None)),
        ("kill -9 $$", exited(None, Some(9))),
    ] {
        // console-ok: test-only file, never built into a release binary
        let child = std::process::Command::new("sh")
            .args(["-c", script])
            .spawn()
            .expect("sh");
        assert_eq!(
            super::ClaudeSession::wait_for_child(child, "test"),
            ended,
            "{script}"
        );
    }
}

/// The waiter reads each observation before the step that would change it.
#[test]
fn the_waiter_observes_before_it_changes_anything() {
    let src = include_str!("../session.rs");
    let waiter = src
        .split_once(concat!("let child_exit = Self::", "wait_for_child("))
        .expect("the waiter")
        .1;
    let steps = [
        "let state_at_exit",
        "let stdin_open",
        "untrack_exited_pid(",
        "writer_for_waiter.close()",
        "let state_before_close",
        "state_for_waiter.force_close()",
        "recovery_owned_for_waiter.load(",
        "decide(",
    ];
    let at: Vec<usize> = steps
        .iter()
        .map(|step| waiter.find(step).unwrap_or_else(|| panic!("{step}")))
        .collect();
    assert!(at.is_sorted(), "{steps:?} at {at:?}");
}

/// A session restarted in place is still in the worktree it was promoted into.
/// A spawn needs a running app, so this reads the two places that hand it on.
#[test]
fn a_restart_in_place_keeps_the_worktree_record() {
    let src = include_str!("../session.rs");
    let after = |start: &str| src.split_once(start).expect(start).1;
    assert!(src.contains(concat!("let worktree_for_waiter = ", "worktree.clone();")));
    let waiter = after(concat!(
        "let restart = Arc::new(Structured",
        "LaneRestart {"
    ));
    let captured = waiter.split_once("});").expect("the record").0;
    assert!(captured.contains("worktree: worktree_for_waiter.clone()"));
    let respawn = after(concat!("let new_session = match Self::", "spawn_body("));
    let args = respawn.split_once(") {").expect("its arguments").0;
    assert!(args.contains("dead.worktree.clone(),"), "{args}");
}

/// `child_started` flips exactly once, in the `Ok` arm of the CLI
/// process spawn — never before it (a pre-child refusal would then keep
/// its tree for no reason) and nowhere else.
#[test]
fn child_started_is_set_only_where_the_cli_process_comes_into_being() {
    let src = include_str!("../session.rs");
    let body = src
        .split_once(concat!("fn spawn_", "body("))
        .expect("spawn_body")
        .1;
    let sets: Vec<usize> = body
        .match_indices(concat!("child_started.", "set(true)"))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(sets.len(), 1, "set exactly once");
    let spawn_at = body
        .find(concat!("match cmd.", "spawn() {"))
        .expect("the CLI process spawn");
    assert!(sets[0] > spawn_at, "set only after the process spawn");
    let between = body.get(spawn_at..sets[0]).expect("a char boundary");
    assert!(
        between.contains("Ok(c) =>") && !between.contains("Err("),
        "set inside the spawn's Ok arm: {between}"
    );
}
