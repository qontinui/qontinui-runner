# Windows test-leg deferral on merge candidates — escape runbook

Policy: served `testing` clause `a-platform-leg-deferral-is-certified-by-its-paired-lanes`
(operator-ruled 2026-12-12, R19) and `finished-criteria` `an-escaped-red-has-a-culprit-and-an-owner`.
Read both fresh; this page carries the procedure, not the authority.
Plan: qontinui-dev-notes
`plans/2026-12-12-runner-merge-candidates-defer-the-windows-legs-that-already-ran-on-the-pull-request.md`.

## The moving parts

| Part | Where | What it does |
|---|---|---|
| `windows-scope` | `ci.yml`, merge-candidate pushes only | Writes one `windows-deferral-manifest` notice: the recorded inputs and `decision` (`run`/`defer`). `scripts/ci/windows_scope.py --replay <manifest.json>` recomputes it. |
| Rules | `scripts/ci/windows-relevance.toml` | What sends a candidate to a full run. Only ever ADD to it without a new PASS. |
| Arm / latch | repo variable `RUNNER_CI_WINDOWS_CANDIDATE_DEFERRAL` | `armed` defers; unset, `shadow` or `latched` runs the leg. |
| Backstop health | inside `windows_scope.py` | Any main push whose `test (windows-latest)` ended in anything but `success` suspends deferral until a LATER main push passes it; a main sha with no verdict past T_max = 24 h suspends too. No write needed. |
| `windows-backstop-check` | `ci.yml`, push to `main` only | Fails with `windows-deferral escape candidate` (or `escape UNKNOWN`) when `test (windows-latest)` is red, `test (ubuntu-22.04)` passed and `Repo invariants (lint-as-test)` (that leg's lint half) did not fail, and a land in the window was deferred (or the window could not be read). |

Version 1 defers only `test (windows-latest)`. `Clippy (windows)` and `Holder crates (windows-latest)`
run on every candidate, so a red in either is never an escape of this lever.

## When `windows-backstop-check` fails

1. **Classify (infrastructure or not).** A failure is infrastructure only when its own log shows a lost
   runner, a setup or fetch step, an offline pool, or a cancellation the job did not cause by its own
   time bound; or a re-run of the same sha passes the leg. On a main push a time bound or out-of-memory
   failure is infrastructure ONLY when a re-run of that same sha passes. An unread or unclassifiable
   failure counts. Re-run the failed job once on the same sha. A green re-run → not an escape; post a
   coord finding saying so and stop.
2. **Culprit certificate.** Search the window's lands (the annotation names them), deferred lands first,
   then a batch's members. Probe a land by `workflow_dispatch` of `ci.yml` on a branch at that sha (a
   dispatch never defers). A pass is conclusive; confirm a fail with 3 runs (same test, same signature,
   same environment). Never revert a batch as a unit.
3. **Replay.** Save the culprit candidate's manifest JSON and run
   `python3 -I scripts/ci/windows_scope.py --replay <file>`. The leg must have been deferred there. If it
   ran there and passed, record an environment-parity or determinism violation instead — not an escape.
4. **Revert first.** When the culprit is attributable and its revert applies cleanly, the red-main fixer
   reverts it and asks coord for the expedited land (`expedited-land-request`). Do not fix forward. The
   culprit's author re-lands a corrected change.
5. **Latch.** On a confirmed escape — or an `escape UNKNOWN` that is not classified within the session —
   `gh variable set RUNNER_CI_WINDOWS_CANDIDATE_DEFERRAL --body latched -R qontinui/qontinui-runner`, read
   it back with `gh variable get`, and send `coord_notify_sensitive_action` with the revert handle
   (`--body armed`). Post a coord finding.
6. **Owners.** The culprit's author owns the product fix through coord's red-main route. The plan's work
   unit owns the miss: root-cause it to a named channel (a path the rules missed, a callee interaction, a
   Windows-only test of shared code) as a coord finding.
7. **Re-arming.** Only when all three hold: the escape is attributed; it is EXPLAINED (root-caused to a
   named channel and corrected by a fix or by a nested rule that would have sent the culprit to a full
   run, recorded in a finding — an ignore, deletion or platform gate on the failing test explains it only
   with an independent fresh-context review agreeing the test, not the product, was wrong); and the
   monitoring read, with the escape counted, keeps the one-sided 95 % Clopper-Pearson upper bound at or
   under r̄ = 0.01. An UNEXPLAINED escape keeps the latch until a fresh plan on fresh shas reads PASS.
8. **Finished** when the clause's (a)–(d) hold: attributed, owned, explained, and the latch state recorded.

T_max for the runner's Windows backstop is 24 h (`production-and-cost`
`spawns-outrank-ci-and-builds-backstop-class`).

## Kill switch

`gh variable set RUNNER_CI_WINDOWS_CANDIDATE_DEFERRAL --body shadow -R qontinui/qontinui-runner`. Every
candidate then runs the leg; `windows-scope` keeps logging `would_defer`.
