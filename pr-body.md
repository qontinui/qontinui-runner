Lane `qontinui/qontinui-runner/auto-11` batch 1: 3 released plan range(s), rebased onto `main` b8b0345924de.

Plan: 2026-12-28-followup-qontinui-runner-pr-ci-poll-floods-coord delivers: complete
Plan: 2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming delivers: complete
Plan: 2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated phases: 1,2

## Per-plan review (D7)

| Plan | Commits (by trailer, after rebase) | Review finding id | Verification banner | Released |
|---|---|---|---|---|
| `2026-12-28-followup-qontinui-runner-pr-ci-poll-floods-coord` | 1 commit(s) carrying `Plan: 2026-12-28-followup-qontinui-runner-pr-ci-poll-floods-coord` | `review-arm:638051ff-ad27-475b-b755-e2024e5ec1ec@91c49511684a3c28fa8fdd6395c51cc9fbdfc361` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=1 tests_ran=19623 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=58` | 2026-12-28T18:35:44Z at `91c49511684a` |
| `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | 1 commit(s) carrying `Plan: 2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `review-arm:87e4b3ec-9252-4300-838b-f7a139bd899e@bcbc648d8a89aee487d73dbee1be25e787af4db7` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=8 tests_ran=22373 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=57` | 2026-12-28T23:58:39Z at `bcbc648d8a89` |
| `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated` | 1 commit(s) carrying `Plan: 2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated` | `review-arm:87e4b3ec-9252-4300-838b-f7a139bd899e@5f2cf2fb87466c9836381d3434352543bf53af29` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=8 tests_ran=22411 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=51` | 2026-12-29T03:28:45Z at `5f2cf2fb8746` |

## Rebase proof (D4 step 2)

The closer rebased the batch by hand. Every commit is still there, in order, with its author and message. These changed, and were reviewed as `code-reviewer-3842-round2`:

- fix(session-manager): bound coord PR-status reads for the whole process
- fix: restarting a finished Claude pane resumes its session
- feat(resource-guard): publish machine capability and shadow a scaled memory ladder

Every difference from a plain rebase, and the test that would fail if it were wrong (all texts and answers: `refs/lanes/auto-11/resolved/1`):

| Item | Kind | Plan | File | Commit | Test |
|---|---|---|---|---|---|
| `e502b6621019e46a` | outside | `2026-12-28-followup-qontinui-runner-pr-ci-poll-floods-coord` | `src-tauri/src/commands/pr_ci_state.rs` | `8d7f30e6114d` | none: a doc comment, no test reads its claim; the reader's own bounds are held by the tests in src-tauri/src/commands/pr_ci_state.rs |
| `f927d4151b53325b` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/contexts/TransitionEffectsContext.tsx` | `94b19e65b5e1` | none: no test mounts TransitionEffectsProvider, and the parameter is optional, so tsc accepts its absence too |
| `fa908e82d1b6c372` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/contexts/TransitionEffectsContext.tsx` | `94b19e65b5e1` | none: no test mounts TransitionEffectsProvider, and the argument is optional, so tsc accepts its absence too |
| `b7383301e62d81b6` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/contexts/TransitionEffectsContext.tsx` | `94b19e65b5e1` | none: no test mounts TransitionEffectsProvider; restartInZone.test.ts covers only the function it calls |
| `b7be6429b21051ee` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::restart of a pane that ran a Claude session > passes on who asked for the restart |
| `349b5f4159244abf` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::restart of a pane that ran a Claude session > it.each rows went-to-pane and in-flight (answered resume-declined) |
| `359d7b7123a4a514` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::restart of a pane that ran a Claude session > keeps a pane whose session may still run: a fork |
| `57a43f69f25b2925` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::restart of a pane that ran a Claude session > keeps a pane whose session may still run: a fork |
| `82fabe91167d56dd` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::restart of a pane that ran a Claude session > passes on who asked for the restart |
| `2e96e300659961df` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::resumePaneSession > is the person who clicked, though reading the record outlasts the click |
| `c6052c108b66afa3` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::resumePaneSession > is the person who clicked, though reading the record outlasts the click |
| `fa2bfd1284968c47` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::resumePaneSession > resumes from the record's directory and account |
| `2adf2518820bfda8` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::resumePaneSession > is the person who clicked, though reading the record outlasts the click |
| `ca1bdbe55ef9e8bb` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::restart in zone > says when nobody asked for the new terminal |
| `45f155c29afc16fa` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::restart in zone > says when nobody asked for the new terminal |
| `465ecdf2e887d861` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::restart in zone > says when nobody asked for the new terminal |
| `320a8501b362bd95` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::restart of a pane that ran a Claude session > passes on who asked for the restart |
| `8c37556c8c5b2708` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::restart of a pane that ran a Claude session > passes on who asked for the restart |
| `32de1ceca4f43275` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts` | `94b19e65b5e1` | pnpm exec tsc --noEmit (the exhaustive switch over ResumeOutcome); behaviour: src/components/terminal/restartInZone.test.ts::restart of a pane that ran a Claude |
| `ebe2383a3fe7ea0f` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts` | `94b19e65b5e1` | pnpm exec tsc --noEmit (switch must return a string for each value); behaviour: src/components/terminal/restartInZone.test.ts::restart of a pane that ran a Clau |
| `dd202a86707a97f1` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::resumePaneSession > is the person who clicked, though reading the record outlasts the click |
| `f77e53e82d0b8cf9` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::resumePaneSession > is the person who clicked, though reading the record outlasts the click |
| `1698101a3e8e7fb6` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::resumePaneSession > is the person who clicked, though reading the record outlasts the click |
| `f87858c1bc621e4e` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::restart of a pane that ran a Claude session > passes on who asked for the restart |
| `d5f9925e730e0364` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::restart in zone > says when nobody asked for the new terminal |
| `5518d85ff8597f69` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::restart in zone > says when nobody asked for the new terminal |
| `cb787a4ab1557a86` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::restart of a pane that ran a Claude session > passes on who asked for the restart |
| `aef1f9ffa59a3385` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts` | `94b19e65b5e1` | src/components/terminal/restartInZone.test.ts::restart of a pane that ran a Claude session > keeps a pane whose session may still run: a fork and restart of a p |
| `b9471b2720025de0` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts` | `94b19e65b5e1` | pnpm exec tsc --noEmit (ResourceGuardSource is used nowhere in the file any more) |
| `d5304b406ce060e6` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts` | `94b19e65b5e1` | none: a comment |
| `bbce31a9b6d78601` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useShellIntegration.test.ts` | `94b19e65b5e1` | src/components/terminal/useShellIntegration.test.ts::resumeClickInTab (restart-in-zone) > does not take over from a live original on 'fork' |
| `276bcc0af4327cd4` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useShellIntegration.test.ts` | `94b19e65b5e1` | src/components/terminal/useShellIntegration.test.ts::resumeClickInTab (restart-in-zone) > does not take over from a live original on 'fork' |
| `610304338b612d81` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useShellIntegration.test.ts` | `94b19e65b5e1` | src/components/terminal/useShellIntegration.test.ts::resumeClickInTab (restart-in-zone) > does not take over from a live original on 'fork' |
| `f61a15be147e19f7` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useShellIntegration.ts` | `94b19e65b5e1` | src/components/terminal/useShellIntegration.test.ts::useShellIntegration — who started the resumed tab > is the person who answers the dialog, though a script o |
| `9402d1f942e08100` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useStateTransitionEffects.autoRestart.test.ts` | `94b19e65b5e1` | src/components/terminal/useStateTransitionEffects.autoRestart.test.ts::asks for the new terminal in the window's own name |
| `89d8a1c3870fde87` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useStateTransitionEffects.autoRestart.test.ts` | `94b19e65b5e1` | src/components/terminal/useStateTransitionEffects.autoRestart.test.ts::asks for the new terminal in the window's own name |
| `d5ec195bf35d9b04` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useStateTransitionEffects.autoRestart.test.ts` | `94b19e65b5e1` | src/components/terminal/useStateTransitionEffects.autoRestart.test.ts::asks for the new terminal in the window's own name |
| `8e2953531f232ce4` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useStateTransitionEffects.autoRestart.test.ts` | `94b19e65b5e1` | src/components/terminal/useStateTransitionEffects.autoRestart.test.ts::asks for the new terminal in the window's own name |
| `b917ded13e7eb940` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useStateTransitionEffects.autoRestart.test.ts` | `94b19e65b5e1` | src/components/terminal/useStateTransitionEffects.autoRestart.test.ts::asks for the new terminal in the window's own name |
| `1e93d6e4acc7dc18` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useStateTransitionEffects.ts` | `94b19e65b5e1` | pnpm exec tsc --noEmit (autoRestartZone needs the promise, the timer passes two arguments) |
| `f2e75eb40f3a13e7` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useStateTransitionEffects.ts` | `94b19e65b5e1` | src/components/terminal/useStateTransitionEffects.autoRestart.test.ts::asks for the new terminal in the window's own name; and src/components/terminal/transitio |
| `9362609edc834345` | conflict | `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated` | `docs/workspace-assumptions.dispositions.toml` | `bfd1818e15b5` | crates/runner-repo-tests/tests/repo_lints/workspace_assumptions_are_enumerated.rs::workspace_assumption_roster_is_fresh |
| `a3cbba55a51d8546` | conflict | `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated` | `docs/workspace-assumptions.md` | `bfd1818e15b5` | crates/runner-repo-tests/tests/repo_lints/workspace_assumptions_are_enumerated.rs::workspace_assumption_roster_is_fresh |
| `259ffb6573a04fbf` | conflict | `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated` | `docs/workspace-assumptions.md` | `bfd1818e15b5` | crates/runner-repo-tests/tests/repo_lints/workspace_assumptions_are_enumerated.rs::workspace_assumption_roster_is_fresh |

