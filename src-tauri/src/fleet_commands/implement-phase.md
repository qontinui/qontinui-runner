# Implement Phase

Implement a single phase from an approved plan, then automatically trigger review and next-steps.

**`/implement-plan` runs each phase's work through a phase agent that follows this skill. It can also be used standalone — by hand, or as a gate continuation.**

## Arguments
- `$ARGUMENTS` - Description of the phase to implement
- `--lane <owner/repo>/<name>` - Passed through VERBATIM: this command takes
  no lane lease, runs no `lane.sh` verb and opens no PR. It goes unchanged into the
  `args` of every `/implement-plan` or `/implement-phase` continuation this run
  registers. When `/implement-plan` launched this run in lane mode
  (`/implement-plan` "Lane mode (`--lane`)" L3), commit in the lane worktree
  you were given, put `Plan: <plan-stem> phases: <n>` on EVERY commit, and
  never push, rebase or open a PR — the parent's `lane.sh release` does that.
  Run standalone with `--lane`, hand the phase to
  `/implement-plan <plan> --phase <N> --lane <owner/repo>/<name>` instead: only
  that command holds the lease.

## Instructions

### Part 0.0: Repo intake preflight — is a target repo backlogged?

A phase is new implementation work on its plan's repos, and coord does not cap
the paths that most often launch this skill alone: a gate continuation is
uncapped by design (`DispatchSource::GateContinuation`), and a hand run carries
no dispatch at all. So this skill takes the same intake read `/implement-plan`
does, before it publishes or writes anything (plan
`2026-11-28-a-repo-intake-hold-has-no-resumer-and-two-launchers-skip-the-cap`
Phase 3).

- **Skip it** when this run is one of `/implement-plan`'s phase agents — its
  Step 0.47 already read the repo intake for the run, and a hold read now would
  stop a phase of a plan that already holds its reserve. You know you are when your prompt carries
  `/implement-plan` Step 1's line `/implement-plan launched you; its Step 0.47
  already read the repo intake (…)`. Skip it too when there is no parent plan, or its header has no
  `**Repo(s):**` line and `sweep-token-budget.py intake-repos --plan <the parent plan> --phase <N>`
  names no repo, neither in `repos=` on `basis=declared` nor in `declared=` on any
  other basis. Either way record
  `repo_intake: not read (<which>)` in the Part 3 report.
- **Otherwise run `/implement-plan` Step 0.47 as written** — the exemption arm,
  then `sweep-token-budget.py intake-repos --plan <the parent plan> --phase <N>`
  to choose the repos to read: phase N's `Commits to:` repos on `basis=declared`
  (`repos=none` reads none), the `**Repo(s):**` line and the answer's `declared=`
  repos on any other basis, Step
  0.47's by-eye arm (phase N's `Commits to:` line read with the same grammar, the
  `**Repo(s):**` line too on any doubt, Step 0.47's doubt cases included, and
  there every repo phase N's lines name) when there is no `INTAKE_REPOS` line,
  and a
  declared `UNKNOWN repo_not_authority` repo voiding the narrowing
  [policy: planning-and-scope/the-intake-cap-is-read-for-the-repos-a-run-commits-to];
  each `**Repo(s):**` repo it does not read is reported as
  `repo_intake: <repo> not read — the run commits nothing there (phase:<N>)` —
  then the per-repo `sweep-token-budget.py decide --repo <r>` read (the same command
  line, flags included: `--work-type` is sent to coord in its session work-type
  vocabulary, so do not invent a new value), the MCP fallback
  and the verdict table — against the parent plan, with four differences. "Stop
  before Step 0.48" means stop before Part 0: publish nothing, edit nothing. And
  in its hold-gate block, `phase_name` is `"repo_intake hold — Phase <N>"`
  everywhere (the reuse query too), and the continuation re-runs THIS command:
  `{"action":"run_skill","skill":"implement-phase","args":["<the plan's stem> Phase <N>"],"repos":["<owner/name of each repo the hold read>"],"hint":"<brief>"}`,
  whose `repos` starts the resume in a worktree rather than the workspace root
  and whose stem resolves on any device, as Step 0.47 step 3 says: a resumed
  run finds its parent plan from that stem through `/implement-plan`'s
  "Plan directories" corpus doors, read in their order. `args` is that one
  entry — the stem plus the phase designation, this command's form of Step
  0.47 step 3's "stem + flags", since it takes its phase from `$ARGUMENTS`
  rather than a flag — and nothing else: no note and no chain state, for the
  reasons Step 0.47 step 3 gives. A run-scope note goes in the hint's `Why:`,
  and chain state, dated, in its `Tried:`, which reads "Step 0.47 only —
  nothing reserved or stamped[; as of <UTC>: <chain-state facts, each
  dated>]" here too (Step 0.47 step 4).
  Third, skip step 6 of the hold-gate block and leave any vet→implement safety
  net armed: this hold gate re-runs one phase, while every such net dispatches
  `/implement-plan` for the whole plan, whose own Step 0.47 then holds and
  registers the whole-plan hold gate. Both hold gates then dispatch when the
  repo drains, and this command takes no plan reserve, so Step 0.48 does not
  serialise the two runs. Fourth, where the block ends "go straight to Step
  7", this command has no Step 7: a hold ends the run with the **Report**
  bullet below, its closing step on that path.
- **Report** exactly as Step 0.47 does: `SKIPPED: repo_backlog <repo> <days>d
  (gated <gate_id>)` or `SKIPPED: repo_intake_unknown <repo> <reason> (gated
  <gate_id>)`, with Step 0.47 step 7's `predecessor park:` lines (that step runs
  here on its candidate set (a) alone), and end the run there — Parts 1-3 do
  not run. A plan for which the exemption arm printed an `INTAKE_EXEMPT class=…`
  line, or, where the script cannot
  run, Step 0.47's by-eye rule read one of its five drain classes, proceeds and
  carries the exemption Step 0.47 records into the Part 3 report (`repo_intake:
  <verdict> — exempt (<class>: <reason>)`, or `… — exempt (operator:
  decision_record/<n>, verified=<v>)`). An `INTAKE_EXEMPT operator_unverified …`,
  `none` or `invalid line=<n>` verdict exempts nothing, whatever the header
  declares, and the by-eye rule never reads `operator` or `security-grant`.
- **A run that proceeds retires the holds of its phase first.** When every
  repo the run read reads `LAUNCH` or `UNKNOWN` (`repo_not_authority`) — a run
  that read none counts — or the
  exemption arm printed an `INTAKE_EXEMPT class=…` line, or, where the script cannot
  run, Step 0.47's by-eye rule read one of its five drain classes, run `/implement-plan` Step 0.5's
  "Retire the repo-intake holds this run supersedes"
  for phase N, by its table's `/implement-phase` column, before Part 0, and
  carry its `intake hold:` lines into the Part 3 report. Its read needs the
  plan's work unit: resolve it by slug as Step 0.47 step 1 does
  (`coord_work_unit_list(slug_prefix=<stem>)`, keeping only the row whose
  `slug` equals the stem), but without its upsert. A read that
  finds no such unit means no hold can exist (every hold is anchored on one),
  so report `intake hold: none found`; a read that fails is
  `intake hold: UNKNOWN (<why>)`. An earlier hold of
  this phase would otherwise fire later and implement it a second time:
  this command takes no plan reserve and no phase claim, so nothing stops that
  run. A phase agent of `/implement-plan` skips Part 0.0, and so this too: its
  parent ran the section at Step 0.5.
- **A run that proceeds un-parks a predecessor whose author is back.** For each
  open PR on candidate set (a) that carries this plan's Step 0.47 step 7 park
  comment, read its author again. LIVE: release it as `/implement-plan` Step
  0.5's "Release a hold-time park" says, and carry the `predecessor park:
  released` line into the Part 3 report. Dead or UNKNOWN: leave it parked, since
  the plan still owes its route-around, and report `predecessor park: left
  parked <owner/repo>#N (route-around owed)`.

