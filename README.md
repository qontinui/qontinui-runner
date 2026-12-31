# Resolution of `qontinui/qontinui-runner`, 592761fd7ee1 on 0ca864357762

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

Released commits: 3. Items to answer: 18. Generated files: {'pnpm-lock.yaml': 'proven'}.
Markers left: 0. Test guard: unknown guard_test_weakening.py is not there, 0 hits (questions, not a verdict).
Checks from qontinui-claude-config `f42835f3397cbf69a2f29875d52ee58801cb93b5`.

| # | Id | Kind | Plan | Place | Answer |
|---|---|---|---|---|---|
| [1](items/001-9eff393d70bd6bda.md) | `9eff393d70bd6bda` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `package.json`:9 | open: no answer |
| [2](items/002-ca6134d4a1cbfb85.md) | `ca6134d4a1cbfb85` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml`:46 | generated |
| [3](items/003-da671f6a6bdd262f.md) | `da671f6a6bdd262f` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml`:51 | generated |
| [4](items/004-d0904dffaf81a466.md) | `d0904dffaf81a466` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml`:55 | generated |
| [5](items/005-8d87af1c7eea17c8.md) | `8d87af1c7eea17c8` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml`:1457 | generated |
| [6](items/006-d75538cf11d677a5.md) | `d75538cf11d677a5` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml`:6776 | generated |
| [7](items/007-bebfd8ee16bb2f6f.md) | `bebfd8ee16bb2f6f` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml`:6778 | generated |
| [8](items/008-f4310863c9369a69.md) | `f4310863c9369a69` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml`:6783 | generated |
| [9](items/009-4716a033331b1bee.md) | `4716a033331b1bee` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml`:6786 | generated |
| [10](items/010-d2bf6e276162fe5c.md) | `d2bf6e276162fe5c` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml`:6797 | generated |
| [11](items/011-b9ef480ba05d5c1f.md) | `b9ef480ba05d5c1f` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src-tauri/src/mcp/ui_bridge/elements.rs`:653 | open: no answer |
| [12](items/012-72b8375ec1181854.md) | `72b8375ec1181854` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src-tauri/src/mcp/ui_bridge/elements.rs`:695 | open: no answer |
| [13](items/013-b639b91601cde2dd.md) | `b639b91601cde2dd` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src-tauri/src/mcp/ui_bridge/elements.rs`:6522 | open: no answer |
| [14](items/014-64c74009ced3a0d0.md) | `64c74009ced3a0d0` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/changeTrackingHandler.test.ts`:532 | open: no answer |
| [15](items/015-02a59501694cbd4c.md) | `02a59501694cbd4c` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/changeTrackingHandler.test.ts`:543 | open: no answer |
| [16](items/016-4c70135eaa03be55.md) | `4c70135eaa03be55` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/changeTrackingHandler.test.ts`:460 | open: no answer |
| [17](items/017-2321bde71c24d03d.md) | `2321bde71c24d03d` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/changeTrackingHandler.ts`:8 | open: no answer |
| [18](items/018-9393631887a320da.md) | `9393631887a320da` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/changeTrackingHandler.ts`:50 | open: no answer |
| [19](items/019-81d206c9ee21b0bf.md) | `81d206c9ee21b0bf` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/changeTrackingHandler.ts`:224 | open: no answer |
| [20](items/020-aa7ffbac7786de8a.md) | `aa7ffbac7786de8a` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/changeTrackingHandler.ts`:277 | open: no answer |
| [21](items/021-1da8d257339b49a7.md) | `1da8d257339b49a7` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/ui-bridge-events/textActionRequests.ts`:52 | open: no answer |
| [22](items/022-8dd346ad2bd617a1.md) | `8dd346ad2bd617a1` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/ui-bridge-events/textActionRequests.ts`:58 | open: no answer |
| [23](items/023-04de31522ea44690.md) | `04de31522ea44690` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/ui-bridge-events/textActionRequests.ts`:131 | open: no answer |
| [24](items/024-956ae2f72485bd92.md) | `956ae2f72485bd92` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/ui-bridge-events/textActionRequests.ts`:157 | open: no answer |
| [25](items/025-30962f9a66aedd45.md) | `30962f9a66aedd45` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/lib/ui-bridge/servedActions.0.46.json`:2 | open: no answer |
| [26](items/026-5efbf4401b398695.md) | `5efbf4401b398695` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/types/browserErrors.ts`:113 | open: no answer |
| [27](items/027-182c8d48011b48a9.md) | `182c8d48011b48a9` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src-tauri/src/commands/new_project_templates/react-ui-bridge/package.json.tmpl`:16 | open: no answer |
