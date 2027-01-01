---
description: One transport-agnostic door to register, attest, or withdraw a coord gate — runs the native MCP tool, an auto-discovered loopback proxy (JSON-RPC), REST writes through the runner's proxy-nonce write forwarder, or coord's generic remote MCP door (POST /mcp, device JWT), plus four residual file-independent credentials (an in-process proxy nonce minted from the local runner, which is the only mint that answers on a headless box; then a device JWT from the runner's UI Bridge; then an acting-bearer mint from $COORD_AGENT_JWT; then Step 4b's bootstrap credential (register only), an anonymous POST /agents/credential that needs no runner at all) — so you never touch ports, nonces, or proxies. Use it whenever coord_register_gate is not a visible tool.
argument-hint: "register|attest|withdraw [args]"
allowed-tools: Read, Bash, Glob, Grep, ToolSearch
---

# Gate — set, attest, or withdraw a coord gate over whatever transport works

`/gate` is the **single executable front door** for coord gate registration,
attestation, and withdrawal. You describe the gate; `/gate` figures out *how*
to reach coord —
native MCP tool, the loopback proxy (MCP JSON-RPC), REST through the runner's
proxy-nonce write forwarder, or coord's generic remote MCP door
(`POST $COORD_HTTP_URL/mcp`, device JWT) — and reports which transport it used
plus the returned `gate_id`. You never have to know about ports, nonces, or
which JWT the session holds.

**Be honest about the cascade's shape:** Steps 2 and 3 BOTH key off the **proxy
nonce** (`X-Coord-Mcp-Proxy-Key`, or `Authorization: Bearer <nonce>` on configs
written after the Phase 2 header move — accept BOTH) from the same `.mcp.json` file family — Step 2
speaks MCP JSON-RPC through it, Step 3 speaks REST through the runner's write
forwarder with it. **Two** credential sources are independent of that file
family, and Step 3's residual covers all of them: an **in-process proxy nonce
minted from the local runner** (`POST /coord-mcp/provision-session`), an
explicitly exported `$COORD_AGENT_JWT`, and a **device JWT minted from the local
runner's UI Bridge** (`:9876`), which holds no secret at rest.
One further credential source is independent of the runner ENTIRELY: **Step
4b's bootstrap credential**, an anonymous `POST $COORD_HTTP_URL/agents/credential`
whose only input is a `device_id` read off disk. Every mint listed above is
minted BY the runner — the nonce mint in-process, the UI-Bridge device JWT
through its WebView — so one wedged runner takes them all down together. That
rung is the one that survives it, and it is the only one that does.
The cascade therefore buys protocol redundancy AND genuinely independent
credential paths. **Step 4 is the one rung that is a genuinely different
transport** — `POST $COORD_HTTP_URL/mcp`, coord's whole MCP tool surface over a
single device-authed HTTPS POST with no session handshake — rather than another
spelling of the same two. It is also the only rung not limited to hand-written
routes, which matters for the ~14 coord writes that have no REST twin at all.

⚠️ **On a HEADLESS runner only ONE of those mints can answer.** Every
`/ui-bridge/*` route is a frontend proxy — it bounces the request through the
WebView to reach the Rust process that holds the credential — so on a runner
reporting `frontendState: "window_missing"` the UI-Bridge mint returns HTTP 500
after a 10s timeout, and re-wording it as an `invoke` does not help (measured:
504 after a full 30.0s). The nonce mint runs entirely in-process and is
unaffected, which is why it is listed FIRST. **Read `/health.frontendReady`
before concluding anything from a mint timeout** — never the timeout string,
which cannot tell a WebView-less runner apart from one that is merely slow to
boot its WebView. A dead transport is not an absent credential, and reporting
one as the other is the failure this cascade was repaired to stop.

⚠️ **A stale `.mcp.json` family does not exhaust the cascade.** Measured
2026-08-19: all **14** candidate `.mcp.json` files answered `401` (the runner had
rotated its nonce), `$COORD_AGENT_JWT` and `$COORD_DEVICE_JWT` were both unset,
and `~/.qontinui/coord-device-jwt` was absent — yet the runner on `:9876` was
healthy and minted a working device JWT on the first try, which carried a
work-unit upsert and a gate registration straight through to
`https://coord.qontinui.io`. An earlier revision of this file called
`$COORD_AGENT_JWT` "the **only** credential source independent of the file
family", which would have sent that session to Step 5's honest-failure report
with a credential sitting one call away. Absence of a nonce is not absence of a
credential.

This skill is the **executable implementation** of the canonical spec
`_gate-registration` (predicate kinds, anchor derivation, `clearance_audience`,
masked-tool honesty). `_gate-registration` stays the spec of record; this is the
door. Keep the two in sync. `/blocked` is the **session-close** procedure (it
calls this same registration); `/gate-sweep` *reports* open/closed gates — both
distinct from `/gate`. Do not merge them.

> **If `coord_register_gate` isn't a visible tool in this session, that is not a
> dead end — run `/gate`.** A masked or absent MCP tool is exactly what the
> cascade below is for.

> **Different failure, different door: if a coord MCP tool was VISIBLE and its
> call returned `"Command failed with no output"`, run `/coord-revive` first.**
> That string is the client's undifferentiated mask for a dead cached transport
> (evicted proxy key, dead port, credential refresh, timeout) — the tools stay
> listed, so it does not read as masked and the cascade above never triggers.
> **Treat such a write as LOST, not slow:** 8 of 8 prod-adjudicable "no output"
> writes were adjudicated lost on 2026-07-26, four of them `coord_register_gate`
> — i.e. this failure lands squarely on the gates `/gate` exists to set.
> `/coord-revive` replaces the mask with a typed verdict and names the door that
> is live right now; re-issue over that door, then **verify by read**. A retry's
> success is never evidence the original landed.

## Arguments — `$ARGUMENTS`

- `register [condition…]` — register a gate (default if a sub-verb is omitted).
- `attest [gate_id|condition…]` — attest an OPEN agent-audience gate you have just
  satisfied.
- `withdraw <gate_id> "<reason>"` — cancel a gate **you registered** that is
  erroneous/superseded (see "Withdraw" below — **LIVE**: coord PR #1247 landed,
  so an erroneous gate no longer has to wait for operator dismissal).

If you arrive here without explicit args, infer the action from context: you are
**deferring/blocking** work on an observable condition → `register`; you just
**completed** the work a gate was watching → `attest`; you registered a gate
this session that turned out **wrong/superseded** → `withdraw`.

---

## Part A — build the typed gate (transport-independent)

Do this first, regardless of which transport ends up carrying it.

### A1. Pick the predicate kind (the forcing function)

`coord_register_gate` deserializes input into a **typed `GatePredicate`** and
**rejects kind-less prose**. Map what you wait on to exactly one kind:

| What you are waiting on | Predicate kind | Shape / notes |
|---|---|---|
| A PR merging | `pr_merged` | `{repo, pr_number}` — works on coord-orchestrated repos too: since the land-aware `pr_merged_verdict` shipped it clears from coord's OWN ff-land provenance (`close_cause`), not a GitHub merge event, so the clear can lag GitHub's close slightly. Registration emits an informational steer, not a rejection. (The older "never fires on a coord-orchestrated repo" advice is STALE — corrected 2026-08-03 against `gates.rs` `pr_merged_verdict`.) ⚠️ If what you are really waiting on is a DEPLOY, this is the weaker predicate — see the deploy-order row below. A **work-unit-anchored** registration whose `phase_name` says so answers with a non-blocking `deploy_order_predicate_weaker:` steer; a **claim-anchored** one (`claim_kind` + `resource_key`) has no `phase_name` for the steer to read — coord refuses that field without a `work_unit_id` — so it gets **no steer at all** and the predicate choice is entirely yours. Both refusal and steer ship in qontinui-coord#2315, LANDED on coord `main` 2026-09-21 (`72c50b3f`) — landed, not necessarily serving, which is this row's own subject. |
| Work landing on main of a **coord-orchestrated repo** | `commit_live` | `{repo, commit_sha, on_ref?}` — ancestor-of-main check; anchor a **post-land main SHA** (or use `unit_status` — **not `file_exists`, which is broken**), NEVER the pre-land branch-head SHA — rebase-land rewrites SHAs and the gate rots open |
| A specific **device's running build** being at-or-past a SHA | `runner_served_sha` | `{device_id, repo, expected_sha}` — device-scoped, and NOT interchangeable with `commit_live`: `commit_live` only checks repo-main ancestry (the code has landed), while `runner_served_sha` checks that THAT device's currently-running binary is at-or-past `expected_sha` (the code has been rebuilt onto). Stays `open` while the commit has landed but the device hasn't restarted onto it — `verdict_reason` names the device's current build id when open (e.g. "device `<id>` is serving `<build>`, not yet at-or-past `<sha>` ... runner has not rebuilt onto the target"), which is the read-back signal for "still on the old build." Registered live 2026-09-02 (plan `2026-08-31-coord-mcp-credential-selection-by-binding-provenance`); missing from this table until then. |
| **Verify a runner fix once the device serves it** | `runner_served_sha` + a typed `continuation` | `{device_id, repo, expected_sha}` plus `continuation {action:"run_skill", skill, hint, target_device_id, repos}` and an `expires_at`. It replaces the `[VERIFICATION:PENDING]` output-text marker the runner deleted: output text never schedules verification. Register BEFORE the device rebuilds (a `continuation_dropped_born_cleared:` response means verify now, in-session); the `hint` opens with a device-identity guard, worded to run BEFORE the skill, because `target_device_id` is only a preference (canonical: `_gate-registration` → "Predicate choice guidance") |
| A **fault firing** (an alert going open) | `alert_open` | `{alert_kind, alert_key?, alert_id?}` — clears while a `coord.alerts` row of `alert_kind` is UNRESOLVED: *"resume when X breaks"*, not *"resume when X is fixed"* (the negated form was deliberately not added). `alert_key` narrows to one watcher's dedupe key, `alert_id` to one episode — and a resolved/absent/wrong-kind `alert_id` REGISTERS `misconfigured` rather than being refused, so read the verdict back. The evaluator never returns `Failed`, but the sweep's unevaluable escalation still can, from outside it. Omit `tenant_id` — coord stamps it; another tenant's is refused, your own is accepted. Landed qontinui-coord#2239, 2026-09-19 (canonical: `_gate-registration`) |
| A deploy going healthy | `deploy_healthy` | `{service, expected_rev}` — BOTH required; clears only when the service is healthy AND the deployed rev includes `expected_rev` (fail-closed if the deployed rev is unknown). `service` is an EXACT vocabulary, not free text — **`coord` or `web`, no variants**: not `qontinui-web`, not `qontinui-staging/web` (the target coord's own `coord_query_release_state` prints). The predicate conjoins three independently-implemented lookups that normalize differently, and the health one does raw `==` on an alert key's final `:`-segment, so a near-miss spelling names an observation but no alert and the health half is SILENTLY SKIPPED. Coord refuses an unresolvable `service`, and a blank `expected_rev`, at the door — **once the coord that answers you is SERVING qontinui-coord#2315**, which landed on coord `main` 2026-09-21 (`72c50b3f`) but whose deployment is a separate fact this file cannot state; read `coord_query_release_state` for `coord`. Until it does, a near-miss spelling is accepted and silently half-evaluates. Canonical: `_gate-registration` → "Merged is not deployed" |
| **Repo A must not ship until repo B's change is LIVE on the serving backend** | `deploy_healthy` | **not `pr_merged`** — merged is not deployed. `pr_merged` is a fact about a pull request and has no unknown arm; a rollback leaves it cleared TERMINALLY while the backend no longer carries the code. Set `expected_rev` to the landed commit of the upstream half. Where coord does not observe the service at all, `deploy_healthy` cannot see it — use `commit_live` or `runner_served_sha` and say in the phase text which weaker thing you are gating on. Canonical: `_gate-registration` → "Merged is not deployed" |
| A claim going terminal | `claim_terminal` | claim-anchored (`claim_kind`+`resource_key`) |
| A human decision / judgment | `operator_approval` | `{prompt}` — cleared by an operator decision; closed-list decisions and on-page verification only (see `_gate-registration` → "Sensitive-work rule"); the human escape hatch |
| CI going green | `ci_green` | `{repo, head_sha}` — a FIXED head SHA, not a branch name: the evaluator matches `coord.pr_check_runs_latest` rows BY head SHA, so a branch name matches nothing and the gate stays open forever |
| A **PR's** CI going green across pushes | `pr_ci_green` | `{repo, pr_number}` — the HEAD-FOLLOWING sibling of `ci_green`: it re-resolves the PR's head from `coord.repo_branches` on every sweep, so ONE `gate_id` (and any continuation on it) survives a rebase, a fix commit or a regenerated artifact, clearing when CI is green on whatever the head then is. **A red head is `Open` with a loud reason, never `Failed`** — the only terminal arms come from the PR lifecycle: merged/ff-landed clears it, closed without a land record fails it. Choose it over `ci_green` whenever the PR may need a NEW head before it goes green — `ci_green` pins one `head_sha` and goes terminally `Failed` on a red check, so a `ci_green` gate on a head that gets replaced can never clear and wakes nobody. The field is `pr_number`, not `pr` (one spelling with `pr_merged`). Declared by qontinui-coord `GatePredicate`; missing from this table until 2026-09-25. |
| A **PR's** CI going RED (settled) at its current head | `pr_ci_red` | `{repo, pr_number}` — the HEAD-FOLLOWING inverse of `pr_ci_green` (same head re-resolution, same `pr_number` spelling): clears once every check at the PR's CURRENT head is completed and at least one is non-passing — **settled** red, not any red, so it never wakes a session to fix a run still in flight. **It stays `Open` while main is red on a workflow also failing at the head** (reason `main_red_same_workflow`; `main_red_repo_level` when the head's workflow set is unknown) — that red belongs to coord's red-main lane, not the author. A PR that LANDS withdraws the gate (`withdrawn`, reason `pr_landed_watch_moot`): no continuation fires and nothing pages, because a land is the watch's happy outcome; closed without a land record is `Failed`, as for `pr_ci_green`. One-shot: it clears once, so a fix-and-rewatch loop re-registers it and caps its own rounds. **An open `pr_ci_red` gate with a `RunSkill` continuation is the author's CLAIM on the fix**: coord's `stuck_ci_red` fixer lane and its `ci_rework` mailbox delivery hold for it — bounded: while the gate is open and for `COORD_PR_FIX_GATE_HOLD_SECS` (default 7200) after it clears, then the fixer lane resumes as the backstop. A `NotifyOnly` gate claims nothing. Declared by qontinui-coord `GatePredicate` from plan `2026-10-02-a-red-or-conflicting-pr-cannot-trigger-a-gate-continuation-and-delivery-ignores-context-cost` Phase 1; a coord build predating it refuses the kind at registration. |
| A **PR** starting to conflict | `pr_conflicting` | `{repo, pr_number}` — HEAD-FOLLOWING, like `pr_ci_red`: clears when the PR's CURRENT head is conflicting by coord's one shared definition (`mergeable IS FALSE` or `merge_state_status = dirty`, `pr_merge/conflicting_now.rs`). Same terminality: landed → `withdrawn` (`pr_landed_watch_moot`, no continuation, no page); closed unlanded → `Failed`; one-shot. **It lets a waiter LEARN of a conflict — a stacked child, a session whose plan depends on the PR — and is never a claim on fixing it**: conflict timing stays coord's, so the gate never holds coord's conflict detectors (land-conflict, conflicting-unproposed, the merge-conflict sweep). A `RunSkill` continuation dedups against coord's fixer: it checks coord's dispatch records first and marks the head; if coord already dispatched one, the spawn degrades to notify (`deduped_by:<path>`). Declared by qontinui-coord `GatePredicate` from plan `2026-10-02-a-red-or-conflicting-pr-cannot-trigger-a-gate-continuation-and-delivery-ignores-context-cost` Phase 1; a coord build predating it refuses the kind at registration. |
| A published GitHub Release catching up with its `v*` tag | `release_in_sync` | `{repo?}` — a repo's published GitHub Release is in sync with its latest `v*` tag; `repo` defaults to `qontinui/qontinui-runner`, so a bare `{}` gates the runner installer, and when present it must be `owner/name` (a bare slug is refused). It reads the release observer's PERSISTED observation, not a live probe: `in_sync` clears; `in_flight` (building / inside grace) and `unknown` stay `Open` quietly; `stale` (tag pushed, nothing published past grace) and `failed_deploy` (a stuck DRAFT) stay `Open` with a LOUD reason and self-heal when the release is fixed; only `rolled_back` (a published release un-published or deleted) is `Failed`. Declared by qontinui-coord `GatePredicate`; missing from this table until 2026-09-25. |
| A branch becoming safe to delete | `branch_reapable` | `{repo, branch, pr_number?, merged_at?, grace_secs}` — clears once the grace window since `merged_at` (default: registration time) has elapsed AND no live `branch_name` claim, no non-terminal `coord.agent_worktrees` row, and no open/draft PR basing on it remain; coord's reap worker then DELETES the ref. `grace_secs` has NO default at this door — pass the reap-on-merge hook's window (2100s today) unless you mean otherwise. You rarely register one: the reap-on-merge hook registers it on PR close/merge for a branch with session coverage (a claims-audit row, an `agent_worktrees` row or a `Session-Id:` trailer); an uncovered branch gets an `operator_approval` gate instead, so do not assume every closed PR's branch is being watched. **Every guard is a LIVENESS check, none a landedness proof** — a hand-registered PR-less one (`pr_number` omitted) is YOUR assertion that the branch's content already landed (e.g. by `land-evidence.sh`), which coord does not verify before deleting. The door refuses `main` / `master` LITERALLY (it has no webhook payload to learn the real default branch, so a repo whose default branch has another name is NOT protected there) and coord's scratch prefixes `merge-candidate/`, `merge-candidate-spec/`, `speculative/`, as well as a non-`owner/name` or padded `repo`, a blank `branch` and a non-positive `pr_number`. Declared by qontinui-coord `GatePredicate`; missing from this table until 2026-09-25. |
| A git ref/tag appearing | `ref_exists` | the ref (refs, **not** file contents) |
| A metric crossing a threshold | `metric_threshold` | `{metric, labels, op, value, window_secs?}` — name `labels` explicitly |
| A plan held by the **repo-intake cap** (`/implement-plan` Step 0.47 HOLD or `repo_intake_unknown`) | `repo_intake` | `{repo}` — clears when the repo's intake read says LAUNCH; stays open on HOLD and UNKNOWN, never `failed`; tenant comes from the row. Proposed in qontinui-coord#4694, so whether the coord answering you serves it is a read (`coord_check_gate_predicate`); when it is not served, register `time_elapsed` `{duration_secs: 86400}` instead (canonical: `_gate-registration`) |
| A phase held by an **isolation `wait`** (allocate or `coord_explain_isolation_decision` answered `isolation.mode: wait`) | `allocation_available` | `{device_id, repo, build_required?, build_target?, footprint?, footprint_confidence?, placement_dir?, settle_secs?, backstop_at?}` — replays the refused request on that device (one gate per requested repo; `allocate-worktree.sh --dry-run` prints the body to copy); clears after `settle_secs` of headroom or at `backstop_at` (default now + 24 h, at most seven days); unreadable or stale reads, and a host-memory read coord cannot grade yet, wait through to the backstop, only a structural fault (no device row, undecodable device tenant) is `failed` — fix it and register afresh. Set the continuation's `target_device_id` to `device_id` with `pin: "strict"` (alone it is only a preference); no `time_elapsed` sibling, and no bare `time_elapsed` re-check instead unless the coord answering you refuses the kind (canonical: `_gate-registration`; procedure: `/implement-plan`'s `isolation.mode` … `wait` arm) |
| A time window / burn-in elapsing | `time_elapsed` | `{since (default now), duration_secs}` |
| **A vetted plan that is ready, dispatchable work** | `unit_ready` | `{work_unit_id, ready_status}` — auto-clears when the unit reaches `ready_status` + sibling gates cleared; **NOT** `operator_approval` |
| The WHOLE alembic chain applied to the serving database (database-wide) | `migration_at_head` | `{schema: "coord"}` — reads coord's PERSISTED schema observation, not a live probe. `schema` is a constant guard (any value but `"coord"` sits `Open` forever), and a gate registered before coord's observation reflects the new chain head is born cleared (canonical: `_gate-registration` → the SCHEMA-change traps; *What "born cleared" means*). For ONE table/column, use `schema_object_exists` below |
| A specific **schema object** (table or column) existing on the database coord itself is connected to | `schema_object_exists` | `{schema, object, column?}` — `information_schema` tables/columns only; no `constraint`/`index` arity (a name there silently probes a nonexistent table and sits `Open` forever), a **view** reachable via the table arm. found → `Cleared`; definitive empty → `Open`; failed read → `Indeterminate{reason}`, stored as the `open` tag — read `verdict_reason`, not the tag. `schema` is not pinned to one value; name it. |
| Infra drift / active-negation clearing | `infra_drift_clear` | `{}` — live infra observer |
| A repo file / workflow / migration file existing | `file_exists` — **usable again.** The 2026-08-05 fleet-wide 403 was root-caused and FIXED by coord `e6f486b8` (2026-08-15), which is deployed; a live re-probe on 2026-08-31 registered `201` and cleared. Residual: that probe was one PUBLIC repo — re-probe before relying on it against a private one. | `{repo, path, on_ref?}` — file contents/presence |
| A specific change landing in a file that ALREADY exists | `content_matches` | `{repo, path, pattern, on_ref?}` — clears when the Rust regex matches the decoded file (pattern ≤512 bytes; `^`/`$` are line anchors; `(?s)` to span lines). A non-compiling or empty-matching pattern is refused at registration; a file not there yet stays `open`, a file over ~1 MB evaluates `misconfigured`. Anchor on something distinctive to the change. Prefer `file_exists` when the change creates the file. Pre-flight with `coord_check_gate_predicate`. |
| A coord data count crossing a bound | `sql_count` | `{query_id, op, n}` — whitelisted `query_id` only (`devices_null_tenant`\|`open_gates`\|`draft_plans`), never raw SQL |
| An umbrella plan (work unit) reaching a status | `unit_status` | `{work_unit_id, status}` — reads the work unit's `status` |
| Another, cross-anchor gate clearing | `gate_cleared` | `{gate_id}` — composition |
| Sensitive / security / credential / billing | **not a predicate choice** — pick by what you wait on; proceed + notify | `_gate-registration` → "Sensitive-work rule" |

**`unit_ready` vs `operator_approval` — do not mismodel a work queue as a human
decision.** Ready, dispatchable, vetted work is `unit_ready`
(`{"kind":"unit_ready","work_unit_id":"<uuid from upsert>","ready_status":"vetted"}`).
`operator_approval` is for genuine human decisions only.
⚠️ Transition the unit FIRST, then key `ready_status` on `vetted`. The upsert that
created the unit made you its owner, and an owner may not attest an **Attested**
value (`vetted`/`superseded`/`obsolete`) without an `independence` declaration, so
a `vetted` key is satisfiable only by a transition that carries one.
`/vet-plan` §5.4 sends ONE `→ vetted` call carrying that declaration. On a refusal
it leaves the status unchanged and reports the attestation owed — there is no
fallback status — and registers NO `unit_ready` record gate: a `vetted` key over a
unit that never reaches `vetted` pins open forever. The debt's record is coord's
own auto-registered `attestation:vetted` gate.
(Canonical: `_gate-registration`
→ "`unit_ready` vs `operator_approval`".) **No kind fits?** Either it is a real human
decision → `operator_approval{prompt}`, or it has **no observable trigger** → it
is *not a gate*; leave it in your report. Never register prose as a predicate.

> ⚠️ **Probe before you re-derive a predicate's behaviour.** Two rows of the
> table above are corrections of a mechanism this command once asserted as fact
> — `pr_merged` *"never fires on a coord-orchestrated repo"* (STALE since
> 2026-08-03) and the `file_exists` fleet-wide 403 (root-caused and fixed by
> coord `e6f486b8`, re-probed live 2026-08-31) — and both were re-derived from
> scratch by sessions that could have been told. Before you write *"this
> predicate kind is broken / never fires / cannot be evaluated here"* into a
> report, a plan or a gate's withdraw reason, call **`coord_recent_findings`**
> with `topic: "coord-gates"`, or with the `resource_keys` of the plan and repo
> you are about to gate. `coord.findings` is pull-by-relevance — nothing pushes a
> finding at you, so a session that never asks is told nothing, and its guess
> lands in the report looking exactly like a measurement.
>
> ⚠️ **`resource_keys` and `topic` are OR'd, not AND'd — passing both WIDENS the
> read.** coord's `recent` matches *keys-overlap* **OR** *topic-equals* as one
> disjunction, not a conjunction (qontinui-coord `crates/coord/src/findings.rs`,
> `recent`; the predicate is quoted verbatim there — it is **not** quoted here on
> purpose, because a positional-parameter marker in a slash-command body is a
> harness argument placeholder and gets substituted out from under you at
> injection time). There is no way to ask for *"findings about these keys,
> **within** this topic"*; intersect yourself if you need it. When the tool is masked or its transport is dead, the
> twin is `GET $COORD_HTTP_URL/coord/agent-findings?topic=…&resource_keys=…`,
> driven by the credentials Part B already builds — same query, same OR. Read
> `available` **before** `count`: `available: false` is **UNKNOWN**, not "no
> finding was filed" [policy: `verification-and-evidence`
> `silent-empty-is-unknown`].
>
> This gates the CAUSE, never the OBSERVATION. *"registration answered
> `initial_verdict_reason: <text>`"* is a measurement and is always reportable.
> *"this predicate kind cannot be evaluated on this repo"* is a mechanism, and is
> not — until you have asked.

