# Resolution of `qontinui/qontinui-runner`, bfd1818e15b5 on b8b0345924de

Every change that the hand-made rebase makes, against what a plain rebase makes of the released commits.
**For the reviewer**, who has not resolved this rebase: for each item, find out from the commits named there what the
landed side was for and what the lane side was for, then look whether the resolved text still does both. Accept only what
you can point to. Reject when a side was taken whole although the other had a purpose of its own that is lost, when a line of
either side is gone without a reason, or when a change outside a conflict is not made necessary by the landed one. Do not
correct anything. You may run tests, in a clone of your own. The messages of the commits stay as they were released,
also where a number in them is overtaken.

Fill in `answers.json`: `reviewer` (your session or agent id) and `arm` (`code-reviewer`, or what else you are), and for each item `verdict` (`accept` or
`reject`), `landed_needs` and `lane_needs` (one sentence each), `landed_kept` and `lane_kept` (`yes` when the purpose is
still served, also in other words; else `no`), and `test` (the test that would notice, or `none: <why>`, which does not do for a generated file whose command could not prove it: there name a test by file or id, such as `tests/test_x.py::test_y`).

Hints are questions, not findings. `original`: a line that the released commits added and that is gone; `main`: one of the
default branch; `successor`: a line that neither side wrote.

Released commits: 3. Items to answer: 44. Generated files: none.
Markers left: 0. Test guard: unknown guard_test_weakening.py is not there, 0 hits (questions, not a verdict).
Checks from qontinui-claude-config `unknown`.