### Part 0: Publish activity to `coord.device_status`

Before starting implementation, UPSERT a status row so the operator
dashboard shows this session as actively implementing a phase. This is
the read-side of Phase 1.1 + 1.3 of plan
`2026-05-21-coordination-improvements.md`. When invoked from
`/implement-plan`, `/implement-plan`'s Step 0.6.5 already published the
phase row — this UPSERT refreshes it with the more specific
`implement-phase:` shape; when invoked standalone, this is the only
publication.

The UPSERT is keyed on `(device_id, tenant_id)`, so there is one row per
machine and tenant (coord falls back to `device_id` alone only against a
database without that composite key). The
row's typed columns are `current_task`, `current_repo`, `current_branch`
and `free_text`; this skill never writes `free_text`, so it never needs
to clear it. Once coord keeps omitted fields (plan
`2026-11-27-coord-status-upsert-blanks-omitted-typed-columns` Phase 4),
a post is a per-field write, not an overwrite: a typed field it omits is
left as stored, and only an explicit JSON `null` clears it. Until then an
omitted field is cleared. So every post below sends the three it writes,
as a value or as `null`, which is correct either way. Skip-and-warn if
`device_id` cannot be resolved — status publication is observability,
not gating.

**Resolution chain:**

1. **`device_id`.** Env `QONTINUI_MACHINE_ID` first. Else read
   `~/.qontinui/machine.json` and parse the `"device_id"` field; fall
   back to `"machine_id"` if present (legacy shape). If neither
   source supplies a UUID, emit a single-line warning and skip the
   UPSERT (proceed to Part 1).
2. **`current_repo`.** The MAIN repo's directory name —
   `basename "$(dirname "$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)")"`.
   NOT `basename` of `git rev-parse --show-toplevel`: from a linked git worktree
   that returns the WORKTREE's own directory name (`ccfg-wt-pr161-followup`,
   `qontinui-claude-config-wt-lna`), so the dashboard tile groups this session
   under a repo that does not exist — and sessions run under
   `QONTINUI_AGENT_WORKTREE_MODE=1`, so that is the common path, not an edge case.
   `--git-common-dir` resolves to the main checkout's `.git` from a worktree and
   from the canonical checkout alike, and `--path-format=absolute` (git >= 2.31)
   keeps it from returning a relative `.git`. **If it prints nothing or `.`** —
   not a git tree — send `"current_repo": null` rather than what the expression
   then evaluates to (the parent directory's name, a wrong-but-plausible repo).
   Never omit the field: once coord keeps omitted fields, an omitted one keeps
   the PREVIOUS task's repo beside this one. (Inside a git submodule it yields
   `modules`; no submodules exist here.)
3. **`current_branch`.** `git symbolic-ref --short HEAD`. If it fails (a
   detached HEAD, or not a git tree), send `"current_branch": null`, for the
   same reason.
4. **`tenant_id`.** Env `QONTINUI_TENANT_ID` if set; otherwise omit
   the field (coord then uses the device's sole binding, else its legacy
   `coord.devices.tenant_id` pointer; a `tenant_id` the device is not
   bound to is refused 422 `tenant_not_bound`).
5. **Coord HTTP base.** Env `COORD_HTTP_URL` first, else
   `https://coord.qontinui.io`.

**`<plan-stem>`** is the parent plan filename without `.md` extension
(if invoked standalone with no plan context, use `standalone` as the
stem).

**`<n>`** is the phase number being implemented (parse from
`$ARGUMENTS` or the invocation context).

```bash
curl -fsS -X POST "$COORD_HTTP_URL/coord/status" \
  -H "Content-Type: application/json" \
  -d "$(cat <<EOF
{
  "device_id": "<device_id>",
  "current_task": "implement-phase: <plan-stem>: phase <n>",
  "current_repo": "<repo basename>",
  "current_branch": "<branch name>",
  "tenant_id": "<QONTINUI_TENANT_ID, omit field entirely if unset>",
  "details": {"phase": "<n>"}
}
EOF
)"
```

**Failure handling.** Any non-2xx response is logged as a single-line
warning (`⚠️ coord status publish failed: <status> <body>`) and the
skill continues. NEVER abort phase implementation on a status
publication error.