### A2. Derive the anchor (zero user input)

Every gate needs exactly ONE anchor:

- **Plan-anchored (usual):** `(work_unit_id, phase_name)` — a plan tracked as a
  work unit.
  - `work_unit_id` — the MCP tool **`coord_work_unit_upsert`** where this session
    has it, else its REST twin
    `POST $COORD_HTTP_URL/coord/work-units/upsert`, with `{ "slug":"<stem>",
    "title":"<plan H1>" }` (idempotent on slug = plan filename stem) → **capture
    `work_unit_id`** (a UUID) from the response, OR
    `GET $COORD_HTTP_URL/coord/agent-work-units/<slug>` to read an existing id.
    This UUID — not the slug — is what the `unit_ready`/`unit_status` predicates
    take.
  - This is a **separate FIRST call**: the `register-gate` route does NOT upsert
    (it 404s `work_unit_not_found` if the slug is absent).
- **Claim-anchored:** `(claim_kind, resource_key)` — only when the gate is bound
  to a specific coord claim, not a plan phase. **Never anchor a "watch / babysit
  this OPEN PR" continuation on `claim:pr:<owner>/<repo>#<n>`**: coord's auto-PR
  hook registers (on PR open, when enabled) its own open `pr_merged` gate on
  that exact anchor, so your cleared continuation is held until the PR lands
  while `will_dispatch` still reads `true`. Use a work-unit anchor or a
  non-`pr` `claim_kind` (e.g. `babysit`). `/babysit-prs` lineage gates use
  `claim_kind: "pr"` with `resource_key` `<owner>/<repo>#<n>:babysit-lineage`.
  That is a different key from the hook's anchor, and that command's Step 2
  item 4 says why.
  Canonical: `_gate-registration` → "Anchor derivation (zero user input)".

> **The work-unit WRITES are device-authed — no more upsert wall.** The work-unit
> upsert + register routes live on coord's `require_jwt` sub-router, so a **device
> JWT** (the proxy/HTTP-acting transports' identity) resolves `tenant_id`
> server-side and CAN upsert + register — the old "a device principal cannot upsert
> `coord.plans`" wall is gone. **The reads are on a different path:**
> `GET /coord/work-units/<slug>` is the operator dashboard's `TenantId`-tier route
> and answers a device JWT with **403 `tenant_not_resolved`** — read through the
> device-authed door `GET /coord/agent-work-units/<slug>` instead (it returns
> `{work_unit, recent_history, citations}`). If for some reason you still cannot mint/resolve a
> `work_unit_id` (no JWT reaches coord at all), do NOT block — anchor on a
> **`file_glob` claim** instead: `claim_kind: "file_glob"`,
> `resource_key: "<plan-or-file path>"`, and note in your report that it is
> claim-anchored on the path rather than plan-anchored.

`$COORD_HTTP_URL` defaults to `https://coord.qontinui.io`. Tenant **always**
derives server-side from the JWT — never pass a tenant argument.

### A2b. Which tenant: the one that OWNS the repo the gate is about

"Tenant derives from the JWT" means **the credential you send IS the tenant you
write under**. On a device bound to several tenants, that tenant is often the
wrong one.

Measured on 2020Dell on 2026-10-18 (the device is bound to `meryts-2-0` and
`qontinui`):

- A session started at the workspace root had a native coord-mcp whose runner
  reported `tenant_source: unpinned-default`.
- That runner held one credential slot, for `meryts-2-0`.
- So every gate the session registered about a `qontinui/*` repo landed under
  `meryts-2-0`.
- The owner tenant's readers could not see those gates. They had to be
  withdrawn and re-registered by hand.

The fix is plan
`2026-10-18-a-dispatched-continuation-strands-on-a-role-closed-target-and-a-multi-bound-device-writes-gates-under-the-wrong-tenant`.

**When this section applies.** It applies to any gate that names an
`owner/name` repo, either as a predicate `repo` or as an `owner/name#N`
`resource_key`.

**Known gap.** A plan-anchored gate whose predicate names no repo, such as
`deploy_healthy`, is not covered. It still writes under the session's default
tenant.

**A2b.1: prove the owner** before Part B:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/coord-owner-call.sh --repo "<owner/name>" --prove
```

The script prints its verdict on stdout as five fields (with `--call`, the
response body follows them):

- `owner_state`
- `owner_tenant`
- `bearer_src`
- `bindings_count`, which is a number or `UNKNOWN`
- `multi_bound`, which is `0`, `1` or `UNKNOWN`

It is stateless. Each run proves the owner again, stages that tenant's bearer in
a private temp dir, and deletes it on exit. Run it from the real cwd, with the
real workspace root substituted for `<workspace-root>`.

**A2b.2: act on its exit code.**

- **Exit 0 (proven, and a device-JWT bearer is in hand).**
  1. Read the tenant the native door acts as with the **`coord_query_identity`**
     tool (`tenant_id`), when that tool is visible.
  2. If it equals `owner_tenant`, register with Part B **Step 1 only**. If
     Step 1 fails, do **not** fall to Steps 2-4b. Those rungs pick credentials
     that are never checked against the owner. Use the script instead, as in
     step 3.
  3. If it differs, or there is no native door to ask, **skip Part B
     entirely**. Register through the script, in this order. Each step is an
     independent call under the same owner:
     - **Plan-anchored gate only, first:** run `coord_work_unit_upsert` through
       the script, so the unit is created in the owner's tenant.
     - **Register:** run `--call coord_register_gate` with the arguments object
       Step 1 would take.
     - **Read back:** run `--call coord_gate_inspect '{"gate_id":"<id>"}'`. A
       read made under the session's own credential cannot see a gate in
       another tenant: coord answers "not found".

     ```bash
     bash <workspace-root>/qontinui-claude-config/scripts/coord-owner-call.sh --repo "<owner/name>" \
       --call coord_register_gate '<the coord_register_gate arguments object>'
     ```

     Report the carrying rung as **"A2b (coord-owner-call over Step 4's
     door)"**. On `--call`, three exit codes mean something other than success:
     - **Exit 5:** coord reported an error or a refusal. The body is on
       stdout; read it, and verify by read if the body does not settle whether
       anything was written.
     - **Exit 6:** the door failed, so the write is UNKNOWN. Verify by read
       before you re-issue.
     - **Exit 2:** the arguments were invalid, and nothing was sent.
- **Exit 3 (not proven: refuted or unknown).**
  - **`multi_bound=0`:** register over Part B, and say in your report that the
    owner was `refuted` or `unknown` (quote `owner_state`). The device has one
    tenant, so there is no other tenant the gate could have belonged to.
  - **`multi_bound=1` or `UNKNOWN`:** **do not write.** The library's contract
    is that a caller with no proven owner acts under no tenant. Part B's
    default credential is exactly the wrong-tenant write this section exists to
    stop. Report Step 5's honest failure, and quote the script's stderr.
- **Exit 4 (proven, but the only credential this box could get for the owner
  is a bootstrap mint).** The owner is known; only the script's own door is
  closed (it never spends a bootstrap credential on `/mcp`).
  1. Read the native door's tenant with `coord_query_identity`, exactly as for
     exit 0. **If it equals `owner_tenant`, register with Part B Step 1 only**
     — the session's own credential is already the owner's.
  2. Otherwise **do not write.** Report Step 5's honest failure, naming the
     proven owner (`owner_tenant`) and the missing credential slot. This is
     today's state on 2020Dell for `qontinui/*` repos; the lasting fix is a
     runner credential slot for every bound tenant (plan
     `2026-10-17-runner-credential-for-every-account-tenant`).
- **Exit 2 (usage error, invalid arguments, missing library, or insecure coord
  URL).** A LOCAL fault, not a coord verdict, and nothing was sent. Fix the
  call and re-run; if the fault is the environment, **stop and report** — do
  not register over Part B with the owner unproven.

**After qontinui-coord's repo-tenant guard deploys**, coord runs this check for
claim-anchored gates itself.

- The guard is unshipped as of 2026-10-18 (Phase 2 of the plan above). Until it
  ships, no refusal comes back from coord, and A2b.1 / A2b.2 are the only
  guard.
- Once it ships, coord refuses a Part B Step 1 registration when both of these
  hold:
  - the gate's repo is owned by a tenant bound to your device;
  - you are acting as a different tenant.
- The refusal is a tool error that opens `repo_owned_by_other_tenant:`, or an
  HTTP 409. **Nothing was written.**
- That refusal is not a dead door. Do not fall to Part B Steps 2-4b. Run A2b.1
  and A2b.2 for the refused repo.

### A3. `clearance_audience`

- **`agent`** — an agent-verifiable fact a later session can attest
  (`coord_attest_gate`). Set this explicitly for agent-fact gates.
- **`operator`** — a genuine closed-list operator decision (product/strategy, an
  item-2 resource only a human can grant) or on-page human verification.
  **Default when omitted.** Sensitivity alone (security / credential / billing)
  never makes a gate `operator` or `operator_approval`: when the wait is
  observable, gate on the observable; otherwise proceed (subject to the served
  tier) and post a durable notification. Canonical: `_gate-registration` →
  "Sensitive-work rule".

### A4. `gate_class` (optional — LIVE, send it)

Optionally classify the gate: **`security-surface`** | **`routine-review`** |
**`ops-confirm`** (recommended vocabulary; freeform TEXT, no CHECK). coord
#1246/#1249 and web #872 all landed and the round trip is verified in production
(2026-08-03), so **pass it** through whichever transport carries the
registration — it rides the same argument/body as `clearance_audience` on every
step below (the `gate_class?` markers in the Step 2/3 body sketches are this
same field).

**When to classify:** `security-surface` when the deferred work this gate guards
would itself fire a `security-and-autonomy` glob or content trigger;
`ops-confirm` for deploy / sweep / migration / config confirmations;
`routine-review` for mechanical follow-ups judgeable on the diff alone. **Omit
when none applies** — omitting is safe and is never a loophole, and a guessed
class is worse than none.

Coord's per-tenant clearance-authority matrix (`policy_rules` v2 rows,
`decision_domain = 'gate_clearance'`) matches rules on the **exact class string**
and resolves who may attest/reject: `operator_only` | `agent_non_author` |
`agent_any` (waives self-approval protection for that class). ⚠️ **The old
"do not ask for `agent_non_author` on this fleet — nobody may attest" warning is
SUPERSEDED** (canonical text and the re-verification: `_gate-registration` →
"`gate_class`"). The ladder over `{device, agent, session}` —
`non_author_verdict` since qontinui-coord#4928 (the landed successor of #2627),
formerly `non_author_allows_identities` — refuses first at **tier 0** when the
caller's credential is not `sod_actor_admitted`, and also refuses at tiers 1
(internal producer), 2 (a device absent on either side), 4 (equal agent pair)
and 5 (equal proven session pair). It admits **a different device** by identity
(tier 3), and this is not a one-device fleet in any case, so `agent_non_author`
IS satisfiable here. On the **same device** a differing session pair no longer
admits on its own (#4928; a session id is caller-mintable, plan
`2026-09-26-gate-ladder-session-rung-is-caller-mintable-so-tier-5-proves-a-session-not-an-actor`):
an equal agent or proven-session pair refuses, and anything else admits only on
a well-formed `independence` declaration (`{verified, against, context}`)
passed on the attest / reject / force-clear / set-audience call and stored in
`coord.gates.clear_independence`. Reach for `operator_only` when you want
separation of duties **and** no clearer will be either a different device or a
same-device context that can honestly declare its independence — not
reflexively. **NULL — or an
unmatched class — falls in the default bucket, never more permissive than today;
unclassified is never a loophole. This tenant has zero configured
`gate_clearance` rules as of 2026-08-03, so behavior is byte-identical to today
until the operator authors one.** (Canonical: `_gate-registration` →
"`gate_class`".)

### A5. Continuation (auto-resume) — OFF by default

**Omit the continuation ENTIRELY unless the follow-up will outlive this session
— no `continuation` and no `continuation_prompt` (MCP `coord_register_gate`),
and no `continuation_spawn` (HTTP `register-gate`).** These are three spellings
of **one knob**: coord materializes both MCP fields into the DB's
`continuation_spawn` column and both spawn, so "omitting `continuation_spawn`"
while still passing `continuation_prompt` produces exactly the duplicate,
parallel run this default exists to prevent. The default is **omission**
(`continuation_spawn` NULL) — *not* the typed `{"action":"notify_only"}`, which
stores a payload and is a different DB state; reach for `notify_only` only when
you deliberately want an explicit typed no-op.

Under charter rule 10 ("Finish to zero") a session finishes its own follow-ups
in-session, so a redundant continuation queues a duplicate, parallel run of the
same work. Attach one only for: a follow-up that can only run after the
watched event (a session never stays alive to wait — operator decision
2026-10-17 — so every such follow-up outlives it); a session closing WITHOUT
dispatching the follow-up (`/blocked`); an
`operator_approval` / human-decision gate (unbounded in time); or a cross-session
chain owned by another work unit or device. Sensitive subject matter changes
none of this. (Canonical: `_gate-registration` → "Continuation policy".)

**When you do attach one, all three spellings are that same knob — pick ONE.**
Prefer the typed `continuation` on MCP (e.g.
`{"action":"run_skill","skill":"implement-phase","args":["<stem>","Phase N"],"hint":"<the brief below>"}`);
**`continuation.args` MUST be a JSON ARRAY**, not a string. The legacy
`continuation_prompt` (e.g. `run /implement-phase <stem> "Phase N"`) still works
but hardcodes `"repos": []`, dropping the spawned terminal's cwd onto the shared
root uncoordinated. Over HTTP the field is `continuation_spawn`, where you can
populate `repos` yourself. Delivery is currently a live defect — continuations
are being dispatched but never consumed, and coord's 7-day pending window drops
them permanently — so treat any spawn as best-effort and read
`continuation_consumed_outcome` rather than assuming a `consumed` continuation
actually ran (a **null** outcome means never claimed, which is worse than a
recorded `spawn_failed`).

**And populate `hint` — it is the only field that can carry *why*.** coord
flattens the continuation to `run /<skill> <args>`, appends `\n\n<hint>` **only
if a hint is present**, then (for any skill but `unattended`) a closing line to
run `/unattended`. Beside it coord attaches its own dispatch-time `brief`, which
holds only references coord can resolve — the work unit's slug, the PR the
predicate names, its block reason, finding ids — plus a fixed end-of-session
step, never a plan body, a PR body or what this session tried. So a hintless
continuation spawns an agent that may learn which plan and PR, but not why this
session stopped. Six labelled lines, **references before bodies**, **≤2000
characters**:

```
Plan: <plan-stem>
Why: <≤2 sentences>
PR: <owner/repo#N>
Blocked: <block_reason_code>[ ×N since <ISO8601>]
Resource-keys: <keys a peer's coord_recent_findings would match>
Tried: <what this session did, and what it deliberately did NOT do>
```

Omit a line you have no value for; never write `unknown`. Nothing enforces the
cap and nothing truncates for you, so cut prose rather than references — the
spawned agent has the plan-library door, `coord_pr_status` and
`coord_recent_findings` — and end a cut brief with
`[hint truncated at 2000 chars -- full context: <plan-stem> / <owner/repo#N>]`; a
silent truncation is the failure mode. `continuation_prompt` and the untagged
HTTP `continuation_spawn` have no hint field: append the brief to the prompt /
`initial_prompt` after a blank line, which is byte-for-byte what coord builds
from a `hint`, less the closing `/unattended` line coord adds only to a typed
`run_skill`. (Canonical: `_gate-registration` → "The brief — a continuation
with no `hint` is a fresh agent with no context" — keep copies in sync.)

---

## Part B — the transport cascade (try in order; stop at the first that works)

**Each step is validated by a cheap probe before you trust it.** Always report
which step carried the gate and the returned `gate_id`.

### Step 1 — Native MCP tool `coord_register_gate` (probe: tool present)

> **A gate that names an `owner/name` repo runs A2b first.** A2b decides
> whether this cascade runs at all, and when it allows Step 1 it allows Step 1
> ONLY — its "fall to Step 2" below does not apply.

If `coord_register_gate` is in this session's tool set, call it with the anchor,
typed predicate, `clearance_audience`, optional `gate_class`, and optional
continuation. (Load it via `ToolSearch` if it is a deferred tool name.) Tenant
derives server-side.

- **Probe:** the tool exists / `tools/list` shows it. If the call returns
  **unknown / method-not-found**, the tool is masked → **do not stop**; fall to
  Step 2. A masked tool reading as "no such tool" is the trigger for the cascade,
  not a failure to report.

### Step 2 — Auto-discover a live loopback proxy (probe: `tools/list` → HTTP 200)

A runner-provisioned `.mcp.json` may point coord-mcp at a **loopback proxy**:

```json
{ "mcpServers": { "coord-mcp": {
    "type": "http",
    "url": "http://127.0.0.1:<port>/coord-mcp",
    "headers": { "X-Coord-Mcp-Proxy-Key": "<nonce>" } } } }
```

**Two header shapes, both live.** Phase 2 of plan
`2026-08-20-coord-mcp-reconnect-dcr-and-restart-orphaning` moves the nonce into
`"headers": { "Authorization": "Bearer <nonce>" }` — a custom header makes the
MCP client attach an OAuth provider, so a stale-key 401 escalates into discovery
and then Dynamic Client Registration, which the runner 404s. The runner keeps
honouring the legacy header and configs are rewritten only on session spawn, so
**both shapes coexist on disk indefinitely — read either.**

A raw JSON-RPC POST to that `url` with that header authenticates as a **device
principal** and the proxy injects a fresh device JWT per request — no static
bearer, no TTL worry. **The catch:** the workspace-root `.mcp.json` is often
**stale/mis-ported** (dead port or evicted nonce → 401) while a **sibling repo's**
`.mcp.json` (e.g. `qontinui-coord/.mcp.json`) holds the **live** key/port. So
**probe every candidate and use the first whose `tools/list` returns HTTP 200.**

⚠️ **The MCP CLIENT's cached key and the FILE's key are different things — and
the mtime tells them apart.** If the workdir `.mcp.json`'s mtime is NEWER than
this session's start, the client is holding a key it read at spawn while the
file on disk carries a fresher one. The file's key still works over raw JSON-RPC
to `/coord-mcp` — which is exactly what this Step does — so the verdict there is
**"client cache stale"**, never "proxy dead". Read the file's key rather than
concluding from Step 1's masked/failing tool that the transport is gone; the raw
workdir-key path IS this rung, and `/coord-revive`'s L1 and L2 are the same
probe. (Dossier contribution `9206bde5-2d3e-4cf4-ab7c-c5d526b6d995`, "Mechanism 4".)

Candidate order (cwd → repo root → siblings):

```bash
COORD_RPC='{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
# Workspace root = the directory containing your repo checkouts. $WORKSPACE_ROOT,
# else the runner's $QONTINUI_ROOT, overrides; otherwise, via `--git-common-dir`,
# the MAIN checkout itself when it holds the config checkout (a workspace root
# that is its own git repo), else that checkout's parent; from a non-git cwd
# fall back to $PWD.
#
# NOT `--show-toplevel`: inside a LINKED GIT WORKTREE that returns the worktree
# path, whose parent is the worktree container (`agent-worktrees/<uuid>`,
# `.claude/worktrees`) — no repo `.mcp.json` lives there, so the sweep below
# probes nothing and Step 2 reports "no live proxy" while one is live at the
# real root. Sessions run under QONTINUI_AGENT_WORKTREE_MODE=1, so this is the
# common path, not an edge case. `--git-common-dir` resolves to the MAIN repo's
# .git from a worktree and the canonical checkout alike.
ROOT="${WORKSPACE_ROOT:-${QONTINUI_ROOT:-}}"
if [ -z "$ROOT" ]; then
  GC="$(git rev-parse --git-common-dir 2>/dev/null)"
  [ -n "$GC" ] && GC="$(cd "$GC" 2>/dev/null && pwd)"
  # The MAIN checkout is the parent of that .git. It IS the workspace root when
  # it holds the config checkout (a cwd at a workspace root that is its own
  # git repo); otherwise the workspace root is its parent. A bare dirname-twice
  # lands one level too high in the first case, and loses every helper sourced
  # from $ROOT along with the sibling sweep.
  # The test is the checkout's own .git, never the bare directory: a repo
  # can TRACK a docs-only directory of that name, and a -d test resolved
  # ROOT to that repo itself.
  if [ -n "$GC" ]; then
    MAIN="$(dirname "$GC")"
    if [ -e "$MAIN/qontinui-claude-config/.git" ]; then ROOT="$MAIN"; else ROOT="$(dirname "$MAIN")"; fi
  fi
fi
if [ -z "$ROOT" ] || [ "$ROOT" = "." ]; then
  echo "warn: not inside a git checkout — assuming \$PWD is the workspace root (set QONTINUI_ROOT to override)" >&2
  ROOT="$PWD"
fi
CANDIDATES=(
  "$PWD/.mcp.json"
  "$ROOT/.mcp.json"
  "$ROOT/qontinui-coord/.mcp.json"
  "$ROOT/qontinui-runner/.mcp.json"
  "$ROOT/qontinui-web/.mcp.json"
)
# also sweep any sibling repo .mcp.json not listed above — dedupe so the three
# explicit repos above aren't probed a second time (a live curl each) when they
# reappear in the glob.
while IFS= read -r f; do
  for c in "${CANDIDATES[@]}"; do [ "$c" = "$f" ] && continue 2; done
  CANDIDATES+=("$f")
done < <(ls "$ROOT"/*/.mcp.json 2>/dev/null)