| # | Id | Kind | Plan | Place | Answer |
|---|---|---|---|---|---|
| [1](items/001-e502b6621019e46a.md) | `e502b6621019e46a` | outside | `2026-12-28-followup-qontinui-runner-pr-ci-poll-floods-coord` | `src-tauri/src/commands/pr_ci_state.rs`:363 | open: no answer |
| [2](items/002-f927d4151b53325b.md) | `f927d4151b53325b` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/contexts/TransitionEffectsContext.tsx`:85 | accepted |
| [3](items/003-fa908e82d1b6c372.md) | `fa908e82d1b6c372` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/contexts/TransitionEffectsContext.tsx`:93 | accepted |
| [4](items/004-b7383301e62d81b6.md) | `b7383301e62d81b6` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/contexts/TransitionEffectsContext.tsx`:101 | accepted |
| [5](items/005-b7be6429b21051ee.md) | `b7be6429b21051ee` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts`:44 | accepted |
| [6](items/006-349b5f4159244abf.md) | `349b5f4159244abf` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts`:290 | accepted |
| [7](items/007-359d7b7123a4a514.md) | `359d7b7123a4a514` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts`:394 | accepted |
| [8](items/008-57a43f69f25b2925.md) | `57a43f69f25b2925` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts`:400 | accepted |
| [9](items/009-82fabe91167d56dd.md) | `82fabe91167d56dd` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts`:411 | accepted |
| [10](items/010-2e96e300659961df.md) | `2e96e300659961df` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts`:453 | accepted |
| [11](items/011-c6052c108b66afa3.md) | `c6052c108b66afa3` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts`:463 | accepted |
| [12](items/012-fa2bfd1284968c47.md) | `fa2bfd1284968c47` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts`:483 | accepted |
| [13](items/013-2adf2518820bfda8.md) | `2adf2518820bfda8` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts`:488 | accepted |
| [14](items/014-ca1bdbe55ef9e8bb.md) | `ca1bdbe55ef9e8bb` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts`:50 | accepted |
| [15](items/015-45f155c29afc16fa.md) | `45f155c29afc16fa` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts`:70 | accepted |
| [16](items/016-465ecdf2e887d861.md) | `465ecdf2e887d861` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts`:76 | accepted |
| [17](items/017-320a8501b362bd95.md) | `320a8501b362bd95` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.test.ts`:94 | accepted |
| [18](items/018-8c37556c8c5b2708.md) | `8c37556c8c5b2708` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts`:94 | accepted |
| [19](items/019-32de1ceca4f43275.md) | `32de1ceca4f43275` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts`:107 | accepted |
| [20](items/020-ebe2383a3fe7ea0f.md) | `ebe2383a3fe7ea0f` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts`:111 | accepted |
| [21](items/021-dd202a86707a97f1.md) | `dd202a86707a97f1` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts`:145 | accepted |
| [22](items/022-f77e53e82d0b8cf9.md) | `f77e53e82d0b8cf9` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts`:147 | accepted |
| [23](items/023-1698101a3e8e7fb6.md) | `1698101a3e8e7fb6` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts`:165 | accepted |
| [24](items/024-f87858c1bc621e4e.md) | `f87858c1bc621e4e` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts`:219 | accepted |
| [25](items/025-d5f9925e730e0364.md) | `d5f9925e730e0364` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts`:221 | accepted |
| [26](items/026-5518d85ff8597f69.md) | `5518d85ff8597f69` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts`:234 | accepted |
| [27](items/027-cb787a4ab1557a86.md) | `cb787a4ab1557a86` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts`:267 | accepted |
| [28](items/028-aef1f9ffa59a3385.md) | `aef1f9ffa59a3385` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts`:273 | accepted |
| [29](items/029-b9471b2720025de0.md) | `b9471b2720025de0` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts`:10 | accepted |
| [30](items/030-d5304b406ce060e6.md) | `d5304b406ce060e6` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/restartInZone.ts`:191 | accepted |
| [31](items/031-bbce31a9b6d78601.md) | `bbce31a9b6d78601` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useShellIntegration.test.ts`:651 | accepted |
| [32](items/032-276bcc0af4327cd4.md) | `276bcc0af4327cd4` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useShellIntegration.test.ts`:659 | accepted |
| [33](items/033-610304338b612d81.md) | `610304338b612d81` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useShellIntegration.test.ts`:663 | accepted |
| [34](items/034-f61a15be147e19f7.md) | `f61a15be147e19f7` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useShellIntegration.ts`:457 | accepted |
| [35](items/035-9402d1f942e08100.md) | `9402d1f942e08100` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useStateTransitionEffects.autoRestart.test.ts`:14 | open: no answer |
| [36](items/036-89d8a1c3870fde87.md) | `89d8a1c3870fde87` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useStateTransitionEffects.autoRestart.test.ts`:39 | open: no answer |
| [37](items/037-d5ec195bf35d9b04.md) | `d5ec195bf35d9b04` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useStateTransitionEffects.autoRestart.test.ts`:56 | open: no answer |
| [38](items/038-8e2953531f232ce4.md) | `8e2953531f232ce4` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useStateTransitionEffects.autoRestart.test.ts`:58 | open: no answer |
| [39](items/039-b917ded13e7eb940.md) | `b917ded13e7eb940` | outside | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useStateTransitionEffects.autoRestart.test.ts`:60 | open: no answer |
| [40](items/040-1e93d6e4acc7dc18.md) | `1e93d6e4acc7dc18` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useStateTransitionEffects.ts`:29 | accepted |
| [41](items/041-f2e75eb40f3a13e7.md) | `f2e75eb40f3a13e7` | conflict | `2026-10-01-terminal-restart-chip-spawns-blank-shell-instead-of-resuming` | `src/components/terminal/useStateTransitionEffects.ts`:252 | accepted |
| [42](items/042-9362609edc834345.md) | `9362609edc834345` | conflict | `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated` | `docs/workspace-assumptions.dispositions.toml`:1181 | accepted |
| [43](items/043-a3cbba55a51d8546.md) | `a3cbba55a51d8546` | conflict | `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated` | `docs/workspace-assumptions.md`:19 | accepted |
| [44](items/044-259ffb6573a04fbf.md) | `259ffb6573a04fbf` | conflict | `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated` | `docs/workspace-assumptions.md`:258 | accepted |
