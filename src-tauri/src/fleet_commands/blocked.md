---
description: Session-close protocol for a blocked agent — register a typed coord gate for any work you are stopping incomplete-because-WAITING on an observable condition, so the blocker becomes a watched gate instead of a silent stall.
argument-hint: "[brief description of what you are blocked on]"
allowed-tools: Read, Bash, Glob, Grep, ToolSearch
---

# Blocked — emit-on-block (session-close protocol)

You are about to stop work that is **not finished, because it is WAITING on an
observable condition** — something coord can later watch and detect (a PR
merging, a deploy going healthy, CI going green, a metric crossing a threshold,
a schema reaching head, a file appearing, a SQL count crossing a bound, a plan
reaching a status, another gate clearing, a time window elapsing, or an operator
approving).

**Before you close, you MUST register a typed coord gate** so coord watches the
condition and can auto-resume (or notify) after every session closes. A blocked
item that just sits in your report rots; a registered gate is a durable,
tenant-scoped, fleet-wide observation that survives session death.

This is the active half of coord gate auto-identification (harvest is the passive
half). The canonical spec for the registration mechanics is `_gate-registration`
— this skill is the canonical **session-close procedure** that invokes it. Keep
the two in sync.

## When this fires (and when it does NOT)

Fire `/blocked` when you stop work and the reason you can't finish is an
**observable trigger** — a condition with a concrete, machine- or
operator-detectable flip.

**Do NOT register a gate** for a blocker with **no observable trigger**:

- an open-ended TODO ("clean this up someday"),
- a product / scope / strategy call with no concrete detectable event,
- a vague "needs more thought" / design question.

A gate models **"watch until it flips, then act once."** A blocker that has
nothing to watch is NOT a gate — **leave it in your report** as a plain blocker.
Do not invent a predicate to force-fit it; that pollutes the gate registry with
gates that never clear.

## Step 1 — Pick the predicate kind (the forcing function)

`coord_register_gate` deserializes its input into a **typed `GatePredicate`** and
**rejects kind-less prose** — you cannot register "wait until the thing is ready"
as free text. Map what you are waiting on to exactly one kind:

| What you are waiting on | Predicate kind | Shape / notes |
|---|---|---|
| A PR merging | `pr_merged` | identify the PR (`repo` + `pr` number). It **does** clear on a coord-orchestrated repo: `gates::pr_merged_verdict` never reads GitHub's `merged` bool, it reads coord's OWN land record — `pr_state = 'merged'` **or** `close_cause ∈ {merged, commits_landed_via_other_pr}` — so **both** land shapes clear, and registration emits an informational steer, not a rejection. Two qualifications, both load-bearing: an explicitly `open`/`draft` `pr_state` carrying a land cause hits the **contradiction guard** and returns `Open` (not a clear — it converges once the PR leaves open/draft); and a **dying land** can leave it terminally `Failed` on work that is provably on `main`, whose discriminator is a `merged` `coord.merge_proposals` row for **this** PR — no merged proposal ⇒ the `Failed` is genuine (`author_closed` reaches `Failed` too, and its content is on `main` as well). Canonical: `_gate-registration`. ⚠️ The older *"never fires on a coord-orchestrated repo"* advice is **STALE** — true when learned (2026-07-11, on runner PR #744), fixed in coord days later by the land-aware `pr_merged_verdict`. **Before registering, apply `knowledge-base/qontinui-specific/coord-ff-lands.md` → "Pushing to a branch whose PR may already have landed"** (`gh pr view <n> --json state,headRefOid`). This gate clears on the land, so a commit pushed after coord lands the PR is watched by nothing. If that section says the PR no longer carries your commits, take its fresh-branch path and gate the new PR instead, unless the close was deliberate. If nothing is unlanded, the wait is over: register no `pr_merged` gate. If the PR does carry them but its head is not your local tip, push (or reconcile) first, then apply the section's after-push re-check before registering. Decide what is unlanded by content, not ancestry: after a rebase-land your SHA is never on `main` (`knowledge-base/qontinui-specific/coord-ff-lands.md` → "Ancestry is a one-way signal") |
| Work landing on main of a **coord-orchestrated repo** | `commit_live` | `{repo, commit_sha, on_ref?}` — ancestor-of-main check; anchor a **post-land main SHA** (or use `unit_status` — **not `file_exists`, which is broken**), NEVER the pre-land branch-head SHA. That anchor **is** a coin-flip: it clears only if the rebase preserved the sha, and whether `main` moves between your read and coord's land is not predictable at registration time — so on a rewrite the SHA never becomes an ancestor and the gate rots open (gate `c14d103c`, 2026-07-11). The hazard is the pre-land SHA, **not** `pr_merged` |
| A specific **device's running build** being at-or-past a SHA | `runner_served_sha` | `{device_id, repo, expected_sha}` — device-scoped, and NOT interchangeable with `commit_live`: `commit_live` only checks repo-main ancestry (the code has landed), while `runner_served_sha` checks that THAT device's currently-running binary is at-or-past `expected_sha` (the code has been rebuilt onto). Stays `open` while the commit has landed but the device hasn't restarted onto it — `verdict_reason` names the device's current build id when open (canonical: `_gate-registration`) |
| **Verify a runner fix once the device serves it** | `runner_served_sha` + a typed `continuation` | `{device_id, repo, expected_sha}` plus `continuation {action:"run_skill", skill, hint, target_device_id, repos}` and an `expires_at`. It replaces the `[VERIFICATION:PENDING]` output-text marker the runner deleted: output text never schedules verification. Register BEFORE the device rebuilds (a `continuation_dropped_born_cleared:` response means verify now, in-session); the `hint` opens with a device-identity guard, worded to run BEFORE the skill, because `target_device_id` is only a preference (canonical: `_gate-registration` → "Predicate choice guidance") |
| A **fault firing** (an alert going open) | `alert_open` | `{alert_kind, alert_key?, alert_id?}` — clears while a `coord.alerts` row of `alert_kind` is UNRESOLVED: *"resume when X breaks"*, not *"resume when X is fixed"* (the negated form was deliberately not added). `alert_key` narrows to one watcher's dedupe key, `alert_id` to one episode — and a resolved/absent/wrong-kind `alert_id` REGISTERS `misconfigured` rather than being refused, so read the verdict back. The evaluator never returns `Failed`, but the sweep's unevaluable escalation still can, from outside it. Omit `tenant_id` — coord stamps it; another tenant's is refused, your own is accepted. Landed qontinui-coord#2239, 2026-09-19 (canonical: `_gate-registration`) |
| A deploy going healthy | `deploy_healthy` | `{service, expected_rev}` — **both required**, and it is a CONJUNCTION: healthy AND the deployed rev *includes* `expected_rev`, never a health-only check. `service` is an EXACT vocabulary, not free text — `coord` or `web`, **no variants**: not `qontinui-web`, not `qontinui-staging/web` (the target `coord_query_release_state` prints). The three lookups this predicate conjoins normalize differently and the health one does raw `==` on an alert key segment, so a near-miss spelling names an observation but no alert and the health half is SILENTLY SKIPPED — the gate could clear while a critical deploy alert was open. A service coord does not observe at all used to register cleanly and then fail closed on every tick forever, silently. Both are REFUSED at the door — **once the coord answering you is SERVING qontinui-coord#2315**, which landed on coord `main` 2026-09-21 (`72c50b3f`); landed is not serving, which is this table's own subject. Until then a near-miss spelling is accepted and silently half-evaluates. Canonical: `_gate-registration` → "Merged is not deployed" |
| **Repo A must not ship until repo B's change is LIVE on the serving backend** | `deploy_healthy` | **not `pr_merged`** — merged is not deployed. `pr_merged` is a fact about a pull request and has no unknown arm; a rollback leaves it cleared TERMINALLY while the backend no longer carries the code. Set `expected_rev` to the landed commit of the upstream half. Registering `pr_merged` on a deploy-shaped `phase_name` answers with a non-blocking `deploy_order_predicate_weaker:` steer (same coord#2315, same caveat — landed on coord `main`, serving unconfirmed) (branch on the **prefix**, never on `warnings[].is_empty()`). That steer reads the ANCHOR's `phase_name`, so a **claim-anchored** registration (`claim_kind` + `resource_key`) carries none and gets no steer at all — at this door, which registers claim-anchored gates routinely, the choice is entirely yours. For a SCHEMA change this is a third question again — `migration_at_head` `{schema: "coord"}` answers "the whole chain is applied" (database-wide); for "table X exists on the database coord is connected to" (the serving database) use `schema_object_exists`. Canonical: `_gate-registration` → "Merged is not deployed" |
| A claim going terminal (released/expired) | `claim_terminal` | claim-anchored, not plan-anchored (`claim_kind`+`resource_key`) |
| A human decision / judgment | `operator_approval` | `{prompt}` — cleared by an operator decision; closed-list decisions and on-page verification only (see `_gate-registration` → "Sensitive-work rule"); the only free-text-ish kind, and the human escape hatch |
| CI going green | `ci_green` | the ref/workflow that must pass |
| A **PR's** CI going green across pushes | `pr_ci_green` | `{repo, pr_number}` — the HEAD-FOLLOWING sibling of `ci_green`: it re-resolves the PR's head from `coord.repo_branches` on every sweep, so ONE `gate_id` (and any continuation on it) survives a rebase, a fix commit or a regenerated artifact, clearing when CI is green on whatever the head then is. **A red head is `Open` with a loud reason, never `Failed`** — the only terminal arms come from the PR lifecycle: merged/ff-landed clears it, closed without a land record fails it. Choose it over `ci_green` whenever the PR may need a NEW head before it goes green — `ci_green` pins one `head_sha` and goes terminally `Failed` on a red check, so a `ci_green` gate on a head that gets replaced can never clear and wakes nobody. The field is `pr_number`, not `pr` (one spelling with `pr_merged`) (canonical: `_gate-registration`) |
| A **PR's** CI going RED (settled) at its current head | `pr_ci_red` | `{repo, pr_number}` — the HEAD-FOLLOWING inverse of `pr_ci_green` (same head re-resolution, same `pr_number` spelling): clears once every check at the PR's CURRENT head is completed and at least one is non-passing — **settled** red, not any red, so it never wakes a session to fix a run still in flight. **It stays `Open` while main is red on a workflow also failing at the head** (reason `main_red_same_workflow`; `main_red_repo_level` when the head's workflow set is unknown) — that red belongs to coord's red-main lane, not the author. A PR that LANDS withdraws the gate (`withdrawn`, reason `pr_landed_watch_moot`): no continuation fires and nothing pages, because a land is the watch's happy outcome; closed without a land record is `Failed`, as for `pr_ci_green`. One-shot: it clears once, so a fix-and-rewatch loop re-registers it and caps its own rounds. **An open `pr_ci_red` gate with a `RunSkill` continuation is the author's CLAIM on the fix**: coord's `stuck_ci_red` fixer lane and its `ci_rework` mailbox delivery hold for it — bounded: while the gate is open and for `COORD_PR_FIX_GATE_HOLD_SECS` (default 7200) after it clears, then the fixer lane resumes as the backstop. A `NotifyOnly` gate claims nothing (canonical: `_gate-registration`) |
| A **PR** starting to conflict | `pr_conflicting` | `{repo, pr_number}` — HEAD-FOLLOWING, like `pr_ci_red`: clears when the PR's CURRENT head is conflicting by coord's one shared definition (`mergeable IS FALSE` or `merge_state_status = dirty`, `pr_merge/conflicting_now.rs`). Same terminality: landed → `withdrawn` (`pr_landed_watch_moot`, no continuation, no page); closed unlanded → `Failed`; one-shot. **It lets a waiter LEARN of a conflict — a stacked child, a session whose plan depends on the PR — and is never a claim on fixing it**: conflict timing stays coord's, so the gate never holds coord's conflict detectors (land-conflict, conflicting-unproposed, the merge-conflict sweep). A `RunSkill` continuation dedups against coord's fixer: it checks coord's dispatch records first and marks the head; if coord already dispatched one, the spawn degrades to notify (`deduped_by:<path>`) (canonical: `_gate-registration`) |
| A published GitHub Release catching up with its `v*` tag | `release_in_sync` | `{repo?}` — a repo's published GitHub Release is in sync with its latest `v*` tag; `repo` defaults to `qontinui/qontinui-runner`, so a bare `{}` gates the runner installer, and when present it must be `owner/name` (a bare slug is refused). It reads the release observer's PERSISTED observation, not a live probe: `in_sync` clears; `in_flight` (building / inside grace) and `unknown` stay `Open` quietly; `stale` (tag pushed, nothing published past grace) and `failed_deploy` (a stuck DRAFT) stay `Open` with a LOUD reason and self-heal when the release is fixed; only `rolled_back` (a published release un-published or deleted) is `Failed` (canonical: `_gate-registration`) |
| A branch becoming safe to delete | `branch_reapable` | `{repo, branch, pr_number?, merged_at?, grace_secs}` — clears once the grace window since `merged_at` (default: registration time) has elapsed AND no live `branch_name` claim, no non-terminal `coord.agent_worktrees` row, and no open/draft PR basing on it remain; coord's reap worker then DELETES the ref. `grace_secs` has NO default at this door — pass the reap-on-merge hook's window (2100s today) unless you mean otherwise. You rarely register one: the reap-on-merge hook registers it on PR close/merge for a branch with session coverage (a claims-audit row, an `agent_worktrees` row or a `Session-Id:` trailer); an uncovered branch gets an `operator_approval` gate instead, so do not assume every closed PR's branch is being watched. **Every guard is a LIVENESS check, none a landedness proof** — a hand-registered PR-less one (`pr_number` omitted) is YOUR assertion that the branch's content already landed (e.g. by `land-evidence.sh`), which coord does not verify before deleting. The door refuses `main` / `master` LITERALLY (it has no webhook payload to learn the real default branch, so a repo whose default branch has another name is NOT protected there) and coord's scratch prefixes `merge-candidate/`, `merge-candidate-spec/`, `speculative/`, as well as a non-`owner/name` or padded `repo`, a blank `branch` and a non-positive `pr_number` (canonical: `_gate-registration`) |
| A git ref/tag appearing | `ref_exists` | the ref that must exist (refs, **not** file contents) |
| A metric crossing a threshold | `metric_threshold` | `{metric, labels, op, value, window_secs?}` — name `labels` explicitly (e.g. `coord_ci_runner_count` MUST filter `{status:"idle"}`) |
| The **repo-intake cap** holding new work on a repo (`HOLD`, or an `UNKNOWN` intake) | `repo_intake` | `{repo}` — clears only when the repo's intake reads `LAUNCH`; `UNKNOWN` never clears. Use it instead of a `time_elapsed` re-check; a 24 h `time_elapsed` is the fallback only while coord refuses the kind (canonical: `_gate-registration`; procedure: `/implement-plan` Step 0.47 → "The hold gate") |
| A phase held by an **isolation `wait`** (allocate or `coord_explain_isolation_decision` answered `isolation.mode: wait`) | `allocation_available` | `{device_id, repo, build_required?, build_target?, footprint?, footprint_confidence?, placement_dir?, settle_secs?, backstop_at?}` — replays the refused request on that device (one gate per requested repo; `allocate-worktree.sh --dry-run` prints the body to copy); clears after `settle_secs` of headroom or at `backstop_at` (default now + 24 h, at most seven days); unreadable or stale reads, and a host-memory read coord cannot grade yet, wait through to the backstop, only a structural fault (no device row, undecodable device tenant) is `failed` — fix it and register afresh. Set the continuation's `target_device_id` to `device_id` with `pin: "strict"` (alone it is only a preference); no `time_elapsed` sibling, and no bare `time_elapsed` re-check instead unless the coord answering you refuses the kind (canonical: `_gate-registration`; procedure: `/implement-plan`'s `isolation.mode` … `wait` arm) |
| A time window / burn-in elapsing | `time_elapsed` | `{since (default now), duration_secs}` |
| A vetted plan that is ready, dispatchable work | `unit_ready` | `{work_unit_id, ready_status}` — auto-clears when the unit reaches `ready_status` + sibling gates cleared; **NOT** `operator_approval`. Transition the unit FIRST (one `→ vetted` call carrying an `independence` declaration) and key `ready_status` on `vetted` — never on the status a refused transition left, which on a fresh unit is `""` and clears at once; on a refused transition register no `unit_ready` gate (canonical: `_gate-registration`) |
| The WHOLE alembic chain applied to the serving database (database-wide) | `migration_at_head` | `{schema: "coord"}` — reads coord's PERSISTED schema observation (`applied_head == chain_head`), not a live probe. `schema` is a constant guard (any value but `"coord"` sits `Open` forever), and a gate registered before coord's observation reflects the new chain head is born cleared (canonical: `_gate-registration` → the SCHEMA-change traps; *What "born cleared" means*). For ONE table/column, use `schema_object_exists` below |
| A specific **schema object** (table or column) existing on the database coord itself is connected to | `schema_object_exists` | `{schema, object, column?}` — checked against `information_schema.tables`/`.columns` only. There is **no `constraint`/`index` arity** (indexes are absent from `information_schema` and `pg_catalog` is deliberately never read); naming one is not refused, it silently probes a table that does not exist and sits `Open` forever. A **view** *is* reachable via the table arm. Three outcomes, two stored tags: found → `Cleared`; a definitive empty read → `Open` (not there *yet* — a wait, not a rejection); a failed read → `Indeterminate{reason}`, non-clearing but stored as the `open` tag, so read `verdict_reason` rather than the tag. Unlike `migration_at_head`, `schema` is **not** pinned to one value — name it explicitly. |
| Infra drift / active-negation clearing | `infra_drift_clear` | `{}` — delegates to the live infra observer (no active negation) |
| A repo **file / workflow / migration file** existing | `file_exists` — **usable again.** The 2026-08-05 fleet-wide 403 was root-caused and FIXED by coord `e6f486b8` (2026-08-15), which is deployed; a live re-probe on 2026-08-31 registered `201` and cleared. Residual: that probe was one PUBLIC repo — re-probe before relying on it against a private one. | `{repo, path, on_ref?}` — file **contents/presence**, unlike `ref_exists` |
| A specific change landing in a file that **already exists** | `content_matches` | `{repo, path, pattern, on_ref?}` — a Rust regex over the decoded file contents (pattern ≤512 bytes, line-anchored `^`/`$`); a non-compiling or empty-matching pattern is refused at registration, a file not there yet stays `open`, a file over ~1 MB evaluates `misconfigured`. Prefer `file_exists` when the change creates the file (canonical: `_gate-registration`) |
| A coord **data count** crossing a bound | `sql_count` | `{query_id, op, n}` — `query_id` is a **whitelisted named query** (`devices_null_tenant` \| `open_gates` \| `draft_plans`), never raw SQL |
| An umbrella plan (work unit) reaching a status | `unit_status` | `{work_unit_id, status}` — reads the work unit's `status` (e.g. `shipped`/`archived`); distinct from `unit_ready` (ready + siblings) |
| Another, cross-anchor gate clearing | `gate_cleared` | `{gate_id}` — composition; same-anchor AND-of-gates is already implicit |

`sql_count.query_id` is a **typed enum, not a SQL string** — the same
typed-not-free-text discipline as the predicate itself. If you need a count that
isn't one of the three whitelisted queries, that is a "new predicate shape
needed" note (see Step 5), not a reason to smuggle SQL.

**No kind fits?** Then either (a) it is genuinely a human decision → register
`operator_approval{prompt}` with `clearance_audience: operator`, OR (b) it has no
observable trigger at all → it is **not a gate**, leave it in the report. You may
ALSO, when a real observable trigger exists but no current kind expresses it,
register `operator_approval{prompt}` as the interim gate AND add to your report:
**"new predicate kind needed: `<proposed shape>`"** so the vocabulary can grow.
You may never register prose as an evaluable predicate.

## Step 2 — Derive the anchor (zero user input)

Every gate needs an anchor — one of two shapes:

- **Plan-anchored (the usual case):** `(work_unit_id, phase_name)` — a plan tracked
  as a work unit.
  - `work_unit_id` — the MCP tool **`coord_work_unit_upsert`**, or its REST twin
    `POST $COORD_HTTP_URL/coord/work-units/upsert`, with `{ "slug":
    "<plan-stem>", "title": "<plan H1>" }` (idempotent on slug; slug = plan
    filename stem, no `.md`/path) → capture `work_unit_id` (a UUID) from the
    response, OR `GET $COORD_HTTP_URL/coord/agent-work-units/<slug>` to read an
    existing id (the **device-authed** read door — the operator
    `GET /coord/work-units/<slug>` is `TenantId`-only and 403s a device JWT).
    The `unit_ready`/`unit_status` predicates take this UUID, not the slug.
  - `phase_name` — the phase heading text the block belongs to (or the plan title
    / section heading for a whole-plan deferral).
- **Claim-anchored** (only when the blocker is bound to a specific coord claim,
  not a plan phase): `(claim_kind, resource_key)` — e.g. "resume when this
  alembic-head claim goes terminal" → `claim_kind`+`resource_key` with a
  `claim_terminal` predicate.

  **Never anchor a "watch / babysit this OPEN PR" continuation on
  `claim:pr:<owner>/<repo>#<n>`**: coord's auto-PR hook registers (on PR open,
  when enabled) its own open `pr_merged` gate on that exact anchor, so your
  cleared continuation is held until the PR lands while `will_dispatch` still
  reads `true`. Use a work-unit
  anchor or a non-`pr` `claim_kind` (e.g. `babysit`). Canonical:
  `_gate-registration` → "Anchor derivation (zero user input)".

