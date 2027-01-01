Lane `qontinui/qontinui-runner/auto-1` batch 1: 2 released plan range(s), rebased onto `main` 77cbf4e6ba31.

Plan: 2026-12-26-structured-crash-resume-and-interrupt-race phases: 1,2
Plan: 2026-12-26-crash-restart-replay-ordering-gaps phases: 1,2

Resolves-Followup: 430a48f9-4a20-4b42-87d1-8e2bfbc639d4

## Per-plan review (D7)

| Plan | Commits (by trailer, after rebase) | Review finding id | Verification banner | Released |
|---|---|---|---|---|
| `2026-12-26-structured-crash-resume-and-interrupt-race` | 4 commit(s) carrying `Plan: 2026-12-26-structured-crash-resume-and-interrupt-race` | `review-arm:9a4bdfab-a249-4584-ae7d-73d528a2e512@e042f88ec3258bd208e91c50a1ba30283358fc18` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=7 tests_ran=22296 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=84` | 2026-12-26T14:19:42Z at `e042f88ec325` |
| `2026-12-26-crash-restart-replay-ordering-gaps` | 5 commit(s) carrying `Plan: 2026-12-26-crash-restart-replay-ordering-gaps` | `review-arm:f5a3d8bd-c9a4-4ed7-9d60-219e4bdb80f8@82c19fc79f19a84faf4d054ec8754635608515d0` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=8 tests_ran=22316 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=462` | 2026-12-28T03:13:08Z at `82c19fc79f19` |

## Rebase proof (D4 step 2)

The closer rebased the batch by hand. Every commit is still there, in order, with its author and message. These changed, and were reviewed as `review-arm:eab62602-6d9d-44c6-847b-7fa64e28f448@1586461edc2f7ed6e4c758a32ead4935f6b02dcf`:

- fix: record and resume a structured session whose process crashed
- fix(claude-session): a restart loses no message and revives no stopped turn
- fix(claude-session): a restart tells its texts apart by origin, not by words
- refactor(failure-recovery): move the in-place resume and the tests into files of their own
- refactor(claude-session): move the session tests into files of their own

Every difference from a plain rebase, and the test that would fail if it were wrong (all texts and answers: `refs/lanes/auto-1/resolved/1`):

