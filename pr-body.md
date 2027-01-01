Lane `qontinui/qontinui-runner/auto-4` batch 1: 2 released plan range(s), rebased onto `main` b8b0345924de.

Plan: 2026-12-26-followup-qontinui-runner-playwright-config-comment delivers: complete
Plan: 2026-12-26-supervisor-ci-shares-one-cargo-target-between-checkouts-and-can-pass-on-anothers-build phases: 3

## Per-plan review (D7)

| Plan | Commits (by trailer, after rebase) | Review finding id | Verification banner | Released |
|---|---|---|---|---|
| `2026-12-26-followup-qontinui-runner-playwright-config-comment` | 1 commit(s) carrying `Plan: 2026-12-26-followup-qontinui-runner-playwright-config-comment` | `review-arm:fa720347-61ee-44da-9b00-43f544073491@fb57ebd3abb61be5d3cb89ab5cf6a3460d7c1039` | `test-verify: verdict=VERIFIED repo=qontinui-runner runner=vitest tests_ran=7493 skipped=0 runner_exit=0 min_tests=none` | 2026-12-26T09:02:57Z at `fb57ebd3abb6` |
| `2026-12-26-supervisor-ci-shares-one-cargo-target-between-checkouts-and-can-pass-on-anothers-build` | 1 commit(s) carrying `Plan: 2026-12-26-supervisor-ci-shares-one-cargo-target-between-checkouts-and-can-pass-on-anothers-build` | `review-arm:67dec999-1af7-4759-af99-480dd82256be@eb8e30fe802c6a46c286bb0431f856a98570fe61` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=8 tests_ran=22245 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=76` | 2026-12-27T23:39:27Z at `eb8e30fe802c` |

## Rebase proof (D4 step 2)

The closer rebased the batch by hand. Every commit is still there, in order, with its author and message. These changed, and were reviewed as `code-reviewer-subagent-of-5911dcfa`:

- docs: the header of playwright.config.ts names CI's one Playwright job

Every difference from a plain rebase, and the test that would fail if it were wrong (all texts and answers: `refs/lanes/auto-4/resolved/1`):

| Item | Kind | Plan | File | Commit | Test |
|---|---|---|---|---|---|
| `dbd37ef1d051c79a` | outside | `2026-12-26-followup-qontinui-runner-playwright-config-comment` | `playwright.config.ts` | `8bb6ca7522f0` | none: only comment text changes, and no test reads the header of playwright.config.ts |
| `79cb9171beb02eaf` | conflict | `2026-12-26-followup-qontinui-runner-playwright-config-comment` | `playwright.config.ts` | `8bb6ca7522f0` | none: only comment text changes, and no test reads the header of playwright.config.ts |
| `ea780e59712de992` | conflict | `2026-12-26-followup-qontinui-runner-playwright-config-comment` | `playwright.config.ts` | `8bb6ca7522f0` | none: only comment text changes, and no test reads the header of playwright.config.ts; playwright::executor::tests::a_flow_script_runs exercises the behaviour t |

Full verification of this tree: `Tests  7869 passed (7869); ℹ pass 721; ci-wait: run 53046258262 of commit d39bd7f3e101362cd9b5e46d81b09101da6582ca: required jobs succeeded, tests_ran=23849`

`git range-diff 3feb14a67be6..17634c8474d6 b8b0345924de..d39bd7f3e101`:

```
1:  872899295 < -:  --------- docs: the header of playwright.config.ts names CI's one Playwright job
-:  --------- > 1:  8bb6ca752 docs: the header of playwright.config.ts names CI's one Playwright job
2:  17634c847 ! 2:  d39bd7f3e fix(ci-node): give each concurrent dispatch of a repo its own cargo target
    @@ Commit message
         Session-Id: 67dec999-1af7-4759-af99-480dd82256be
         Session-Name: resume-unit-6b488580-lane-evict-29e1dde5
         Rebased-By: 67dec999-1af7-4759-af99-480dd82256be
    +    Rebased-By: 5911dcfa-35fa-4937-9014-968529aa9f8f
    +    Rebased-By: e9d40337-0e3c-4d49-acb1-ff40fcbb6bbe
     
      ## src-tauri/src/ci_node/admission.rs ##
     @@ src-tauri/src/ci_node/admission.rs: pub(crate) fn disk_gate(
```