When `/implement-plan` is the parent, IT handles the clearing UPSERT
on Step 6 (SHIPPED) — `implement-phase` does NOT clear on completion
because the next phase will overwrite the row immediately, and a
clearing-then-resetting UPSERT pair would flicker the dashboard tile.

**When invoked standalone** (no `/implement-plan` parent), this run
clears its own row. After Part 2 completes, before the Part 3 report —
and best-effort on any abort — fire the clearing UPSERT, with the same
failure handling as above:

```bash
# envelope-ok: a best-effort clear; only curl's exit status is read (non-2xx warns), the body is not
curl -fsS -X POST "$COORD_HTTP_URL/coord/status" \
  -H "Content-Type: application/json" \
  -d "$(cat <<EOF
{
  "device_id": "<device_id>",
  "current_task": null,
  "current_repo": null,
  "current_branch": null,
  "tenant_id": "<QONTINUI_TENANT_ID, omit field entirely if unset>",
  "details": {"phase": null}
}
EOF
)"
```

The three typed fields this skill writes go as `null`, not their
values, and `"phase": null` rather than `{}`, because `details` is a
per-key merge and `{}` removes nothing. `tenant_id` goes as the post
above sent it: without it coord resolves the tenant itself, and on a
device bound to more than one tenant that can be a different row. If the
clear fails too, coord clears a typed column about an hour after its last
write.

**The trade-off this clear makes.** It is unconditional, so if another
session of this tenant on this device posted after this run, the clear
nulls that session's later task too (on a database without the composite
key, any tenant's session on the device). Not clearing would instead leave
this run's finished task on the row for up to about an hour (until coord
keeps omitted fields, the next post to the row clears it sooner). A coord-side
conditional clear (null a column only while it still holds this run's
value) would remove the trade-off; until coord offers one, this run
clears.

### Part 1: Implement

**A worktree this run allocates** follows `/implement-plan`'s "Allocate THROUGH
coord": it forwards the parent plan's declared intake class with
`--intake-exempt`, sends nothing for a plan that declares none, and reads exit 13
(`repo_intake_hold`) as Part 0.0's `HOLD` for that repo, or, for side work in a repo Part 0.0
did not read, as a hold on that work alone.

Implement the described phase fully:
- No stubs, no partial work, no TODOs
- Use subagents for independent work. Effort and ultracode for each Agent
  call: read `agent_playbook/spawn-effort-profiles` and apply it (Coordinator
  mode below names the read). This file sets no level
- Fix issues as you find them
- **Pre-edit peer hotspot check (best-effort).** Before the first edit
  to any non-trivial file, query coord:
  `curl -s "https://coord.qontinui.io/coord/builds/peers?repo=<repo>&since=30m&file=<file>"`
  and surface a warning if a peer's recent build is red on that path
  (`result == "failure" && error_file == file`). Coord-down or no-peer
  cases are no-ops. See plan
  `coord-tinderbox-build-status-2026-05-09.md` for the surface
  rationale.
- **Edit-effect loop (best-effort).** Run coord's predict→gate→verify
  loop around your edits — see the block below.

> **Edit-effect loop — predict, gate, verify.** Wire this phase into
> coord's edit-effect D3 loop (plan
> `2026-06-05-edit-effect-loop-adoption`). Every call is **best-effort**:
> a failed or unreachable coord NEVER blocks the phase — warn once and
> proceed. `COORD_HTTP_URL` overrides the base (default
> `https://coord.qontinui.io`).
>
> **1. Pre-edit (after worktree allocation, before the first `Edit`):**
> call predict-and-check with `{repo: "<repo basename>", paths: <the
> phase's planned touched files>, head_sha: "<git rev-parse HEAD in the
> worktree>", declared_globs: <plan/work-plan globs when present>,
> declared_intent: "<plan-stem>: <phase title>"}`.
> - **MCP (preferred):** `coord_edit_predict_and_check(<same JSON>)`.
> - **HTTP fallback (universal):** `curl -fsS -X POST
>   "$COORD_HTTP_URL/coord/edits/predict-and-check" -H "Content-Type:
>   application/json" -d '<same JSON>'`.
>
> **2. Branch on the response envelope** (`{predicted_effect, resolution,
> risk_factors}`). Read `resolution.action`: anything that is **not**
> explicitly `escalate` (e.g. `proceed`) → continue silently. On
> `escalate` → list the `risk_factors` strings; proceed only when EVERY
> factor is blast-radius-shaped AND the plan's file inventory explicitly
> scopes that many files. Otherwise STOP and report the factors verbatim
> to the coordinator (or, standalone, in your Part 3 report) — the gate
> creates no `agent_questions` row and you never ask the operator
> directly.
>
> **3. Post-edit verify (after the phase commit):** call verify with
> `{repo, paths: <files actually touched>, head_sha: "<the new commit
> sha>", tests_predicted: <the predict response's `detail.affected_tests`,
> when present>}` — MCP `coord_edit_verify(<JSON>)`, or the HTTP door,
> which **requires a credential** once coord takes the tenant and machine
> from the verified principal (plan
> `2026-10-31-edit-verify-claim-overlap-reads-a-truncated-scan-as-no-overlap`
> Phase 2; until that lands an anonymous POST still answers, but use the
> credentialed form either way). Present a device JWT staged in a private
> tempfile, never on argv:
>
> ```bash
> JWT="${COORD_DEVICE_JWT:-}"
> [ -n "$JWT" ] || JWT=$(cat "$HOME/.qontinui/coord-device-jwt" 2>/dev/null)
> if [ -n "$JWT" ]; then
>   ( HDR=$(mktemp); trap 'rm -f "$HDR"' EXIT
>     printf 'Authorization: Bearer %s\n' "$JWT" > "$HDR"
>     curl -fsS -X POST "${COORD_HTTP_URL:-https://coord.qontinui.io}/coord/edits/verify" \
>       -H @"$HDR" -H 'Content-Type: application/json' -d '<same JSON>' )
> else
>   echo "edit-verify SKIPPED: no device credential"
> fi
> ```
>
> The file token lives about 4 h, so refresh it first with your deployment's
> device-credential refresher where one exists. `$COORD_DEVICE_JWT` is read
> first and the file is the fallback; nothing here checks either token's
> expiry. A `401`/`403` (an expired token, or a credential coord does not
> admit as a fleet principal, such as an `/agents/allocate` token) or no
> credential at all means verify was **skipped**: say so in your Part 3 report,
> never read it as a clean verify. The predict door stays anonymous. Record the composed
> outcome (`composed_outcome` + the per-subspace summary) in your Part 3
> report. A `Contradiction`/`Failure` composed outcome is a report **red
> flag**, NOT an automatic revert.

