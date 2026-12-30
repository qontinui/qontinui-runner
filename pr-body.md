Lane `qontinui/qontinui-runner/auto-9` batch 1: 3 released plan range(s), rebased onto `main` ea5a5292f04d.

Plan: 2026-10-23-session-duration-by-work-type-and-per-device-session-load phases: 4
Plan: 2026-10-12-digital-twin-runner-panels-end-to-end phases: 1,2
Plan: 2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread phases: 1,2,3,4,5

Carried from `2026-10-23-session-duration-by-work-type-and-per-device-session-load`:

Adoption-Of: qontinui/qontinui-runner#3794

Carried from `2026-10-23-session-duration-by-work-type-and-per-device-session-load`:

Adoption-Supersedes: qontinui/qontinui-runner#3794 at 670c31ceeb4dfdfb61e7c4608c37cb3c4875d7f9
Adoption-Original-Untouched: 670c31ceeb4dfdfb61e7c4608c37cb3c4875d7f9
Adoption-Ownership-Evidence: coord_session_census session_id=64f9dc88-b616-4877-a058-737b4cb0e9c8 answered 0 rows
Adoption-Credit: Session-Id 64f9dc88-b616-4877-a058-737b4cb0e9c8, and the sessions its Session-Id-Inherited lines name

Resolves-Followup: 53b93334-27ce-4ab7-bbb9-995fedfdd90e

## Per-plan review (D7)

| Plan | Commits (by trailer, after rebase) | Review finding id | Verification banner | Released |
|---|---|---|---|---|
| `2026-10-23-session-duration-by-work-type-and-per-device-session-load` | 1 commit(s) carrying `Plan: 2026-10-23-session-duration-by-work-type-and-per-device-session-load` | `review-arm:7814a9ef-4bd9-4b1b-b33e-7ff0c3a44ba3@627bdd61dad61e11355536ba7ef6f3adefe02ec6` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=1 tests_ran=4812 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=126` | 2026-12-29T05:56:56Z at `627bdd61dad6` |
| `2026-10-12-digital-twin-runner-panels-end-to-end` | 1 commit(s) carrying `Plan: 2026-10-12-digital-twin-runner-panels-end-to-end` | `review-arm:87e4b3ec-9252-4300-838b-f7a139bd899e@3048a80dc93794d706a80852d754313af914df1e` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=8 tests_ran=22450 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=104` | 2026-12-29T10:17:23Z at `3048a80dc937` |
| `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | 5 commit(s) carrying `Plan: 2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | `review-arm:df556722-ed8c-4a60-88c8-e2a4089c6402@1ddeb8b1e03c8072453cf17a5a7cd2ee3d88ddd4` | `test-verify: verdict=VERIFIED repo=UNRESOLVED runner=vitest tests_ran=2010 skipped=0 runner_exit=0 min_tests=none` | 2026-12-29T22:51:13Z at `1ddeb8b1e03c` |

## Rebase proof (D4 step 2)

The closer rebased the batch by hand. Every commit is still there, in order, with its author and message. These changed, and were reviewed as `review-arm:df556722-ed8c-4a60-88c8-e2a4089c6402@d5cae28589c6a460ffa8ff30806dad080252dd43`:

- fix: run app commands off the window thread and correct the freeze notice

Every difference from a plain rebase, and the test that would fail if it were wrong (all texts and answers: `refs/lanes/auto-9/resolved/1`):

| Item | Kind | Plan | File | Commit | Test |
|---|---|---|---|---|---|
| none | | | | | |

Full verification of this tree: `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=17 tests_ran=22753 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=58; test-verify: verdict=VERIFIED repo=armtree runner=vitest tests_ran=7570 skipped=0 runner_exit=0 min_tests=none`

`git range-diff 3feb14a67be6..1ddeb8b1e03c ea5a5292f04d..d5cae28589c6`:

