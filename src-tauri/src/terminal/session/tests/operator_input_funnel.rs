// The operator-input emitter driven through the real `write` /
// `submit_prompt` / `insert_prompt` funnels (plan
// `2026-09-20-agents-sustained-per-operator-hour-needs-an-operator-touch-record`,
// Phase 2). A child of `session::tests`, so it uses that module's live PTY
// fixtures without growing `session.rs`.

#![cfg(test)]

use super::*;

/// A live fixture BOUND to a coord session id, so the funnel reaches the
/// attributed path (state read + enqueue) instead of stopping at
/// `unattributed`.
fn attributed_session() -> LiveTestSession {
    let session = LiveTestSession::new(Arc::new(Mutex::new(Vec::new())));
    session.set_coord_session_id(uuid::Uuid::new_v4());
    session
}

/// Driven through the real `write` funnel: each producer on a fresh,
/// attributed terminal opens an episode iff its door is `human` or
/// `unknown`.
#[test]
fn write_opens_an_operator_input_episode_only_for_human_and_ambiguous_doors() {
    use crate::terminal::operator_input::actor_class_of;
    let every = [
        PtyWriteCaller::HttpSubmitPrompt,
        PtyWriteCaller::LoopingAgentNudge,
        PtyWriteCaller::AccountMigration,
        PtyWriteCaller::SessionMessagePoller,
        PtyWriteCaller::AutoResponse {
            rule_id: "r".to_string(),
        },
        PtyWriteCaller::WorkerSession,
        PtyWriteCaller::ReviewNotes,
        PtyWriteCaller::TauriTerminalWrite,
        PtyWriteCaller::TauriOperatorAction,
        PtyWriteCaller::TauriAutoApprove,
        PtyWriteCaller::TauriLaunch,
        PtyWriteCaller::TauriUiBridgeAction,
        PtyWriteCaller::TauriTerminalWriteUnspecified,
        PtyWriteCaller::TauriInvokeProxy,
        // Both arms of the relayed door: the operator-web path, and a
        // frame admitted under an attach grant (`remote` block).
        PtyWriteCaller::RemoteTerminalInput(Default::default()),
        PtyWriteCaller::RemoteTerminalInput(crate::terminal::input_funnel::RelayInputProvenance {
            remote_block: true,
            ..Default::default()
        }),
        PtyWriteCaller::HttpWrite,
        PtyWriteCaller::WebSocketInput,
        PtyWriteCaller::PtyTransport,
        PtyWriteCaller::ClaudeCliTransport,
        PtyWriteCaller::LaunchInitialCommand,
        PtyWriteCaller::HttpCreateInitialCommand,
        PtyWriteCaller::StewardLaunchCommand,
        PtyWriteCaller::GracefulExit,
        PtyWriteCaller::FinishTakenBack,
        PtyWriteCaller::Test,
    ];
    let mut emitting = 0;
    for caller in every {
        let expected = u64::from(actor_class_of(&caller).is_some());
        emitting += expected;
        let session = attributed_session();
        let tag = caller.to_string();
        session.write(b"x", caller).expect("live fixture write");
        assert_eq!(
            session.operator_input_episodes().opened(),
            expected,
            "{tag}"
        );
    }
    assert_eq!(emitting, 11, "three human doors + eight ambiguous doors");
}

/// `submit_prompt` is the second funnel and carries the same hook.
#[test]
fn submit_prompt_opens_an_operator_input_episode_for_an_ambiguous_door() {
    let session = attributed_session();
    session
        .submit_prompt("redirect", PtyWriteCaller::HttpSubmitPrompt)
        .expect("live fixture submit");
    assert_eq!(session.operator_input_episodes().opened(), 1);
    let nudge = attributed_session();
    nudge
        .submit_prompt("nudge", PtyWriteCaller::LoopingAgentNudge)
        .expect("live fixture submit");
    assert_eq!(nudge.operator_input_episodes().opened(), 0);
}

/// `insert_prompt` shares `paste_prompt` with `submit_prompt`, so an
/// unsent draft typed through an ambiguous door opens an episode too —
/// and an automated producer's insert still opens none.
#[test]
fn insert_prompt_opens_an_operator_input_episode_for_an_ambiguous_door() {
    let session = attributed_session();
    session
        .insert_prompt("draft", PtyWriteCaller::ReviewNotes)
        .expect("live fixture insert");
    assert_eq!(session.operator_input_episodes().opened(), 1);
    let nudge = attributed_session();
    nudge
        .insert_prompt("draft", PtyWriteCaller::LoopingAgentNudge)
        .expect("live fixture insert");
    assert_eq!(nudge.operator_input_episodes().opened(), 0);
}