# The proxy nonce is key material and must NEVER travel on curl's argv: process
# cmdlines are world-readable on this multi-session machine, so a nonce on argv
# leaks to every peer session — and this loop would leak EVERY candidate's, not
# just the live one. Stage it in a private tempfile and pass `curl -H @file`.
# (`cygpath -w` because a native curl.exe cannot open mktemp's POSIX path when
# MSYS pathconv is off.) Same rule for the acting bearer in the block below.
HDR=$(mktemp) || { echo "mktemp failed — cannot stage the nonce off argv" >&2; exit 1; }
AUTH=""   # Step 3's residual (c) stages the acting bearer here, and Step 4 the
          # device JWT; ONE trap must cover whichever lands PLUS $HDR, or a
          # later `trap … EXIT` silently replaces this one and leaves a live
          # nonce in $TMPDIR after exit.
trap 'rm -f "$HDR" "$AUTH"' EXIT
hdrp() { command -v cygpath >/dev/null 2>&1 && cygpath -w "$HDR" || printf '%s' "$HDR"; }
# This session's OWN id as one `curl -H @file` header line, or nothing at all,
# so coord can stamp what this call writes with the session that made it (plan
# 2026-09-30-session-attribution-is-too-sparse-to-derive-a-terminal-state,
# Phase 2). The rule is coord-revive.sh's `caller_session_id`, and
# a test pins every copy of this function, byte-identical, to that rule:
# validate-then-fall-through, so a MALFORMED QONTINUI_AGENT_SESSION_ID cannot
# mask a good CLAUDE_CODE_SESSION_ID (a well-formed one still wins, stale or
# not: it is the deliberate override), and a non-uuid is never sent (coord
# would count it `malformed`). Not a credential; coord binds it to the device
# fail-closed.
caller_session_line() {
  local _cs
  for _cs in "${QONTINUI_AGENT_SESSION_ID:-}" "${CLAUDE_CODE_SESSION_ID:-}"; do
    if [[ "$_cs" =~ ^[[:xdigit:]]{8}-[[:xdigit:]]{4}-[[:xdigit:]]{4}-[[:xdigit:]]{4}-[[:xdigit:]]{12}$ ]]; then
      printf 'X-Coord-Caller-Session: %s\n' "$_cs"
      return 0
    fi
  done
  return 0
}

# jq is NOT guaranteed to exist — it is ABSENT on the Windows operator box
# (verified 2026-08-06). With `jq ... 2>/dev/null` inline, a missing binary is
# indistinguishable from an empty field: url/key come back EMPTY for EVERY
# candidate, the `continue` below skips them all, and the sweep reports "no live
# proxy" while a door is live — the same false-exhausted-cascade this Step exists
# to prevent, from a different cause. Pick a reader up front and fail LOUD if
# neither exists, so a missing tool can never read as a coord verdict.
# NEVER use a shell positional parameter — a `$` followed by a single digit —
# anywhere in these fences. In a slash-command markdown body those are HARNESS
# ARGUMENT PLACEHOLDERS, not shell positionals: Claude Code substitutes the
# invocation's argument words into the body BEFORE injecting it, indexed from
# ZERO (the zeroth placeholder is the FIRST word), and leaves unfilled positions
# LITERAL. `/gate` is argument-taking (`/gate register …`), so the first-index
# placeholder these readers used became the SECOND word of the invocation; both
# opened a file by that name which does not exist; url AND key came back EMPTY
# for every candidate; and the cascade reported an exhausted door over a LIVE
# one — a silent-empty failure. Read the named `$MCP_CFG` set by the sweep loop
# below instead, and never reintroduce a positional. (This comment spells no
# `$`-digit of its own on purpose: it would be substituted too, garbling the
# warning.)
if command -v jq >/dev/null 2>&1; then
  # STDIN, not an argument — see the MSYS_NO_PATHCONV note below.
  mcp_url() { jq -r '.mcpServers["coord-mcp"].url // ""' < "$MCP_CFG" 2>/dev/null; }
  # BOTH header shapes. Plan 2026-08-20-coord-mcp-reconnect-dcr-and-restart-orphaning
  # Phase 2 moves the proxy nonce out of the custom `X-Coord-Mcp-Proxy-Key`
  # header and into `Authorization: Bearer <nonce>` -- a custom header makes the
  # MCP client attach an OAuth provider, so a stale-key 401 escalates into
  # discovery and then Dynamic Client Registration, which the runner 404s. The
  # runner keeps accepting the legacy header, so BOTH shapes sit on disk
  # indefinitely (configs are rewritten only on session spawn). Reading only the
  # legacy name would empty `key` on exactly the configs the fix produces and
  # this sweep would report "no live proxy" over a workspace full of live doors.
  # `Authorization` wins when both are present, mirroring the runner's own
  # precedence; the value is kept VERBATIM (`Bearer ` prefix included), and
  # `mcp_keyhdr` reports which header name to stage it under.
  mcp_key() { jq -r '(.mcpServers["coord-mcp"].headers // {}) as $h | if (($h.Authorization // "") | tostring) != "" then $h.Authorization else ($h["X-Coord-Mcp-Proxy-Key"] // "") end' < "$MCP_CFG" 2>/dev/null; }
  mcp_keyhdr() { jq -r 'if (((.mcpServers["coord-mcp"].headers.Authorization // "") | tostring) != "") then "Authorization" else "X-Coord-Mcp-Proxy-Key" end' < "$MCP_CFG" 2>/dev/null; }
elif command -v python >/dev/null 2>&1; then
  # BOTH the path and the key stay off argv. The KEY is credential material: it
  # is returned on stdout into a shell variable, exactly as the jq arm does. The
  # PATH is fed on STDIN because a NATIVE python.exe cannot open a POSIX path
  # under an inherited MSYS_NO_PATHCONV=1 (FileNotFoundError, measured at vet of
  # plan 2026-11-02-gate-and-policy-loopback-sweeps-skip-a-stdio-shim-door) -- and
  # on a box with no jq this arm is the only arm, so every candidate read EMPTY.
  # /policy's sweep and coord-revive.sh already read on stdin for this reason.
  # `sys.stdin.buffer`, not `sys.stdin`: bytes let json detect UTF-8 itself,
  # where text mode decodes with the locale codec on a native Windows python.
  # Same no-positionals rule as the jq arm: `$MCP_CFG`, never `$N`.
  mcp_url() { python -c "import json,sys;print(json.load(sys.stdin.buffer).get('mcpServers',{}).get('coord-mcp',{}).get('url',''))" < "$MCP_CFG" 2>/dev/null; }
  mcp_key() { python -c "import json,sys;h=json.load(sys.stdin.buffer).get('mcpServers',{}).get('coord-mcp',{}).get('headers',{});print(h.get('Authorization') or h.get('X-Coord-Mcp-Proxy-Key','') or '')" < "$MCP_CFG" 2>/dev/null; }
  mcp_keyhdr() { python -c "import json,sys;h=json.load(sys.stdin.buffer).get('mcpServers',{}).get('coord-mcp',{}).get('headers',{});print('Authorization' if h.get('Authorization') else 'X-Coord-Mcp-Proxy-Key')" < "$MCP_CFG" 2>/dev/null; }
else
  echo "neither jq nor python can read .mcp.json — cannot probe any proxy candidate (LOCAL fault, not a coord verdict)" >&2
  exit 1
fi

# ENV REFERENCES: the runner writes the nonce as
# `Bearer ${QONTINUI_COORD_MCP_NONCE_<K>:-<workdir nonce>}` (plan
# 2026-09-22-one-coord-mcp-nonce-per-terminal-so-the-terminal-leg-engages). Expand
# it from THIS shell's environment exactly as Claude Code does, through the one
# bash owner - never stage the literal reference as a bearer. The _for_url form
# reads the environment only for 127.0.0.1 on this terminal's hosting-runner port
# ($QONTINUI_RUNNER_API_PORT; else the file's default), so a sibling .mcp.json
# naming another host or port never receives an environment value.
# Without the helper a key carrying a reference is skipped; a literal key still works.
MCP_ENV_REF_LIB="$ROOT/qontinui-claude-config/scripts/lib/mcp-env-ref.sh"
if [ -r "$MCP_ENV_REF_LIB" ]; then . "$MCP_ENV_REF_LIB"; else MCP_ENV_REF_LIB=""; fi
# STDIO SHIM ENTRIES: the runner provisions `.mcp.json` as a stdio
# `coord-mcp-shim.py --credential <file>` entry, which carries no `url` for the
# readers above. The ONE bash opener for that shape is sourced here (plan
# 2026-11-02-gate-and-policy-loopback-sweeps-skip-a-stdio-shim-door; its header
# is the contract). Without it such an entry is NAMED as not opened, never
# skipped in silence; a proxy-shaped entry needs no helper.
MCP_STDIO_DOOR_LIB="$ROOT/qontinui-claude-config/scripts/lib/mcp-stdio-door.sh"
if [ -r "$MCP_STDIO_DOOR_LIB" ]; then . "$MCP_STDIO_DOOR_LIB"; else MCP_STDIO_DOOR_LIB=""; fi