```
1:  627bdd61d ! 1:  646b658e7 feat(session): durable run records for Claude session runs (supersedes #3794)
    @@ Commit message
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
         Session-Id: 7814a9ef-4bd9-4b1b-b33e-7ff0c3a44ba3
         Session-Name: resume-unit-08613d26-phase-4-b15a0b41
    +    Rebased-By: df556722-ed8c-4a60-88c8-e2a4089c6402
     
      ## src-tauri/src/agent_runtime.rs ##
     @@ src-tauri/src/agent_runtime.rs: fn apply_drain_to_claim_with_role(
2:  3048a80dc ! 2:  5af8dfeef fix: relay chats carry their run id and their session state
    @@ Commit message
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
         Session-Id: 87e4b3ec-9252-4300-838b-f7a139bd899e
         Session-Name: Vet-imp-sweep coord plan store
    +    Rebased-By: df556722-ed8c-4a60-88c8-e2a4089c6402
     
      ## src-tauri/src/claude_session/dispatcher.rs ##
     @@ src-tauri/src/claude_session/dispatcher.rs: fn emit_state_if_possible(
3:  784d8a51d ! 3:  a753390bb fix: classify the agentic run record's provider stamp
    @@ Commit message
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
         Session-Id: df556722-ed8c-4a60-88c8-e2a4089c6402
         Session-Name: sessions-more-performant
    +    Rebased-By: df556722-ed8c-4a60-88c8-e2a4089c6402
     
      ## scripts/cli-shaped-sites-allowlist.json ##
     @@
4:  499083f82 ! 4:  75d4881db fix(terminal): look up previous sessions cheaply, off the window thread
    @@ Commit message
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
         Session-Id: df556722-ed8c-4a60-88c8-e2a4089c6402
         Session-Name: sessions-more-performant
    +    Rebased-By: df556722-ed8c-4a60-88c8-e2a4089c6402
     
      ## src-tauri/src/commands/terminal.rs ##
     @@ src-tauri/src/commands/terminal.rs: pub(crate) fn record_close_for(
5:  7683f6588 ! 5:  c617e7f53 perf(terminal): the Session Manager's polls run once per window
    @@ Commit message
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
         Session-Id: df556722-ed8c-4a60-88c8-e2a4089c6402
         Session-Name: sessions-more-performant
    +    Rebased-By: df556722-ed8c-4a60-88c8-e2a4089c6402
     
      ## src/components/terminal/SessionManagerPanel.render.test.tsx ##
     @@ src/components/terminal/SessionManagerPanel.render.test.tsx: function managerOver(
6:  8aec30593 ! 6:  59486b2e8 fix: run app commands off the window thread and correct the freeze notice
    @@ Commit message
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
         Session-Id: df556722-ed8c-4a60-88c8-e2a4089c6402
         Session-Name: sessions-more-performant
    +    Rebased-By: df556722-ed8c-4a60-88c8-e2a4089c6402
     
    - ## crates/runner-repo-tests/tests/sync_tauri_command_no_block_on.rs ##
    + ## crates/runner-repo-tests/tests/repo_lints/sync_tauri_command_no_block_on.rs ##
     @@
      //!
      //! ## Why this test exists
    @@ crates/runner-repo-tests/tests/sync_tauri_command_no_block_on.rs
      //!
      //! ## Fixing a failure
      //!
    -@@ crates/runner-repo-tests/tests/sync_tauri_command_no_block_on.rs: fn no_sync_tauri_command_directly_calls_block_on_or_block_in_place() {
    +@@ crates/runner-repo-tests/tests/repo_lints/sync_tauri_command_no_block_on.rs: fn no_sync_tauri_command_directly_calls_block_on_or_block_in_place() {
          assert!(
              violations.is_empty(),
              "sync `#[tauri::command]` functions must not call `block_on` or `block_in_place` \
    @@ crates/runner-repo-tests/tests/sync_tauri_command_no_block_on.rs: fn no_sync_tau
              violations.join("\n  - ")
          );
      }
    -@@ crates/runner-repo-tests/tests/sync_tauri_command_no_block_on.rs: fn extractor_recognizes_sync_vs_async_commands() {
    +@@ crates/runner-repo-tests/tests/repo_lints/sync_tauri_command_no_block_on.rs: fn extractor_recognizes_sync_vs_async_commands() {
      
              #[tauri::command]
              pub async fn async_with_block_on() -> Result<(), String> {
    @@ crates/runner-repo-tests/tests/sync_tauri_command_no_block_on.rs: fn extractor_r
                  Ok(())
              }
     
    - ## crates/runner-repo-tests/tests/tauri_commands_are_registered.rs ##
    + ## crates/runner-repo-tests/tests/repo_lints/tauri_commands_are_registered.rs ##
     @@
      //! - **No `#[tauri::command(rename = ...)]`.** `ipc_group!` builds each group's
      //!   routing names with `stringify!` on the fn ident, which equals the name
    @@ crates/runner-repo-tests/tests/tauri_commands_are_registered.rs
     +//!   only where a command happens to be slow. `src/command_lane.rs` has the
     +//!   threads that run them instead.
      
    - mod common;
    + use crate::common;
      
    -@@ crates/runner-repo-tests/tests/tauri_commands_are_registered.rs: fn no_tauri_command_is_renamed() {
    +@@ crates/runner-repo-tests/tests/repo_lints/tauri_commands_are_registered.rs: fn no_tauri_command_is_renamed() {
              renamed.join("\n"),
          );
      }
7:  1ddeb8b1e ! 7:  d5cae2858 fix(session): keep the run records cheap and count the ends coord ignores
    @@ Commit message
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
         Session-Id: df556722-ed8c-4a60-88c8-e2a4089c6402
         Session-Name: sessions-more-performant
    +    Rebased-By: df556722-ed8c-4a60-88c8-e2a4089c6402
     
      ## src-tauri/src/mcp_api.rs ##
     @@ src-tauri/src/mcp_api.rs: async fn health(
```

