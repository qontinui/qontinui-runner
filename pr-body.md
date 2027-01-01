Lane `qontinui/qontinui-runner/auto-15` batch 1: 2 released plan range(s), rebased onto `main` ee2552671ec2.

Plan: 2026-11-09-runner-test-git-helpers-inherit-a-hooks-repo-local-git-env phases: 2,3,4
Plan: 2026-12-31-devops-a-machine-whose-claude-accounts-were-never-opened-consumes-and-loses-every-gate-continuation phases: 2

Resolves-Followup: 147372d5-e726-46aa-8086-098f681aecc9

## Per-plan review (D7)

| Plan | Commits (by trailer, after rebase) | Review finding id | Verification banner | Released |
|---|---|---|---|---|
| `2026-11-09-runner-test-git-helpers-inherit-a-hooks-repo-local-git-env` | 2 commit(s) carrying `Plan: 2026-11-09-runner-test-git-helpers-inherit-a-hooks-repo-local-git-env` | `review-arm:2f1ac505-894f-4af0-a6ac-29f0d7fe79a9@9b12557597df272192e94538c260012555b4c131` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=8 tests_ran=22434 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=77` | 2026-12-30T08:21:50Z at `9b12557597df` |
| `2026-12-31-devops-a-machine-whose-claude-accounts-were-never-opened-consumes-and-loses-every-gate-continuation` | 2 commit(s) carrying `Plan: 2026-12-31-devops-a-machine-whose-claude-accounts-were-never-opened-consumes-and-loses-every-gate-continuation` | `review-arm:e7ace52b-6340-447e-b960-2cfadc91f8b5@6b1ce6078a7bdd45d8104c4cc765cdbecb4b0f1f` | `2026-12-31T21:13:10.1621558Z test result: ok. 34 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.06s` | 2026-12-31T22:13:20Z at `6b1ce6078a7b` |

## Rebase proof (D4 step 2)

The closer rebased the batch by hand. Every commit is still there, in order, with its author and message. These changed, and were reviewed as `code-reviewer-auto-15-1-r1`:

- test: route fixture git spawns through the env-scrubbing chokepoint

Every difference from a plain rebase, and the test that would fail if it were wrong (all texts and answers: `refs/lanes/auto-15/resolved/1`):

| Item | Kind | Plan | File | Commit | Test |
|---|---|---|---|---|---|
| `fdf99ae290ab35c6` | outside | `2026-11-09-runner-test-git-helpers-inherit-a-hooks-repo-local-git-env` | `src-tauri/src/agent_runtime.rs` | `7ba052e6d0bd` | process_helpers::raw_git_guard::no_git_spawn_anywhere_bypasses_the_chokepoint |
| `1c9615dd4d4d3afb` | conflict | `2026-11-09-runner-test-git-helpers-inherit-a-hooks-repo-local-git-env` | `src-tauri/src/agent_worktree/mod.rs` | `7ba052e6d0bd` | agent_worktree::tests::the_allocate_add_failure_masks_a_credential_url (landed side); process_helpers::raw_git_guard::no_git_spawn_anywhere_bypasses_the_chokepo |
| `09ba0bb4b292b16b` | outside | `2026-11-09-runner-test-git-helpers-inherit-a-hooks-repo-local-git-env` | `src-tauri/src/agent_worktree/parent_commit.rs` | `7ba052e6d0bd` | none: an unused import is a compiler or clippy warning, not a test failure |
| `38d056b32cccf053` | outside | `2026-11-09-runner-test-git-helpers-inherit-a-hooks-repo-local-git-env` | `src-tauri/src/agent_worktree/parent_commit.rs` | `7ba052e6d0bd` | process_helpers::raw_git_guard::no_git_spawn_anywhere_bypasses_the_chokepoint |
| `a0e8024b7814a441` | outside | `2026-11-09-runner-test-git-helpers-inherit-a-hooks-repo-local-git-env` | `src-tauri/src/agent_worktree/parent_commit.rs` | `7ba052e6d0bd` | process_helpers::raw_git_guard::no_git_spawn_anywhere_bypasses_the_chokepoint |
| `aecd5720679487ff` | conflict | `2026-11-09-runner-test-git-helpers-inherit-a-hooks-repo-local-git-env` | `src-tauri/src/session/wind_down_observer.rs` | `7ba052e6d0bd` | session::closing::trees::git::tests::what_the_runner_was_started_with_does_not_reach_git |
| `9d33056f091163a4` | conflict | `2026-11-09-runner-test-git-helpers-inherit-a-hooks-repo-local-git-env` | `src-tauri/src/session/wind_down_observer.rs` | `7ba052e6d0bd` | process_helpers::raw_git_guard::no_git_spawn_anywhere_bypasses_the_chokepoint |

Full verification of this tree: `test result: ok. 37 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.18s`

`git range-diff 0e31311987a7..6b1ce6078a7b ee2552671ec2..f71717f45349`:

```
1:  36eb1ed92 ! 1:  7ba052e6d test: route fixture git spawns through the env-scrubbing chokepoint
    @@ Commit message
         Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
         Session-Id: 2f1ac505-894f-4af0-a6ac-29f0d7fe79a9
         Session-Name: resume-unit-d6900ade-dispatch-e34aba76
    +    Rebased-By: 2f9154bc-446a-469a-968e-25342af8e52d
     
      ## crates/runner-repo-tests/Cargo.toml ##
     @@ crates/runner-repo-tests/Cargo.toml: workspace = true
    @@ crates/runner-repo-tests/Cargo.toml: workspace = true
      qontinui-types = { path = "../../../qontinui-schemas/rust" }
      glob-match = "0.2"
     
    - ## crates/runner-repo-tests/tests/workspace_assumptions_are_enumerated.rs ##
    -@@ crates/runner-repo-tests/tests/workspace_assumptions_are_enumerated.rs: fn check_ceiling(fresh: &[Row], checked: &[Row], ceiling: usize) -> Result<(), S
    + ## crates/runner-repo-tests/tests/repo_lints/workspace_assumptions_are_enumerated.rs ##
    +@@ crates/runner-repo-tests/tests/repo_lints/workspace_assumptions_are_enumerated.rs: fn check_ceiling(fresh: &[Row], checked: &[Row], ceiling: usize) -> Result<(), S
      /// A `git` invocation in `repo` with the repository-selecting variables an
      /// enclosing hook or worktree may export removed, so `current_dir` is
      /// authoritative (the same hazard `fleet_skills/.../lib/git-scope.sh` names).
    @@ src-tauri/src/agent_runtime.rs: mod unspawned_door_tests {
                      .args(["-C", &canonical.to_string_lossy(), "cat-file", "-e", &probe])
                      .status()
                      .expect("git runs")
    +@@ src-tauri/src/agent_runtime.rs: mod unspawned_door_tests {
    +         git(&pusher, &["commit", "-q", "-am", "two"]);
    +         git(&pusher, &["push", "-q", "origin", "main"]);
    +         let sha = git(&pusher, &["rev-parse", "HEAD"]);
    +-        let unfetched = std::process::Command::new("git")
    ++        let unfetched = crate::process_helpers::no_window("git")
    +             .arg("-C")
    +             .arg(&canonical)
    +             .args(["cat-file", "-e", &format!("{sha}^{{commit}}")])
     
      ## src-tauri/src/agent_worktree/census.rs ##
     @@ src-tauri/src/agent_worktree/census.rs: mod tests {",
    @@ src-tauri/src/agent_worktree/mod.rs: pub fn coord_ws_to_http(coord_url: &str) ->
     +        cmd
     +    }
     +
    -     /// coord#2779 added `sibling_notes`; the runner must decode it (so it can
    -     /// log it) and must still decode a coord that predates it.
    -     #[test]
    +     /// The allocate door redacts a credential URL in `git worktree add`'s
    +     /// stderr exactly as the launch door does. Kills the mutant that drops the
    +     /// scrub from `worktree_add_failure`.
     @@ src-tauri/src/agent_worktree/mod.rs: mod tests {
              // on a feature branch and assert the resolver still returns `main`,
              // and that `resolve_origin_default_sha` returns origin/main's tip
    @@ src-tauri/src/agent_worktree/mod.rs: mod tests {
              // Dirty the tree, then attempt a switch to a different branch → bail.
              std::fs::write(path.join("a.txt"), b"dirty").unwrap();
     
    + ## src-tauri/src/agent_worktree/parent_commit.rs ##
    +@@ src-tauri/src/agent_worktree/parent_commit.rs: pub(crate) async fn fresh_origin_default_sha(checkout: &Path) -> Result<String,
    + mod tests {
    +     use super::*;
    +     use std::path::PathBuf;
    +-    use std::process::Command;
    + 
    +     fn run(cwd: &Path, args: &[&str]) -> String {
    +-        let out = Command::new("git")
    ++        let out = crate::process_helpers::no_window("git")
    +             .args(args)
    +             .current_dir(cwd)
    +             .output()
    +@@ src-tauri/src/agent_worktree/parent_commit.rs: mod tests {
    + 
    +     fn worktree_add(checkout: &Path, sha: &str) -> std::process::Output {
    +         let target = checkout.parent().unwrap().join("wt");
    +-        Command::new("git")
    ++        crate::process_helpers::no_window("git")
    +             .args([
    +                 "worktree",
    +                 "add",
    +
      ## src-tauri/src/agent_worktree/reclaim.rs ##
     @@ src-tauri/src/agent_worktree/reclaim.rs: pub(in crate::agent_worktree) mod tests {
          const PROBE_BUDGET: Duration = Duration::from_secs(30);
    @@ src-tauri/src/served_corpus/git2_parity.rs: fn try_git(dir: &Path, args: &[&str]
              .output()
              .map_err(|e| format!("run git: {e}"))?;
     
    - ## src-tauri/src/session/wind_down_observer.rs ##
    -@@ src-tauri/src/session/wind_down_observer.rs: impl GitCustodyProbe {
    -             .arg("-C")
    -             .arg(root)
    -             .args(args)
    --            // An inherited GIT_DIR / GIT_WORK_TREE would point every probe at
    --            // some other repository than the one named by `-C`.
    --            .env_remove("GIT_DIR")
    --            .env_remove("GIT_WORK_TREE")
    -             .env("GIT_OPTIONAL_LOCKS", "0")
    -             // A probe must never touch the network: in a partial clone a
    -             // missing object would otherwise be lazily fetched.
    -@@ src-tauri/src/session/wind_down_observer.rs: mod tests {
    - 
    -     /// Run git in `dir` with an identity and no hooks, panicking on failure.
    -     fn git(dir: &Path, args: &[&str]) {
    --        let out = std::process::Command::new("git")
    -+        let out = crate::process_helpers::no_window("git")
    -             .arg("-C")
    -             .arg(dir)
    -             .args([
    -@@ src-tauri/src/session/wind_down_observer.rs: mod tests {
    -                 "init.defaultBranch=main",
    -             ])
    -             .args(args)
    --            .env_remove("GIT_DIR")
    --            .env_remove("GIT_WORK_TREE")
    -             .output()
    -             .expect("git runs");
    -         assert!(
    -
      ## src-tauri/src/session_pr_reconciler.rs ##
     @@ src-tauri/src/session_pr_reconciler.rs: mod tests {
          /// so these cases need actual repositories, not just a `.git` directory.
2:  9b1255759 ! 2:  8f975b370 fix: resolve follow-up 147372d5 — describe project.apps as a machine registry
    @@ Commit message
         Session-Id: 2f1ac505-894f-4af0-a6ac-29f0d7fe79a9
         Session-Name: resume-unit-d6900ade-dispatch-e34aba76
         Rebased-By: 2f1ac505-894f-4af0-a6ac-29f0d7fe79a9
    +    Rebased-By: 2f9154bc-446a-469a-968e-25342af8e52d
     
      ## src-tauri/src/database/pg/mod.rs ##
     @@ src-tauri/src/database/pg/mod.rs: impl PgDb {
3:  9b40829d3 ! 3:  a4bf26ccc fix: a logged-in Claude account that was never opened can start a session
    @@ Commit message
         Change-Id: I6b10e49710f7a4a9f6a6642cb4557aef97161679
         Session-Id: e7ace52b-6340-447e-b960-2cfadc91f8b5
         Session-Name: resume-unit-03a4f6bc-lane-evict-0d094763
    +    Rebased-By: 2f9154bc-446a-469a-968e-25342af8e52d
     
      ## src-tauri/src/ambient.rs ##
     @@ src-tauri/src/ambient.rs: mod tests {
4:  6b1ce6078 ! 4:  f71717f45 fix: reach the test home fixture from the binary crate too
    @@ Commit message
         Change-Id: I6b10e49710f7a4a9f6a6642cb4557aef97161679
         Session-Id: e7ace52b-6340-447e-b960-2cfadc91f8b5
         Session-Name: resume-unit-03a4f6bc-lane-evict-0d094763
    +    Rebased-By: 2f9154bc-446a-469a-968e-25342af8e52d
     
      ## src-tauri/src/claude_session/workspace_trust.rs ##
     @@ src-tauri/src/claude_session/workspace_trust.rs: mod tests {
```