# LIVE_VIA says which shape won: `proxy` (LIVE_KEY/LIVE_HDR hold the nonce) or
# `stdio` (LIVE_KEY is EMPTY; LIVE_CRED names the credential file the shim
# re-stages from -- see the fresh-shell note below).
LIVE_URL=""; LIVE_KEY=""; LIVE_HDR="X-Coord-Mcp-Proxy-Key"; LIVE_CRED=""; LIVE_VIA=""
SEEN_CRED="|"
# WHAT THIS SWEEP LEARNED ABOUT THIS WORKDIR'S OWN `.mcp.json`, for a later rung
# that would re-provision -- and so EVICT -- this workdir's slot (/gate's
# residual (a)). `absent` no file; `no-door` a file with no coord-mcp door in it;
# `untested` a door the sweep did not probe, OR probed and got no definite
# verdict on its nonce (000, a 403, a 5xx, any code but 401); `stdio-unopened` a
# stdio entry the helper could not open (a typed STDIO_* / staging skip line);
# `proxy-tested` / `stdio-tested` a door this sweep PROBED and found STALE (a
# 401). Only `absent`, `no-door` and the two `-tested` values let (a) evict.
WORKDIR_ENTRY=absent; [ -e "$PWD/.mcp.json" ] && WORKDIR_ENTRY=untested
for f in "${CANDIDATES[@]}"; do
  [ -r "$f" ] || continue
  # jq reads via STDIN so bash opens the file and no path crosses to the NATIVE
  # jq.exe. As an ARGUMENT, "$f" reaches jq unconverted under an inherited
  # MSYS_NO_PATHCONV=1 — which persists in the shell once any SSM runbook fence
  # exports it (ui-bridge.md, ui-bridge-debug/SKILL.md both do) — jq exits 2
  # "Could not open file", url/key come back EMPTY, and EVERY candidate is
  # skipped. The sweep then reports no live proxy while every door is fine:
  # the same false-exhausted-cascade this Step exists to prevent. Same fix PR
  # #171 made in pr-status.sh's sweep.
  # Hand the candidate to the readers through a NAMED variable, never as a
  # positional argument — a positional inside this fence is harness-substituted at
  # injection time (see the readers' definitions above).
  MCP_CFG="$f"
  url=$(mcp_url)
  key=$(mcp_key)
  via=proxy
  case "$url" in
    *"/coord-mcp"*) ;;
    *)
      # NOT proxy-shaped. A stdio `coord-mcp-shim.py --credential <file>` entry is
      # this session's OWN door, opened through the shim's `--print-door` by the
      # helper sourced above: it stages the nonce into $HDR (never argv), prints
      # the loopback url, and runs only the shim beside itself -- never a shim
      # path the entry names. A file that is neither shape is no door.
      if [ -z "$MCP_STDIO_DOOR_LIB" ]; then
        if grep -q 'coord-mcp-shim' "$f" 2>/dev/null; then
          echo "skip: $f -> stdio coord-mcp-shim entry not opened (mcp-stdio-door.sh not reachable)"
          [ "$f" = "$PWD/.mcp.json" ] && WORKDIR_ENTRY=stdio-unopened
        else
          [ "$f" = "$PWD/.mcp.json" ] && WORKDIR_ENTRY=no-door
        fi
        continue
      fi
      if ! cred=$(mcp_stdio_door_cred "$MCP_CFG"); then
        # No credential read. A file still naming the shim is a stdio entry this
        # reader could not take apart (no --credential, odd JSON): NAMED, and NOT
        # a door-less file -- /gate's residual (a) would otherwise evict it.
        if grep -q coord-mcp-shim "$f" 2>/dev/null; then
          echo "skip: $f -> stdio coord-mcp-shim entry not opened (STDIO_ENTRY_UNREADABLE)"
          [ "$f" = "$PWD/.mcp.json" ] && WORKDIR_ENTRY=stdio-unopened
        else
          [ "$f" = "$PWD/.mcp.json" ] && WORKDIR_ENTRY=no-door
        fi
        continue
      fi
      # Configs naming one credential are one door: probe it once.
      case "$SEEN_CRED" in *"|$cred|"*) continue ;; esac
      SEEN_CRED="$SEEN_CRED$cred|"
      # The url and the typed failure line come back in TWO variables, never one
      # merged stream: a stray warning on stderr must not become part of the url.
      if ! mcp_stdio_door_stage_vars "$MCP_CFG" "$HDR"; then
        # ONE typed LOCAL line (STDIO_CREDENTIAL_UNUSABLE, STDIO_SHIM_FAILED, ...).
        # Nothing was sent, so this door was NOT tested: say so.
        echo "skip: $f -> stdio coord-mcp-shim entry not opened ($MCP_STDIO_DOOR_WHY)"
        [ "$f" = "$PWD/.mcp.json" ] && WORKDIR_ENTRY=stdio-unopened
        continue
      fi
      url="$MCP_STDIO_DOOR_URL"; via=stdio
      # AFTER the helper's own non-empty check: the session line alone must
      # never make it pass.
      caller_session_line >> "$HDR"
      ;;
  esac
  if [ "$via" = proxy ]; then
    [ -n "$key" ] || continue
    if [ -n "$MCP_ENV_REF_LIB" ]; then
      mcp_expand_env_ref_for_url key "$url" "$key" || continue   # names UNEXPANDED_ENV_REF <NAME>
    else
      case "$key" in *'${'*'}'*) echo "skip: $f -> its nonce is a \${...} reference and mcp-env-ref.sh is not reachable" >&2; continue ;; esac
    fi
    # Verify the staging: `curl -H @<empty file>` does NOT error, it sends the
    # probe with NO credential — every door then 401s and the sweep concludes
    # "no live proxy" while every door is fine.
    { printf '%s: %s\n' "$(mcp_keyhdr)" "$key" > "$HDR"; } 2>/dev/null
    [ -s "$HDR" ] || { echo "cannot stage the nonce header (LOCAL fault, not a coord verdict)" >&2; break; }
    # AFTER the -s guard: the session line alone must never make it pass.
    caller_session_line >> "$HDR"
  fi
  # The x-qontinui-* headers DECLARE the rung (plan
  # 2026-09-20-first-rung-coord-reachability-is-unmeasured-then-unfixed);
  # reporter-step `probe` keeps a diagnostic sweep out of the reads coord's
  # fold counts once that plan's Phase 3 coord half (the probe filter) lands.
  code=$(curl -s --connect-timeout 5 -m 20 -o /dev/null -w '%{http_code}' -X POST "$url" \
    -H "Content-Type: application/json" \
    -H 'x-qontinui-transport: loopback_proxy' -H 'x-qontinui-reporter: gate' \
    -H 'x-qontinui-reporter-step: probe' \
    -H @"$(hdrp)" -d "$COORD_RPC")
  # "Tested" means a DEFINITE stale-key verdict: the proxy refused this nonce
  # with a 401. A 403 is NOT one -- the runner's origin guard answers 403 too,
  # about the REQUEST rather than the nonce. A 000 (no answer, a timeout), a 5xx
  # or any other code says nothing about the nonce either -- the slot may be live
  # behind a busy runner -- so the entry stays `untested` and residual (a)
  # refuses to evict it.
  case "$code" in
    401) [ "$f" = "$PWD/.mcp.json" ] && WORKDIR_ENTRY="$via-tested" ;;
  esac
  if [ "$code" = "200" ]; then
    if [ "$via" = stdio ]; then
      LIVE_URL="$url"; LIVE_KEY=""; LIVE_CRED="$cred"; LIVE_VIA=stdio; echo "live proxy: $f ($url) [stdio] cred=$cred"
    else
      LIVE_URL="$url"; LIVE_KEY="$key"; LIVE_HDR="$(mcp_keyhdr)"; LIVE_VIA=proxy; echo "live proxy: $f ($url)"
    fi
    break
  fi
  echo "skip stale: $f -> HTTP $code"
done

```

> **A uniform failure across every candidate is the expected shape of ONE flaky
> probe, not corroboration.** These candidates usually name the SAME door — one
> `.mcp.json` per session workdir, all pointing at the local runner — so "all N
> timed out" is frequently N attempts at a single endpoint on a loaded box, not N
> independent verdicts. A curl exit 28 says nothing about the door; it says this
> box got no answer inside the budget. Before reporting no live proxy: **re-run
> the sweep once** (`coord-revive.sh`'s `probe_door()` now retries a `TIMEOUT`
> exactly once after `sleep 3`, and dedups candidates to distinct `(url, auth)`
> pairs so the count it prints is doors, not files). A live door has been
> reported DEAD this way — finding `4e8bcd86`.

**Run each of these blocks as ONE shell invocation.** They rely on shell state
(`$LIVE_KEY`, `$HDR`, the `EXIT` trap); the Bash tool does not persist state
between calls, so splitting them mid-block leaves an empty variable and a
tempfile the previous call's trap already deleted.

If a live proxy is found, register/attest via raw JSON-RPC `tools/call` against it.
The proxy carries MCP JSON-RPC only, so use the **MCP tools** here — `coord_register_gate`
folds the work-unit upsert (or call `coord` work-unit upsert first and pass the
captured `work_unit_id`):

```bash
# $HDR/hdrp() still hold the winning nonce from the sweep above (same shell). In
# a fresh shell, re-stage it — never inline it on argv:
#   HDR=$(mktemp); trap 'rm -f "$HDR"' EXIT
#   printf '%s: %s\n' "$LIVE_HDR" "$LIVE_KEY" > "$HDR"   # $LIVE_HDR = the header name the sweep found the nonce under
#   caller_session_line >> "$HDR"   # define caller_session_line as in the Step-2 sweep first
# After a `[stdio]` win ($LIVE_VIA=stdio) $LIVE_KEY is EMPTY, so the printf line
# above would stage nothing: re-stage from the credential file through the same
# helper the sweep used. A fresh shell has no $LIVE_CRED, $LIVE_URL or $ROOT, so
# take the credential off the sweep's PRINTED win line,
# `live proxy: <file> (<url>) [stdio] cred=<path>`
# (the cred= value is a file path or a ${...} reference, never a secret), take
# the URL from what the helper prints -- the credential file is the authority for
# both, so a runner restart that moved the port is followed rather than posted
# to the port an earlier sweep saw -- and resolve the root here by the sweep's
# own rule. The helper runs the shim beside
# itself with native paths, writes the nonce to $HDR (never argv), checks $HDR is
# non-empty, and on any failure prints ONE typed line and exits 2 -- so stop
# there rather than send a probe:
#   LIVE_CRED='<cred= path off the live proxy line>'
#   ROOT="${WORKSPACE_ROOT:-${QONTINUI_ROOT:-}}"
#   if [ -z "$ROOT" ]; then GC="$(git rev-parse --git-common-dir 2>/dev/null)"; [ -n "$GC" ] && GC="$(cd "$GC" 2>/dev/null && pwd)"
#     [ -n "$GC" ] && { MAIN="$(dirname "$GC")"; if [ -e "$MAIN/qontinui-claude-config/.git" ]; then ROOT="$MAIN"; else ROOT="$(dirname "$MAIN")"; fi; }; fi
#   [ -n "$ROOT" ] || ROOT="$PWD"
#   . "$ROOT/qontinui-claude-config/scripts/lib/mcp-stdio-door.sh" || exit 1
#   LIVE_URL="$(mcp_stdio_door_restage "$LIVE_CRED" "$HDR")" || exit 1
#   caller_session_line >> "$HDR"
#   hdrp() { command -v cygpath >/dev/null 2>&1 && cygpath -w "$HDR" || printf '%s' "$HDR"; }
# The rung is DECLARED: the loopback proxy, reporter `gate`.
curl -fsS -X POST "$LIVE_URL" -H "Content-Type: application/json" \
  -H 'x-qontinui-transport: loopback_proxy' -H 'x-qontinui-reporter: gate' \
  -H @"$(hdrp)" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"coord_register_gate",
        "arguments":{
          "work_unit_id":"<uuid>", "phase_name":"P3 web gate_class forward (trigger 5)",
          "predicate":{"kind":"commit_live","repo":"qontinui/qontinui-web",
                       "commit_sha":"<POST-LAND main sha>"},
          "clearance_audience":"agent",
          "gate_class":"security-surface"
        }}}'
# ^ commit_live anchors a POST-LAND main sha, so it is immune to rebase-ff SHA
#   rewrites. `pr_merged` would ALSO clear here (coord's ff-land provenance) —
#   commit_live is the sturdier choice, not the only working one.
#   security-surface because the guarded work changes who may clear a gate —
#   `security-and-autonomy` content trigger 5, named in phase_name above.
# ^ NO continuation: omitting is the default (A5). Add one ONLY when the
#   follow-up must outlive this session.
```

Read the `gate_id` out of the JSON-RPC `result`. (For attest, use
`"name":"coord_attest_gate","arguments":{"gate_id":"<id>"}`.) Remember the
claim-anchor fallback from A2 here: if a `work_unit_id` can't be minted at all,
anchor `file_glob` + `resource_key`.

### Step 3 — REST through the runner's write forwarder, same proxy nonce (probe: `tools/list` → HTTP 200)

<!-- lint-coord-door-parity: allow attest — this step IS the non-MCP rung of
     the cascade. Steps 1-2 above are the MCP door for the same verb; naming
     that native tool inside the fallback that exists for when it is dead would
     invert the step's whole subject. The tool name is deliberately NOT written
     in this comment: spelling it here would satisfy check #32's token test on
     its own and quietly make this marker decorative.

     `upsert` is NOT exempt here, and the asymmetry is deliberate. This section
     already back-references Step 2's `coord_register_gate` for the
     claim-anchored fallback, which is how `register-gate` passes by token
     presence rather than by exemption; the prose below does the same for the
     upsert, naming Step 2's tool as the JSON-RPC twin of the forwarder call.
     A back-reference keeps the guard ARMED on that verb where an exemption
     would disarm it, and it reads as what it is — a pointer back up the
     cascade, not an instruction to use the native door in the rung that exists
     for its absence. -->

Step 3 is Step 2's **REST twin**: the same proxy nonce, but plain HTTP routes on
the runner's write forwarder instead of MCP JSON-RPC — for when the JSON-RPC
`tools/call` surface misbehaves (masked tool, RPC framing errors) while the
runner's HTTP API is fine. The forwarder authenticates on the registered
`X-Coord-Mcp-Proxy-Key` nonce — or the same nonce under `Authorization: Bearer`
on configs written after the Phase 2 header move — and injects a fresh device JWT upstream per
request — no static bearer, no TTL worry.

**Finding the nonce:** hunt the first `.mcp.json` whose coord-mcp entry opens a
door — either **proxy-shaped** (`url` + `headers["X-Coord-Mcp-Proxy-Key"]`,
**or** `url` + `headers.Authorization` carrying a raw nonce) or a **stdio
`coord-mcp-shim.py --credential <file>` entry**, which the Step-2 sweep opens
through the `mcp-stdio-door.sh` helper (the shim's `--print-door` stages the
nonce into `$HDR` and prints the loopback url) — and whose `tools/list` probe
returns HTTP 200. Reuse `$LIVE_URL` and the staged `$HDR` from Step 2 if that
sweep already found one (`$LIVE_KEY` is empty after a `[stdio]` win; re-stage
from `$LIVE_CRED` per the fresh-shell note); otherwise re-run the Step-2 sweep
code above.
A stale nonce **401s** — a runner restart rotates the key and can move the
port, so probe, never trust a file. If `tools/list` itself won't parse but the
port answers, try a forwarder POST directly — a non-401 means the nonce is
live even though the JSON-RPC surface is broken.
Then POST the forwarder routes (`$LIVE_URL` ends in `/coord-mcp`):

```bash
# $HDR/hdrp() carry the nonce off argv — staged by the Step-2 sweep above, in
# the SAME shell. Starting fresh? Re-stage per the comment in the block above.
# Every call DECLARES the rung: the runner's REST write forwarder, reporter
# `gate` (plan 2026-09-20-first-rung-coord-reachability-is-unmeasured-then-unfixed).
# KNOWN GAP: the forwarder (`coord_write_proxy_handler`) does not call
# `record_coord_transport_rung` today, so these headers are sent but NO rung
# row is written for this door yet. They are sent now so the rows are correct
# from the day the forwarder records them (a tracked follow-up).
DECL_W=(-H 'x-qontinui-transport: write_forwarder' -H 'x-qontinui-reporter: gate')
# Every forwarder call rides out the runner's BOOT GAP through runner_curl
# (scripts/lib/runner-call.sh; plan 2026-11-24-runner-upgrades-itself-daily-
# keeping-sessions-alive-with-no-outage-and-automatic-rollback, D2): it re-sends
# a call ONLY on a 503 RUNNER_BOOTING (nothing was dispatched) or a refusal while
# the upgrade's booting marker names this port (nothing was sent), for at most
# 90 s, and fails LOUDLY (exit 75, a RUNNER_BOOT_BUDGET_SPENT line) when the
# budget is spent. A runner that is simply down still fails on the first attempt.
# The workspace root is resolved HERE, as Step 2 resolves it, so this block
# does not depend on a $ROOT some earlier shell set.
RC_ROOT="${WORKSPACE_ROOT:-${QONTINUI_ROOT:-}}"
if [ -z "$RC_ROOT" ]; then
  RC_GC="$(git rev-parse --git-common-dir 2>/dev/null)"
  [ -n "$RC_GC" ] && RC_GC="$(cd "$RC_GC" 2>/dev/null && pwd)"
  # The MAIN checkout is the parent of that .git. It IS the workspace root when
  # it holds the config checkout (a cwd at a workspace root that is its own
  # git repo); otherwise the workspace root is its parent. A bare dirname-twice
  # lands one level too high in the first case, and loses every helper sourced
  # from $RC_ROOT along with the sibling sweep.
  # The test is the checkout's own .git, never the bare directory: a repo
  # can TRACK a docs-only directory of that name, and a -d test resolved
  # ROOT to that repo itself.
  if [ -n "$RC_GC" ]; then
    RC_MAIN="$(dirname "$RC_GC")"
    if [ -e "$RC_MAIN/qontinui-claude-config/.git" ]; then RC_ROOT="$RC_MAIN"; else RC_ROOT="$(dirname "$RC_MAIN")"; fi
  fi
fi
RC_LIB="${RC_ROOT:-$PWD}/qontinui-claude-config/scripts/lib/runner-call.sh"
if [ -r "$RC_LIB" ]; then . "$RC_LIB"
else
  echo "gate: $RC_LIB is not readable -- the forwarder calls below use plain curl, with NO boot-gap ride-out" >&2
  runner_curl() { local rc_a=() rc_seen="" rc_x; for rc_x in "$@"; do if [ -n "$rc_seen" ]; then rc_a+=("$rc_x"); elif [ "$rc_x" = -- ]; then rc_seen=1; fi; done; curl "${rc_a[@]}"; }
fi
# 1. plan-anchored: upsert the work unit (capture work_unit_id), then register:
WU=$(runner_curl -- -fsS -X POST "$LIVE_URL/work-units/upsert" \
  -H @"$(hdrp)" "${DECL_W[@]}" -H "Content-Type: application/json" \
  -d '{"slug":"<stem>","title":"<plan H1>"}')   # work_unit_id is in $WU
