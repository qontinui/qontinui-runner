# Resolution of `qontinui/qontinui-runner`, b823a735a535 on b8b0345924de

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

Released commits: 9. Items to answer: 9. Generated files: none.
Markers left: 0. Test guard: unknown guard_test_weakening.py is not there, 0 hits (questions, not a verdict).
Checks from qontinui-claude-config `unknown`.

| # | Id | Kind | Plan | Place | Answer |
|---|---|---|---|---|---|
| [1](items/001-425d416ed761cb6f.md) | `425d416ed761cb6f` | conflict | `2026-12-26-structured-crash-resume-and-interrupt-race` | `src-tauri/src/session/mod.rs`:126 | open: unfinished answer (landed_needs, lane_needs, test, landed_kept, lane_kept) |
| [2](items/002-a4939770e0cd4332.md) | `a4939770e0cd4332` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery.rs`:69 | open: unfinished answer (landed_needs, lane_needs, test, landed_kept, lane_kept) |
| [3](items/003-4b295ac599d5edf5.md) | `4b295ac599d5edf5` | conflict | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery.rs`:1368 | open: unfinished answer (landed_needs, lane_needs, test, landed_kept, lane_kept) |
| [4](items/004-413d0e921dcec8d5.md) | `413d0e921dcec8d5` | conflict | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery.rs`:1369 | open: unfinished answer (landed_needs, lane_needs, test, landed_kept, lane_kept) |
| [5](items/005-d475cf6192399d33.md) | `d475cf6192399d33` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery/resume_in_place.rs`:62 | open: unfinished answer (landed_needs, lane_needs, test, landed_kept, lane_kept) |
| [6](items/006-d802d517eab5f87d.md) | `d802d517eab5f87d` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery/resume_in_place.rs`:66 | open: unfinished answer (landed_needs, lane_needs, test, landed_kept, lane_kept) |
| [7](items/007-c223c69d652fb84d.md) | `c223c69d652fb84d` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery/resume_in_place.rs`:85 | open: unfinished answer (landed_needs, lane_needs, test, landed_kept, lane_kept) |
| [8](items/008-fa216430c1a31074.md) | `fa216430c1a31074` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery/tests.rs`:1246 | open: unfinished answer (landed_needs, lane_needs, test, landed_kept, lane_kept) |
| [9](items/009-2cd326b00a918a8c.md) | `2cd326b00a918a8c` | outside | `2026-12-26-crash-restart-replay-ordering-gaps` | `src-tauri/src/session/failure_recovery/tests.rs`:1437 | open: unfinished answer (landed_needs, lane_needs, test, landed_kept, lane_kept) |