| Item | Kind | Plan | File | Commit | Test |
|---|---|---|---|---|---|
| `c8b4bd0dbc8a10ed` | conflict | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/manager.rs` | `6b24b26eda54` | src-tauri/src/claude_session/manager.rs::an_empty_table_holds_no_live_session, src-tauri/src/claude_session/manager.rs::a_poisoned_table_holds_no_live_session a |
| `1bdaaf66c7815265` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `6b24b26eda54` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (up to commit 6 it stands in session.rs; read, not ru |
| `81e9b227bddde278` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `6b24b26eda54` | none: a comment; that it is true now shows in src-tauri/src/mcp/backend_relay.rs, which passes 'Some(relay_chat_context(..))' to the spawn where main passed 'No |
| `4e8f486ca31f97a1` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `6b24b26eda54` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (asks about all three outcomes where their texts stan |
| `57efe449f1682cc9` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `6b24b26eda54` | none: the closure needs a running app; the compiler refuses the move, because 'restart_notice' borrows 'delivery' further down |
| `6be7bdcba45faee0` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `6b24b26eda54` | src-tauri/src/claude_session/session/tests.rs::a_restart_announces_its_state_after_its_notice (looks for this call ahead of the state; the landed argument would |
| `b5bc54db50dd40c8` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `6b24b26eda54` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (the changed lines are the test; the landed assertion |
| `d2ac0c4326f20bdc` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `6b24b26eda54` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (these lines are the case; it fails when a waiting hi |
| `dbd33a539b3589b9` | conflict | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `6b24b26eda54` | src-tauri/src/claude_session/session/tests.rs::a_restart_announces_its_state_after_its_notice (fails when the notice stands behind the state; a second one left  |
| `ea0db874b7171d59` | conflict | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `264ceead5c49` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one for the function; for the order the comment gives src |
| `3bf007aac4b4b93a` | conflict | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `264ceead5c49` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one and src-tauri/src/claude_session/session/tests.rs::a_ |
| `5cea8f03a44b6d29` | conflict | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/dispatcher.rs` | `5debda21021a` | src-tauri/src/claude_session/session/tests.rs::the_restart_asks_every_guard (at this commit it looks for the call of 'turn_finished' in the source of 'dispatch_ |
| `67d66b323e4751aa` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `5debda21021a` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (read, not run: its case of an unread message after a |
| `334a9a6093ef6bef` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `5debda21021a` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (fails when the sentence is gone, always there or tur |
| `c23b3dbfb1042653` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `5debda21021a` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (does not compile without the imports) |
| `ce90263019600e8c` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `5debda21021a` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (does not compile with the old argument) |
| `8ff232d4e85580fa` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `5debda21021a` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (does not compile with the old values) |
| `44ec18cf692037b4` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `5debda21021a` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (these lines are its assertions; each fails when the  |
| `149a257da49bfddd` | outside | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `5debda21021a` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (these lines are those cases: after a stop the text m |
| `d72eb3cf81a87da6` | conflict | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `5debda21021a` | src-tauri/src/claude_session/session/tests.rs::the_restart_asks_every_guard (reads from the source that the restart holds, takes and delivers in this order); sr |
| `c0297161bc2cae50` | conflict | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `5debda21021a` | none: the field 'with_next_message' is gone with this commit, so the lines would not compile |
| `6b975b3f8211bdcd` | conflict | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/claude_session/session.rs` | `5debda21021a` | src-tauri/src/claude_session/session/tests.rs::a_restart_announces_its_state_after_its_notice (fails when the notice stands behind the state; a second one left  |
| `fbcc152900435e10` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/dispatcher.rs` | `8b775dba748c` | none: a closing brace; with it the file does not parse |
| `7ceb7920e6eebbc2` | conflict | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/dispatcher.rs` | `8b775dba748c` | none: 'dispatch_line' needs a running app and no test reads this closure; src-tauri/src/claude_session/dispatcher.rs::an_errored_turn_announces_ready_last cover |
| `5bf0704bf4dd2c09` | conflict | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/dispatcher.rs` | `8b775dba748c` | src-tauri/src/claude_session/dispatcher.rs::a_turn_started_while_the_last_one_ends_is_not_retired (the old call would not compile here, 'turn_finished' takes th |
| `c4d229a0b89098be` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session.rs` | `8b775dba748c` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (read, not run: 'owed(true)' needs the first arm, 'ow |
| `98e7b8d0858db306` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session.rs` | `8b775dba748c` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (fails when the arm is gone or says another text; the |
| `0555226d3e6cc715` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session.rs` | `8b775dba748c` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (fails when the sentence is gone, always there or tur |
| `50208f71c0f05586` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session.rs` | `8b775dba748c` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (reads the end of this sentence, so it fails when the |
| `dc9d0b828d648464` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session.rs` | `8b775dba748c` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (does not compile without the import) |
| `4dddf6217a03eefc` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session.rs` | `8b775dba748c` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (does not compile without the import) |
| `ffae66a214b67672` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session.rs` | `8b775dba748c` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (does not compile without the fourth argument) |
| `c8243d51a54b2dc5` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session.rs` | `8b775dba748c` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (the next three cases ask through this helper; withou |
| `d60f5d67ce8ea93a` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session.rs` | `8b775dba748c` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (does not compile without the fourth argument) |
| `0514ddbdd961fbe3` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session.rs` | `8b775dba748c` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (does not compile with the old value; marked 'NotStor |
| `f12aefe6e6d71b49` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session.rs` | `8b775dba748c` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (this is that case; its last assertion fails when a h |
| `ae89a3ab0572cfdf` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session.rs` | `8b775dba748c` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (this is that case: nothing is unread in this restart |
| `ad67d596f9fd0869` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session.rs` | `8b775dba748c` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one (the first line is the unread message that is sent ag |
| `45e6a25c8c66e2eb` | conflict | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session.rs` | `8b775dba748c` | src-tauri/src/claude_session/session/tests.rs::the_restart_asks_every_guard (looks for this argument in the source) and src-tauri/src/claude_session/restored_co |
| `3c25c44ca7549fa4` | conflict | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/runner_spawn_sites.txt` | `f631c7e3e139` | src-tauri/src/runner_spawn_sites.rs::every_launching_site_states_its_run_facts and src-tauri/src/runner_spawn_sites.rs::every_spawn_site_is_listed_and_no_row_is |
| `03c70f4a208c1f0b` | conflict | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery.rs` | `f631c7e3e139` | src-tauri/src/runner_spawn_sites.rs::every_launching_site_states_its_run_facts (fails when the moved resume stamps nothing or names another origin; it does not  |
| `d02e1e47190e5db3` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery/resume_in_place.rs` | `f631c7e3e139` | none: the resume needs a running app and a real pane; the stamp below takes the value, so without these lines the crate does not compile |
| `7e0eb74fd97788f2` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery/resume_in_place.rs` | `f631c7e3e139` | src-tauri/src/runner_spawn_sites.rs::every_launching_site_states_its_run_facts (fails when this file stamps nothing and when it names another origin; it does no |
| `cb9f4aa3b8d99006` | conflict | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session.rs` | `472188593cfe` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one and src-tauri/src/claude_session/session/tests.rs::a_ |
| `df010d51e9b92def` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/claude_session/session/tests.rs` | `472188593cfe` | src-tauri/src/claude_session/session/tests.rs::a_restart_claims_restored_context_only_when_it_replayed_one and src-tauri/src/claude_session/session/tests.rs::a_ |

Full verification of this tree: `# pass 95`

`git range-diff b8b0345924de..eb7f62eecf06 77cbf4e6ba31..1586461edc2f`:

```
 1:  5288cca91 !  1:  6b24b26ed fix: record and resume a structured session whose process crashed
    @@ Commit message
         Rebased-By: f5a3d8bd-c9a4-4ed7-9d60-219e4bdb80f8
         Rebased-By: 7de5aacf-09b8-413f-8de4-11938854da16
         Rebased-By: c0cac16d-7d31-4635-8021-d712096d85c2
    +    Rebased-By: eab62602-6d9d-44c6-847b-7fa64e28f448
     
      ## src-tauri/src/claude_session/dispatcher.rs ##
     @@ src-tauri/src/claude_session/dispatcher.rs: mod tests {
    @@ src-tauri/src/claude_session/manager.rs: impl SessionManager {
          /// Close and remove all active sessions (used during app shutdown or stop-all).
          pub fn close_all_sessions(&self) {
              if let Ok(mut guard) = self.sessions.lock() {
    -@@ src-tauri/src/claude_session/manager.rs: fn replace_entry_if<T>(
    - mod tests {
    -     use super::*;
    +@@ src-tauri/src/claude_session/manager.rs: mod tests {
    +         assert!(!manager.holds_live_session("any-task-run"));
    +     }
      
     +    /// Context parked for a session goes out once, ahead of the message, and
     +    /// is not lost when the send fails.
    @@ src-tauri/src/claude_session/session.rs: impl crate::session::failure_recovery::
          }
      }
      
    +@@ src-tauri/src/claude_session/session.rs: fn mark_closed_then_close_input(state: &SessionStateTracker, close_input: impl F
    + }
    + 
    + /// What a session is told after a restart in place. It claims restored context
    +-/// only when there was a conversation to replay.
    +-fn restart_notice(account_label: &str, replayed: bool) -> String {
    +-    if replayed {
    +-        format!("Session restarted on account '{account_label}'. Conversation context restored.")
    +-    } else {
    +-        format!("Session restarted on account '{account_label}'. No earlier conversation was found to restore.")
    +-    }
    ++/// only when the new process has the conversation.
    ++fn restart_notice(
    ++    account_label: &str,
    ++    conversation: &Conversation,
    ++    delivery: &restored_conversation::Delivery,
    ++) -> String {
    ++    let restored = match (conversation, &delivery.with_next_message) {
    ++        (Conversation::Empty, _) => "No earlier conversation was found to restore.",
    ++        (_, Some(_)) => "Its earlier conversation goes in with your next message.",
    ++        (_, None) => "Conversation context restored.",
    ++    };
    ++    format!("Session restarted on account '{account_label}'. {restored}")
    + }
    + 
    + /// Send an interrupt and settle what it overtakes. The broker stops parking and
     @@ src-tauri/src/claude_session/session.rs: pub struct ClaudeSession {
          /// `2026-09-20-ai-session-handling-is-claude-shaped-provider-manifest-and-failure-taxonomy`,
          /// Phase 9). Shared with the stdout reader.
    @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
              cli_session_ctx: Option<&crate::claude_session::runner::CliSessionContext>,
              agent_log_emitter: Option<super::coord_register::AgentLogEmitter>,
     +        // The ctx the account is read from: the session's own, except where a
    -+        // session with no ctx (a relay chat) is resumed and its account must
    -+        // still be named without tagging its output.
    ++        // session with no ctx is resumed and its account must still be named
    ++        // without tagging its output.
     +        account_ctx: Option<&AiSessionContext>,
     +        child_started: &std::cell::Cell<bool>,
              // Caller-authoritative permission posture. Every autonomous site
    @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
     +                session_id_for_waiter, state_before_close
                  );
      
    -             // Review notes sent into this worker are never confirmed from a
    +             // Run ledger (plan 2026-10-23-session-duration-by-work-type-and-
     @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
                      emitter.close();
                  }
    @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
     +            .map(|mut queue| queue.drain(..).collect())
     +            .unwrap_or_default();
     +        let delivery = restored_conversation::delivery(&conversation, dead.cause, unsent);
    -+        let restored = match (&conversation, &delivery.with_next_message) {
    -+            (Conversation::Empty, _) => "There was no earlier conversation to restore.",
    -+            (_, Some(_)) => "Its earlier conversation goes in with your next message.",
    -+            (_, None) => "Conversation context restored.",
    -+        };
              commit_restart(
                  || {
                      sm.replace_if(session_id, new_session.clone(), |current| {
    @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
     -                if let Some(ref replay_prompt) = conversation_context {
     -                    if let Err(e) = new_session.send_initial_prompt(replay_prompt) {
     -                        warn!("Failed to send replay prompt: {}", e);
    -+                if let Some(context) = delivery.with_next_message {
    -+                    sm.push_pending_context(session_id, context);
    ++                if let Some(context) = &delivery.with_next_message {
    ++                    sm.push_pending_context(session_id, context.clone());
     +                }
     +                if let Some(prompt) = &delivery.turn {
     +                    if let Err(e) = new_session.send_initial_prompt(prompt) {
    @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
                  let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                      emit_ai_output(
                          app_handle,
    --                    &format!(
    --                        "Session restarted on account '{}'. Conversation context restored.",
    --                        label
    --                    ),
    -+                    &format!("Session restarted on account '{label}'. {restored}"),
    +-                    &restart_notice(&label, conversation_context.is_some()),
    ++                    &restart_notice(&label, &conversation, &delivery),
                          "status",
                          None,
                          Some(ctx),
    @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
                  }
              }
     @@ src-tauri/src/claude_session/session.rs: mod tests {
    + 
    +     #[test]
    +     fn a_restart_claims_restored_context_only_when_it_replayed_one() {
    +-        assert!(super::restart_notice("a", true).contains("context restored"));
    +-        let bare = super::restart_notice("a", false);
    ++        use crate::claude_session::restored_conversation::{delivery, Conversation};
    ++        use crate::session::structured_exit::RestartCause;
    ++        let notice = |conversation: Conversation, cause| {
    ++            let delivery = delivery(&conversation, cause, Vec::new());
    ++            super::restart_notice("a", &conversation, &delivery)
    ++        };
    ++        let history = || Conversation::Replayed("history".into());
    ++
    ++        assert!(notice(history(), RestartCause::NamedFailure).contains("context restored"));
    ++        let bare = notice(Conversation::Empty, RestartCause::NamedFailure);
    +         assert!(bare.contains("account 'a'"), "{bare}");
    +         assert!(!bare.contains("context restored"), "{bare}");
    ++        // No turn was running: the history waits for the operator's next message.
    ++        let idle = RestartCause::Crash {
    ++            turn_in_progress: false,
    ++        };
    ++        let waiting = notice(history(), idle);
    ++        assert!(waiting.contains("with your next message"), "{waiting}");
    ++        assert!(!waiting.contains("context restored"), "{waiting}");
    +     }
    + 
    +     /// The restart's `ready` must be the last thing a client hears of it.
    +@@ src-tauri/src/claude_session/session.rs: mod tests {
              assert!(super::spawn_failure(true, "init timeout".to_string()).child_started);
          }
      
 2:  b26e7c081 !  2:  264ceead5 fix(claude-session): an interrupt can no longer race a turn or its result
    @@ Commit message
         Rebased-By: f5a3d8bd-c9a4-4ed7-9d60-219e4bdb80f8
         Rebased-By: 7de5aacf-09b8-413f-8de4-11938854da16
         Rebased-By: c0cac16d-7d31-4635-8021-d712096d85c2
    +    Rebased-By: eab62602-6d9d-44c6-847b-7fa64e28f448
     
      ## src-tauri/src/claude_session/dispatcher.rs ##
     @@
    @@ src-tauri/src/claude_session/session.rs: use super::dispatcher;
      /// Metadata about a git worktree this session has been promoted into.
      ///
      /// When `Some`, the underlying Claude CLI process has its `cwd` set to
    -@@ src-tauri/src/claude_session/session.rs: fn mark_closed_then_close_input(state: &SessionStateTracker, close_input: impl F
    -     close_input();
    +@@ src-tauri/src/claude_session/session.rs: fn restart_notice(
    +     format!("Session restarted on account '{account_label}'. {restored}")
      }
      
     -/// Send an interrupt and settle what it overtakes. The broker stops parking and
    @@ src-tauri/src/claude_session/session.rs: mod tests {
      
     +    use crate::claude_session::turn_start::test_support::harness;
     +
    -     /// A deliberate close is Closed BEFORE the CLI's stdin closes, so a CLI
    -     /// that exits on the EOF finds the waiter reading a deliberate close —
    -     /// never a failure to recover from.
    +     #[test]
    +     fn a_restart_claims_restored_context_only_when_it_replayed_one() {
    +         use crate::claude_session::restored_conversation::{delivery, Conversation};
     @@ src-tauri/src/claude_session/session.rs: mod tests {
          }
      
 3:  f33f33c90 !  3:  5debda210 fix(claude-session): a restart loses no message and revives no stopped turn
    @@ Commit message
         Rebased-By: f5a3d8bd-c9a4-4ed7-9d60-219e4bdb80f8
         Rebased-By: 7de5aacf-09b8-413f-8de4-11938854da16
         Rebased-By: c0cac16d-7d31-4635-8021-d712096d85c2
    +    Rebased-By: eab62602-6d9d-44c6-847b-7fa64e28f448
     
      ## src-tauri/src/claude_session/dispatcher.rs ##
     @@ src-tauri/src/claude_session/dispatcher.rs: pub fn observe_frame(
    @@ src-tauri/src/claude_session/dispatcher.rs: pub fn dispatch_line(
          if let Some(state) = outcome.transitioned_to {
              release_interrupt_at_turn_end(permissions, state);
     @@ src-tauri/src/claude_session/dispatcher.rs: pub fn dispatch_line(
    -     if let Some(ref signal) = outcome.failure {
    -         report_structured_failure(app_handle, session_ctx, ledger.session_key(), signal);
    -     }
    +         |signal| report_structured_failure(app_handle, session_ctx, ledger.session_key(), signal),
    +         |state| emit_state_if_possible(app_handle, session_ctx, state),
    +     );
     +    if outcome.turn_ended && outcome.failure.is_none() {
     +        // A turn that ended in a failure stays: its recovery tries it again.
     +        turns.turn_finished();
    @@ src-tauri/src/claude_session/session.rs: struct StructuredLaneRestart {
          }
      
          fn restart(&self, rotate_account: bool) -> Result<(), String> {
    -@@ src-tauri/src/claude_session/session.rs: fn mark_closed_then_close_input(state: &SessionStateTracker, close_input: impl F
    +@@ src-tauri/src/claude_session/session.rs: fn restart_notice(
    +     conversation: &Conversation,
    +     delivery: &restored_conversation::Delivery,
    + ) -> String {
    +-    let restored = match (conversation, &delivery.with_next_message) {
    +-        (Conversation::Empty, _) => "No earlier conversation was found to restore.",
    +-        (_, Some(_)) => "Its earlier conversation goes in with your next message.",
    +-        (_, None) => "Conversation context restored.",
    ++    let restored = match conversation {
    ++        Conversation::Empty => "No earlier conversation was found to restore.",
    ++        // Nothing of it was sent, so all of it waits.
    ++        Conversation::Replayed(_) if delivery.turn.is_none() => {
    ++            "Its earlier conversation goes in with your next message."
    ++        }
    ++        _ => "Conversation context restored.",
    +     };
    +-    format!("Session restarted on account '{account_label}'. {restored}")
    ++    let kept = if delivery.messages_for_later.is_some() {
    ++        " Messages it had not started on also go in with your next one."
    ++    } else {
    ++        ""
    ++    };
    ++    format!("Session restarted on account '{account_label}'. {restored}{kept}")
    + }
      
      /// Send an interrupt and settle what it overtakes, in this order:
      ///
    @@ src-tauri/src/claude_session/session.rs: fn mark_closed_then_close_input(state:
      ///    behind the interrupted turn would otherwise start the next one before the
      ///    interrupt is written, and the interrupt would stop that one.
      /// 2. The broker stops parking requests and accepting answers.
    -@@ src-tauri/src/claude_session/session.rs: fn mark_closed_then_close_input(state: &SessionStateTracker, close_input: impl F
    +@@ src-tauri/src/claude_session/session.rs: fn restart_notice(
      /// A turn that ends during the write was interrupted, so that is a success. A
      /// failed write puts the state back and releases the broker, unless the turn
      /// ended meanwhile: its end released the broker already, and a second release
    @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
     -            .map(|mut queue| queue.drain(..).collect())
     -            .unwrap_or_default();
     -        let delivery = restored_conversation::delivery(&conversation, dead.cause, unsent);
    --        let restored = match (&conversation, &delivery.with_next_message) {
     +        //
     +        // The new session is reachable as soon as it is swapped in, so its
     +        // turns are held until it has been given what the dead one was owed.
    @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
     +        let message_count = undelivered.messages.len();
     +        let delivery = restored_conversation::delivery(&conversation, dead.cause, undelivered);
     +        let waiting = delivery.messages_for_later.as_deref();
    -+        let restored = match (&conversation, &delivery.history_for_later) {
    -             (Conversation::Empty, _) => "There was no earlier conversation to restore.",
    --            (_, Some(_)) => "Its earlier conversation goes in with your next message.",
    --            (_, None) => "Conversation context restored.",
    -+            (Conversation::Replayed(_), Some(_)) => {
    -+                "Its earlier conversation goes in with your next message."
    -+            }
    -+            _ => "Conversation context restored.",
    -+        };
    -+        let kept = if waiting.is_some() {
    -+            " Messages it had not started on also go in with your next one."
    -+        } else {
    -+            ""
    -         };
              commit_restart(
     +            || Self::restart_still_wanted(&sm, session_id, &dead.dead_instance),
                  || {
    @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
     +                Ok(())
                  },
                  || {
    --                if let Some(context) = delivery.with_next_message {
    --                    sm.push_pending_context(session_id, context);
    +-                if let Some(context) = &delivery.with_next_message {
    +-                    sm.push_pending_context(session_id, context.clone());
     -                }
                      if let Some(prompt) = &delivery.turn {
     -                    if let Err(e) = new_session.send_initial_prompt(prompt) {
    @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
              )?;
     +        drop(hold);
      
    -         // Emit state event so frontend knows the session is back
    -         crate::commands::ai_session::emit_session_state_ex(
    -@@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
    -             let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
    -                 emit_ai_output(
    -                     app_handle,
    --                    &format!("Session restarted on account '{label}'. {restored}"),
    -+                    &format!("Session restarted on account '{label}'. {restored}{kept}"),
    -                     "status",
    -                     None,
    -                     Some(ctx),
    +         // The dead process's exit ended the session's run; this one is the next.
    +         crate::session::run_record_emitter::agentic_successor_registered(session_id, || {
     @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
              Ok(())
          }
    @@ src-tauri/src/claude_session/session.rs: fn rotate_if_still_wanted<T>(
              Ok(()) => {
                  replay();
                  Ok(())
    +@@ src-tauri/src/claude_session/session.rs: mod tests {
    +     #[test]
    +     fn a_restart_claims_restored_context_only_when_it_replayed_one() {
    +         use crate::claude_session::restored_conversation::{delivery, Conversation};
    ++        use crate::claude_session::resume::{ConversationTurn, TurnRole};
    ++        use crate::claude_session::turn_start::Undelivered;
    +         use crate::session::structured_exit::RestartCause;
    +         let notice = |conversation: Conversation, cause| {
    +-            let delivery = delivery(&conversation, cause, Vec::new());
    ++            let delivery = delivery(&conversation, cause, Undelivered::default());
    +             super::restart_notice("a", &conversation, &delivery)
    +         };
    +-        let history = || Conversation::Replayed("history".into());
    ++        let history = || {
    ++            Conversation::Replayed(vec![ConversationTurn {
    ++                role: TurnRole::User,
    ++                content: "history".into(),
    ++            }])
    ++        };
    ++        let named = RestartCause::NamedFailure {
    ++            turn_interrupted: false,
    ++        };
    + 
    +-        assert!(notice(history(), RestartCause::NamedFailure).contains("context restored"));
    +-        let bare = notice(Conversation::Empty, RestartCause::NamedFailure);
    ++        assert!(notice(history(), named).contains("context restored"));
    ++        assert!(notice(Conversation::Resumed(None), named).contains("context restored"));
    ++        let bare = notice(Conversation::Empty, named);
    +         assert!(bare.contains("account 'a'"), "{bare}");
    +         assert!(!bare.contains("context restored"), "{bare}");
    +         // No turn was running: the history waits for the operator's next message.
    +@@ src-tauri/src/claude_session/session.rs: mod tests {
    +         let waiting = notice(history(), idle);
    +         assert!(waiting.contains("with your next message"), "{waiting}");
    +         assert!(!waiting.contains("context restored"), "{waiting}");
    ++        assert!(!waiting.contains("with your next one"), "{waiting}");
    ++        // The CLI never read the only stored message, and the operator pressed
    ++        // stop: the message waits, and the new process was given nothing.
    ++        let told = |cause, undelivered| {
    ++            let conversation = history();
    ++            let delivery = delivery(&conversation, cause, undelivered);
    ++            super::restart_notice("a", &conversation, &delivery)
    ++        };
    ++        let unread = |interrupted| Undelivered {
    ++            messages: vec!["history".into()],
    ++            interrupted,
    ++            ..Undelivered::default()
    ++        };
    ++        let stopped = told(named, unread(true));
    ++        assert!(stopped.contains("with your next message"), "{stopped}");
    ++        assert!(stopped.contains("with your next one"), "{stopped}");
    ++        assert!(!stopped.contains("context restored"), "{stopped}");
    ++        // Without the stop it was sent again.
    ++        assert!(told(named, unread(false)).contains("context restored"));
    +     }
    + 
    +     /// The restart's `ready` must be the last thing a client hears of it.
     @@ src-tauri/src/claude_session/session.rs: mod tests {
              }
          }
 4:  855bc8489 !  4:  8b775dba7 fix(claude-session): a restart tells its texts apart by origin, not by words
    @@ Commit message
         Rebased-By: f5a3d8bd-c9a4-4ed7-9d60-219e4bdb80f8
         Rebased-By: 7de5aacf-09b8-413f-8de4-11938854da16
         Rebased-By: c0cac16d-7d31-4635-8021-d712096d85c2
    +    Rebased-By: eab62602-6d9d-44c6-847b-7fa64e28f448
     
      ## src-tauri/src/claude_session/dispatcher.rs ##
     @@ src-tauri/src/claude_session/dispatcher.rs: pub fn unsuccessful_but_not_failed(
    @@ src-tauri/src/claude_session/dispatcher.rs: pub fn dispatch_line(
     -    if let Some(state) = outcome.transitioned_to {
     +    let outcome = settle_frame(ledger, &msg, line.len(), state_tracker, turns, |state| {
              release_interrupt_at_turn_end(permissions, state);
    -         emit_state_if_possible(app_handle, session_ctx, state);
     -    }
     +    });
    -     if let Some(ref signal) = outcome.failure {
    -         report_structured_failure(app_handle, session_ctx, ledger.session_key(), signal);
    -     }
    +     announce_outcome(
    +         &outcome,
    +         |signal| report_structured_failure(app_handle, session_ctx, ledger.session_key(), signal),
    +         |state| emit_state_if_possible(app_handle, session_ctx, state),
    +     );
     -    if outcome.turn_ended && outcome.failure.is_none() {
     -        // A turn that ended in a failure stays: its recovery tries it again.
     -        turns.turn_finished();
    @@ src-tauri/src/claude_session/manager.rs: fn replace_entry_if<T>(
          use super::*;
     +    use crate::claude_session::turn_start::test_support::typed;
      
    -     /// Context parked for a session goes out once, ahead of the message, and
    -     /// is not lost when the send fails.
    +     /// No session under the id: nothing holds it, so a failed resume or an
    +     /// exiting process may end the run.
     @@ src-tauri/src/claude_session/manager.rs: mod tests {
              let sm = SessionManager::new();
              sm.push_pending_context("s", "earlier conversation".into());
    @@ src-tauri/src/claude_session/session.rs: use crate::session::structured_exit::{
      use super::restored_conversation::{self, Conversation};
      use super::runner::{cli_session_pin, stream_json_launch_spec, CliPin};
      use super::state::{SessionState, SessionStateTracker};
    +@@ src-tauri/src/claude_session/session.rs: fn restart_notice(
    +     conversation: &Conversation,
    +     delivery: &restored_conversation::Delivery,
    + ) -> String {
    +-    let restored = match conversation {
    +-        Conversation::Empty => "No earlier conversation was found to restore.",
    ++    let restored = match (conversation, &delivery.history_for_later) {
    ++        (_, Some(_)) => "Its earlier conversation goes in with your next message.",
    ++        (Conversation::Empty, _) if !delivery.replays_history() => {
    ++            "No earlier conversation was found to restore."
    ++        }
    +         // Nothing of it was sent, so all of it waits.
    +-        Conversation::Replayed(_) if delivery.turn.is_none() => {
    ++        (Conversation::Replayed(_), _) if delivery.turn.is_none() => {
    +             "Its earlier conversation goes in with your next message."
    +         }
    +         _ => "Conversation context restored.",
    +     };
    +-    let kept = if delivery.messages_for_later.is_some() {
    +-        " Messages it had not started on also go in with your next one."
    +-    } else {
    ++    let kept = if delivery.messages_for_later.is_empty() {
    +         ""
    ++    } else {
    ++        " Messages it had not finished also go in with your next one."
    +     };
    +     format!("Session restarted on account '{account_label}'. {restored}{kept}")
    + }
     @@ src-tauri/src/claude_session/session.rs: pub struct ClaudeSession {
          /// Thread-safe stdin writer.
          stdin_writer: Arc<StdinWriter>,
    @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
     +            undelivered,
     +            &sm.waiting_stored_texts(session_id),
     +        );
    -         let restored = match (&conversation, &delivery.history_for_later) {
    --            (Conversation::Empty, _) => "There was no earlier conversation to restore.",
    --            (Conversation::Replayed(_), Some(_)) => {
    --                "Its earlier conversation goes in with your next message."
    -+            (_, Some(_)) => "Its earlier conversation goes in with your next message.",
    -+            (Conversation::Empty, _) if !delivery.replays_history() => {
    -+                "There was no earlier conversation to restore."
    -             }
    -             _ => "Conversation context restored.",
    -         };
    --        let kept = if waiting.is_some() {
    --            " Messages it had not started on also go in with your next one."
    --        } else {
    -+        let kept = if delivery.messages_for_later.is_empty() {
    -             ""
    -+        } else {
    -+            " Messages it had not finished also go in with your next one."
    -         };
              commit_restart(
                  || Self::restart_still_wanted(&sm, session_id, &dead.dead_instance),
    +             || {
     @@ src-tauri/src/claude_session/session.rs: impl ClaudeSession {
                          if swap {
                              // Here nobody can reach the new session yet, so the first
    @@ src-tauri/src/claude_session/session.rs: mod tests {
     -    use crate::claude_session::turn_start::test_support::harness;
     +    use crate::claude_session::turn_start::test_support::{harness, typed};
      
    -     /// A deliberate close is Closed BEFORE the CLI's stdin closes, so a CLI
    -     /// that exits on the EOF finds the waiter reading a deliberate close —
    +     #[test]
    +     fn a_restart_claims_restored_context_only_when_it_replayed_one() {
    ++        use crate::claude_session::outgoing::{LogCopy, Outgoing};
    +         use crate::claude_session::restored_conversation::{delivery, Conversation};
    +         use crate::claude_session::resume::{ConversationTurn, TurnRole};
    +-        use crate::claude_session::turn_start::Undelivered;
    ++        use crate::claude_session::turn_start::{CliHistory, Undelivered};
    +         use crate::session::structured_exit::RestartCause;
    +         let notice = |conversation: Conversation, cause| {
    +-            let delivery = delivery(&conversation, cause, Undelivered::default());
    ++            let delivery = delivery(&conversation, cause, Undelivered::default(), &[]);
    +             super::restart_notice("a", &conversation, &delivery)
    +         };
    +         let history = || {
    +@@ src-tauri/src/claude_session/session.rs: mod tests {
    +         assert!(!waiting.contains("with your next one"), "{waiting}");
    +         // The CLI never read the only stored message, and the operator pressed
    +         // stop: the message waits, and the new process was given nothing.
    +-        let told = |cause, undelivered| {
    ++        let told = |cause, undelivered, parked: &[String]| {
    +             let conversation = history();
    +-            let delivery = delivery(&conversation, cause, undelivered);
    ++            let delivery = delivery(&conversation, cause, undelivered, parked);
    +             super::restart_notice("a", &conversation, &delivery)
    +         };
    +         let unread = |interrupted| Undelivered {
    +-            messages: vec!["history".into()],
    ++            messages: vec![Outgoing::message("history", LogCopy::Stored)],
    +             interrupted,
    +             ..Undelivered::default()
    +         };
    +-        let stopped = told(named, unread(true));
    ++        let stopped = told(named, unread(true), &[]);
    +         assert!(stopped.contains("with your next message"), "{stopped}");
    +         assert!(stopped.contains("with your next one"), "{stopped}");
    +         assert!(!stopped.contains("context restored"), "{stopped}");
    ++        // It still waits when the new process dies idle.
    ++        let again = told(idle, Undelivered::default(), &["history".to_string()]);
    ++        assert!(again.contains("with your next message"), "{again}");
    ++        assert!(!again.contains("context restored"), "{again}");
    +         // Without the stop it was sent again.
    +-        assert!(told(named, unread(false)).contains("context restored"));
    ++        assert!(told(named, unread(false), &[]).contains("context restored"));
    ++        // No stored conversation can be found, but the old process died before it
    ++        // read the replay it was given: that one is still owed.
    ++        let owed = |interrupted| {
    ++            let replay = Undelivered {
    ++                cli_history: CliHistory::Unread(vec![ConversationTurn {
    ++                    role: TurnRole::User,
    ++                    content: "history".into(),
    ++                }]),
    ++                interrupted,
    ++                ..Undelivered::default()
[cut: the whole range-diff is 849 lines; the command above prints it]
```