runner_curl -- -fsS -X POST "$LIVE_URL/work-units/<stem>/register-gate" \
  -H @"$(hdrp)" "${DECL_W[@]}" -H "Content-Type: application/json" \
  -d '{ "phase_name":"deploy confirmation",
        "predicate":{"kind":"deploy_healthy","service":"coord",
                     "expected_rev":"<sha the deploy must INCLUDE>"},
        "clearance_audience":"agent",
        "gate_class":"ops-confirm" }'
# 2. claim-anchored (no slug) — the NEW forwarder route:
runner_curl -- -fsS -X POST "$LIVE_URL/gates/register" \
  -H @"$(hdrp)" "${DECL_W[@]}" -H "Content-Type: application/json" \
  -d '{ "claim_kind":"file_glob", "resource_key":"qontinui-coord/crates/coord/src/gates.rs",
        "predicate":{"kind":"ci_green","repo":"qontinui/qontinui-coord",
                     "head_sha":"<the sha CI must be green for>"},
        "clearance_audience":"agent",
        "gate_class":"security-surface" }'
# ^ security-surface: the guarded file IS the gate-clearance authority code.
#   ci_green takes a FIXED head_sha — never a branch name.
# attest (unchanged — keyed by gate_id):
runner_curl -- -fsS -X POST "$LIVE_URL/gates/<gate_id>/attest" \
  -H @"$(hdrp)" "${DECL_W[@]}"