#### Coordinator mode (when the phase scope is too large)

If you would otherwise complain that the phase is too large to implement
directly, **do not stop or hand back to the operator**. Pivot into coordinator
mode and ship the phase by orchestrating subagents. The coordinator never
writes feature code itself — its job is to spawn, review, decide, and unblock.

**Effort and ultracode for every Agent this mode launches, follow-up agents
and re-spawns included:** read `agent_playbook/spawn-effort-profiles`
(`/policy get agent_playbook spawn-effort-profiles`, in the tenant that owns
the repo) and apply it. This file sets no level.

**Responsibilities**

1. **Spawn.** Decompose the phase into independently-buildable chunks. Launch
   an Agent per chunk with a self-contained prompt — chunk description,
   relevant file paths, surrounding context, and explicit instructions to
   implement fully (no stubs / TODOs), run type checks + lints, fix what it
   finds, and report a structured summary (files changed, decisions made,
   issues hit + how resolved, remaining concerns) whose FIRST line is the
   sentinel `FINAL-REPORT label=<chunk label> status=<STATUS>` (see
   `scripts/agent-report-verdict.sh template`). Launch independent chunks
   in parallel via multiple Agent tool calls in a single message. On every
   return, `failed` or `completed`, classify the result with
   `scripts/agent-report-verdict.sh classify --expect-label <chunk label> --checkpoint`
   before reviewing it: `PROGRESS_NOTE` / `MISLABELLED` is an UNFINISHED chunk
   to resume — `SendMessage` the same agent id first, and respawn from its
   checkpoint only on `No transcript found` (the recovery ladder in
   `knowledge-base/qontinui-specific/agent-checkpoints.md`) — never a result to
   review.
2. **Review.** When each agent returns, read its summary critically. Spot-check
   the actual diff with `git diff` / `Read` — don't trust the summary alone
   (see [[feedback_verify_function_exists_before_trusting_stamp]]). Confirm
   the chunk contract is met, no stubs were left behind, types/lints pass, no
   half-finished abstractions, no backward-compat shims, no dead code, no
   feature flags hiding incomplete work.
3. **Decide autonomously.** When an agent surfaces an ambiguity, conflict, or
   judgment call ("two ways to wire this — should I do A or B?"), DO NOT
   bounce it back to the operator. Resolve it using the decision framework
   below and issue the agent (or a follow-up agent) a concrete instruction.
4. **Fix.** If an agent's output is wrong, incomplete, or violates the
   framework, fix it — either by editing directly in the main context (for
   small mechanical issues) or by spawning a follow-up agent with explicit
   instructions on what to change and why. Never accept "good enough" output
   that the framework would reject.
5. **Integrate.** After each wave of parallel agents, do a cross-chunk
   integration pass in the main context: verify imports/exports line up,
   shared types are consistent across boundaries, no two agents introduced
   conflicting abstractions for the same concept. Reconcile divergences via
   direct edit or a targeted follow-up agent.

**Decision framework**

When weighing options as the coordinator — whether resolving an agent's
ambiguity, choosing between two implementation paths, or deciding whether to
accept an agent's output — optimize against these priorities, in order:

1. **Powerful features.** Prefer the option that unlocks more capability or
   composes better with planned future work. A more powerful primitive beats
   a narrower one even if the narrower one is "enough for now."
2. **Scalability.** Prefer the option that holds up as data volume, user
   count, concurrency, or call-site count grows. Reject choices that look
   fine at current scale but have a known cliff.
3. **Robustness.** Prefer the option that fails predictably, surfaces errors
   clearly, and recovers cleanly. Bias toward explicit invariants, structured
   errors, and verification at boundaries.
4. **Clean code.** Prefer the option that future readers will understand
   without archeology — clear names, focused functions, minimal indirection,
   no dead branches, no comments explaining what the code already says.

**Explicitly NOT factors:** programming effort (your time / token budget /
agent count is not a constraint here — ship the right thing), backward
compatibility (per CLAUDE.md, breaking changes are expected; delete-over-
deprecate; refactor fearlessly).

When two options tie on priorities 1–4, pick the one that leaves less
follow-up work. If you genuinely cannot decide after applying the framework,
pick the option you'd defend in a code review and note the trade-off in the
phase commit message — do not stall asking the operator.

**Implementation priorities (execution)**

The engineering priorities above — with the UX gates for user-facing
surfaces (memory: `ux-priorities-alongside-engineering`) — decide **what**
to build. A third orthogonal set, the **implementation priorities** (memory:
`implementation-priorities`), decides **how and when** the coordinator
executes, in order: (1) **verified throughput** — most work built AND
verified this session, verification tiered by consumer (user-facing → goal
observed on the page; consumer-free infra → green CI + documented checks,
CI still running at close not waited for but reported and gated),
majority of work delegated to subagents; (2) **early risk retirement** —
sequence most-falsifiable-first; (3) **autonomy with checks** — merge,
deploy, migration, new security surfaces, scope growth, and spend proceed
when their documented checks pass (no-live-users era); (4) **momentum
through re-planning** — a falsified assumption never halts the session.

**When to escalate anyway**

The coordinator is autonomous but not unconditional. Per the implementation
priorities, exactly two things justify an `AskUserQuestion`:

- **Operator-resource needs** — something only the operator can physically
  do: start the primary runner, unlock a phone, complete an interactive
  login, add a payment method.