`$COORD_HTTP_URL` defaults to `https://coord.qontinui.io`. Tenant always derives
server-side from the session JWT — **never pass a tenant argument.**

## Step 3 — Choose `clearance_audience`

Declare WHO is expected to clear the gate. It governs whether a later agent
session can attest the gate itself versus whether only an operator can:

- **`agent`** — an **agent-verifiable fact** the session that later completes the
  work can attest (e.g. "/vet-plan was run", "the crate exists + its tests are
  green", "the migration applied cleanly", "a dual run emitted evidence"). The
  completing session closes the loop via `coord_attest_gate` instead of waiting
  on a human click.
- **`operator`** — a genuine closed-list operator **decision** (product /
  strategy, an item-2 resource only a human can grant), or **on-page human
  verification**. Only an operator clears it.

**Default is `operator`** when omitted (the safe default). **Sensitivity
alone never creates or upgrades a gate.** Security / credential / billing
subject matter never by itself makes a blocker `operator_approval` or
`operator`-audience: if the wait is observable, gate on the observable;
otherwise proceed (subject to the served tier) and post a durable
notification. Canonical: `_gate-registration` → "Sensitive-work rule".

**Also pass `gate_class` — LIVE, and `/blocked` should classify BY DEFAULT.**
coord PRs #1246/#1249 and web #872 landed; the round trip is verified in
production (2026-08-03). A blocked-work gate is precisely where clearance
authority matters, so pick a class rather than omitting reflexively:

- **`security-surface`** — the deferred work this gate guards would itself fire
  a `security-and-autonomy` path glob or content trigger. You have already made
  that match to decide how to implement; reuse the answer. The class does
  not force `clearance_audience: operator` — sensitivity never does (above).
- **`ops-confirm`** — you are blocked on a deploy, sweep, migration, or config
  application landing.
- **`routine-review`** — a mechanical follow-up another session can judge from
  the diff alone.
- **Omit** only when none of the three genuinely applies. Omitting is safe and
  is never a loophole; a guessed class is worse than none.

It feeds the per-tenant clearance-authority matrix that decides who may later
attest/reject the gate. NULL or an unmatched class falls in the default bucket
(never more permissive than today), and this tenant has zero configured
`gate_clearance` rules as of 2026-08-03, so behavior is byte-identical to today
until the operator authors one. (Canonical: `_gate-registration` →
"`gate_class`".)

## Step 4 — Auto-resume (`continuation` / `continuation_prompt` / `continuation_spawn`)

**Gate registration is CONTINUATION-LESS by DEFAULT** (canonical:
`_gate-registration` → "Continuation policy") — by default you omit the
continuation entirely: **no `continuation` and no `continuation_prompt` (MCP
`coord_register_gate`), and no `continuation_spawn` (HTTP `register-gate`)**. All
three spellings are the SAME knob — coord materializes both MCP fields into the
DB's `continuation_spawn` and both spawn — so "omitting `continuation_spawn`"
while still passing `continuation_prompt` produces exactly the duplicate,
parallel run the default exists to prevent. The default is **omission**
(`continuation_spawn` NULL), *not* the typed `{"action":"notify_only"}`, which
stores a payload and is a different DB state.

**`/blocked` is one of the enumerated exceptions**: this is the *session-close*
protocol, so by definition this session is NOT going to finish the follow-up, and
the blocker would otherwise become the silent stall this procedure exists to
prevent. So here a continuation is the norm — for a blocker whose resume is a
known action, pass one so coord can pick it up on clearance instead of just
recording it:

- `continuation` (preferred, typed) — e.g.
  `{"action":"run_skill","skill":"implement-phase","args":["<plan-stem>","Phase N"],"hint":"<the brief below>"}`.
  `args` MUST be a JSON **array**. A typed `{"action":"notify_only"}` is coord's
  explicit no-op action — it is NOT the default (the default is no continuation
  field at all).
- `continuation_prompt` (legacy free text) — the prompt coord injects into the
  resumed session when the gate clears (e.g.
  `run /implement-phase <plan-stem> "Phase N"`). Advisory context for the spawned
  agent — it is **not** what selects the action. Note it hardcodes `"repos": []`,
  which drops the spawned terminal's cwd onto the SHARED ROOT uncoordinated;
  prefer the typed `continuation`, or the HTTP `continuation_spawn` with `repos`
  populated.
- The continuation is resolved at **clearance** time, not registration time — do
  not assume this device will still exist; coord re-targets a healthy runner. It
  becomes *eligible* to spawn then — coord still requires a resolved ONLINE target
  device and a non-sensitive anchor, else it notifies instead.

**Always populate `hint` — it is the only field that can carry *why*.** coord
flattens the continuation to `run /<skill> <args>` and appends `\n\n<hint>` only
if a hint is present. Beside it coord attaches its own dispatch-time `brief`, but
that holds only references coord can resolve (the work unit's slug, the PR the
predicate names, its block reason, finding ids) and a fixed end-of-session step
— never a plan body, a PR body, or anything only you know. So a hintless
`/blocked` continuation spawns a fresh agent that may learn which plan or PR, but
neither the blocker in your words nor what you already tried. Six labelled
lines, **references before bodies**, **≤2000 characters**:

```
Plan: <plan-stem>
Why: <≤2 sentences — the blocker, in your own words>
PR: <owner/repo#N>
Blocked: <block_reason_code>[ ×N since <ISO8601>]
Resource-keys: <the keys a peer's coord_recent_findings would match>
Tried: <what this session did, and what it deliberately did NOT do>
```

Omit a line you have no value for; never write `unknown`. Nothing enforces the
cap and nothing truncates for you, so if you must cut, cut prose and keep the
references (the spawned agent has the plan-library door, `coord_pr_status` and
`coord_recent_findings`) and end with
`[hint truncated at 2000 chars -- full context: <plan-stem> / <owner/repo#N>]` —
a silent truncation is the failure mode. Legacy `continuation_prompt` has no
hint field: append the brief to the prompt after a blank line. (Canonical:
`_gate-registration` → "The brief — a continuation with no `hint` is a fresh
agent with no context" — keep copies in sync.)

**There is no omit case in `/blocked` for sensitive subject matter** (security /
credential / billing): sensitivity alone never creates or upgrades a gate,
and a gate it does take carries a continuation like any other
(`_gate-registration` → "Sensitive-work rule"). And an attached continuation
always carries a brief, per the block above.

**Hard guard — attach the continuation regardless of the expected wait.** A
session never stays alive to wait (operator decision 2026-10-17, which retires
the ≲2h keep-alive arm of `planning-and-scope` `dependency-wait-and-resume`):
waiting is never owed work, so even a 20-minute CI wait or deploy is a gate whose
continuation does the follow-up, and the session stops. A short expected wait is
**never** a reason to skip `/blocked`, nor a reason to register a gate and drop
the dispatcher: a watched gate with no dispatcher on a closed session is
precisely the silent stall this procedure exists to prevent. A
genuine `operator_approval` gate IS unbounded in time and always takes a
continuation — but Step 5's plan-anchored HTTP fallback **403s**
`operator_approval` (`operator_approval_requires_operator_auth`), so that
exception is registerable only over MCP `coord_register_gate` or the
operator/acting `POST $COORD_HTTP_URL/coord/gates/register` route (Step 5 item 3).

**Know the delivery risk before relying on the spawn.** Continuations are
currently being **dispatched but never consumed**, and coord's 7-day pending window
drops them permanently — treat the spawn as best-effort, and read the gate's
`continuation_consumed_outcome` rather than assuming a `consumed` continuation
ran (a **null** outcome means never claimed, which is worse than a recorded
`spawn_failed`). Attach it anyway: a best-effort dispatcher strictly beats none.

## Step 5 — Register (the call)

**Prefer the MCP tool `coord_register_gate`.** Pass the anchor (`work_unit_id` +
`phase_name`, or `claim_kind` + `resource_key`), the typed predicate object,
`clearance_audience`, and the optional continuation. Tenant derives server-side.
With `/coord/work-units/upsert` device-authed, the MCP path works from a device
session (the old `plan_ready`-needs-a-`plan_id` blocker is gone).

**HTTP fallback** when MCP is unavailable — for a **plan-anchored** gate it is now
TWO device-authed calls on coord's `require_jwt` sub-router (device/agent/service
JWT all work), first reachable transport wins:
1. **Upsert the work unit (always first):** MCP **`coord_work_unit_upsert`** —
   the native twin, and it is a SEPARATE tool from `coord_register_gate`, so
   reach for it even in a session where the register tool is masked — else
   `POST $COORD_HTTP_URL/coord/work-units/upsert {slug, title?, status?}` →
   **capture `work_unit_id`** from the response. `register-gate` does NOT upsert —
   it 404s `work_unit_not_found` if you skip this.
2. **Register:** `POST $COORD_HTTP_URL/coord/work-units/<slug>/register-gate` with
   body `{predicate, phase_name (required), continuation_spawn?,
   clearance_audience?, gate_class?}`. Reach it over the held device JWT; the runner's
   proxy-nonce write forwarder (`POST {runner}/coord-mcp/work-units/…`, header
   `X-Coord-Mcp-Proxy-Key` — or `Authorization: Bearer <nonce>` on newer configs —
   read from a live `.mcp.json`, and expanded from your own environment when it
   is an env reference like `${QONTINUI_COORD_MCP_NONCE_<K>:-<nonce>}` (the variable
   when set and non-empty, else the default; allowlisted names only: `mcp_expand_env_ref_for_url <var> <door url> <value>`, `scripts/lib/mcp-env-ref.sh`,
   handed the SAME url you send to: it reads the environment only for `127.0.0.1:$QONTINUI_RUNNER_API_PORT` and gives every other door the file's own default (never the plain `mcp_expand_env_ref`, which reads it for any destination) - never sent literally); the forwarder injects a
   fresh device JWT per request); or the acting-user-service token
   (`bash …/scripts/coord-acting-bearer.sh` — sourced from **`$COORD_AGENT_JWT`
   ONLY**: no `.mcp.json` carries a bearer anymore, every config is
   proxy-shaped; its exit 4 means coord refused that token as a presenter — only a paired
   device JWT or an allocated-authenticated agent token is admitted — so to
   register, fall through to `/gate` Step 4b) — all on the same two routes. It
   accepts any predicate-cleared kind; `operator_approval` is rejected **403** (a
   human decision, never a work queue).
3. **Claim-anchored gates** have no slug: register via MCP `coord_register_gate`
   (`claim_kind` + `resource_key`); the runner write forwarder
   `POST {runner}/coord-mcp/gates/register` (proxy-nonce authed, body
   `{claim_kind, resource_key, predicate, clearance_audience?,
   gate_class?, continuation_spawn?}` — needs the Phase-1a/1b deploys of
   `2026-07-21-gate-cascade-step3-proxy-rebase`; 404 = not deployed yet); or the
   operator/acting `POST $COORD_HTTP_URL/coord/gates/register` (default
   `https://coord.qontinui.io`) with the same anchor + predicate +
   `clearance_audience` + `gate_class?` + optional
   `continuation_prompt`.

A successful register returns **`201` with `{ "gate_id": "<uuid>" }`** on a new
gate, and **`200` with `deduplicated: true`** when it de-duplicated onto an
existing open gate with the same anchor + predicate (coord build containing
qontinui-coord#3802). On a `200` the body's `registered_by`,
`clearance_audience` and `expires_at` are that row's, not what you sent, and
`caller_is_registrant` says whether you pass withdraw's registrant check (the
operator door, which records no registrant, always reads `false`). Read
`_gate-registration` → "The dedup-hit disclosure". A build predating #3802 answers
`201` either way, so an absent `deduplicated` is UNKNOWN, not `false`.

### Warnings honesty — a `gate_id` is necessary, NOT sufficient

*(policy: `coordination` `gate-warnings-mean-not-usable`)*

The response also carries `initial_verdict`, `initial_verdict_reason`,
`warnings[]` and `steer`. **Branch on the VERDICT, never on
`warnings[].is_empty()`.** The gate is **REGISTERED-BUT-NOT-USABLE** when
`initial_verdict_reason` says the predicate **cannot be evaluated**, or when
`initial_verdict` is a terminal state it can never clear from (`misconfigured` /
`failed`). **This matters most here of all:** `/blocked` is the session-close
door, so a gate that silently cannot clear is a blocker nobody ever comes back
to.

**A non-empty `warnings[]` is NOT that signal — read it, do not count it.** Most
warnings are informational: every `pr_merged` gate on a coord-orchestrated repo
carries one (the `ℹ` steer, prefix `pr_merged_orchestrated_repo:`); `continuation_dropped_born_cleared:` drops only the
continuation while leaving a healthy gate, on ANY predicate kind (it branches
on the verdict, not the predicate); and `deploy_order_predicate_weaker:` says
only that a deploy-shaped `pr_merged` gate clears EARLIER than the condition
its `phase_name` describes (the deploy-order row above). That last one fires on
the same predicate kind as the orchestrated-repo steer, so the two co-occur and
a healthy gate returns **at least two**
warnings. Branch on the PREFIX, never on the count: branching on emptiness
withdraws good gates on routine runs — which at the session-close door means
throwing away the one watcher the blocker had.

**A `gate_id` from a dedup hit is a real gate that may not be yours.** When
the reply reads `deduplicated: true`, report "deduplicated onto `<gate_id>`,
registrant `<registered_by>`", never "registered". Read
`caller_is_registrant`. `false` means registering did not make you the
registrant, so do not withdraw on the strength of it (the only other withdraw
arm is the landed-supersession discharge for coord's auto `pr_merged` gate).
`null` is UNKNOWN: read the gate back first. The prefixes
(`dedup_hit_foreign_registrant:`, `dedup_hit_no_device_registrant:`,
`dedup_hit_registrant_unconfirmed:`, `clearance_audience_not_applied_dedup_hit:`,
`expires_at_not_applied_dedup_hit:`, `gate_class_not_applied_dedup_hit:`,
`gate_class_unconfirmed_dedup_hit:`) are check-intent, or verify-before-relying
(UNKNOWN), never not-usable. Full reading: `_gate-registration` → "The dedup-hit disclosure".

When the verdict test DOES fire: re-check with
`coord_check_gate_predicate {predicate}` **against a control whose
answer you already know** (identical output on the control proves the predicate
is dead, not your anchor), re-register on a predicate coord can evaluate,
withdraw the unusable one, and close out quoting the NEW `gate_id`. Canonical:
`_gate-registration` → "Registration warnings".

### Masked-tool honesty

Per-agent MCP allow-set curation can **mask `coord_register_gate` as an unknown
tool** (coord `mcp/mod.rs` masking — an allow-set omitting the tool makes it read
as "no such tool"). If the call fails as unknown / method-not-found:

- Report exactly: **"gate NOT registered — coord_register_gate not in this
  session's tool allow-set"**, then
- First establish WHICH tool is masked: the upsert half has its own tool,
  **`coord_work_unit_upsert`**, and an allow-set omitting `coord_register_gate`
  frequently still carries it. A `work_unit_id` back from that call proves the
  MCP transport is alive and pins the failure on one tool — report that, not
  "MCP is unavailable", which is a claim about a transport you did not test.
- Fall back to the HTTP route (Step 5: device-authed `POST /coord/work-units/upsert`
  then `POST /coord/work-units/<slug>/register-gate` for a plan-anchored agent
  session, else `POST /coord/gates/register` for a claim-anchored gate), OR —
  only once `bash <session-workdir>/.claude/skills/coord-revive/coord-revive.sh --floor-claim` from the real cwd has
  printed a `FLOOR-CLAIM:` block reading `verdict=FLOOR` — surface the blocker
  to the operator **with that block pasted verbatim**. The block carries the
  probe time, the runner build, this box's load and a per-door table; the bare
  sentence "HTTP is also unavailable" carries none of them and is not written.
  `<session-workdir>` is the coord-revive skill directory's root: the session
  workdir the runner provisioned the skill into, else — for a hand-started session
  whose cwd carries no copy, as most agent worktrees do not — a checked-out copy
  of your deployment's agent config. Substitute it; an unsubstituted
  `<session-workdir>` produces `No such file or directory`, which is a paste
  error, not a missing door.
  A `verdict=UNKNOWN` (exit 5: sampled under this box's own load, or an
  unreadable load) is reported as UNKNOWN with its reason — re-run after the
  builds finish — never as "unavailable".

Before "HTTP is also unavailable" becomes the last word: a 401/405 on one
spelling of one host is what the wrong-host mechanism looks like from inside.
Enumerate before you conclude —

<!-- detector-reach-fence:start -->
> **A capability negative cites EMITTED EVIDENCE, never a probe.** Before
> recording "no door", "agents cannot", "this route does not exist" or any
> other claim that a capability is ABSENT, paste beside it, verbatim, ONE of
> the two lines that can evidence one (items 1 and 2; item 3 can only refute
> one) — each from a tool run from wherever your deployment installs it,
> spelled by its absolute path, because a bare relative path resolves only
> from the checkout that ships it, and a session standing anywhere else gets
> exit 127:
>
> 1. **A census trailer** from the route census,
>    `coord-route-census.sh <fragment>` (it reads `origin/main` of BOTH
>    `qontinui-coord` and `qontinui-web`, never a working tree and never a
>    live host):
>    `census: fragment=<f> hosts_read=coord.qontinui.io,api.qontinui.io ref=<sha>,<sha> routes=<n> unextracted=<n> unmounted=<n> generated=<ISO time>`
>    — the line that parses under the census tool's own `CENSUS_TRAILER_RE`.
>    `routes=UNKNOWN` (exit 2) settles nothing; `routes=0` with both refs
>    resolved is the only honest negative; `routes=` above 0 contradicts it;
>    `admits=unknown` on a listed row means unmeasured, never "operator-only".
> 2. **A `FLOOR-CLAIM:` line** from
>    `coord-revive.sh --floor-claim` (the coord-revive skill's resolver)
>    whose verdict is `FLOOR` — `verdict=LIVE` contradicts the negative, and
>    `verdict=UNKNOWN` settles nothing.
> 3. **A `refusal-read:` line is NOT evidence FOR a negative.** It comes from
>    `refusal-remedy.sh`:
>    `refusal-read: code=<code> tool=<tool> state=<REMEDY_WORKS|REMEDY_PRECONDITION_UNMET|REMEDY_FAILED|NO_REMEDY_PROBE|UNKNOWN> detail=<token> measured=<ISO>`
>    — and a typed refusal shows coord ANSWERED and named a precondition, so
>    it never stamps a negative. Any state that shows coord answered
>    CONTRADICTS the negative whose code (or the tool the probe called) it
>    matches: `state=REMEDY_WORKS`, `REMEDY_PRECONDITION_UNMET` with
>    `detail=` `session_not_owned_by_caller`, `caller_owns_no_active_session`,
>    `harness_session_id_required_measured`, `header_not_honored` or
>    `stale_build`, and `REMEDY_FAILED detail=build_current` or `detail=deliberate_exclusion`. Publish the
>    precondition and its remedy instead of the negative. Every other line
>    shows nothing either way: `UNKNOWN`, `NO_REMEDY_PROBE` (no probe ran),
>    `REMEDY_FAILED detail=orient_refused` (the probe's own call was
>    refused), a detail this list does not name.
>
> Where no census tool is reachable at all, a route negative cannot be
> settled and is UNVERIFIED.
> Your deployment's reference documentation names where these tools are
> installed and how to invoke them.
>
> A stamp counts only when the tool EMITTED it on this box; a line you typed,
> however well-formed, is not evidence. It counts only beside the negative it
> is offered for: a census only for a negative about the route it names —
> never a refusal, never one in a sentence naming a coord tool — and only
> when censuses cover every route that negative names; a `FLOOR-CLAIM:` for
> a door or credential negative with no refusal in it — and every negative
> in the text, clause by clause, needs its own. A 401, 404 or 405 on ONE spelling of
> ONE host is a sample, not a search: `/api/v1/memory` refuses on
> `coord.qontinui.io` and answers on `api.qontinui.io`. `_routes` is not a
> census either — of the five `user_id`-bearing credential doors (roster in
> `knowledge-base/qontinui-specific/coord-gates-and-access.md`), "three of
> them are not routes at all, and one of them (door 5) is a file on local disk
> that no route census, `_routes` enumeration or allowlist read can surface."
> So **a credential-door class-negative is settled by probing the roster,
> never by enumerating a surface**, and a report that could not probe a
> member says `UNKNOWN (door N unprobed)` for it rather than folding the miss
> into a class verdict. A claim without accepted evidence is **UNVERIFIED and
> is not recorded** — not as a finding, not as a memory, not as a plan
> premise. The publication-time capability-negative gate quotes this very
> block as its deny message.
<!-- detector-reach-fence:end -->

**NEVER report a gate as registered without a returned `gate_id`.** A silent "no
such tool" — or any response missing the `gate_id` — must never read as success.

**And the other mask:** a call that returns **`"Command failed with no output"`**
is a *dead cached transport*, not a masked tool — the tool is present, so the
fallback above never triggers. Presume the registration **LOST** (8 of 8 such
writes were adjudicated lost 2026-07-26, four of them `coord_register_gate`),
run **`/coord-revive`** for a typed verdict naming the live door, re-issue there,
and verify by read. This matters most at `/blocked`: a session closing on a gate
it wrongly believes it set leaves the blocker unwatched with nobody left to
notice. Canonical: `_gate-registration` → "Dead-transport honesty".

## Step 6 — If this session IS a gate continuation, say so on the gate

A continuation is spawned to *do* something, and coord records what came of it
on the gate's `continuation_consumed_outcome`. The runner writes only
`spawned` / `spawn_failed` there, the instant the spawn attempt resolves — that
answers *"did a terminal appear?"*, never *"did the work happen?"*. **The
spawned session is the only actor that can answer the second question**, and by
the time `/blocked` fires the honest answer is `work_abandoned`: this session is
stopping incomplete, and the gate it was spawned from must not read as if the
work landed.

**The precondition is two environment variables, and you read them BY NAME:**

```bash
GATE_ID="$(printenv QONTINUI_GATE_ID)"
GATE_DEVICE_ID="$(printenv QONTINUI_GATE_DEVICE_ID)"
```

Never an `env` dump. The session environment carries plaintext passwords, and
the habitual `JWT|KEY|TOKEN|SECRET` redaction filter matches no variable named
`PASSWORD` — the same rule `/whereami` applies to `QONTINUI_RUNNER_CONTEXT`.

The runner injects both **only for a genuine gate continuation.** coord's
payload slot is overloaded: a work-unit DAG dispatch reuses the same frame with
a `dispatch_id` and has **no `coord.gates` row at all**. So **either variable
absent means there is no gate to report to — skip this step silently.** Never
guess a gate id, and never substitute a device id from another source: the
outcome UPDATE carries `AND continuation_consumed_by = $3`, so a device id that
is not the consuming one writes nothing and tells you nothing.

**The call.** This is coord's unauthenticated device-keyed data-plane ack, so it
carries no bearer (`$COORD_HTTP_URL` defaults to `https://coord.qontinui.io`):

```bash
curl -sS -X POST \
  "$COORD_HTTP_URL/coord/gates/$GATE_ID/continuation-consumed" \
  -H 'Content-Type: application/json' \
  -d "{\"device_id\":\"$GATE_DEVICE_ID\",\"outcome\":\"work_abandoned\",\"detail\":\"<one line naming what you are waiting on>\"}"
```

`detail` is **one line** — coord keeps its first line, trimmed, to 200 chars,
and discards the rest. Spend it on the blocker and the `gate_id` you just
registered in Step 5, e.g. `blocked on CI green for qontinui-web#1712, gate
3f1c8a02`. That is what a later reader gets instead of this transcript.

**Read the response — the 200 is not the answer, `outcome_recorded` is.** coord
echoes what it actually persisted, and `normalize_consume_outcome` persists
`work_abandoned` as `work_abandoned: <your first line>`, so match the **prefix**
— never equality on the bare marker. A non-2xx, a missing `outcome_recorded`, or
a value that is not the one you sent is **a failure to report**, and Step 7 says
so. A producer that reads a 200 as success is the silent-success defect this
route was fixed to expose.

**One transition, and yours is the authoritative one.** coord permits exactly
one `spawned → work_*` move and refuses `work_* → work_*`. A refusal here
therefore means an outcome already stands: if this same session posted
`work_completed` earlier (`/implement-plan` Step 6, `/unattended` Step 4.5),
that is the intended ordering and not a failure — report which value stands and
move on. The runner's own PTY-exit fallback fires after you and is refused the
same way, by design.

**Best-effort, never blocking.** A missing variable, an unreachable coord or a
refused write must never block the registration in Step 5 or anything else this
session owes. It is *reported*, never swallowed.

## Step 7 — Report

In your session-close report, list for each blocker either:

- **registered** — the predicate kind, the human-readable condition, the
  `clearance_audience`, and the **returned `gate_id`**; or
- **not a gate** — the blocker has no observable trigger; left in the report as a
  plain blocker; or
- **new predicate kind needed** — a real observable trigger exists but no current
  kind expresses it; interim `operator_approval` registered (with its `gate_id`),
  plus the proposed `<shape>`.

**And one line for Step 6**, whenever this session was a gate continuation:
the `gate_id` it reported against and the `outcome_recorded` coord echoed back —
or **"work outcome NOT reported"** plus the failure you actually saw (variables
absent, a non-2xx, a mismatched echo — or coord unreachable, which is only ever
the `FLOOR-CLAIM: verdict=FLOOR` block that `bash <session-workdir>/.claude/skills/coord-revive/coord-revive.sh --floor-claim`
printed, pasted verbatim, never the bare phrase). "Not a continuation" is
also an outcome: when both variables were absent, say the step did not apply
rather than leaving the reader to guess whether it was skipped or failed.

(Optional convenience: you MAY mirror what you registered into a `## Gates` block
in the plan file for the operator's eyeballs — but **coord is the source of
truth**; never require the block, never read it back as authoritative.)

---

*(Canonical registration spec: `_gate-registration` — keep this procedure and its
predicate-choice table in sync with that file and the consumer-skill copies.)*
