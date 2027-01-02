Lane `qontinui/qontinui-runner/auto-7` batch 1: 1 released plan range(s), rebased onto `main` 15ec7e014faf.

Plan: 2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed phases: 4

## Per-plan review (D7)

| Plan | Commits (by trailer, after rebase) | Review finding id | Verification banner | Released |
|---|---|---|---|---|
| `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | 3 commit(s) carrying `Plan: 2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `review-arm:e49ffe09-899f-4467-a329-67cfc0264546@4924ce204c5ad734db5d661d51be56451a81a596` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=8 tests_ran=21925 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=236` | 2026-12-29T17:15:05Z at `3ed20ae5a885` |

## Rebase proof (D4 step 2)

The closer rebased the batch by hand. Every commit is still there, in order, with its author and message. These changed, and were reviewed as `review-arm:0bb72675-9246-4720-b633-58a765ac4dec@f8409e749f50f4d8ddb0a9cb7c1d35fec94fb566`:

- fix: raise the react-ui-bridge template's headless pin to 0.9.2

Every difference from a plain rebase, and the test that would fail if it were wrong (all texts and answers: `refs/lanes/auto-7/resolved/1`):

| Item | Kind | Plan | File | Commit | Test |
|---|---|---|---|---|---|
| `9aca7d660e8ce080` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src-tauri/src/commands/new_project_templates/react-ui-bridge/package.json.tmpl` | `db73d9fadfa5` | src-tauri/src/commands/new_project_templates/tests.rs::template_tool_and_kit_peer_pins_agree (rule 1 for the kit, rule 2 for ui-bridge); tests.rs::template_ui_b |
| `63e4782b27fb2bf6` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `design/kit/package-lock.json` | `f8409e749f50` | src-tauri/src/commands/new_project_templates/tests.rs::template_tool_and_kit_peer_pins_agree (rule 3, stale lock) |
| `f18e2a719d19c374` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `design/kit/package-lock.json` | `f8409e749f50` | .github/workflows/ci.yml job design-guide, step 'Install design-kit': npm ci refuses a locked 0.91.0 against the 0.94.0 pin (seen in a dry run) |
| `500dac460aab6e2c` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `design/kit/package-lock.json` | `f8409e749f50` | none: npm ci accepts the old range here too (tried in a dry run) and no Rust rule reads this entry; I compared it with the registry's peerDependencies of ui-bri |
| `55aa583dfec6ca6c` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `design/kit/package-lock.json` | `f8409e749f50` | .github/workflows/ci.yml job design-guide, step 'Install design-kit': npm ci refuses a locked 0.7.0 against the 0.9.2 pin (seen in a dry run) |
| `d6b643f6c27f9925` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `design/kit/package-lock.json` | `f8409e749f50` | none: npm ci accepts the lock with the old dependency line too (tried in a dry run) and no Rust rule reads it; I compared it with the registry's dependencies of |
| `e7617e5365e614e5` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `design/kit/package-lock.json` | `f8409e749f50` | none: npm ci accepts the lock without the line too (tried in a dry run) and nothing in the repo runs that command from design/kit; I compared it with the regist |
| `ba731645ba84b56a` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `design/kit/package.json` | `f8409e749f50` | src-tauri/src/commands/new_project_templates/tests.rs::template_tool_and_kit_peer_pins_agree (rule 2, ui-bridge pins) |

Full verification of this tree: `Ran 9 tests in 0.397s`

`git range-diff b8b0345924de..d5209d2f0a27 15ec7e014faf..f8409e749f50`:

```
1:  398f68b6e ! 1:  329eab930 fix: artifact saves persist, and a refused UI Bridge request is not a success
    @@ Commit message
         Session-Name: resume-unit-dcdc9e34-phase-4-e950f398
         Rebased-By: 133581b6-3dee-49b1-a0ab-90d4a10aa4d3
         Rebased-By: bd8d7667-b9d8-4dff-b029-1539194527c6
    +    Rebased-By: 0bb72675-9246-4720-b633-58a765ac4dec
     
      ## package.json ##
     @@
2:  8a3a5fd49 ! 2:  db73d9fad fix: raise the react-ui-bridge template's @qontinui/ui-bridge pin to 0.94.0
    @@ Commit message
         Session-Name: resume-unit-dcdc9e34-phase-4-e950f398
         Rebased-By: 133581b6-3dee-49b1-a0ab-90d4a10aa4d3
         Rebased-By: bd8d7667-b9d8-4dff-b029-1539194527c6
    +    Rebased-By: 0bb72675-9246-4720-b633-58a765ac4dec
     
      ## src-tauri/src/commands/new_project_templates/react-ui-bridge/package.json.tmpl ##
     @@
        },
        "dependencies": {
    -     "@qontinui/design-kit": "github:qontinui/qontinui-design-kit#v0.1.1",
    +     "@qontinui/design-kit": "github:qontinui/qontinui-design-kit#v0.4.1",
     -    "@qontinui/ui-bridge": "0.91.0",
     +    "@qontinui/ui-bridge": "0.94.0",
          "@radix-ui/react-checkbox": "^1.4.1",
3:  d5209d2f0 < -:  --------- fix: raise the react-ui-bridge template's headless pin to 0.9.2
-:  --------- > 3:  f8409e749 fix: raise the react-ui-bridge template's headless pin to 0.9.2
```