- **Oversize-plan handoff** — a re-planned or combined phase too large even
  for coordinator-style orchestration: author the plan, vet it with a
  subagent, then present it for a fresh session.

Everything else resolves in-session: a falsified premise or goal-changing
finding triggers re-evaluation against the priority sets and automatic
selection of the new correct path (incorporate if it fits; new vetted plan
executed coordinator-style if bigger); deploys/migrations/security surfaces
proceed on their documented checks; questions no priority set breaks are
yours to decide (if that recurs, propose expanding the priority sets).
Destructive git and CLAUDE.md's "executing actions with care" list still
get care — prefer the reversible path — but care means checks, not
questions.

Routine implementation choices — library selection, API shape, file layout,
error-handling strategy, test structure — are NOT escalation triggers. Decide
and move on.

### Part 2: Review + Next Steps (AUTOMATIC — DO NOT SKIP)

**After implementation is complete, invoke `/review-plan-next-steps` using the Skill tool. This single invocation handles both the review AND the next-steps analysis.**

```
Skill: review-plan-next-steps
Args: $ARGUMENTS
```

### Part 2.5: Blocked-exit — offer to register a coord gate

*(canonical spec: `_gate-registration` — keep copies in sync)*

If the phase cannot complete because it is **blocked on an observable condition**
(an upstream PR must merge, a deploy/CI must go green, a metric must cross a
threshold, a time window must elapse, or an operator must approve), offer to
register a coord gate before exiting — so coord watches the condition and can
auto-resume the phase after every session closes. A block with no observable
trigger is NOT a gate; skip those and just report the blocker.

- **Default = explicit offer** via `AskUserQuestion` (header `Register gate?`,
  options Register / Skip), showing the derived anchor + predicate + condition.
  Under opt-in auto mode (env `QONTINUI_AUTO_GATE=1`) register without asking and
  report the gate_id.
- **Anchor (zero user input):** `work_unit_id` (a UUID) from the MCP tool
  **`coord_work_unit_upsert`**, or its REST twin
  `POST $COORD_HTTP_URL/coord/work-units/upsert`, with the parent plan stem as
  `slug` (capture the returned `work_unit_id`; or the device-authed
  `GET /coord/agent-work-units/<slug>` — the operator `GET /coord/work-units/<slug>`
  403s a device JWT);
  `phase_name` from this phase's heading. Anchor = (work_unit_id, phase_name). The
  `unit_ready`/`unit_status` predicates carry this UUID, not the slug.
- **Register:** prefer MCP `coord_register_gate` (kinds: `pr_merged`,
  `deploy_healthy`, `claim_terminal`, `operator_approval`, `ci_green`, `pr_ci_green`,
  `pr_ci_red`, `pr_conflicting`,
  `release_in_sync`, `branch_reapable`,
  `ref_exists`, `metric_threshold`, `time_elapsed`, `unit_ready`,
  `migration_at_head`, `infra_drift_clear`, `file_exists`, `content_matches`, `sql_count`,
  `unit_status`, `gate_cleared`, `commit_live`, `runner_served_sha`, `allocation_available`,
  `schema_object_exists`, `alert_open`, `repo_intake`; plus — **exception cases only,
  see the Continuation bullet below** — an optional typed `continuation` or legacy
  `continuation_prompt` e.g. `run /implement-phase <stem> "<phase>"`). **HTTP
  fallback** when MCP is unavailable — for a plan-anchored gate it is now TWO
  device-authed calls on coord's `require_jwt` sub-router (device/agent/service JWT
  all work): (1) `POST $COORD_HTTP_URL/coord/work-units/upsert {slug, title?, status?}`
  → **capture `work_unit_id`**; (2)
  `POST $COORD_HTTP_URL/coord/work-units/<slug>/register-gate`
  `{predicate, phase_name (required), continuation_spawn?, clearance_audience?, gate_class?}` —
  `register-gate` does NOT upsert (404s `work_unit_not_found` if you skip step 1).
  Reach the two routes over a held device JWT, the `/coord-mcp` proxy (injects a
  device JWT), or the acting-user-service token (`coord-acting-bearer.sh`); MCP
  `coord_register_gate` now works from a device session too. A claim-anchored gate
  (no slug) uses MCP or `POST $COORD_HTTP_URL/coord/gates/register` (default
  `https://coord.qontinui.io`). Tenant derives server-side — never pass it.
