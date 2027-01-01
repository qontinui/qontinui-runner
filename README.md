# Resolution of `qontinui/qontinui-runner`, f8409e749f50 on 15ec7e014faf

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

Released commits: 3. Items to answer: 8. Generated files: none.
Markers left: 0. Test guard: unknown guard_test_weakening.py is not there, 0 hits (questions, not a verdict).
Checks from qontinui-claude-config `5b49e475fd5a214d20598b4e48f1061004ed0272`.

| # | Id | Kind | Plan | Place | Answer |
|---|---|---|---|---|---|
| [1](items/001-9aca7d660e8ce080.md) | `9aca7d660e8ce080` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src-tauri/src/commands/new_project_templates/react-ui-bridge/package.json.tmpl`:15 | open: no answer |
| [2](items/002-63e4782b27fb2bf6.md) | `63e4782b27fb2bf6` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `design/kit/package-lock.json`:10 | open: no answer |
| [3](items/003-f18e2a719d19c374.md) | `f18e2a719d19c374` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `design/kit/package-lock.json`:97 | open: no answer |
| [4](items/004-500dac460aab6e2c.md) | `500dac460aab6e2c` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `design/kit/package-lock.json`:111 | open: no answer |
| [5](items/005-55aa583dfec6ca6c.md) | `55aa583dfec6ca6c` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `design/kit/package-lock.json`:150 | open: no answer |
| [6](items/006-d6b643f6c27f9925.md) | `d6b643f6c27f9925` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `design/kit/package-lock.json`:155 | open: no answer |
| [7](items/007-e7617e5365e614e5.md) | `e7617e5365e614e5` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `design/kit/package-lock.json`:158 | open: no answer |
| [8](items/008-ba731645ba84b56a.md) | `ba731645ba84b56a` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `design/kit/package.json`:7 | open: no answer |
