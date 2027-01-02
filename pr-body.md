Lane `qontinui/qontinui-runner/auto-14` batch 2: 5 released plan range(s), rebased onto `main` 77cbf4e6ba31.

Plan: 2026-12-22-runner-semantic-consolidation-pilot-rewrites-overlapping-prs-as-one delivers: partial
Plan: 2026-12-29-repair-runner-pr-2134 delivers: complete
Plan: 2026-12-29-repair-runner-pr-1784 delivers: complete
Plan: 2026-12-30-followup-qontinui-runner-two-flaky-tests delivers: complete
Plan: 2026-12-30-runner-child-census-outlasts-its-deadline-and-two-load-sensitive-tests delivers: complete

Carried from `2026-12-29-repair-runner-pr-2134`:

Adoption-Supersedes: qontinui/qontinui-runner#2134 at f870557f40312c7962a9d49aca6084f3b649c10a

Carried from `2026-12-29-repair-runner-pr-1784`:

Adoption-Supersedes: qontinui/qontinui-runner#1784 at 19e3af307137159fdcbf1c51cc49a56f03e8ddfc

## Per-plan review (D7)

| Plan | Commits (by trailer, after rebase) | Review finding id | Verification banner | Released |
|---|---|---|---|---|
| `2026-12-22-runner-semantic-consolidation-pilot-rewrites-overlapping-prs-as-one` | 1 commit(s) carrying `Plan: 2026-12-22-runner-semantic-consolidation-pilot-rewrites-overlapping-prs-as-one` | `review-arm:6a3b6063-5e40-4f35-acba-d749b5a32b80@18313ebab08f96e34ff243d5198d3a28a254cb92` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=8 tests_ran=22449 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=125` | 2026-12-30T07:46:13Z at `18313ebab08f` |
| `2026-12-29-repair-runner-pr-2134` | 1 commit(s) carrying `Plan: 2026-12-29-repair-runner-pr-2134` | `review-arm:99085b72-a90a-41bb-b5f0-3364f5cdefcc@eb9d0120735109b2bd8e89d5a8ec5541b8da70c9` | `test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 19736 filtered out; finished in 3.03s` | 2026-12-30T12:12:37Z at `2cd2638c5dcf` |
| `2026-12-29-repair-runner-pr-1784` | 1 commit(s) carrying `Plan: 2026-12-29-repair-runner-pr-1784` | `review-arm:2c067f7d-7e1c-408f-a685-8bb4ed800ca6@0b2d33993f0659b2a38f2acbbcb2524d33679e14` | `test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 19736 filtered out; finished in 3.03s` | 2026-12-30T13:01:35Z at `a84b5526a02a` |
| `2026-12-30-followup-qontinui-runner-two-flaky-tests` | 2 commit(s) carrying `Plan: 2026-12-30-followup-qontinui-runner-two-flaky-tests` | `a2e1c7a898a36fbc0` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=7 tests_ran=25 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=89` | 2026-12-30T15:36:34Z at `e85472f014c1` |
| `2026-12-30-runner-child-census-outlasts-its-deadline-and-two-load-sensitive-tests` | 1 commit(s) carrying `Plan: 2026-12-30-runner-child-census-outlasts-its-deadline-and-two-load-sensitive-tests` | `review-arm:974bdf11-55ed-485b-bd1a-33db457d26da@7adbaf19ed34b2112f37e220e106236a148c1df5` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=8 tests_ran=196 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=83` | 2026-12-31T07:39:03Z at `7adbaf19ed34` |

## Rebase proof (D4 step 2)

The closer rebased the batch by hand. Every commit is still there, in order, with its author and message. These changed, and were reviewed as `review-arm:974bdf11-55ed-485b-bd1a-33db457d26da@f62b3fa7c9d2c998a6ed8a2c12556b1af2281000`:

- fix(resource_guard): track every blocking body the thread-lane grading subtracts
- test: the stray re-proof tests ask again when the machine is too slow

Every difference from a plain rebase, and the test that would fail if it were wrong (all texts and answers: `refs/lanes/auto-14/resolved/2`):

| Item | Kind | Plan | File | Commit | Test |
|---|---|---|---|---|---|
| `c5c161becc0c7fa2` | conflict | `2026-12-29-repair-runner-pr-2134` | `src-tauri/src/mcp/restart_readiness.rs` | `9321b1c1252c` | src-tauri/src/wedge_diagnostics.rs::no_untracked_blocking_site_outside_the_allowlist (tracking); src-tauri/src/mcp/restart_readiness.rs::only_one_record_read_is |
| `edf8bb6832128838` | outside | `2026-12-29-repair-runner-pr-2134` | `src-tauri/src/mcp_api.rs` | `9321b1c1252c` | src-tauri/src/wedge_diagnostics.rs::no_untracked_blocking_site_outside_the_allowlist |
| `e2c16f7c3ec28cc7` | outside | `2026-12-29-repair-runner-pr-2134` | `src-tauri/src/session/claude_activity.rs` | `9321b1c1252c` | src-tauri/src/wedge_diagnostics.rs::no_untracked_blocking_site_outside_the_allowlist (tracking); src-tauri/src/session/claude_activity.rs::bounded_record_read_r |
| `57f1eab1634fc173` | conflict | `2026-12-29-repair-runner-pr-2134` | `src-tauri/src/session/wind_down_executor.rs` | `9321b1c1252c` | src-tauri/src/wedge_diagnostics.rs::no_untracked_blocking_site_outside_the_allowlist (tracking); src-tauri/src/session/wind_down_executor/tests.rs::the_drain_li |
| `7baa602938a34ba4` | conflict | `2026-12-30-followup-qontinui-runner-two-flaky-tests` | `src-tauri/src/session/stray_wait.rs` | `1fcd1b893ee6` | none: reprove_strays, REPROVE_BUDGET and the test that used past_budget are all gone at 9a173ac76, so there is no behaviour left to test |
| `df471f5389bbad6d` | conflict | `2026-12-30-followup-qontinui-runner-two-flaky-tests` | `src-tauri/src/session/stray_wait.rs` | `1fcd1b893ee6` | src-tauri/src/session/stray_wait.rs::a_real_self_matching_loop_is_stray_until_its_target_runs and ::a_real_loop_on_a_frozen_file_is_stray_until_the_file_lets_it |

Full verification of this tree: `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=17 tests_ran=22947 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=274`

`git range-diff d77be3c9df17..25631bdca200 77cbf4e6ba31..f62b3fa7c9d2`:

```
1:  b1db9a809 = 1:  21cb28b39 fix: a timeout on one host delays only the slots that need it
2:  d890a69a1 ! 2:  9321b1c12 fix(resource_guard): track every blocking body the thread-lane grading subtracts
    @@ src-tauri/src/mcp/policy_tenant.rs: pub(crate) fn resolve_shell_pane_policy_tena
              Ok(_) => {
                  debug!(
     
    - ## src-tauri/src/mcp/restart_readiness.rs ##
    -@@ src-tauri/src/mcp/restart_readiness.rs: pub async fn gather_activity_evidence(
    -         HashMap::new()
    -     } else {
    -         let guard = InFlightRead(in_flight);
    --        let read = tokio::task::spawn_blocking(move || {
    -+        let read = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
    -             // Released when the read ENDS (or unwinds), not when the caller
    -             // stops waiting for it.
    -             let _guard = guard;
    -
      ## src-tauri/src/mcp/session_review.rs ##
     @@ src-tauri/src/mcp/session_review.rs: impl PromptDoor for LiveDoor {
                      let text = text.to_string();
    @@ src-tauri/src/mcp_api.rs: async fn health(
     +    .unwrap_or(crate::session::tenant_pin::TenantPin::Unresolvable);
          let (active_tenant_id_json, active_tenant_pin) = active_tenant_health_fields(pin);
      
    -     // AI provider circuit breaker states
    +     // The machine's capability and the shadow ladder derived from it (plan
    +@@ src-tauri/src/mcp_api.rs: async fn health(
    +     // pin read above. A join error established nothing: every field is UNKNOWN
    +     // with that reason, never a zero. The ladder block reads settings.json, so it
    +     // is built in the same task.
    +-    let (machine_capability, commit_ladder_shadow_json) = tokio::task::spawn_blocking(|| {
    ++    let (machine_capability, commit_ladder_shadow_json) = spawn_blocking_tracked(|| {
    +         let capability = crate::fleet::machine_capability::probe();
    +         let shadow = crate::resource_guard::commit_ladder::health_json(capability.ladder_basis);
    +         (capability, shadow)
     @@ src-tauri/src/mcp_api.rs: fn hand_off_transport_rung_in(
          // then fails is arm (c), counted by the emitter itself as
          // `outboxWriteFailed`.
    @@ src-tauri/src/runner_upgrade/routes.rs: pub async fn gather(
                  PreflightInputs {
                      candidate: &candidate,
     
    + ## src-tauri/src/session/claude_activity.rs ##
    +@@ src-tauri/src/session/claude_activity.rs: where
    +     let Some(guard) = InFlightRead::try_acquire(flag) else {
    +         return Err(RecordReadMiss::InFlight);
    +     };
    +-    let task = tokio::task::spawn_blocking(move || {
    ++    let task = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
    +         // Released when the read ENDS (or unwinds), not when the caller stops
    +         // waiting for it.
    +         let _guard = guard;
    +
      ## src-tauri/src/session/continuation_finish_relay.rs ##
     @@ src-tauri/src/session/continuation_finish_relay.rs: struct CoordReader {
      async fn coord_reader() -> Result<CoordReader, String> {
    @@ src-tauri/src/session/finish_net_retire.rs: pub async fn retire_many_for_finish(
          let client = match reqwest::Client::builder().build() {
              Ok(c) => c,
     
    - ## src-tauri/src/session/wind_down_executor.rs ##
    -@@ src-tauri/src/session/wind_down_executor.rs: impl CloseEffects for LiveCloseEffects<'_> {
    -         finished_at_ms: Option<i64>,
    -     ) -> Result<TranscriptFacts, String> {
    -         let session_id = session_id.to_string();
    --        tokio::task::spawn_blocking(move || {
    -+        qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
    -             crate::session::transcript_facts::facts_for_session(
    -                 &session_id,
    -                 finished_at_ms,
    -
      ## src-tauri/src/terminal/account_migration.rs ##
     @@ src-tauri/src/terminal/account_migration.rs: pub(crate) struct ResumeSpawn<'a> {
      /// respawn's close hold never learns about. A join failure reads as no model,
3:  a6c39946f = 3:  26e30566b feat(coord-mcp): one coord-mcp key per terminal, named through the environment
4:  9f2d0bd48 = 4:  8138ebd08 test: the orphaned-check-run suite reads its output without a pipe
5:  42e95d7f8 < -:  --------- test: the stray re-proof tests ask again when the machine is too slow
-:  --------- > 5:  1fcd1b893 test: the stray re-proof tests ask again when the machine is too slow
6:  25631bdca = 6:  f62b3fa7c fix: the wedge child census finishes inside its deadline on a saturated box
```