```

A successful register returns **`201` with `{ "gate_id": "<uuid>" }`** on a new
gate, and **`200` with `deduplicated: true`** when it de-duplicated onto an
existing open gate with the same anchor + predicate (coord build containing
qontinui-coord#3802). On a `200` the body's `registered_by`,
`clearance_audience` and `expires_at` are that row's, not what you sent, and
`caller_is_registrant` says whether you pass withdraw's registrant check (the
operator door, which records no registrant, always reads `false`). Read
`_gate-registration` → "The dedup-hit disclosure". A build predating #3802 answers
`201` either way, so an absent `deduplicated` is UNKNOWN, not `false`.
`register-gate` does NOT upsert (404s `work_unit_not_found` if you skip the
upsert). That first call is the REST twin of Step 2's `coord_work_unit_upsert`
— same handler, same idempotence on the slug, same `work_unit_id` back — so if
you are here because the JSON-RPC surface misbehaved rather than because the
nonce is dead, either spelling mints the same unit. The claim-anchored `POST {runner}/coord-mcp/gates/register` (forwarding
to coord's device-authed `POST /coord/gates/register-agent`) requires the
Phase-1a/1b PRs of `2026-07-21-gate-cascade-step3-proxy-rebase` to be deployed
in coord + the running runner — a 404 from either hop means they aren't yet;
until then a claim-anchored REST registration falls back to the acting-bearer
path below (or Step 2's JSON-RPC `coord_register_gate`, which takes claim
anchors today).

**Residual last resort — three file-independent credentials, in order.** When no
candidate `.mcp.json` yields a live proxy, nothing writes a bearer into any
`.mcp.json` anymore (every config is either proxy-shaped or a stdio
`coord-mcp-shim.py --credential` entry, and the Step-2 sweep already tried
both -- the stdio one through the `mcp-stdio-door.sh` helper; the old
`headers.Authorization` hunt is deleted), so the remaining credentials are:

**(a) Mint your OWN proxy nonce from the local runner — try this FIRST. It is
the only mint that answers on a headless box, and it is a nonce, not a bearer.**
`POST /coord-mcp/provision-session` runs entirely inside the runner process (no
`/ui-bridge/*` hop) and returns a `.mcp.json`-shaped config carrying **this
runner's own bound `url`** plus a nonce. The nonce is a *local capability
token*: worthless off-box, and the runner injects a freshly-read device JWT per
forwarded request, so nothing here ever hands you a coord credential or a TTL to
manage. The shared helper does the whole thing — do not hand-roll it, and never
put the nonce or the handshake secret on argv:

```bash
# $ROOT is resolved exactly as in (c) below (`--git-common-dir`, NOT
# `--show-toplevel`). The helper prints `url=` / `nonce=` on stdout and its
# named diagnosis on stderr; it NEVER echoes the handshake secret.
#
# THE EVICTION GUARD. The mint re-provisions THIS workdir's slot, evicting the
# key it holds -- safe only when the Step-2 sweep TESTED this workdir's own
# entry (proxy or stdio) and the proxy refused its nonce with a 401, or there
# is no door to evict. $WORKDIR_ENTRY is that sweep's record, and it exists ONLY in
# the shell the sweep ran in. A stdio entry the sweep could not open (a `stdio
# coord-mcp-shim entry not opened (...)` line), a door it never probed, and a
# door that answered 000, a 403 (the origin guard's refusal too) or a 5xx were
# NOT tested: skip (a), go to (b).
# So (a) can evict a STDIO workdir entry only when the Step-2 sweep fence and
# this fence run in ONE Bash invocation. In a fresh shell there is no record:
# a proxy-shaped or absent entry keeps the old premise, but a stdio entry is
# always skipped.
A_OK=""
case "${WORKDIR_ENTRY:-}" in
  absent|no-door|proxy-tested|stdio-tested) A_OK=1 ;;
  stdio-unopened|untested)
    echo "residual (a) skipped: the Step-2 sweep did not test this workdir's own .mcp.json ($WORKDIR_ENTRY) -- a mint would evict its slot; go to (b)" >&2 ;;
  *)
    if [ -r "$PWD/.mcp.json" ] && grep -q 'coord-mcp-shim' "$PWD/.mcp.json" 2>/dev/null; then
      echo "residual (a) skipped: this workdir's .mcp.json is a stdio coord-mcp-shim entry no Step-2 sweep in this shell tested -- run that sweep here first, or go to (b)" >&2
    else
      A_OK=1
    fi ;;
esac
if [ -n "$A_OK" ]; then
  CPN="$ROOT/qontinui-claude-config/scripts/coord-provision-nonce.sh"
  NOUT=$(bash "$CPN" mint --cwd "$PWD") || {
    echo "no proxy nonce (see the coord-provision-nonce line above for WHICH: no
          handshake key / typed refusal / route absent / UNKNOWN) — try (b)"; }
  LIVE_URL=$(printf '%s\n' "$NOUT" | sed -n 's/^url=//p'   | head -n 1)
  LIVE_KEY=$(printf '%s\n' "$NOUT" | sed -n 's/^nonce=//p' | head -n 1)
  LIVE_HDR="X-Coord-Mcp-Proxy-Key"; LIVE_VIA=proxy; LIVE_CRED=""   # a minted nonce is proxy-shaped
fi
# Stage it off argv, exactly as the Step-2 sweep does, then use Step 2's
# JSON-RPC block or Step 3's REST block UNCHANGED:
#   HDR=$(mktemp); trap 'rm -f "$HDR"' EXIT
#   printf '%s: %s\n' "$LIVE_HDR" "$LIVE_KEY" > "$HDR"
#   caller_session_line >> "$HDR"   # define caller_session_line as in the Step-2 sweep first
#   hdrp() { command -v cygpath >/dev/null 2>&1 && cygpath -w "$HDR" || printf '%s' "$HDR"; }
```

⚠️ **Use `$LIVE_URL` VERBATIM.** The nonce is paired to the runner's own
bound port; a scanned or assumed port answers `401`.

⚠️ **It re-provisions ONE slot, keyed by `cwd`.** Pass `--cwd "$PWD"` and
nothing else: minting for another workdir evicts *that* workdir's live key. It
still evicts THIS workdir's key, so it is safe only when the Step-2 sweep
**tested** this workdir's own entry — proxy-shaped or stdio — and the proxy
refused its nonce with a `401`. That is no longer a premise taken on
trust: the sweep records what it learned about `$PWD/.mcp.json` in
`$WORKDIR_ENTRY`, and the block above runs (a) only for `absent`, `no-door`,
`proxy-tested` or `stdio-tested`. A probe that got `000` (no answer), a `403`
(which the runner's origin guard also answers, about the request rather than
the nonce) or a `5xx` leaves the entry `untested`. A stdio `coord-mcp-shim` entry the sweep could not
open (`stdio-unopened` — its `skip: … stdio coord-mcp-shim entry not opened
(…)` line) was never probed. In both cases (a) is skipped and you go to (b).

**`$WORKDIR_ENTRY` lives only in the shell the Step-2 sweep ran in.** So (a) can
evict a stdio workdir entry ONLY when the sweep runs in the same invocation; in
a fresh shell it is skipped for a stdio entry. To reach (a) on a stdio workdir,
paste the Step-2 sweep fence and then this residual (a) fence into ONE Bash
command, so the guard reads the sweep's own record. Before the sweep had a stdio arm it
never tested that shape at all, and this mint could evict the session's own live
door (plan `2026-11-02-gate-and-policy-loopback-sweeps-skip-a-stdio-shim-door`).

The typed refusals each have a different fix, so read WHICH one you got rather
than collapsing them: `..._NOT_OPTED_IN` (create the operator's opt-in marker
`~/.qontinui/allow-session-coord-identity`; deleting it is the live kill switch,
re-read per request), `..._NO_HANDSHAKE` / `..._HANDSHAKE_MISMATCH` (no
handshake key was sent, or the one sent is not the key of the runner on THAT
port — the primary's key posted to a secondary's port, or a stale one. The key
is PER RUNNER: `~/.qontinui/runner-loopback-key-<bound port>`, 0600, rewritten
at every start, and the runner names it as `loopback_key_path` in its
breadcrumb record `~/.qontinui/runner/api-port*.json` (`"schema": 2`; a
`"schema": 1` record is a runner built before the per-port key and still means
the legacy bare `~/.qontinui/runner-loopback-key`, which is never deleted). The
helper resolves it per origin from the record whose `.port` matches, never by
deriving a file name; `$QONTINUI_RUNNER_LOOPBACK_KEY` overrides that for every
origin, so one set from another runner, or before this one restarted, is the
usual cause when it is set; when it is not, a `"schema": 1` record read beside a
bare file another runner start has since rewritten), `..._INVALID_BODY` /
`..._INVALID_CWD`,
`..._PORT_UNRESOLVABLE`. A `404` means this runner's build predates the route —
**do not restart a running runner over it** (served policy
`production-and-cost` `runner-lifecycle`); the next start picks it up.

> ⚠️ **Probe a second, independent instance before you name a cause.** Every
> refusal above is a *local* verdict — this workdir's slot, the key file of the
> runner on this port, this runner's build. None of them licenses the claim a
> session at this point actually wants to write, which is *"coord is
> unreachable"* or *"the gate door
> is gone"*. Before writing either, ask a **second, independent instance** of the
> door:
>
> ```bash
> curl -sS -o /dev/null -w '%{http_code}\n' -m 10 \
>   "${COORD_HTTP_URL:-https://coord.qontinui.io}/coord/agent-prompt-documents"
> ```
>
> **This rung is unconditional.** It needs no coord tool, no nonce, no device
> JWT, no runner and no allow-set — one `curl`, so no degraded transport excuses
> skipping it. A `401` is a **pass**: it proves the route is *served* and the
> deployment is up, which is exactly the claim a local `404` or a
> `..._PORT_UNRESOLVABLE` was about to be used to deny.
>
> **It gates the CAUSE, never the OBSERVATION.** *"`POST
> /coord-mcp/provision-session` answered `404`"* is a measurement and is always
> reportable, probe or no probe. *"this runner's build predates the route"*,
> *"coord is down"*, *"gates cannot be registered right now"* are mechanisms —
> none of them may go into Step 5's honest-failure block until the second
> instance has answered. And if that instance is silent too, the answer is
> **UNKNOWN**, not confirmation of the local one: two silent doors are two silent
> doors. Name both probes you ran.
>
> **The stamped form of both probes is one command:**
> `bash <session-workdir>/.claude/skills/coord-revive/coord-revive.sh --floor-claim` runs this same
> unauthenticated probe as one door of its cascade and prints a `FLOOR-CLAIM:`
> block carrying the probe time, the runner build, this box's load and a
> per-door table — the block Step 5's report pastes. The bare `curl` stays
> here because it needs nothing at all; the block is what makes the answer
> quotable a day later.
> `<session-workdir>` is the coord-revive skill directory's root: the session
> workdir the runner provisioned the skill into, else — for a hand-started session
> whose cwd carries no copy, as most agent worktrees do not — a checked-out copy
> of your deployment's agent config. Substitute it; an unsubstituted
> `<session-workdir>` produces `No such file or directory`, which is a paste
> error, not a missing door.

> **(b) and (c) below end in HAND-WRITTEN REST routes** — they reach the two
> `/coord/…` paths spelled out under each. If what you need is a coord tool
> with no REST twin, take (b)'s device JWT to **Step 4** instead: same
> credential, whole tool surface.

**(b) A bearer minted from the local runner — its IN-PROCESS invoke door
first, the WebView eval mint ONLY as the fallback for a runner build that lacks
the allowlist entry.** The invoke door answers on a headless runner (no WebView
hop) and is not subject to the CSP that refuses `page/evaluate` on the builds
measured refusing (`58414a05-1788118917383`, 2026-09-02; an unrecorded build,
2026-08-31 — while it ANSWERED on `546e9e024-1788209530736`, 2026-09-01, so
that verdict is per-build, never "every build"); the eval door is kept because it is correct on an older build
that has a WebView — it cannot answer on a headless one, so for THAT door check
`/health.frontendReady` before reading its failure as "signed out"
(`RUNNER_HEADLESS` is a dead transport, not an absent credential). This is the
same two-door mint `render-memory-cache.ps1` and `lib/coord-credential.psm1`
`Get-CoordBearerViaRunner` use; the runner holds no secret at rest and the token
never touches disk or argv. By the runner's own code
(`src-tauri/src/commands/auth.rs`) what comes back is the operator's **Cognito
access token** — the fleet's `COORD_DEVICE_JWT` name is a known misnomer —
so whether these routes accept it is settled by the probe below, not by the
name. Say which door answered (`runner-invoke` / `runner-eval`) beside the
write:

```powershell
# Door 1: the in-process invoke mint. ApiResponse envelope - `data` IS the token.
$jwt = ''; $mintSource = ''
# Two names for one access_token slot: get_coord_device_token first (no tier
# gate; `data: null` means this device is unpaired), then the older spelling.
# THE TENANT this session acts for: $QONTINUI_TENANT_ID, else the runner session
# census row for $QONTINUI_TERMINAL_ID (coord-revive.sh resolve_session_tenant's
# rule). It rides ONLY in the runner's real envelope, {"args":{"tenantId":...}} -
# a top-level key is dropped, which on a multi-slot runner is a 409
# tenant_required. With a tenant named, the older name and the eval mint (the
# DEFAULT slot, which cannot be asked for one) are never consulted, and the
# token's tenant_id claim is checked below.
$tenant = $env:QONTINUI_TENANT_ID
if (-not $tenant -and $env:QONTINUI_TERMINAL_ID) {
  try {
    $census = Invoke-RestMethod -Uri 'http://127.0.0.1:9876/control/sessions/info' -TimeoutSec 10
    $row = @($census.data.sessions) | Where-Object { $_.identity.terminalId -eq $env:QONTINUI_TERMINAL_ID } | Select-Object -First 1  # envelope-ok: a predicate search over the census rows; no row leaves $tenant unset, never a default
    if ($row -and $row.tenancy.row.tenantId) { $tenant = [string]$row.tenancy.row.tenantId }
    elseif ($row -and $row.tenancy.credential.status -eq 'resolved') { $tenant = [string]$row.tenancy.credential.tenantId }
  } catch { }
}
if ($tenant -and $tenant -notmatch '^[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$') { throw "QONTINUI_TENANT_ID '$tenant' is not a uuid - refusing to mint rather than ignore it" }
$mintBody = if ($tenant) { '{"args":{"tenantId":"' + $tenant.ToLower() + '"}}' } else { '{}' }
$absentNames = 0
foreach ($route in 'ui-bridge/invoke/get_coord_device_token', 'ui-bridge/invoke/get_access_token_for_websocket') {
  if ($tenant -and $route -like '*websocket') { break }   # the default slot cannot be asked for a tenant
  try {
    $r = Invoke-RestMethod -Uri "http://127.0.0.1:9876/$route" `
         -Method Post -ContentType 'application/json' -Body $mintBody -TimeoutSec 20
    $jwt = [string]$r.data; $mintSource = 'runner-invoke'  # envelope-ok: PowerShell has no envelope arm; the invoke door answers data as the bare token
    break
  } catch {
    $status = 0; try { $status = [int]$_.Exception.Response.StatusCode } catch { }
    $said = ''; try { $said = [string]$_.ErrorDetails.Message } catch { }
    # The runner's typed 401: its OWN coord credential has expired. Its own
    # outcome - never "pair this device", never a reason to retry the mint
    # (both names read the same credential). Fall through to (c) / Step 4b.
    if ($said -match 'DEVICE_TOKEN_EXPIRED:') { throw "RUNNER_MINT_EXPIRED: the runner's coord credential has expired - sign in to the runner. Do not retry the mint; use (c) or Step 4b. Runner said: $said" }
    # ONLY the allowlist 400 (or a 404 for the route) moves to the next name:
    # this build predates the entry. Anything else is the runner's verdict.
    if (-not (($status -eq 400 -and $said -match 'not in UI Bridge allowlist') -or $status -eq 404)) { throw }
    $absentNames++
  }
}
if ($absentNames -eq 2) {
  # Door 2 opens only when the build serves NEITHER name. A START of a newer
  # build picks get_coord_device_token up - never restart a running runner over it.
  # Door 2: the WebView eval mint (CSP-refused on current builds; cannot answer
  # headless - check /health frontendReady first).
  $evalBody = @{
    expression    = 'window.__TAURI__ ? window.__TAURI__.core.invoke("get_access_token_for_websocket") : invoke("get_access_token_for_websocket")'
    await_promise = $true
  } | ConvertTo-Json -Compress
  $r = Invoke-RestMethod -Uri 'http://127.0.0.1:9876/ui-bridge/control/page/evaluate' `
       -Method Post -ContentType 'application/json' -Body $evalBody -TimeoutSec 60
  # `data.value`, NOT `data.result.value`. The runner unwraps the frontend's
  # `result` envelope before it reaches HTTP (qontinui-runner
  # `ui_bridge/page.rs` -> `Ok(resp.result.unwrap_or(...))`), so the live answer is
  # {"success":true,"data":{"value":"<jwt>","type":"scalar"}} with no `result` key.
  # The old path read $null off a HEALTHY runner and then threw 'signed out?' -
  # telling the operator to sign in a runner that was already holding a valid
  # token. Fallback kept so this resolves against either envelope.
  # Every reader with a bash or python arm goes through .claude/skills/command-scripts/_scripts/lib/envelope.py
  # (carried; its docstring is where the key table lives) or its shell twin envelope.sh (not carried); PowerShell has
  # no arm, so these two reads carry the marker and lint-jwt-cascade-parity
  # A3 pins their order.
  $jwt = [string]$r.data.value  # envelope-ok: PowerShell has no envelope arm; live-first order pinned by lint-jwt-cascade-parity A3
  if (-not $jwt -and $r.data.result) { $jwt = [string]$r.data.result.value }  # envelope-ok: the boxed fallback, same pin
  $mintSource = 'runner-eval'
}
$jwt = $jwt.Trim()
if (-not $jwt -and $tenant) {
  # Named, so neither default-slot door was asked: say which of the two it was.
  if ($absentNames -ge 1) { throw "this runner build has no get_coord_device_token entry - the only door that can be ASKED for tenant $tenant; export a COORD_DEVICE_JWT that claims it (never restart a running runner over this)" }
  throw "the runner holds no token for tenant $tenant (get_coord_device_token answered null) - not a sign-in problem"
}
# Shape-check before trusting it: a SIGNED-OUT runner answers 200 with an empty
# or non-token value, and sending that as a bearer turns a missing credential
# into a 401 the caller then has to decode. Reaching this with an EMPTY $jwt now
# means the runner really did answer without a token, not that the read missed.
if ($jwt.Split('.').Count -ne 3) { throw 'runner returned a non-JWT (signed out?)' }
# CLAIM CHECK: a token for ANOTHER tenant is discarded, never sent - its claim
# is named, the token never is. (No tenant resolved: unchanged, and on a runner
# holding several slots the tenant-less ask above already threw its 409.)
if ($tenant) {
  $p = $jwt.Split('.')[1].Replace('-', '+').Replace('_', '/'); switch ($p.Length % 4) { 2 { $p += '==' } 3 { $p += '=' } }
  $claim = ''; try { $claim = [string]([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($p)) | ConvertFrom-Json).tenant_id } catch { }
  if ($claim -ne $tenant.ToLower()) { $jwt = ''; throw "the runner minted a token claiming tenant '$claim', not this session's $tenant - DISCARDED, never sent" }
}
# An OLDER runner build hands back an EXPIRED token as a success instead of the
# typed 401 above: decode `exp` (expired = exp <= now - 30, the runner's own
# 30 s post-expiry grace, EXPIRY_LEEWAY_SECS)
# and name it the same way rather than send it. Judged AFTER the claim check:
# a wrong-tenant token is discarded as such whatever its exp.
$p = $jwt.Split('.')[1].Replace('-', '+').Replace('_', '/'); $p += '=' * ((4 - $p.Length % 4) % 4)
$exp = $null; try { $exp = [int64](([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($p)) | ConvertFrom-Json).exp) } catch { }
if ($exp -and $exp -le ([DateTimeOffset]::UtcNow.ToUnixTimeSeconds() - 30)) { throw "RUNNER_MINT_EXPIRED: the runner's coord credential has expired - sign in to the runner. Do not retry the mint; use (c) or Step 4b." }
# This session's own id beside the bearer, so coord stamps the gate with the
# session that registered it - the same validate-then-fall-through rule as the
# bash `caller_session_line` (plan
# 2026-09-30-session-attribution-is-too-sparse-to-derive-a-terminal-state).
$hdrs = @{ Authorization = "Bearer $jwt"; 'x-qontinui-transport' = 'http_agent_door'; 'x-qontinui-reporter' = 'gate' }
$cs = @($env:QONTINUI_AGENT_SESSION_ID, $env:CLAUDE_CODE_SESSION_ID) |
  Where-Object { $_ -cmatch '\A[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}\z' } |
  Select-Object -First 1
if ($cs) { $hdrs['X-Coord-Caller-Session'] = $cs }
Invoke-RestMethod -Uri 'https://coord.qontinui.io/coord/work-units/upsert' -Method Post `
  -Headers $hdrs -ContentType 'application/json' `
  -Body '{"slug":"<stem>","title":"<plan H1>"}'
# then POST .../coord/work-units/<stem>/register-gate with the same header.
```

⚠️ **Use `127.0.0.1`, never `localhost`** — Windows resolves `localhost` to `::1`
first and the runner binds IPv4 only, so you pay a doomed IPv6 connect first.
⚠️ **An operator Cognito bearer does NOT work here** — the work-unit/gate routes
sit on coord's device-authed `require_jwt` router and answer a Cognito IdToken
with `401 {"error":"invalid token"}`. That token is for the tenant-scoped
operator routes (`/pr-merge/health`), not these. Do not read that 401 as "coord
rejected my gate".

**(c) An explicitly exported `$COORD_AGENT_JWT`** — mint an acting-user Service
bearer and POST coord's routes directly:

```bash
COORD_HTTP_URL="${COORD_HTTP_URL:-https://coord.qontinui.io}"
# Workspace root as in Step 2 — `--git-common-dir`, NOT `--show-toplevel`, so a
# linked worktree resolves to the real root instead of its container. Getting
# this wrong here doesn't just mis-sweep: $ROOT locates the helper script below,
# so a worktree session silently reports "no acting bearer" for a missing PATH
# rather than a missing credential.
ROOT="${WORKSPACE_ROOT:-${QONTINUI_ROOT:-}}"
if [ -z "$ROOT" ]; then
  GC="$(git rev-parse --git-common-dir 2>/dev/null)"
  [ -n "$GC" ] && GC="$(cd "$GC" 2>/dev/null && pwd)"
  # The MAIN checkout is the parent of that .git. It IS the workspace root when
  # it holds the config checkout (a cwd at a workspace root that is its own
  # git repo); otherwise the workspace root is its parent. A bare dirname-twice
  # lands one level too high in the first case, and loses every helper sourced
  # from $ROOT along with the sibling sweep.
  # The test is the checkout's own .git, never the bare directory: a repo
  # can TRACK a docs-only directory of that name, and a -d test resolved
  # ROOT to that repo itself.
  if [ -n "$GC" ]; then
    MAIN="$(dirname "$GC")"
    if [ -e "$MAIN/qontinui-claude-config/.git" ]; then ROOT="$MAIN"; else ROOT="$(dirname "$MAIN")"; fi
  fi
fi
{ [ -n "$ROOT" ] && [ "$ROOT" != "." ]; } || ROOT="$PWD"
# STOP on a failed or empty mint — do not fall through. An empty $BEARER stages
# "Authorization: Bearer " and coord answers 401, which reads as "coord rejected
# the bearer" when the truth is "there was no bearer".
# Exit 4 is coord refusing the PRESENTER (not a paired device JWT or an
# allocated-authenticated agent token): to REGISTER, go to Step 4b.
# A missing helper is said here, before the call: `bash <missing-file>` exits
# 127, which collides with the helper's OWN exit 127.
AB_HELPER="$ROOT/qontinui-claude-config/scripts/coord-acting-bearer.sh"
[ -f "$AB_HELPER" ] && [ -r "$AB_HELPER" ] || { echo "helper not found under $ROOT"; exit 1; }
BEARER=$(bash "$AB_HELPER"); AB_RC=$?
[ "$AB_RC" = 4 ] && { echo "acting bearer refused: \$COORD_AGENT_JWT is not a proven presenter — to register, see Step 4b; to attest/withdraw, Steps 1-4"; exit 1; }
[ "$AB_RC" = 0 ] || \
  { echo "no acting bearer (exit $AB_RC: 127 = curl or JSON reader missing; otherwise no agent JWT / coord down) — see Step 4, then Step 5"; exit 1; }
[ -n "$BEARER" ] || { echo "acting-bearer mint returned empty — see Step 4, then Step 5"; exit 1; }
# Stage the bearer off argv, exactly as the mint itself does (PR #160): process
# cmdlines are world-readable on this multi-session machine. If you carried
# Step 2's shell forward, $AUTH is already covered by the trap set there; in a
# fresh shell set `trap 'rm -f "$AUTH"' EXIT` here.
# This session's OWN id as one `curl -H @file` header line, or nothing at all,
# so coord can stamp what this call writes with the session that made it (plan
# 2026-09-30-session-attribution-is-too-sparse-to-derive-a-terminal-state,
# Phase 2). The rule is coord-revive.sh's `caller_session_id`, and
# a test pins every copy of this function, byte-identical, to that rule:
# validate-then-fall-through, so a MALFORMED QONTINUI_AGENT_SESSION_ID cannot
# mask a good CLAUDE_CODE_SESSION_ID (a well-formed one still wins, stale or
# not: it is the deliberate override), and a non-uuid is never sent (coord
# would count it `malformed`). Not a credential; coord binds it to the device
# fail-closed.
caller_session_line() {
  local _cs
  for _cs in "${QONTINUI_AGENT_SESSION_ID:-}" "${CLAUDE_CODE_SESSION_ID:-}"; do
    if [[ "$_cs" =~ ^[[:xdigit:]]{8}-[[:xdigit:]]{4}-[[:xdigit:]]{4}-[[:xdigit:]]{4}-[[:xdigit:]]{12}$ ]]; then
      printf 'X-Coord-Caller-Session: %s\n' "$_cs"
      return 0
    fi
  done
  return 0
}
AUTH=$(mktemp) || { echo "mktemp failed — cannot stage the bearer off argv" >&2; exit 1; }
printf 'Authorization: Bearer %s\n' "$BEARER" > "$AUTH"
caller_session_line >> "$AUTH"
AUTHP=$AUTH; command -v cygpath >/dev/null 2>&1 && AUTHP=$(cygpath -w "$AUTH")
# DECLARE the rung, in the staged header file every call below already sends:
# coord's hand-written agent routes, reached directly (edit the attempted list
# to what you actually tried).
printf '%s\n' 'x-qontinui-transport: http_agent_door' \
  'x-qontinui-transport-attempted: native_mcp,loopback_proxy,write_forwarder' \
  'x-qontinui-reporter: gate' >> "$AUTH"
# 1. upsert the work unit (capture work_unit_id):
WU=$(curl -fsS -X POST "$COORD_HTTP_URL/coord/work-units/upsert" \
  -H @"$AUTHP" -H "Content-Type: application/json" \
  -d '{"slug":"<stem>","title":"<plan H1>"}')   # work_unit_id is in $WU
# 2. register the gate (the route's <stem> resolves the work unit; the body
#    carries phase_name. Only unit_ready/unit_status predicates additionally
#    carry the work_unit_id UUID inside the predicate itself):
curl -fsS -X POST "$COORD_HTTP_URL/coord/work-units/<stem>/register-gate" \
  -H @"$AUTHP" -H "Content-Type: application/json" \
  -d '{ "phase_name":"docs sync follow-up",
        "predicate":{"kind":"commit_live","repo":"qontinui/qontinui-coord",
                     "commit_sha":"<POST-LAND main sha>"},
        "clearance_audience":"agent",
        "gate_class":"routine-review" }'
# claim-anchored: POST $COORD_HTTP_URL/coord/gates/register
#   with claim_kind + resource_key + predicate (same bearer)
# attest (unchanged — keyed by gate_id):
curl -fsS -X POST "$COORD_HTTP_URL/coord/gates/<gate_id>/attest" \
  -H @"$AUTHP" -H "Content-Type: application/json"
```

The bearer is **agent-scoped** (work-unit writes + `register` only — never
approve/reject, and never withdraw). So a session whose only working rung is this
one can register a safety net it can never withdraw: `/vet-plan` §5.4 step 6's
no-withdraw-door skip (under `/vet-imp`) and `/implement-plan` Step 0.5's
`NO implement→ship net (no withdraw door: …)` arm register NO such net from it. `coord-acting-bearer.sh` reads `$COORD_AGENT_JWT` — its ONLY
source; there is no file sweep — and always prints `credential from <source>` to
stderr (the source name, never the token). Exit codes: `0` ok; `2` no
`$COORD_AGENT_JWT`; `3` mint failed; `4` coord refused the presenter (only a
paired device JWT or an allocated-authenticated agent token may act for the
operator) — to REGISTER, fall through to Step 4b, which mints its own bootstrap
credential for the two registration routes (register only; never spend an
`/agents/allocate` token there); to attest or withdraw, use a door carrying a
paired device JWT or the proxy nonce (Steps 1–4); `127` curl missing or no
working JSON reader (jq / python). Same claim-anchor
fallback applies (A2).

> **Step 3 is NOT independent of Step 2 — know what its failure means.** Both
> key off the **same proxy nonce** from the same `.mcp.json` family at call time
> (Step 2 spends it on MCP JSON-RPC, Step 3 on the forwarder's REST routes). So
> **if no `.mcp.json` is readable anywhere, Steps 2 and 3 are both down for one
> reason** — say so explicitly rather than walking the cascade to learn nothing;
> keep the per-candidate diagnostics distinct ("no `.mcp.json` readable
> anywhere" vs "N distinct files probed: file → HTTP code"). Step 1 is a partial
> exception: an already-connected coord-mcp client keeps working mid-session,
> but `/mcp` cannot re-establish it until the file is back. Fix it at the source
> — run `/mcp` (which rewrites the file with the live port + rotated key),
> **mint your own proxy nonce** (residual (a) above — the one mint that works
> headless), export `$COORD_AGENT_JWT`, or **mint a device JWT from the local
> runner's UI Bridge** (residual (b)): all three are independent of the file
> family, and neither runner mint needs a prior export, so a healthy runner alone
> is enough to register a gate. Reads are unaffected
> (`https://coord.qontinui.io/health` still answers); only coord *writes* block.
>
> **Which file wins decides which tenant you register under.** With several
> accounts and session-scoped tenancy on one machine, a sibling repo's
> `.mcp.json` may hold a **different account's** proxy nonce (the forwarder's
> injected device JWT — and so the tenant — follows the nonce). Sweep your own
> worktree / `$PWD` first when it matters, and check which candidate file won
> (the `live proxy: <file>` line) before trusting the attribution.

### Step 4 — Generic remote MCP: `POST $COORD_HTTP_URL/mcp` (probe: `tools/list` → HTTP 200 with a tool catalog)

Steps 2 and 3 both key off the **same proxy nonce**, so a `.mcp.json` family
that has gone stale takes them down together — and Step 3's residuals (b) and
(c) then spend their credential on a handful of **hand-written** `/coord/…`
REST paths, which reach exactly the routes someone wrote out. This rung is the
first that needs no `.mcp.json` at all **and** is not limited to a hand-listed
route set: coord serves its **whole MCP tool surface** over one plain HTTPS POST
at `$COORD_HTTP_URL/mcp` — JSON-RPC in the body, **no session handshake, no
`Mcp-Session-Id` to carry** — guarded by `require_jwt` alone. Verified live
2026-08-31: with a device JWT it answers **200 and a 75-tool catalog**;
unauthenticated it answers **401**.

**Take the device JWT residual (b) already minted and spend it HERE first.**
Residual (b) hands you a device JWT and then POSTs two REST routes with it;
this rung takes the *identical* credential and addresses coord tools **by
name**. That difference reaches well past `/gate`: roughly **14 coord writes
have no REST twin at all** — `coord_report_status`, `coord_send_message`,
`coord_record_decision`, `coord_memory_record`, `coord_reserve_resource`,
`coord_request_handoff`, `coord_yield`, `coord_request_merge` and more — so a
per-path REST rung *structurally cannot* carry them. A session whose local
transport is dead keeps most of its **sight** over Steps 3(b)/(c) and loses
most of its **voice**; this rung is what hands the voice back.

**Credential — the DEVICE JWT, and only that.** Three sources, first hit wins:
`$COORD_DEVICE_JWT`; then `~/.qontinui/coord-device-jwt`; then residual (b)'s
runner mint, which holds no secret at rest. Do not write a fourth copy of that
cascade here — residual (b) above is the bash/PowerShell form, and
`scripts/lib/coord-credential.psm1` (`Get-CoordDoorTransport` → `Kind =
'bearer'`) is the shipped implementation, which additionally reports a headless
runner as a **dead transport** rather than a missing credential.

> The file token expires (~4 h). When it has, refresh it with the tracked, eval-free refresher
> `bash <workspace-root>/qontinui-claude-config/scripts/refresh-coord-device-jwt.sh --if-stale`
> (`--tenant <uuid>` on a device bound to several tenants; it never prints the token, and exits 2 when
> the runner is unreachable) before treating the file source as missing.

> ⚠️ **NEVER carry this rung on a JWT minted from `POST /agents/allocate`.**
> That route is genuinely unauthenticated and mints a **4-hour full-scope agent
> JWT** to anyone who knows a registered device UUID. It is an open security
> question the plan
> `2026-08-31-coord-mcp-credential-selection-by-binding-provenance` surfaces and
> explicitly refuses to build on; a new rung that depended on it would deepen
> exactly the exposure under question. Device JWT, or this rung does not run.
> The acting bearer from residual (c) is also not this rung's credential: it is
> agent-scoped and register-only, so it cannot carry the general tool surface.

```bash
COORD_HTTP_URL="${COORD_HTTP_URL:-https://coord.qontinui.io}"
# $DEVICE_JWT comes from the three sources above — residual (b) leaves it in
# hand. Stage it OFF argv exactly as the Step-2 sweep stages the nonce; if you
# carried Step 2's shell forward, $AUTH is already covered by that trap, and in
# a fresh shell the guard below sets one that covers $HDR too.
[ -n "$DEVICE_JWT" ] || { echo "no device JWT — LOCAL fault, not a coord verdict; see residual (b)" >&2; exit 1; }
# This session's OWN id as one `curl -H @file` header line, or nothing at all,
# so coord can stamp what this call writes with the session that made it (plan
# 2026-09-30-session-attribution-is-too-sparse-to-derive-a-terminal-state,
# Phase 2). The rule is coord-revive.sh's `caller_session_id`, and
# a test pins every copy of this function, byte-identical, to that rule:
# validate-then-fall-through, so a MALFORMED QONTINUI_AGENT_SESSION_ID cannot
# mask a good CLAUDE_CODE_SESSION_ID (a well-formed one still wins, stale or
# not: it is the deliberate override), and a non-uuid is never sent (coord
# would count it `malformed`). Not a credential; coord binds it to the device
# fail-closed.
caller_session_line() {
  local _cs
  for _cs in "${QONTINUI_AGENT_SESSION_ID:-}" "${CLAUDE_CODE_SESSION_ID:-}"; do
    if [[ "$_cs" =~ ^[[:xdigit:]]{8}-[[:xdigit:]]{4}-[[:xdigit:]]{4}-[[:xdigit:]]{4}-[[:xdigit:]]{12}$ ]]; then
      printf 'X-Coord-Caller-Session: %s\n' "$_cs"
      return 0
    fi
  done
  return 0
}
[ -n "$AUTH" ] || { AUTH=$(mktemp) || exit 1; trap 'rm -f "$HDR" "$AUTH"' EXIT; }
printf 'Authorization: Bearer %s\n' "$DEVICE_JWT" > "$AUTH"
[ -s "$AUTH" ] || { echo "cannot stage the JWT header (LOCAL fault)" >&2; exit 1; }
caller_session_line >> "$AUTH"   # after the guard, so it can never satisfy it
AUTHP=$AUTH; command -v cygpath >/dev/null 2>&1 && AUTHP=$(cygpath -w "$AUTH")
# PROBE first — this rung's own validation. A 200 whose body carries no
# JSON-RPC `result` is NOT a live door: treat it as dead and report Step 5.
# BUDGET. `--connect-timeout 5 -m 15` — the same pair `coord-revive.sh` spends
# on this EXACT call (`PROBE_CONNECT_TIMEOUT` / `PROBE_TIMEOUT`, whose comment
# names "the L3/L4 bearer probes against ${COORD_URL}/mcp" as what the 15s
# covers). A probe is the one call in a cascade that must not be allowed to
# hang: this rung is REMOTE, so unlike the Step-2 loopback sweep a black-holed
# host can stall it indefinitely, and it is the last live rung — a hang here
# costs the caller the honest-failure report it was owed. The action calls
# below carry no bound on purpose: once the probe has said the door is live, a
# slow write is still a write, and killing one at 15s would leave a coord-side
# effect nobody read back.
# DECLARE the rung, in the staged header file every call below already sends:
# coord's remote MCP door, reached directly (edit the attempted list to what you
# actually tried).
printf '%s\n' 'x-qontinui-transport: remote_mcp' \
  'x-qontinui-transport-attempted: native_mcp,loopback_proxy' \
  'x-qontinui-reporter: gate' >> "$AUTH"
curl -fsS --connect-timeout 5 -m 15 -X POST "$COORD_HTTP_URL/mcp" \
  -H "Content-Type: application/json" \
  -H @"$AUTHP" -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
# register (plan-anchored). The argument shape is Step 1's, unchanged — this IS
# that native tool, reached over HTTPS instead of the client's cached transport:
curl -fsS -X POST "$COORD_HTTP_URL/mcp" -H "Content-Type: application/json" \
  -H @"$AUTHP" \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
        "name":"coord_register_gate",
        "arguments":{"work_unit_id":"<uuid>","phase_name":"deploy confirmation",
          "predicate":{"kind":"deploy_healthy","service":"coord",
                       "expected_rev":"<sha the deploy must INCLUDE>"},
          "clearance_audience":"agent","gate_class":"ops-confirm"}}}'
# Everything else is the same POST with a different name/arguments pair — NOT a
# different route, which is the whole point of this rung:
#   claim-anchored (A2's fallback, no slug):
#     "name":"coord_register_gate",
#     "arguments":{"claim_kind":"file_glob","resource_key":"<path>",
#                  "predicate":{"kind":"ci_green","repo":"qontinui/qontinui-coord",
#                               "head_sha":"<the sha CI must be green for>"},
#                  "clearance_audience":"agent","gate_class":"security-surface"}
#   attest:   "name":"coord_attest_gate",   "arguments":{"gate_id":"<id>","verdict":"met"}
#   withdraw: "name":"coord_withdraw_gate", "arguments":{"gate_id":"<id>","reason":"<why>"}
```

Read the `gate_id` **and the verdict** out of the JSON-RPC `result`, exactly as
for Step 1 — the honesty rules below do not soften because the transport
changed. **A `401` here is a credential verdict, not a coord outage**; a `404`
on `/mcp` would mean this coord deployment predates the route; and a `200`
carrying a JSON-RPC `error` object is a **failed call**, never a registration.

⚠️ **A `404` here is a CAUSE — do not name it from this one request.** The
measurement, *"`POST $COORD_HTTP_URL/mcp` answered `404`"*, is always reportable.
*"this coord deployment predates the route"* is a mechanism about a remote
service inferred from a single client, and it is the expensive kind of wrong: it
sends the next reader off to wait for a deploy that has already happened.
Falsify it first, cheapest rung first.

1. **Ask a second, independent instance of the door — and the strong instance is
   a SEPARATE HOST, which this file used to leave unnamed.** `api.qontinui.io`
   is a **different program on a different host** (qontinui-web's FastAPI
   backend; coord is a Rust service behind `coord.qontinui.io`), so its answer
   is independent of anything wrong with coord's deployment in a way that no
   same-host probe can be:
   `curl -sS -o /dev/null -w '%{http_code}\n' -m 10 "${QONTINUI_WEB_HTTP_URL:-https://api.qontinui.io}/api/v1/plan-library?kind=plan&limit=1"`.
   Measured 2026-09-06: `401` anonymous, **`200`** with a `user_id`-bearing
   device JWT (`~/.qontinui/coord-device-jwt`; an `/agents/allocate` token
   carries no `user_id` and is not a substitute). **Either code is a pass** — the
   fleet's serving plane is up, so your `404` is about coord's `/mcp` mount and
   nothing wider. Only a connect failure leaves this axis **UNKNOWN**, and
   UNKNOWN is still not "down".
   ⚠️ **Two discriminators, both measured the same day, both of which read as a
   credential verdict to a careless probe.** (i) **Method, not credential:**
   `GET https://api.qontinui.io/api/v1/memory/query` answers `405` while `POST`
   answers `401` anonymous and `422` with a device JWT — a `422` there means the
   door is OPEN and only the body was wrong. (ii) **Prefix, not credential:**
   `POST https://coord.qontinui.io/agents/allocate` answers `422` anonymous while
   `POST https://coord.qontinui.io/coord/agents/allocate` answers `404`
   `no_such_route` (measured 2026-09-13; it answered `401` through 2026-09-06) —
   the same capability, one path segment apart, two different-looking verdicts.
   The 404 body now says outright that it is about the PATH and not about your
   credential, and its `did_you_mean` names `POST /agents/allocate`.
2. **Then ask the same host — the weak instance.** `coord.qontinui.io` serves a
   credential-free route:
   `curl -sS -o /dev/null -w '%{http_code}\n' -m 10 "${COORD_HTTP_URL:-https://coord.qontinui.io}/coord/agent-prompt-documents"`.
   Measured 2026-09-06: `401` anonymous, `200` with that same device JWT; and
   `GET ${COORD_HTTP_URL}/health` answers `200` with no credential at all.
   A `401` from it is a **pass** — it proves the deployment is up and routing
   `/coord/…`, which narrows your `404` from *"coord predates `/mcp`"* to
   *"`/mcp` is not mounted for this caller"*, a different remedy. It is weaker
   than probe 1 because it shares a host, a TLS terminator and a deploy with the
   thing you are accusing. If Step 2's loopback proxy answered for you, that is
   a second client path to the same deployment — weaker still, but a `200` there
   refutes the deployment-wide claim outright.
3. **Where any door answers, call `coord_recent_findings`** with `topic:
   "coord-transport"`, or the `resource_keys` of the plan and repo you are
   gating. Peers drive this same door continuously, so a deployment-wide `/mcp`
   regression is exactly the condition one of them has already filed — and
   `coord.findings` is pull-by-relevance: nothing pushes a finding at you, so a
   session that never asks is told nothing. HTTP twin when the tool is masked or
   its transport is dead: `GET
   $COORD_HTTP_URL/coord/agent-findings?topic=…&resource_keys=…`.

If no instance can be reached, the verdict is **UNKNOWN**, not confirmation
of the local mechanism, and the Step-5 block below must say so — naming every
probe you actually ran, **and naming the ones you did not** as `not attempted`.
An axis you skipped is not an axis that failed.

### Step 4b — The bootstrap credential: the one rung that needs no runner (probe: `POST $COORD_HTTP_URL/agents/credential` → HTTP 200 with a JWT-shaped `token`)

<!-- lint-coord-door-parity: allow attest
     lint-coord-door-parity: allow withdraw
     lint-coord-door-parity: allow upsert
     lint-coord-door-parity: allow register-gate
     Same reason Step 3 carries its marker: this rung is reached ONLY after
     Step 1 established that the native MCP door is absent from this session,
     so naming that tool inside the fallback built for its absence inverts the
     step's whole subject. The routes below are named because they are the ONLY
     places this bearer may be spent. The tool names are deliberately NOT
     written in this comment — spelling them would satisfy check #32's token
     test on its own and quietly make these markers decorative. -->

**This rung works, and it is the last one before Step 5's honest failure. Try it
before you write that block.** Measured against production coord from
a Linux fleet box on 2026-09-04, from a Windows fleet box on 2026-09-06, and
again from that Linux box on **2026-09-13** (this file's own re-probe): the
anonymous `POST $COORD_HTTP_URL/agents/credential` answered **`200`** with
`{token, token_exp, token_jti}`, and the control read
`GET $COORD_HTTP_URL/coord/agent-findings?limit=1` answered **`200`** over that
bearer while answering **`401`** without it — so the `200` is the token's doing,
not an open route.

**The route is in coord's source, so this is not probe-only.**
`pub async fn post_credential` (`crates/coord/src/agent_worktrees.rs`) is
registered at `/agents/credential` in `crates/coord/src/routes.rs` on
`qontinui-coord` `origin/main`, commit **`5dd99cc3`** (PR #1850, ff-landed).
Cite the commit for *existence* and a dated probe for *reachability* — they go
stale at different rates.

**Why this rung is not a spelling of the four above.** Steps 1–4 are less
independent than the numbering suggests: Step 2 *is* the runner, Step 3 is the
runner's forwarder, and every mint in the Step-3/Step-4 credential cascade
except the two static files is minted *by* the runner. One wedged runner takes
all of them down at once, and the static files hold a **~4h** device JWT, so
they are expired far more often than not. This rung's only input is a **file on
disk**. Plan
`2026-08-28-closeout-has-no-durable-store-when-the-runner-is-offline`.

**The shape.** Resolve a `device_id` — `$QONTINUI_MACHINE_ID` first, else
`~/.qontinui/machine.json` `"device_id"`, falling back to the legacy
`"machine_id"` — and POST it **anonymously** (no `Authorization` header of any
kind) to `$COORD_HTTP_URL/agents/credential`. This is the
credential-mints-itself carve-out shape: a dedicated credential-only route is
anonymous *because requiring a credential to obtain one is circular*. coord's
own ungated-route list is the precedent to cite (`crates/coord/src/routes.rs`;
the `operator_admin_writes` sub-router is the inverse — the routes explicitly
fenced behind `require_role("admin")`).

```bash
# device_id — LOCAL only. An absent id is a statement about this box, never a
# coord verdict, and nothing is sent: an empty device_id would draw a 4xx you
# would then blame on coord.
DEV="${QONTINUI_MACHINE_ID:-}"
if [ -z "$DEV" ] && [ -r "$HOME/.qontinui/machine.json" ]; then
  DEV=$("${PYTHON:-python3}" -c 'import json,os,sys
try:
    d=json.load(open(os.path.expanduser("~/.qontinui/machine.json")))
    sys.stdout.write(d.get("device_id") or d.get("machine_id") or "")
except Exception:
    pass')
fi
[ -z "$DEV" ] && echo "BOOTSTRAP_NO_DEVICE_ID (local — nothing sent)" >&2

# The token NEVER touches argv. Same rule, same reason, same mechanism as the
# proxy nonce in Step 2: process cmdlines are world-readable on this
# multi-session machine. Stage it in a private tempfile and pass `curl -H @file`.
# `cygpath -w` for the SAME reason Step 2 converts its header path: a native
# curl.exe cannot open mktemp's POSIX path when MSYS pathconv is off, and it
# fails SILENTLY — exit 0, right http_code, body written where bash never looks.
HDR=$(mktemp); chmod 600 "$HDR"
BODY=$(mktemp)
trap 'rm -f "$HDR" "$BODY"' EXIT
# No shell positional anywhere: a `$` followed by a digit is a HARNESS
# placeholder that is substituted before this body is injected. One reader per
# path, exactly as Step 2's `hdrp` is written.
hdrp() { command -v cygpath >/dev/null 2>&1 && cygpath -w "$HDR" || printf '%s' "$HDR"; }
bodyp() { command -v cygpath >/dev/null 2>&1 && cygpath -w "$BODY" || printf '%s' "$BODY"; }
CODE=$(curl -sS -o "$(bodyp)" -w '%{http_code}' -m 25 \
  -X POST "$COORD_HTTP_URL/agents/credential" \
  -H 'Content-Type: application/json' -d "{\"device_id\":\"$DEV\"}")
# The token is read on STDIN, never handed to jq as an argument — same rule as
# Step 2's `mcp_url`/`mcp_key` readers, and for the same MSYS reason.
# jq is NOT guaranteed to exist — it is ABSENT on the Windows operator box
# (verified 2026-08-06). With `jq ... 2>/dev/null` alone, a missing binary is
# indistinguishable from an absent field: the header would be written with an
# EMPTY bearer, the control read would 401, and this rung would report
# BOOTSTRAP_TOKEN_UNVERIFIED about a mint that succeeded. Pick a reader up front
# and fail LOUD, exactly as Step 2 does.
if command -v jq >/dev/null 2>&1; then
  read_token() { jq -r '.token // ""' < "$BODY"; }
elif command -v python3 >/dev/null 2>&1 || command -v python >/dev/null 2>&1; then
  read_token() { "${PYTHON:-python3}" -c 'import json,sys
try:
    sys.stdout.write(json.load(sys.stdin).get("token") or "")
except Exception:
    pass' < "$BODY"; }
else
  echo "BOOTSTRAP reader missing: neither jq nor python is on PATH, so the mint response cannot be read. LOCAL fault — say so; it is not a coord verdict." >&2
  read_token() { printf ''; }
fi
TOK=$(read_token)
[ -z "$TOK" ] && echo "BOOTSTRAP_NO_TOKEN_IN_RESPONSE (HTTP $CODE, but no token field was readable)" >&2
# This session's OWN id as one `curl -H @file` header line, or nothing at all,
# so coord can stamp what this call writes with the session that made it (plan
# 2026-09-30-session-attribution-is-too-sparse-to-derive-a-terminal-state,
# Phase 2). The rule is coord-revive.sh's `caller_session_id`, and
# a test pins every copy of this function, byte-identical, to that rule:
# validate-then-fall-through, so a MALFORMED QONTINUI_AGENT_SESSION_ID cannot
# mask a good CLAUDE_CODE_SESSION_ID (a well-formed one still wins, stale or
# not: it is the deliberate override), and a non-uuid is never sent (coord
# would count it `malformed`). Not a credential; coord binds it to the device
# fail-closed.
caller_session_line() {
  local _cs
  for _cs in "${QONTINUI_AGENT_SESSION_ID:-}" "${CLAUDE_CODE_SESSION_ID:-}"; do
    if [[ "$_cs" =~ ^[[:xdigit:]]{8}-[[:xdigit:]]{4}-[[:xdigit:]]{4}-[[:xdigit:]]{4}-[[:xdigit:]]{12}$ ]]; then
      printf 'X-Coord-Caller-Session: %s\n' "$_cs"
      return 0
    fi
  done
  return 0
}
# DECLARE the rung in the same staged file (plan
# 2026-09-20-first-rung-coord-reachability-is-unmeasured-then-unfixed), with the
# rungs that refused you in cascade order (edit the attempted list to what you
# actually tried); the caller-session line goes LAST, after every write it must
# follow.
ATTEMPTED_HDR='x-qontinui-transport-attempted: native_mcp,loopback_proxy,write_forwarder,remote_mcp,http_agent_door'
printf 'Authorization: Bearer %s\n' "$TOK" > "$HDR"
[ -s "$HDR" ] || { echo "cannot stage the bootstrap bearer header (LOCAL fault, not a coord verdict)" >&2; exit 1; }
printf '%s\n' 'x-qontinui-transport: bootstrap_credential' "$ATTEMPTED_HDR" 'x-qontinui-reporter: gate' >> "$HDR"
caller_session_line >> "$HDR"
# VERIFY BEFORE USE — a mint is not an authentication.
curl -sS -o /dev/null -w '%{http_code}\n' -m 20 -H @"$(hdrp)" \
  "$COORD_HTTP_URL/coord/agent-findings?limit=1"   # must be 200
```

**Then spend the bearer ONLY on the REGISTRATION routes Step 3 already spells
out** — `POST $COORD_HTTP_URL/coord/work-units/upsert` and
`POST $COORD_HTTP_URL/coord/work-units/<stem>/register-gate` — with the header
FILE (`-H @"$(hdrp)"` in place of that block's `-H @"$AUTHP"`), never the token
on argv. That file already DECLARES this rung — the
`bootstrap_credential` transport, the `x-qontinui-transport-attempted` list of
the rungs that refused you, and reporter `gate` — so it replaces that block's
`http_agent_door` lines rather than adding to them. **ATTEST and WITHDRAW are not on this rung.**
Anyone can mint this bearer for any registered device, so it proves nothing
about who is clearing or withdrawing a gate (plan
`2026-09-23-anonymous-agent-credential-mint-can-act-as-any-registered-device`,
decision finding `a777c0e6`). **That fence is coord's too now, not only THIS
rung's:** the server-side refusal (`403 bootstrap_credential_scope`, from
`crates/coord/src/auth_bootstrap_scope.rs`) landed on coord `origin/main` on
2026-10-18 via qontinui-coord#3363 (`6b604d803`, stack tip `40498d7ab` — the
route-around rebuild of #3146, which superseded #2948 and #2437), and both
`coord_attest_gate` and `coord_withdraw_gate` are in its
`BOOTSTRAP_DENIED_TOOLS`. A REST `403` with that code — or, over `/mcp`, a
successful `result` with `isError: true` and `structuredContent.error ==
"tool_not_available_to_principal"` (neither tool has an HTTP twin in
`MCP_HTTP_DOORS`; since qontinui-coord#3852 — `f50fd538c`, live in the
serving build `79429fa20` as of 2026-11-08 — the text names the boundary anyway:
"… this credential was minted without proof of device possession and is
limited to the bootstrap reads and closeout writes on every door", and an older
coord sends the generic masked-tool sentence instead, so classify on the code,
not the prose) — is the boundary, not an outage — do not retry it
on another bootstrap mint; attest or withdraw over a door that carries a paired
device JWT or the runner's proxy nonce (Steps 1–4a), or report the gate spec
as unattested. **`POST $COORD_HTTP_URL/mcp` does accept this bearer**, as
`principal_kind: agent` (measured 2026-10-02 with `coord_query_identity`, HTTP
200 `isError:false`). This paragraph used to say "never carry it onto `/mcp`:
that door's device-JWT-only constraint is unchanged"; no such constraint answers
today. The bearer is `sub_type=agent` with a DEVICE subject
(`sub=device:<uuid>`) and no `agent_id` claim, so what it may call there is
`tools/list`'s answer over the same bearer, never this page's — and that answer
says what coord ACCEPTS, not what this rung may do. Attest and withdraw stay off
this bearer on ANY door, `/mcp` included, for the reason given above: anyone can
mint it for any registered device, so it proves nothing about who is clearing a
gate. This rung spends it on the two registration routes above and nothing else. `coord-revive.sh`'s
`PARTIAL_BOOTSTRAP` block states the same `/mcp` acceptance; this rung and that
one are the same door and must report it in one spelling. The attest/withdraw
fence is this rung's rule, not that block's. **Its consequence for a
continuation-bearing gate:** a session whose only working rung is this one can
register a safety net it can never withdraw, so `/vet-plan` §5.4 step 6's
no-withdraw-door skip (under `/vet-imp`) and `/implement-plan` Step 0.5's
`NO implement→ship net (no withdraw door: …)` arm register NO such net from it.

**What the bearer is, measured.** EdDSA, `iss=qontinui-coord`,
`sub=device:<device_id>`, `sub_type=agent`, tenant resolved server-side from
`coord.devices`, **~4h** TTL (14400s), and every scope empty or false
(`git_push []`, `merge_propose false`, `build_submit false`,
`strategy_admin false`, `introspect false`, no NATS subjects) — narrower than
the sibling `/agents/allocate` token. Use it for the write you came for and
**discard it**: never persist it, never print it, never put it on any process's
argv.

**Verdict vocabulary — reuse `coord-revive.sh`'s L5 spellings verbatim** so
`/gate` and `/coord-revive` report one failure in one spelling:
`BOOTSTRAP_NO_DEVICE_ID`, `BOOTSTRAP_MACHINE_FILE_MALFORMED`,
`BOOTSTRAP_ROUTE_ABSENT`, `BOOTSTRAP_DEVICE_REJECTED`,
`BOOTSTRAP_NO_TOKEN_IN_RESPONSE`, `BOOTSTRAP_TOKEN_UNVERIFIED`,
`BOOTSTRAP_UNREACHABLE`. Their full meanings are the verdict table in
`.claude/skills/coord-revive/SKILL.md`. Two of them are worth restating here:

- **`BOOTSTRAP_ROUTE_ABSENT` is now a REGRESSION, not a known-absent rung.** A
  `405` is how an unregistered POST under `/agents/` reads on this router
  (`POST /agents/definitely-not-a-route` returns the identical empty `405`,
  measured 2026-09-02 and re-confirmed 2026-09-04), so "route absent" is spelled
  405 here rather than 404 — but the same anonymous POST answered `200` on
  2026-09-04, 2026-09-06 and 2026-09-13, so hitting this arm means a rollback or
  a different deployment. Name the code you saw and report it as a regression.
- **`BOOTSTRAP_TOKEN_UNVERIFIED` is never LIVE.** The mint succeeded and the
  control read did not answer `200`. Report BOTH facts; a mint you did not
  verify is not a credential.

> ⚠️ **A failing route does NOT license `POST $COORD_HTTP_URL/agents/allocate`
> as a substitute.** Step 3's prohibition is unqualified and three shipped
> documents carry it. The gate once cited as live authority for the question —
> coord gate **`ece99898-30c6-4f8c-be8e-1de5f09abebc`** — **re-verify it with
> `coord_gate_inspect` (or `/gate-sweep`) before citing it here or anywhere; a
> withdrawn gate reads identically to an open one in prose, so this pointer is
> mandatory and no sentence below is a substitute for asking.** Read that way it
> is `operator_approval`, `gate_class: security-surface`, and **`withdrawn`**, as
> is its successor `3c9b18ca-3300-4dbe-a2f4-1d6db5e5a6d5` — **`coord_gate_inspect`
> that one too** (read 2026-09-11: *"DECIDED, not escalated: do NOT clamp"*),
> which names allocate's anonymity as the residual for the narrower MintCaller
> route. So the allocate question is
> **UNKNOWN — neither still-gated nor cleared — and UNKNOWN is not permission.**
> Two further reasons the prohibition stands independently of any ruling: #1850
> supplies the sanctioned door above and narrows allocate's anonymous scopes,
> and every recovery through allocate manufactures an unreapable
> `coord.agent_worktrees` row. The honest outcome of a failed Step 4b is **Step
> 5 with its full staleness disclosure** — never a token from that door.

**Record that you got this far.** Reaching Step 4b means every ordinary door
failed, which is the condition the fleet most wants counted. `coord-revive.sh`
writes two `guard_decide` breadcrumbs into
`~/.qontinui/logs/guard-decisions.log` for exactly this; if you ran the cascade
by hand, say so in your Step 5 block rather than leaving the reach unrecorded.

### Step 5 — Honest failure (never a silent no-op)

If all five steps fail — Step 4b included — **do not pretend**. Report exactly which link is missing
and point at the self-check:

> **gate NOT registered.** No transport reached coord:
> native `coord_register_gate` not in this session's tool allow-set; no live
> proxy nonce found in any candidate `.mcp.json` (root `:PORT` → HTTP CODE,
> siblings → …) — which downs Step 2 (JSON-RPC) and Step 3 (forwarder REST)
> together; **in-process nonce mint** `POST /coord-mcp/provision-session` →
> TYPED CODE (see residual (a) — name which one); **runner UI Bridge mint
> unavailable** (`127.0.0.1:9876` unreachable, or the runner is signed out and
> returned a non-JWT); acting-bearer mint failed (exit N: `$COORD_AGENT_JWT`
> unset (2) / mint refused or coord down (3) / presenter refused (4) / curl or
> JSON reader missing (127)); **generic remote MCP** `POST $COORD_HTTP_URL/mcp` → HTTP
> CODE, or NO DEVICE JWT RESOLVABLE (say which — and never reach for an
> `/agents/allocate` token to make this line go away);
> **bootstrap credential** `POST $COORD_HTTP_URL/agents/credential` → HTTP CODE
> or one of the `BOOTSTRAP_*` verdicts (say which — a `200` here was measured
> 2026-09-04, 2026-09-06 and 2026-09-13, so a non-2xx is a REGRESSION worth
> naming, not a known-absent route; and whatever the code, `/agents/allocate`
> stays prohibited), or **NOT ATTEMPTED**;
> **web-host axis** `GET https://api.qontinui.io/api/v1/plan-library?kind=plan&limit=1`
> → HTTP CODE, or **NOT ATTEMPTED** (say which — `401` anonymous and `200` with
> a `user_id`-bearing device JWT were both measured 2026-09-06, and either is a
> PASS that refutes a fleet-wide claim).
> Run **`coord doctor`** (runner self-check — names the one failing link + its
> fix) to diagnose the missing credential, then re-run `/gate`.
> `FLOOR-CLAIM:` <the block `bash <session-workdir>/.claude/skills/coord-revive/coord-revive.sh --floor-claim` printed,
> pasted verbatim — probe time, runner build, this box's load, one line per
> door>.

**All EIGHT lines must be true before you report this — and the block is not
complete without the `FLOOR-CLAIM:` line under them.** That line is the only
sanctioned form of "no transport reached coord": it carries the probe time, the
runner build and the load the sample was taken under, so a reader a day later
can age it. It reads `verdict=FLOOR` only when every door was dead AND this box
was not under its own load; `verdict=UNKNOWN` — exit 5 (sampled under own load,
or an unreadable load) or exit 1 with `reason=axis-unprobed` (an axis beyond the
native-tools row was never asked) — means THIS REPORT is UNKNOWN: re-run after
the builds finish, or probe the unprobed axis, and do not write "unavailable"
from that sample. The two runner-mint
lines are the ones most often skipped, and they are the ones that most often
would have worked: a rotated nonce 401s every `.mcp.json` at once while the
runner itself is perfectly healthy. If you did not probe `:9876`, you have not
exhausted the cascade — say "not attempted", never "unavailable".

**The eighth line is a HOST axis, and it is the one this block spent its whole
life without.** The first seven are all `coord.qontinui.io` plus loopback — one
host, one program — so every one of them can fail together for a single cause
that says nothing about whether the fleet's serving plane answers. The exit
criterion, stated here so it is checkable rather than assumed:

- **This block may not be emitted while another axis answers.** A `200` or a
  `401` from `api.qontinui.io` is an axis answering, so it forecloses "no
  transport reached coord" as written — the honest report there is a *credential*
  or *route* failure on the coord host, named as such.
- **An unprobed axis is `not attempted`, never `unavailable`.** That distinction
  is already this block's rule for `:9876`; the host axis is simply the axis it
  did not have. A line that says `NOT ATTEMPTED` is honest and cheap to fix; a
  line that says "unavailable" about a host nobody asked is the fabricated
  negative this whole section exists to prevent.
- **A verdict names the axes it did NOT probe**, in the same breath as the ones
  it did — see the census fence below, which is the same rule for capability
  negatives generally.

And if this report is about to harden into a **capability** claim — that the
route is not mounted, that the door does not exist, that agents cannot register
a gate here — a seven-line probe report is still a sample, not a search:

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

**And there is a FURTHER verdict that is not a failure of the credential at all.**
If `GET http://127.0.0.1:9876/health` answers with `frontendReady: false`, then
the UI-Bridge mint could never have worked on this box and its failure proves
nothing about your sign-in state. Report that arm distinctly:

> **gate NOT registered — the runner is HEADLESS, so the UI-Bridge mint route is
> unavailable** (`/health`: `frontendReady: false`, `frontendState:
> "window_missing"`). That is a **dead transport, not an absent credential**: a
> live device credential may be sitting in the runner store the whole time.
> The in-process door for this box is residual (a); its typed refusal (NAME IT)
> is the fact to act on. Do NOT report this as "signed out", and do not tell the
> operator to sign a runner in over it.

Key that arm on **`/health.frontendReady`**, never on the mint's timeout string:
a desktop runner that is merely slow to boot its WebView produces exactly the
same timeout, and keying on the text would leave the ambiguity in place. A
`/health` probe that itself failed is **UNKNOWN** — it is not a licence to claim
either arm.

(If a `.coord-mcp-status` breadcrumb exists in your cwd, quote its reason here —
**with its age**. It is the RUNNER's own record of why this workdir got no
working coord-mcp, and **six of its fourteen reasons mean that provisioning pass
wrote no `.mcp.json`** — which explains the missing door rather than adding a
second fault to chase. The other eight are the probe's typed verdicts
(`TIMEOUT`, `CONNECT_REFUSED`, `UNAUTHORIZED (401)`, `CREDENTIAL_REFRESHING
(503)`, `HTTP <observed>`, `HTTP_200_NOT_MCP`, `TRANSPORT`, and the
runner-credential verdict — that last one meaning the `.mcp.json` and its nonce
are FINE and the RUNNER's own coord credential cannot answer) and mean the
opposite: a config WAS written — the first seven because the probe got no usable
answer at spawn, the eighth because the runner's own credential is dark — which its
provision-time writer records before any probe runs at all, though its other
writer IS the probe, on a 401 carrying a `runner_credential_*` code. Only `TIMEOUT` establishes
nothing — its own text says `NOT known dead`, and a merely SATURATED runner
produces it — so quote that one as the fault the runner recorded rather than
as a diagnosis; a breadcrumb still guessing a three-way cause in its
parenthesis came from a build predating the typed verdicts. Read "NOT written" as a fact about that pass, not the workdir: a
re-provision leaves an earlier stale config in place, and one reason
(`workdir .mcp.json declares no coord-mcp`) covers three shapes at once — a
foreign config, an unparseable one, or, at a secondary runner's umbrella root,
no file at all — so read it as "the guard refused", never as "the file is fine
and merely not ours".

**Age it before you quote it.** The file's second line is a JSON stamp
(`written_at`, `workdir`, `port`, `verdict`, `build_id`, `schema`). Older runner
builds write line 1 alone. **A stamp older than 30 minutes, an unreadable one,
or no line 2 at all is UNKNOWN — not a fault and not health**: say so, quote it
as an explanation, and let the cascade's own probes settle what is true now. If
line 2's `workdir` is not your cwd, say that too — you are looking at another
directory's evidence. Its **absence proves nothing** either: a healthy provision
and a workdir the runner never provisioned both write nothing at all, and the
runner writes into the workdir IT provisioned, which from a linked worktree is
often the primary checkout rather than your cwd.
Reason table, the stamp and the freshness rule: your deployment's coord
gates-and-access reference, where it ships one.)

---

## Attest — close the loop

`attest` is the same cascade: prefer MCP `coord_attest_gate` (pass `gate_id` —
works from a device session since attest takes no upsert); fall back to the device
loopback forwarder `POST http://127.0.0.1:{runner_port}/coord-mcp/gates/{gate_id}/attest`
(header `X-Coord-Mcp-Proxy-Key`, or `Authorization: Bearer <nonce>` on newer
configs; no body bearer — the maskless tier: a masked
session has only the proxy nonce, not a raw device JWT; runner `mcp_api.rs`
`CoordWriteTarget::AttestGate` forwards it to coord's unchanged
`POST /coord/gates/{gate_id}/attest`), then `coord_attest_gate` over the
generic remote MCP door (Step 4 — `POST $COORD_HTTP_URL/mcp`, device JWT),
then the direct device-authed
`POST $COORD_HTTP_URL/coord/gates/:gate_id/attest` (HTTP). It is legal **only** on an OPEN
`operator_approval` gate whose `clearance_audience = 'agent'`, in your own tenant
— a cross-tenant, already-cleared, `operator`-audience, or non-approval gate is
not agent-attestable; leave those for the operator. Discover the gate by the
`gate_id` you recorded at registration, or look it up by anchor:
`GET $COORD_HTTP_URL/coord/agent-gates?work_unit_id=<id>&phase_name=<name>` (or
the claim-anchored query) and find the OPEN gate your work satisfied. Use the
**`agent-`** path — the operator `GET /coord/gates` is `TenantId`-only and 403s
a device JWT; `/coord/agent-gates` takes the same query params but is
**read-only** (every gate verb stays on the operator routes).

**Attest verdict (LIVE — coord PR #1249 landed):** attest takes
`verdict: "met" | "not_met"` (default `"met"`; `reason` REQUIRED for
`not_met`) on the same cascade. `not_met` is the reject door — use it when you
verified the gate's condition is **unsatisfiable**: the gate goes to `failed`
with your identity stamped, and deliberately does NOT page. Who may attest —
and whether the hardcoded agent-audience rule above still applies — is
resolved per `gate_class` from the tenant's clearance-authority matrix (A4);
this tenant has zero configured rules as of 2026-08-03, so the paragraph above
remains exactly the behavior until the operator authors one.

---

## Withdraw — cancel your own erroneous gate (LIVE — coord PR #1247 landed)

`withdraw <gate_id> "<reason>"` cancels a gate **this registrant set** that is
erroneous or superseded — the primitive that replaces "await operator
dismissal" for such gates (cancelling your own request is not self-approval).
**Registrant-only** under the device-floor rule, any audience, no config
consulted; reason required. Sets terminal verdict **`withdrawn`**, cancels a
dispatched-but-unconsumed continuation, resolves the gate's alerts, never fires
the all-cleared fanout.

Same cascade shape, narrower transports (there is no runner-forwarder REST twin
for withdraw):

1. **Native MCP `coord_withdraw_gate(gate_id, reason)`** — preferred.
2. **Live loopback proxy** (Step-2 sweep) — JSON-RPC `tools/call` with
   `"name":"coord_withdraw_gate","arguments":{"gate_id":"<id>","reason":"<why>"}`.
3. **Generic remote MCP** (Step 4) — the identical `tools/call` payload, POSTed
   to `$COORD_HTTP_URL/mcp` with a **device JWT**, never an `/agents/allocate`
   one.
4. **Direct device-authed HTTP** — `POST $COORD_HTTP_URL/coord/gates/<gate_id>/withdraw`
   with body `{"reason":"<why>"}` (raw device JWT). The acting bearer is
   register-scoped and does NOT carry withdraw.

A 403 means you are not the registrant (a different device — or a different
agent pair on agent-token sessions): leave the gate for its registrant or the
operator. Honesty rule as ever: never report a gate withdrawn without the
returned verdict/`gate_id` from the response; a 404/4xx never reads as
success.

---

## Honesty rules (non-negotiable)

- **Never report a gate registered, attested, or withdrawn without a returned
  `gate_id`** (a *cleared* `gate_id` for attest; the returned `withdrawn`
  verdict for withdraw). A silent "no such tool", a 4xx, or any response
  missing the id must **never** read as success.
- **A `gate_id` is necessary, NOT sufficient — read the verdict**
  [policy: `coordination` `gate-warnings-mean-not-usable`]. **Branch on the
  VERDICT, never on `warnings[].is_empty()`.** A gate is
  **REGISTERED-BUT-NOT-USABLE** when `initial_verdict_reason` says the predicate
  **cannot be evaluated**, or when `initial_verdict` is a terminal state it can
  never clear from (`misconfigured` / `failed`). A non-empty `warnings[]` is
  **not** that signal: most warnings are informational — every `pr_merged` gate
  on a coord-orchestrated repo carries one (the `ℹ` steer, prefix
  `pr_merged_orchestrated_repo:`); so does
  `continuation_dropped_born_cleared:`, which drops only the continuation and
  leaves a healthy gate (on ANY predicate kind — it branches on the verdict, not
  the predicate); so does `registered_as_record_not_watch:`, which says a gate
  registered with no continuation was already satisfied at the door (a record,
  not a watch — the ordinary shape of a `unit_ready` gate whose predicate is
  already true when `/vet-plan` registers it); and so does
  `deploy_order_predicate_weaker:`, which says a `pr_merged` gate whose `phase_name`
  declares deploy intent clears EARLIER
  than the condition it describes — the gate itself is fine (see the
  deploy-order row in A1). That last one fires on the same predicate kind as
  the orchestrated-repo steer, so the two co-occur and a healthy gate comes
  back with **at least two** warnings. Read the warning text; branch on the
  prefix; do not count warnings. When the
  verdict test DOES fire, do not report the item gated. Instead: re-check with
  `coord_check_gate_predicate {predicate}` **against a control whose answer you
  already know** (identical output on the control proves the *predicate* is dead,
  not your anchor), re-register on a predicate coord can evaluate, withdraw the
  unusable one, and quote the NEW `gate_id`. An unevaluable gate looks exactly
  like a patient one and nothing escalates on it — the wrapper fails open, so it
  sits `open` until the ~7-day rot check. Full rule: `_gate-registration` →
  "Registration warnings".
- **A `gate_id` from a dedup hit is a real gate that may not be yours.** When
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
- **A masked/unknown native tool is not the end** — fall through
  Step 1 → 2 → 3 → 4.
- **Always name the transport used** (native MCP / proxy `<url>` / remote MCP
  `$COORD_HTTP_URL/mcp` / HTTP acting bearer) alongside the `gate_id`, so the
  operator can see how it landed.
- **Never claim work done on a gate** without either a cleared `gate_id` or an
  explicit "gate not found" note.

---

*(Canonical registration spec: `_gate-registration` — keep this door and its
predicate/anchor/honesty rules in sync with that file. Session-close emit
procedure: `/blocked`. Open/closed gate report: `/gate-sweep`.)*