Full verification of this tree: `test-verify: verdict=VERIFIED repo=qontinui-runner runner=vitest tests_ran=7908 skipped=0 runner_exit=0 min_tests=none; cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=63 tests_ran=24208 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=76`

`git range-diff e92c9cbe406e..20aa637e368a b8b0345924de..bfd1818e15b5`:

```
1:  55ec36eac ! 1:  8d7f30e61 fix(session-manager): bound coord PR-status reads for the whole process
    @@ Commit message
     
      ## src-tauri/src/commands/pr_ci_state.rs ##
     @@
    - //! for the head, its own `confidence`, and `rebase_block_disposition`. The
    + //! lives: every observed check for the head, and its own `confidence`. The
      //! runner reaches it the way the coord outside observer reaches coord's tool
      //! surface: a device-authed JSON-RPC `tools/call` against
     -//! [`resolve_coord_mcp_door`]'s `/mcp` URL — one call per PR, bounded in
    @@ src-tauri/src/commands/pr_ci_state.rs
      //! ## Never a guessed green
      //!
     @@
    - //! (`finished-criteria` `a-textual-conflict-is-owed-not-watched`).
    + //! [`crate::session::closing`], which asks coord about the heads it waits for.
      
      use std::collections::HashMap;
     -use std::sync::{Mutex, OnceLock};
    @@ src-tauri/src/commands/pr_ci_state.rs: async fn fetch_card_within(
     +    }
     +}
     +
    -+/// Every coord PR-CI read of this process goes through one of these.
    ++/// Every PR-CI read for the hover card goes through one of these, whichever
    ++/// window asks. [`crate::session::closing`] reads the pull requests it waits
    ++/// for by itself.
     +struct PrCiReader {
     +    /// Reads by PR, with when each arrived.
     +    reads: Mutex<HashMap<PrRef, (Instant, PrCiRead)>>,
2:  b51de73fa ! 2:  94b19e65b fix: restarting a finished Claude pane resumes its session
    @@ src/components/terminal/contexts/TransitionEffectsContext.tsx: export function T
         */
     -  const { assignments, replaceTab, setFocusedZone, cosmeticZoneFor } = zoneLayout;
     -  const handleRestartInZone = useCallback(
    --    (zoneIdx: number): Promise<RestartOutcome> =>
    +-    (zoneIdx: number, startedByPerson?: boolean): Promise<RestartOutcome> =>
     -      restartInZone(
     +  const { shellIntegration, workflowGen } = session;
     +  const restartDeps: RestartInZoneDeps = {
    @@ src/components/terminal/contexts/TransitionEffectsContext.tsx: export function T
     +    setZoneLabel: labelsAndTags.setZoneLabel,
     +    createTerminal,
     +    closeTerminal,
    -+    resumeSession: (claudeSessionId) =>
    ++    resumeSession: (claudeSessionId, startedByPerson) =>
     +      resumePaneSession(
              {
     -          zoneLayout: { assignments, replaceTab, setFocusedZone, cosmeticZoneFor },
    @@ src/components/terminal/contexts/TransitionEffectsContext.tsx: export function T
              },
     -        zoneIdx,
     +        claudeSessionId,
    +         startedByPerson,
            ),
     -    [
     -      assignments,
    @@ src/components/terminal/contexts/TransitionEffectsContext.tsx: export function T
     +    restartDepsRef.current = restartDeps;
     +  });
     +  const handleRestartInZone = useCallback(
    -+    (zoneIdx: number): Promise<RestartOutcome> =>
    -+      restartInZone(() => restartDepsRef.current, zoneIdx),
    ++    (zoneIdx: number, startedByPerson?: boolean): Promise<RestartOutcome> =>
    ++      restartInZone(() => restartDepsRef.current, zoneIdx, startedByPerson),
     +    [],
        );
      
    @@ src/components/terminal/restartInZone.test.ts: vi.mock("@/lib/instance-storage",
      /** A page: the live tab list, the real zone layout over it, and its labels. */
      function mountPage(persisted: unknown, initialTabs: string[], remoteTabs: string[] = []) {
     @@ src/components/terminal/restartInZone.test.ts: function mountPage(persisted: unknown, initialTabs: string[], remoteTabs: string
    +   const closed: string[] = [];
    +   const closeOptions: unknown[] = [];
    +   const spawnSources: unknown[] = [];
    ++  /** Who each session's resume was asked by, as `restartInZone` passed it on. */
    ++  const askedBy: unknown[] = [];
    +   let spawns = 0;
        const setZoneLabel = vi.fn((zone: number, label: string) => {
          labels[zone] = label;
        });
     -  /** Restart `zoneIdx`, with `spawned` as the id the replacement gets (or a failed spawn). */
    --  async function restart(zoneIdx: number, spawned: string | null) {
    +-  async function restart(zoneIdx: number, spawned: string | null, startedByPerson?: boolean) {
     -    const layout = render();
     -    const deps: RestartInZoneDeps = {
     -      zoneLayout: layout,
    @@ src/components/terminal/restartInZone.test.ts: function mountPage(persisted: unk
     +      sessionStates: Object.fromEntries(tabIds.map((id) => [id, states[id] ?? "completed"])),
            zoneLabels: { ...labels },
            setZoneLabel,
    --      createTerminal: async () => {
    --        spawns += 1;
    --        if (spawned !== null) tabIds = [...tabIds, spawned];
    --        return spawned;
    --      },
    +-      createTerminal: async (_title, _dir, _tenant, source) => {
     +      createTerminal,
    -       closeTerminal: (tabId, options) => {
    -         closed.push(tabId);
    -         closeOptions.push(options);
    -         tabIds = tabIds.filter((id) => id !== tabId);
    -       },
    --    };
    ++      closeTerminal: (tabId, options) => {
    ++        closed.push(tabId);
    ++        closeOptions.push(options);
    ++        tabIds = tabIds.filter((id) => id !== tabId);
    ++      },
     +      resumeSession,
     +    });
     +  /** Restart `zoneIdx`, with `spawned` as the id the replacement gets (or a failed spawn). */
    -+  async function restart(zoneIdx: number, spawned: string | null) {
    ++  async function restart(zoneIdx: number, spawned: string | null, startedByPerson?: boolean) {
     +    const deps = readDeps(
    -+      async () => {
    -+        spawns += 1;
    -+        if (spawned !== null) tabIds = [...tabIds, spawned];
    -+        return spawned;
    -+      },
    ++      async (_title, _dir, _tenant, source) => {
    +         spawnSources.push(source);
    +         spawns += 1;
    +         if (spawned !== null) tabIds = [...tabIds, spawned];
    +         return spawned;
    +       },
    +-      closeTerminal: (tabId, options) => {
    +-        closed.push(tabId);
    +-        closeOptions.push(options);
    +-        tabIds = tabIds.filter((id) => id !== tabId);
     +      async () => {
     +        throw new Error("a pane with no session must not be resumed");
    -+      },
    +       },
    +-    };
     +    );
    -+    const outcome = await restartInZone(deps, zoneIdx);
    -+    return { outcome, after: render() };
    -+  }
    +     const outcome = await restartInZone(deps, zoneIdx, startedByPerson);
    +     return { outcome, after: render() };
    +   }
     +  /**
     +   * Restart `zoneIdx`, whose pane `tab` ran session `s-<tab>`. The resume opens
     +   * `result.tabId` (shown at once, as `useShellIntegration` does), then
    @@ src/components/terminal/restartInZone.test.ts: function mountPage(persisted: unk
     +      states: Record<string, string>;
     +      close: (id: string) => void;
     +    }) => void = () => {},
    ++    startedByPerson?: boolean,
     +  ) {
     +    const states: Record<string, string> = {};
     +    const resumed: string[] = [];
    @@ src/components/terminal/restartInZone.test.ts: function mountPage(persisted: unk
     +        spawns += 1;
     +        return "blank";
     +      },
    -+      async (claudeSessionId) => {
    ++      async (claudeSessionId, asked) => {
     +        resumed.push(claudeSessionId);
    ++        askedBy.push(asked);
     +        if (result.tabId) {
     +          tabIds = [...tabIds, result.tabId];
     +          render().showSpawnedTab(result.tabId);
    @@ src/components/terminal/restartInZone.test.ts: function mountPage(persisted: unk
     +      { [tab]: `s-${tab}` },
     +      states,
     +    );
    -     const outcome = await restartInZone(deps, zoneIdx);
    ++    const outcome = await restartInZone(deps, zoneIdx, startedByPerson);
     +    expect(resumed).toStrictEqual([`s-${tab}`]);
     +    // Never a blank shell in a session's place, whatever the resume came to.
     +    expect(spawns).toBe(0);
    -     return { outcome, after: render() };
    -   }
    --  return { render, labels, closed, closeOptions, setZoneLabel, restart, spawns: () => spawns };
    -+  return {
    -+    render,
    -+    labels,
    -+    closed,
    -+    closeOptions,
    -+    setZoneLabel,
    -+    restart,
    ++    return { outcome, after: render() };
    ++  }
    +   return {
    +     render,
    +     labels,
    +     closed,
    +     closeOptions,
    +     spawnSources,
    ++    askedBy,
    +     setZoneLabel,
    +     restart,
     +    restartSession,
    -+    spawns: () => spawns,
    -+  };
    +     spawns: () => spawns,
    +   };
      }
    - 
    - const grid = (layoutId: string, assignments: Record<number, string>, focusedZone = 0) => ({
     @@ src/components/terminal/restartInZone.test.ts: describe("restart in zone", () => {
          expect(after.assignments).toStrictEqual({ 0: "a", 1: "r" });
        });
    @@ src/components/terminal/restartInZone.test.ts: describe("restart in zone", () =>
     +    ["failed", "n", "resume-failed"],
     +    ["failed", null, "resume-failed"],
     +    ["skipped-live", null, "resume-declined"],
    ++    ["went-to-pane", null, "resume-declined"],
    ++    ["in-flight", null, "resume-declined"],
     +    ["skipped-unknown", null, "resume-declined"],
     +    ["cancelled", null, "resume-declined"],
     +    ["refused", null, "resume-declined"],
    @@ src/components/terminal/restartInZone.test.ts: describe("restart in zone", () =>
     +    expect(after.focusedZone).toBe(1);
     +  });
     +
    -+  it("keeps a pane whose session may still run: a fork, or Resume anyway", async () => {
    ++  it.each([
    ++    ["a fork", "forked"],
    ++    ["Resume anyway", "resumed"],
    ++  ] as const)("keeps a pane whose session may still run: %s", async (_name, result) => {
     +    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 1), ["a", "b"]);
     +
    -+    const { outcome, after } = await page.restartSession(1, "b", { ...resumed, tookOver: false });
    ++    const { outcome, after } = await page.restartSession(1, "b", {
    ++      outcome: result,
    ++      tabId: "n",
    ++      tookOver: false,
    ++    });
     +
     +    expect(outcome).toStrictEqual({ restarted: true, tabId: "n", retiredTabId: null });
     +    expect(page.closed).toStrictEqual([]);
     +    expect(after.assignments[1]).toBe("b");
     +  });
     +
    ++  it("passes on who asked for the restart", async () => {
    ++    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 0), ["a", "b"]);
    ++    const declined: ResumeInTabResult = { outcome: "cancelled", tabId: null, tookOver: false };
    ++    await page.restartSession(0, "a", declined, undefined, false);
    ++    await page.restartSession(1, "b", declined);
    ++    expect(page.askedBy).toEqual([false, undefined]);
    ++  });
    ++
     +  it("never retires a pane that came back to life while the session resumed", async () => {
     +    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 1), ["a", "b"]);
     +
    @@ src/components/terminal/restartInZone.test.ts: describe("restart in zone", () =>
     +      ...overrides,
     +    }) as PastSession;
     +
    -+  async function run(readPastSession: () => Promise<PastSession | null>) {
    ++  async function run(
    ++    readPastSession: () => Promise<PastSession | null>,
    ++    startedByPerson?: boolean,
    ++  ) {
     +    const resume = vi.fn(async () => ({
     +      outcome: "resumed" as const,
     +      tabId: "n",
     +      tookOver: true,
     +    }));
     +    const notify = vi.fn();
    -+    const result = await resumePaneSession({ readPastSession, resume, notify }, ID);
    ++    const result = await resumePaneSession(
    ++      { readPastSession, resume, notify },
    ++      ID,
    ++      startedByPerson,
    ++    );
     +    return { result, resume, notify };
     +  }
     +
    @@ src/components/terminal/restartInZone.test.ts: describe("restart in zone", () =>
     +        configDir: "/home/u/.claude-x",
     +        provider: "claude",
     +      },
    -+      { conversationName: "fix the bug" },
    ++      { conversationName: "fix the bug", startedByPerson: null },
     +    );
     +    expect(notify).not.toHaveBeenCalled();
     +  });
     +
    ++  it("is the person who clicked, though reading the record outlasts the click", async () => {
    ++    const userActivation = { isActive: true };
    ++    vi.stubGlobal("navigator", { userActivation });
    ++    try {
    ++      const { resume } = await run(async () => {
    ++        userActivation.isActive = false;
    ++        return record();
    ++      });
    ++      expect(resume).toHaveBeenLastCalledWith(
    ++        expect.anything(),
    ++        expect.objectContaining({ startedByPerson: true }),
    ++      );
    ++      userActivation.isActive = true;
    ++      const own = await run(async () => record(), false);
    ++      expect(own.resume).toHaveBeenLastCalledWith(
    ++        expect.anything(),
    ++        expect.objectContaining({ startedByPerson: false }),
    ++      );
    ++    } finally {
    ++      vi.unstubAllGlobals();
    ++    }
    ++  });
    ++
     +  it.each([
     +    ["no record", async () => null],
     +    [
    @@ src/components/terminal/restartInZone.ts
     + * in a test, in both work modes.
       */
      
    - import type { ResourceGuardSource } from "@/lib/resourceGuard";
    +-import type { SpawnSource } from "./spawnSource";
     +import { describeThrown } from "@/lib/utils";
     +import type { ClickResumeOptions, ResumeOutcome } from "./resumeGate";
     +import type { ResumeInTabResult } from "./useShellIntegration";
     +import { pastSessionResumeTarget, type ResumeTarget } from "./resumeInNewTab";
    ++import { personBehind, type SpawnSource } from "./spawnSource";
     +import type { PastSession } from "./usePastSessions";
      import type { CloseTerminalOptions } from "./useTerminalManager";
      
    @@ src/components/terminal/restartInZone.ts: export interface RestartInZoneDeps {
        zoneLabels: Readonly<Record<number, string>>;
        setZoneLabel: (zone: number, label: string) => void;
     @@ src/components/terminal/restartInZone.ts: export interface RestartInZoneDeps {
    -     spawnSource?: ResourceGuardSource,
    +     spawnSource?: SpawnSource,
        ) => Promise<string | null>;
        closeTerminal: (tabId: string, options?: CloseTerminalOptions) => void;
     +  /** Resume a session in a new tab, through the click gate ({@link resumePaneSession}). */
    -+  resumeSession: (claudeSessionId: string) => Promise<ResumeInTabResult>;
    ++  resumeSession: (claudeSessionId: string, startedByPerson?: boolean) => Promise<ResumeInTabResult>;
     +}
     +
     +/** A pane that has ended: the only kind a restart may replace. */
    @@ src/components/terminal/restartInZone.ts: export interface RestartInZoneDeps {
     +  return entry ? Number(entry[0]) : null;
     +}
     +
    -+/** Operator-facing sentence for a resume that did not come back `resumed`. */
    -+function describeResumeOutcome(outcome: Exclude<ResumeOutcome, "resumed">): string {
    ++/** Operator-facing sentence for a resume that brought no session up. */
    ++function describeResumeOutcome(outcome: Exclude<ResumeOutcome, "resumed" | "forked">): string {
     +  switch (outcome) {
     +    case "skipped-live":
    ++    case "went-to-pane":
    ++    case "in-flight":
     +      return "the session is already running or being resumed";
     +    case "skipped-unknown":
     +      return "could not check whether the session is already running";
    @@ src/components/terminal/restartInZone.ts: export interface RestartInZoneDeps {
     +export async function resumePaneSession(
     +  deps: ResumePaneSessionDeps,
     +  claudeSessionId: string,
    ++  startedByPerson?: boolean,
     +): Promise<ResumeInTabResult> {
    ++  // Before the record is read: the webview forgets a click after a few seconds.
    ++  const asked = personBehind({ startedByPerson });
     +  const refuse = (detail: string): ResumeInTabResult => {
     +    deps.notify(detail);
     +    return { outcome: "refused", tabId: null, tookOver: false, detail };
    @@ src/components/terminal/restartInZone.ts: export interface RestartInZoneDeps {
     +  if (!record) return refuse(`Could not resume "${name}": it has no session record`);
     +  const resolved = pastSessionResumeTarget(record);
     +  if (resolved.kind === "refused") return refuse(resolved.notice);
    -+  return deps.resume(resolved.target, { conversationName: resolved.conversationName });
    ++  return deps.resume(resolved.target, {
    ++    conversationName: resolved.conversationName,
    ++    startedByPerson: asked,
    ++  });
     +}
     +
     +/**
    @@ src/components/terminal/restartInZone.ts: export interface RestartInZoneDeps {
     + *
     + * `readDeps` returns the page as it is NOW. A resume can take half a minute
     + * (a dialog, a slow handshake), so the page is read again after it.
    +  *
    +  * `startedByPerson` is `false` for the window's own restart.
       */
      export async function restartInZone(
     -  deps: RestartInZoneDeps,
     +  readDeps: () => RestartInZoneDeps,
        zoneIdx: number,
    +   startedByPerson?: boolean,
      ): Promise<RestartOutcome> {
     -  const { zoneLayout } = deps;
     -  const oldTabId = zoneLayout.assignments[zoneIdx];
    @@ src/components/terminal/restartInZone.ts: export interface RestartInZoneDeps {
          return { restarted: false, reason: "not-restartable", state };
        }
     +  if (oldTab?.claudeSessionId) {
    -+    return restartSession(readDeps, zoneIdx, oldTabId, oldTab.claudeSessionId);
    ++    return restartSession(readDeps, zoneIdx, oldTabId, oldTab.claudeSessionId, startedByPerson);
     +  }
    -+  return restartShell(deps, zoneIdx, oldTabId);
    ++  return restartShell(deps, zoneIdx, oldTabId, startedByPerson);
     +}
     +
     +/**
    @@ src/components/terminal/restartInZone.ts: export interface RestartInZoneDeps {
     +  deps: RestartInZoneDeps,
     +  zoneIdx: number,
     +  oldTabId: string,
    ++  startedByPerson?: boolean,
     +): Promise<RestartOutcome> {
     +  const { zoneLayout } = deps;
     +  const oldTab = deps.tabs.find((t) => t.id === oldTabId);
    @@ src/components/terminal/restartInZone.ts: export async function restartInZone(
     +  zoneIdx: number,
     +  oldTabId: string,
     +  claudeSessionId: string,
    ++  startedByPerson?: boolean,
     +): Promise<RestartOutcome> {
     +  const before = readDeps();
     +  // Focus the pane at the click, not after the wait: by then the operator may
     +  // be typing in another one.
     +  before.zoneLayout.setFocusedZone(zoneIdx);
    -+  const { outcome, tabId, tookOver, detail } = await before.resumeSession(claudeSessionId);
    -+  if (outcome !== "resumed" || !tabId) {
    -+    const why = detail ?? describeResumeOutcome(outcome === "resumed" ? "failed" : outcome);
    -+    return outcome === "failed" || outcome === "resumed"
    ++  const { outcome, tabId, tookOver, detail } = await before.resumeSession(
    ++    claudeSessionId,
    ++    startedByPerson,
    ++  );
    ++  const cameUp = outcome === "resumed" || outcome === "forked";
    ++  if (!cameUp || !tabId) {
    ++    const why = detail ?? describeResumeOutcome(cameUp ? "failed" : outcome);
    ++    return outcome === "failed" || cameUp
     +      ? { restarted: false, reason: "resume-failed", tabId, detail: why }
     +      : { restarted: false, reason: "resume-declined", detail: why };
     +  }
    @@ src/components/terminal/useShellIntegration.test.ts: describe("useShellIntegrati
     +    });
     +  });
     +
    -+  it.each(["fork", "resume-anyway"] as const)(
    -+    "does not take over from a live original on '%s'",
    -+    async (choice) => {
    -+      registry([holder()]);
    -+      fork.attempt = { kind: "verified", tabId: "tab-new" };
    -+      const { hook } = useShellIntegrationWith(vi.fn(async () => "tab-new"));
    -+
    -+      const result = hook.resumeClickInTab(target);
    -+      await flush();
    -+      hook.answerResumeGate(choice);
    -+
    -+      expect(await result).toStrictEqual({
    -+        outcome: "resumed",
    -+        tabId: "tab-new",
    -+        tookOver: false,
    -+      });
    -+    },
    -+  );
    ++  it.each([
    ++    ["fork", "forked"],
    ++    ["resume-anyway", "resumed"],
    ++  ] as const)("does not take over from a live original on '%s'", async (choice, outcome) => {
    ++    registry([holder()]);
    ++    fork.attempt = { kind: "verified", tabId: "tab-new" };
    ++    const { hook } = useShellIntegrationWith(vi.fn(async () => "tab-new"));
    ++
    ++    const result = hook.resumeClickInTab(target);
    ++    await flush();
    ++    hook.answerResumeGate(choice);
    ++
    ++    expect(await result).toStrictEqual({
    ++      outcome,
    ++      tabId: "tab-new",
    ++      tookOver: false,
    ++    });
    ++  });
     +
     +  it("names no tab when nothing was opened", async () => {
     +    registry([holder()]);
    @@ src/components/terminal/useShellIntegration.ts: import {
        type ResumeInNewTabDeps,
        type ResumeTarget,
     @@ src/components/terminal/useShellIntegration.ts: export interface ResumeSessionOptions {
    -   interactive?: boolean;
    +   startedByPerson?: boolean | null;
      }
      
     +/** What {@link useShellIntegration}'s `resumeClickInTab` came to. */
    @@ src/components/terminal/useShellIntegration.ts: export function useShellIntegrat
            beforeStart?: () => void,
     +      onAttempt?: (attempt: ResumeAttempt, mode: StartResumeMode) => void,
          ): Promise<ResumeOutcome> => {
    +       const asked = personBehind(opts);
            // A non-interactive (bulk) caller reports failures in its own summary.
    -       const say = opts.interactive === false ? undefined : notify;
    +@@ src/components/terminal/useShellIntegration.ts: export function useShellIntegration({
            return runClickResume(
              {
                readLive: readLiveSessions ?? fetchLiveClaudeHolders,
     -          start: (t, mode) => {
     +          start: async (t, mode) => {
                  beforeStart?.();
    --            return startResume(t, mode);
    -+            const started = await startResume(t, mode);
    +             // Or somebody has just answered the dialog in between.
    +-            return startResume(t, mode, { startedByPerson: asked || personActsNow() });
    ++            const started = await startResume(t, mode, {
    ++              startedByPerson: asked || personActsNow(),
    ++            });
     +            onAttempt?.(started, mode);
     +            return started;
                },
    @@ src/components/terminal/useShellIntegration.ts: export function useShellIntegrat
          resumeGatePrompt,
          askResumeGate,
     
    + ## src/components/terminal/useStateTransitionEffects.autoRestart.test.ts ##
    +@@ src/components/terminal/useStateTransitionEffects.autoRestart.test.ts: import type { SessionState } from "./useZoneLayout";
    + 
    + (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    + 
    +-const restarted = vi.fn();
    ++const restarted = vi.fn(async (_zoneIdx: number, _startedByPerson?: boolean | null) => ({
    ++  restarted: true,
    ++}));
    ++const history = vi.fn();
    + const refs = {
    +   prev: { current: { t1: "working" } as Record<string, SessionState> },
    +   entered: { current: {} as Record<string, number> },
    +@@ src/components/terminal/useStateTransitionEffects.autoRestart.test.ts: function Probe({ state }: { state: SessionState }) {
    +     stateTimeAccumRef: refs.spent,
    +     setFocusedZone: () => {},
    +     handleRestartInZone: restarted,
    +-    addHistoryEvent: () => {},
    ++    addHistoryEvent: history,
    +   });
    +   return null;
    + }
    +@@ src/components/terminal/useStateTransitionEffects.autoRestart.test.ts: afterEach(() => {
    +   vi.useRealTimers();
    + });
    + 
    +-it("asks for the new terminal in the window's own name", () => {
    ++it("asks for the new terminal in the window's own name", async () => {
    +   act(() => root.render(createElement(Probe, { state: "completed" })));
    +-  act(() => vi.advanceTimersByTime(2_000));
    ++  await act(() => vi.advanceTimersByTimeAsync(2_000));
    +   expect(restarted.mock.calls).toEqual([[2, false]]);
    ++  expect(history.mock.calls.map(([event]) => event)).toContain("Auto-restarted");
    + });
    +
      ## src/components/terminal/useStateTransitionEffects.ts ##
     @@
      import { useState, useEffect, useCallback, useRef } from "react";
    @@ src/components/terminal/useStateTransitionEffects.ts: export interface UseStateT
        stateEntryTimeRef: React.MutableRefObject<Record<string, number>>;
        stateTimeAccumRef: React.MutableRefObject<Record<SessionState, number>>;
        setFocusedZone: (z: number) => void;
    --  handleRestartInZone: (zoneIdx: number) => void;
    -+  handleRestartInZone: (zoneIdx: number) => Promise<Pick<RestartOutcome, "restarted">>;
    +-  handleRestartInZone: (zoneIdx: number, startedByPerson?: boolean) => void;
    ++  handleRestartInZone: (
    ++    zoneIdx: number,
    ++    startedByPerson?: boolean,
    ++  ) => Promise<Pick<RestartOutcome, "restarted">>;
        addHistoryEvent: (type: string, session: string, zone?: number, color?: string) => void;
        /**
         * Tabs whose session the operator muted (`sessionMute.ts`). Their
    -@@ src/components/terminal/useStateTransitionEffects.ts: export function useStateTransitionEffects(
    -     () => instanceStorage.getItem("zone-auto-restart") === "true",
    -   );
    -   const [autoRestartCount, setAutoRestartCount] = useState(0);
    --  const handleRestartInZoneRef = useRef<(zoneIdx: number) => void>(() => {});
    -+  const handleRestartInZoneRef = useRef(handleRestartInZone);
    -   useEffect(() => {
    -     handleRestartInZoneRef.current = handleRestartInZone;
    -   });
     @@ src/components/terminal/useStateTransitionEffects.ts: export function useStateTransitionEffects(
            setPendingRestarts((prev) => ({ ...prev, [zoneIdx]: restartAt }));
      
            const timer = setTimeout(() => {
    --        handleRestartInZoneRef.current(zoneIdx);
    +-        handleRestartInZoneRef.current(zoneIdx, false);
     -        setAutoRestartCount((c) => c + 1);
     -        addHistoryEvent("Auto-restarted", title, zoneIdx, "#7dcfff");
    -+        void autoRestartZone(zoneIdx, handleRestartInZoneRef.current, () => {
    -+          setAutoRestartCount((c) => c + 1);
    -+          addHistoryEvent("Auto-restarted", title, zoneIdx, "#7dcfff");
    -+        });
    ++        void autoRestartZone(
    ++          zoneIdx,
    ++          (zone) => handleRestartInZoneRef.current(zone, false),
    ++          () => {
    ++            setAutoRestartCount((c) => c + 1);
    ++            addHistoryEvent("Auto-restarted", title, zoneIdx, "#7dcfff");
    ++          },
    ++        );
              setPendingRestarts((prev) => {
                const next = { ...prev };
                delete next[zoneIdx];
3:  20aa637e3 ! 3:  bfd1818e1 feat(resource-guard): publish machine capability and shadow a scaled memory ladder
    @@ Commit message
         Rebased-By: 87e4b3ec-9252-4300-838b-f7a139bd899e
     
      ## docs/workspace-assumptions.dispositions.toml ##
    -@@ docs/workspace-assumptions.dispositions.toml: note = "Keeps an account command that names a script launcher (.cmd/.bat/.ps1) a
    +@@ docs/workspace-assumptions.dispositions.toml: note = "The name of the tool in a transcript's tool_use record, compared on ever
      reviewed = [
    -     "if [\".cmd\", \".bat\", \".ps1\"].iter().any(|x| lower.ends_with(x)) {",
    +     '"Bash" | "PowerShell" | "Monitor" => {',
      ]
     +
     +[[disposition]]
    @@ docs/workspace-assumptions.md: Dispositions: `unreviewed` (not yet triaged), `fa
      | `fleet_host_name` | 0 | 0 | 0 | 0 | 0 | 0 |
      | `fleet_device_uuid` | 0 | 0 | 0 | 0 | 0 | 0 |
      | `plans_dir` | 34 | 35 | 34 | 0 | 0 | 0 |
    --| `os_bound_tooling` | 129 | 130 | 95 | 33 | 1 | 0 |
    -+| `os_bound_tooling` | 134 | 135 | 95 | 38 | 1 | 0 |
    +-| `os_bound_tooling` | 135 | 136 | 95 | 39 | 1 | 0 |
    ++| `os_bound_tooling` | 140 | 141 | 95 | 44 | 1 | 0 |
      
      ## `repo_layout` (76 rows)
      
    @@ docs/workspace-assumptions.md: _No hits._
      | `src/plans_dir_migration.rs` | `persist_env_plans_dir` | `let existing = get_setting::<PathSettings>().plans_dir;` | 1 | unreviewed |
      | `src/plans_dir_migration.rs` | `persist_env_plans_dir` | `update_setting::<PathSettings, _>(\|paths\| paths.plans_dir = Some(value.clone()))?;` | 1 | unreviewed |
      
    --## `os_bound_tooling` (129 rows)
    -+## `os_bound_tooling` (134 rows)
    +-## `os_bound_tooling` (135 rows)
    ++## `os_bound_tooling` (140 rows)
      
      | file | symbol | excerpt | n | disposition |
      |---|---|---|---:|---|
```