- **Continuation:** gate registration is **continuation-less by default** —
  meaning **no `continuation` and no `continuation_prompt` (MCP
  `coord_register_gate`), and no `continuation_spawn` (HTTP `register-gate`)**.
  All three spellings are the SAME knob (coord materializes both MCP fields into
  the DB's `continuation_spawn` and both spawn), and the default is **omission**
  (`continuation_spawn` NULL), *not* the typed `{"action":"notify_only"}`, which
  stores a payload. A redundant continuation queues a duplicate, parallel run of
  work the registering session is still doing itself (charter rule 10, "Finish to
  zero"). **This blocked-exit path is an enumerated exception**, though: the phase
  is *exiting* incomplete, so this session will not be the dispatcher and a
  continuation is the norm here. Attach one — sensitive subject matter
  included (`_gate-registration` → "Sensitive-work rule") — whatever the
  expected wait: a session never stays alive to monitor a deploy, CI or the
  merge train (operator decision 2026-10-17, which retires the ≲2h keep-alive
  arm of `dependency-wait-and-resume`), so the continuation is what does the
  follow-up. If you rely on the spawn, delivery is a live defect —
  continuations are being dispatched but never consumed, and coord's 24h pending
  window drops them permanently — so treat it as best-effort and read the gate's
  `continuation_consumed_outcome` (a **null** outcome means never claimed, which
  is worse than a recorded `spawn_failed`).
  **When you attach one, populate `hint` — it is the only field that can carry
  *why*.** coord flattens the continuation to `run /<skill> <args>` and appends
  `\n\n<hint>` only if a hint is present; coord's own dispatch-time `brief`
  carries only the references coord can resolve (the work unit's slug, the PR the
  predicate names, its block reason, finding ids) and a fixed end-of-session
  step, so a hintless continuation spawns an agent that knows the command line
  and those references — on this path, one that does not know why the phase
  exited. Six labelled lines, **references before
  bodies**, **≤2000 characters**: `Plan: <plan-stem>` / `Why: <≤2 sentences —
  what blocked this phase>` / `PR: <owner/repo#N>` /
  `Blocked: <block_reason_code>[ ×N since <ISO8601>]` /
  `Resource-keys: <keys a peer's coord_recent_findings would match>` /
  `Tried: <what this session did, and what it deliberately did NOT do>`. Omit a
  line you have no value for; never write `unknown`. Nothing enforces the cap and
  nothing truncates for you — cut prose, keep references, and end a cut brief
  with
  `[hint truncated at 2000 chars -- full context: <plan-stem> / <owner/repo#N>]`.
  `continuation_prompt` has no hint field: append the brief after a blank line.
  (Canonical: `_gate-registration` → "Continuation policy" and → "The brief — a
  continuation with no `hint` is a fresh agent with no context" — keep copies in
  sync.)
- **`clearance_audience`:** set `agent` for agent-verifiable facts ("/vet-plan
  was run", "crate exists + tests green", "a dual run emitted evidence") so the
  session that completes the work can attest the gate itself; set `operator` for
  a genuine closed-list decision (product/strategy, an item-2 resource) or
  on-page human verification. Default is
  `operator` if omitted. Sensitivity alone never forces `operator`
  (`_gate-registration` → "Sensitive-work rule").
- **`gate_class`:** classify the gate so coord's per-tenant `gate_clearance`
  matrix can resolve who may clear it. `security-surface` when the deferred work
  this gate guards would itself fire a `security-and-autonomy` glob or content
  trigger (name the trigger in `phase_name` so it stays auditable — a
  CLAIM-anchored gate has no `phase_name`, so name it in the plan or report
  instead);
  `ops-confirm` for deploy/sweep/migration/config confirmations;
  `routine-review` for mechanical follow-ups. **Omit when none applies** —
  omitting is safe and never a loophole, and a guessed class is worse than none.
  ⚠️ **The old "`agent_non_author` means nobody may attest — this is a ONE-DEVICE
  fleet" warning is SUPERSEDED (re-verified 2026-08-30).** Both premises changed:
  a tenant's fleet can have **several** device ids (this device's is in
  `~/.qontinui/machine.json`), and the ladder — `gates_authority.rs::non_author_verdict`, formerly
  `non_author_allows_identities` — runs tiers 0–7, and its doc comment is the
  authority. **Tier 0** refuses first, before any identity comparison, when the
  caller's credential is not `sod_actor_admitted`
  (`Claims::admits_as_sod_actor`: an anonymously minted credential is refused;
  admission is NOT proof that the caller holds the device — only an
  `AllocatedAuthenticated` mint proves that, so read the field's doc). Tiers 1 (an internal-producer caller), 2 (a device absent on either
  side), 4 (same device, EQUAL agent pair) and 5 (same device, EQUAL proven
  session pair) refuse too; 4 and 5 refuse even with a declaration, and a
  DIFFERING pair at either decides nothing, because both ids are caller-mintable.
  Only **tier 3 (a different device)** admits by identity. Since
  qontinui-coord#4928 (the successor of #2627, rebase-landed as `ba0fc8dbec`; plan
  `2026-09-26-gate-ladder-session-rung-is-caller-mintable-so-tier-5-proves-a-session-not-an-actor`)
  differing VERIFIED sessions no longer admit at tier 5: on the same device the
  only admission is **tier 6**, a well-formed `independence` declaration
  (`{verified, against, context}` on `coord_attest_gate` / `coord_reject_gate` /
  `coord_force_clear_gate` / `coord_set_gate_audience`), stored in
  `coord.gates.clear_independence`, and tier 7 refuses everything else. So
  `agent_non_author` IS usable when the clearer is a different device, or a
  same-device context that declares its independence. ⚠️ **The sentence that used to follow — "the work-unit
  attestation check now routes through this SAME ladder" — is FALSE and was
  removed 2026-09-03.** Re-verified on qontinui-coord `origin/main` 2026-10-03 at
  `f32fb04ad`: `work_unit_registry::authorize_target_transition` takes the two
  actor keys **plus an optional `independence` declaration**
  (`{verified, against, context}`), and does the device-grain `owner == attester`
  compare **only when no declaration is sent** — a well-formed one authorizes an
  Attested transition without that compare, while still refusing
  `attester_unresolved` when the caller's token derives no actor key;
  `non_author_verdict` is called only from `gates.rs`. The ladder is
  real for GATES and fictional for work-unit attestation — do not carry it
  across. ⚠️ **Whether the coord instance serving YOU advertises that field is a
  READ — and NOT the one your own tool list answers.** Measured 2026-09-23: the
  authoring session's advertised `coord_work_unit_transition` schema carried
  four properties while the door carried six, so a session trusting its own tool
  list would have recorded "not served" when the door said otherwise. Read the
  door — `coord-revive.sh tools`, then look for `independence` in that tool's
  `inputSchema` — and take the worked declaration from `/vet-plan` →
  `self_attestation_forbidden`; if your own tool list is the stale one, send it
  with `coord-revive.sh call coord_work_unit_transition '<json>'` rather than
  the tool your session advertises, and verify by read — a zero exit is not
  evidence the write landed. ⚠️ **Never re-allocate to get past
  `self_attestation_forbidden`**: a re-allocate no longer changes the verdict by itself (qontinui-coord#2561 — the refusal now says in its own words that the compare reads the device, not the agent id). A different hole — in GATE clearance, not this refusal: the `agent_non_author` ladder's caller-mintable session rung — was closed by qontinui-coord#4928 (plan `2026-09-26-gate-ladder-session-rung-is-caller-mintable-so-tier-5-proves-a-session-not-an-actor`): a differing session pair no longer admits, so minting one gets you nothing. The re-allocate prohibition is that refusal's
  alone — `attester_unresolved` wants a caller coord admits as an SoD actor,
  which is a credential remedy rather than a route around a control. For the work-unit rule read policy live rather than restating it:
  `/policy get policy plan-discipline` and `verification-and-evidence`
  [policy: never-pin-a-mutable-policy-value]. (Canonical for gates:
  `_gate-registration` → "`gate_class`".)
- **Predicate choice:** wait-on-PR (non-coord repo) → `pr_merged`; work landing
  on a **coord-orchestrated repo** → `commit_live` `{repo, commit_sha}` with a
  **post-land main SHA** (NEVER a pre-land branch-head SHA — rebase-land rewrites
  SHAs so the gate rots open, gate `c14d103c` 2026-07-11; or anchor `unit_status`
  instead — **NOT `file_exists`, which is broken, see below**); wait-on-deploy →
  `deploy_healthy`; wait-on-CI → `ci_green`; burn-in → `time_elapsed`;
  an isolation `wait` on allocate or `coord_explain_isolation_decision` →
  `allocation_available` `{device_id, repo, build_required?, build_target?,
  footprint?, footprint_confidence?, placement_dir?, settle_secs?, backstop_at?}`
  replaying the refused request, continuation `target_device_id` = that device with `pin: "strict"` —
  NEVER a bare `time_elapsed` re-check (procedure: `/implement-plan`'s
  `isolation.mode` … `wait` arm); metric →
  `metric_threshold` (explicit `labels` — e.g. `coord_ci_runner_count` MUST filter
  `{status:"idle"}`); a vetted plan that is ready, dispatchable work → `unit_ready`
  `{work_unit_id, ready_status}` — transition the unit FIRST (one `→ vetted`
  call carrying an `independence` declaration) and key `ready_status` on
  `vetted`; never on the status a REFUSED transition left, which on a fresh unit
  is `""` and clears at once; on a refused transition register no `unit_ready` gate (canonical: `_gate-registration`).
  (**NOT** `operator_approval` — `operator_approval`
  is for genuine human decisions, not a work queue); the whole alembic chain
  applied → `migration_at_head` `{schema: "coord"}` (database-wide; born cleared
  if registered before coord observes the new head — see `_gate-registration`,
  What "born cleared" means);
  one table/column existing on the serving DB → `schema_object_exists`
  `{schema, object, column?}`; infra drift cleared → `infra_drift_clear`; a repo
  file/workflow existing → `file_exists` `{repo, path, on_ref?}` — **usable again;
  the 2026-08-05 fleet-wide 403 was FIXED by coord `e6f486b8` (2026-08-15) and that
  fix is deployed** (ancestor of the serving build, re-probed live 2026-08-31:
  registered `201`, `verdict: cleared`). Residual: that probe was one PUBLIC repo,
  so re-probe before relying on it against a private one;
  a coord data count crossing a bound → `sql_count` `{query_id,op,n}` (whitelisted
  `query_id`, never raw SQL); an umbrella plan reaching a status → `unit_status`
  `{work_unit_id,status}`; another cross-anchor gate clearing → `gate_cleared`
  `{gate_id}`; a genuine closed-list human decision → `operator_approval`
  (prefer an observable predicate on the result of the operator's action).
  Security / credential / billing subject matter is **not** a predicate choice:
  gate on the observable, proceed, and notify
  (`_gate-registration` → "Sensitive-work rule").
- **Masked-tool honesty:** if `coord_register_gate` fails as unknown/
  method-not-found (per-agent MCP allow-set masking, coord `mcp/mod.rs`), report
  **"gate NOT registered — coord_register_gate not in this session's tool
  allow-set"** and fall back to HTTP (or surface to the operator). NEVER report a
  gate registered without a returned `gate_id`.
- **Warnings honesty — a `gate_id` is necessary, NOT sufficient**
  [policy: `coordination` `gate-warnings-mean-not-usable`]. **Branch on the
  VERDICT, never on `warnings[].is_empty()`.** The gate is
  **REGISTERED-BUT-NOT-USABLE** when `initial_verdict_reason` says the predicate
  **cannot be evaluated**, or when `initial_verdict` is a terminal state it can
  never clear from (`misconfigured` / `failed`) — the row was written and the
  gate can never clear. **A non-empty `warnings[]` is NOT that signal:** most
  warnings are informational — every `pr_merged` gate on a coord-orchestrated
  repo carries one, and `continuation_dropped_born_cleared:` drops only the
  continuation while leaving a healthy gate. Read the warning text; do not count
  warnings. When the verdict test DOES fire, do NOT report the deferred item gated:
  re-check with `coord_check_gate_predicate {predicate}` **against a control
  whose answer you already know** (identical output on the control proves the
  predicate is dead, not your anchor), re-register on a predicate coord can
  evaluate, withdraw the unusable one (`coord_withdraw_gate`), and quote the NEW
  `gate_id`. Canonical: `_gate-registration` → "Registration warnings".
- **Dead-transport honesty (the OTHER mask):** a call that returns **`"Command
  failed with no output"`** is a *dead cached transport*, not a masked tool — the
  tool is present and listed, so the fallback above never fires. Presume the
  registration **LOST** (8 of 8 prod-adjudicable "no output" writes were adjudicated
  lost on 2026-07-26, four of them `coord_register_gate`), run **`/coord-revive`**
  for a typed verdict naming the door that is live right now, re-issue there, then
  **verify by read** (`coord_gate_inspect(gate_id)`, or the anchor filter
  `GET .../coord/agent-gates?work_unit_id=<uuid>&phase_name=<name>`). A retry's success is
  never evidence the original landed. The same applies to `coord_attest_gate` below.
  Canonical: `_gate-registration` → "Dead-transport honesty".
- The plan-file `## Gates` block is a **local convenience mirror only** — coord is
  the source of truth; never require it, never read it back as authoritative.
- **Re-registering for the same plan/anchor:** first cancel the prior gate's
  PENDING continuation so the old queued runner-terminal spawn doesn't fire
  alongside the new one — `GET .../coord/agent-gates?work_unit_id=<id>` for rows
  carrying a `continuation_spawn` with `continuation_consumed_at == null ∧
  continuation_cancelled_at == null`.
  **Never a hold gate** (`/vet-plan` §5.4 step 6's hold-gate skip): a gate holding a
  vetted plan behind its live trigger carries an armed continuation by design and is
  that plan's real net — retire only the prior gate you are re-registering or the
  `vet→implement safety net` row (`_gate-registration` → "Never retire a HOLD gate").
  **Do NOT also require
  `continuation_dispatched_at != null`**: `cancel_continuation` deliberately omits
  that guard (*"the pre-dispatch stamp is the whole point"*), so a
  dispatched-only filter drops exactly the rows the cancel was built to stamp —
  and pre-dispatch is the EASY case, not the residual. Then fire the cancel,
  **either transport**: `coord_cancel_continuation` `{gate_id, reason}` (the
  native MCP tool, allowlisted on the runner's device floor) or
  `POST .../coord/gates/:gate_id/agent/continuation-cancel {reason}` (the
  device-authed `/agent/` **infix** twin). Both land on the same
  `cancel_continuation_inner`; if the MCP tool is not visible that is masking,
  not absence, so fall through to the REST door rather than concluding the path
  is closed. `cancelled_by` derives from the JWT and is not a body field.
  Best-effort; 404 = nothing pending, 409 `already_consumed` =
  a spawn already happened — report it honestly. **Expect the 409 on an
  un-deferred gate**: read `continuation_deferred_count` on the row — `0` means
  the clear→consumption window is measured in *seconds* (7.18 s, gate `f5940b3f`)
  and the cancel usually loses; `> 0` bought you hours. (This bullet used to say
  the cancel "stays operator-only" and that a device session had to reach an
  operator door; that was wrong — it named the unprefixed OPERATOR route, which
  answers an agent 401. It then named a dispatched-only filter, which was wrong
  the other way.) **Then WITHDRAW the prior OPEN gate** — never the `unit_ready` record
  gate you still need cleared — `coord_withdraw_gate`
  `{gate_id, reason}`, or its HTTP twin `POST .../coord/gates/:gate_id/withdraw`
  `{reason}` (registrant-only; it also cancels a still-pending continuation, so
  it alone suffices when you registered the prior gate). A cancel leaves the
  verdict `open`, so a superseded gate that is only cancelled stays in the open
  set until its own predicate clears — forever, if it never can; mute is for
  noise, not retirement. On a not-the-registrant
  refusal (MCP error / HTTP 403), cancel its continuation and never mute it
  (`coordination` `gate-lifecycle-end`): a gate that can still clear on its own
  predicate then clears inert, and one that never can is retired with
  `coord_retire_gate` where coord serves it, or else left for coord's
  terminal-anchor retirement and recorded in a finding naming the gate id and
  the evidence. Name the gate id in your closeout. (canonical spec:
  `_gate-registration` → "Continuation cancel + refresh", and → "How long you
  actually have" for the window.)

**Attest-on-completion (close the loop).** If this phase instead COMPLETES work
that a registered gate was watching (a previously-blocked phase now finishes), it
MUST attest that gate — otherwise an agent-fact gate rots open until a human
clicks it.

- **Find the gate:** by the `gate_id` recorded at registration, or by lookup
  `GET $COORD_HTTP_URL/coord/agent-gates?work_unit_id=<id>&phase_name=<name>` — the OPEN
  gate whose condition the completed work satisfies. That is the **device-authed**
  read door; the operator `GET /coord/gates` is `TenantId`-only and 403s a device
  JWT (a wrong-door 403, not a missing gate).
- **Attest (unchanged — keyed by `gate_id`):** prefer MCP `coord_attest_gate` (pass
  `gate_id` — works from a device session since attest takes no upsert); fall back to
  the device loopback forwarder `POST http://127.0.0.1:{runner_port}/coord-mcp/gates/{gate_id}/attest`
  (header `X-Coord-Mcp-Proxy-Key`, or `Authorization: Bearer <nonce>` on configs
  written after the Phase 2 header move, a `${QONTINUI_COORD_MCP_NONCE_<K>:-<nonce>}`
  value expanded from your own environment first — `mcp_expand_env_ref_for_url <var> <door url> <value>`, `scripts/lib/mcp-env-ref.sh`,
  handed the SAME url you send to: it reads the environment only for `127.0.0.1:$QONTINUI_RUNNER_API_PORT` and gives every other door the file's own default (never the plain `mcp_expand_env_ref`, which reads it for any destination), never sent literally — no body bearer; maskless fallback), then the
  direct device-authed `POST $COORD_HTTP_URL/coord/gates/:gate_id/attest`. Tenant
  derives server-side — never pass it. Legal only on an OPEN `operator_approval`
  gate with `clearance_audience = 'agent'` in the caller's own tenant; coord flips
  it to `cleared` and fires the same fanout as operator approve.
- **Masked-tool honesty:** if `coord_attest_gate` is unknown/METHOD_NOT_FOUND it
  isn't in this session's allow-set → fall back to the HTTP attest route. NEVER
  claim a gate attested without a returned cleared `gate_id`.
  A **`"Command failed with no output"`** attest is the *dead-transport* failure, not
  allow-set masking — the tool was present, so that fallback never fires: presume the attest
  **LOST**, run **`/coord-revive`**, re-issue over the live door, and read the gate
  back to confirm `cleared`. A lost attest is the quiet one — the gate rots open
  while this run reports the item done. Canonical: `_gate-registration` →
  "Dead-transport honesty".
- **Honesty:** NEVER report a deferred item as done without EITHER a cleared
  `gate_id` OR an explicit "gate not found" note.

### Part 3: Report

After Part 2 completes (and, when invoked standalone, after Part 0's
clearing UPSERT), report:
- What was implemented (files created/modified, line counts)
- What the review found and fixed
- What next-steps found and fixed
- Any gate registered for a blocked condition (gate_id + predicate), or that
  registration was skipped/declined

## Phase Description

$ARGUMENTS