/// An empty paste typed nothing: like a zero-byte `write`, it opens no
/// operator-input episode even through an ambiguous door.
#[test]
fn an_empty_insert_opens_no_operator_input_episode() {
    let session = attributed_session();
    let _ = session.insert_prompt("", PtyWriteCaller::ReviewNotes);
    assert_eq!(session.operator_input_episodes().opened(), 0);
    // Control: the same door with a body does open one.
    session
        .insert_prompt("x", PtyWriteCaller::ReviewNotes)
        .expect("live fixture insert");
    assert_eq!(session.operator_input_episodes().opened(), 1);
}

/// 500 keystrokes on an attributed terminal → one episode, ONE state read
/// and ONE event handed to the outbox consumer (two of each only if the loop
/// straddled a bucket boundary, which the bracketing reads detect). Every
/// assertion reads THIS terminal's own counters, which no other test moves;
/// the process-wide `latched` is the one global read, and only as a lower
/// bound on its delta.
#[test]
fn five_hundred_attributed_writes_read_state_once_and_enqueue_once() {
    use crate::session::operator_touch::epoch_bucket;
    let latched = || {
        crate::terminal::operator_input::health_json()["latched"]
            .as_u64()
            .expect("counter")
    };
    let latched_before = latched();

    let session = attributed_session();
    let before = epoch_bucket(chrono::Utc::now().timestamp());
    for _ in 0..500 {
        session
            .write(b"k", PtyWriteCaller::TauriTerminalWrite)
            .expect("live fixture write");
    }
    let after = epoch_bucket(chrono::Utc::now().timestamp());
    let expected = if before == after { 1 } else { 2 };
    let episodes = session.operator_input_episodes();
    assert_eq!(episodes.opened(), expected);
    assert_eq!(
        episodes.state_reads(),
        expected,
        "the grid is read on the latch-opening write only, never per keystroke"
    );
    assert_eq!(
        episodes.enqueued(),
        expected,
        "each opened episode reached the outbox consumer's queue, synchronously"
    );
    assert!(latched() >= latched_before + expected);
}

/// Unattributed (no coord session id): the latch is rolled back, so no
/// state read happens and the bucket is NOT burned — binding the coord id
/// mid-bucket lets the very next write emit.
#[test]
fn an_unattributed_write_does_not_burn_the_bucket() {
    let session = LiveTestSession::new(Arc::new(Mutex::new(Vec::new())));
    session
        .write(b"a", PtyWriteCaller::TauriTerminalWrite)
        .expect("live fixture write");
    let episodes = session.operator_input_episodes();
    assert_eq!(episodes.opened(), 0);
    assert_eq!(episodes.state_reads(), 0);
    assert_eq!(episodes.enqueued(), 0);
    session.set_coord_session_id(uuid::Uuid::new_v4());
    session
        .write(b"b", PtyWriteCaller::TauriTerminalWrite)
        .expect("live fixture write");
    assert_eq!(episodes.opened(), 1);
    assert_eq!(episodes.state_reads(), 1);
    assert_eq!(episodes.enqueued(), 1);
}

/// A focus report is the emulator talking, not a person — no episode.
#[test]
fn a_focus_report_only_chunk_or_an_empty_write_opens_no_operator_input_episode() {
    let session = attributed_session();
    session
        .write(b"\x1b[I", PtyWriteCaller::TauriTerminalWrite)
        .expect("live fixture write");
    session
        .write(b"\x1b[O\x1b[I", PtyWriteCaller::TauriTerminalWrite)
        .expect("live fixture write");
    assert_eq!(session.operator_input_episodes().opened(), 0);
    assert!(session.last_input().last_control_response.is_some());
    // Nor does a zero-byte write: nothing reached the PTY.
    session
        .write(&[], PtyWriteCaller::TauriTerminalWrite)
        .expect("live fixture write");
    assert_eq!(session.operator_input_episodes().opened(), 0);
    assert_eq!(session.operator_input_episodes().state_reads(), 0);
}

/// The non-blocking grid read answers `None` under contention, never waits.
#[test]
fn try_grid_text_does_not_block_on_a_held_grid() {
    let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
    assert!(session.try_grid_text().is_some());
    let grid = session.grid();
    let _held = grid.lock().unwrap();
    assert!(session.try_grid_text().is_none());
}
