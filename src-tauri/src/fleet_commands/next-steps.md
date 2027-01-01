# Next Steps

Analyze a just-completed implementation for missing wiring, polish, and follow-up items, then implement them.

**This skill is invoked automatically by `/implement-phase` after `/review-plan` passes.**

## Arguments
- `$ARGUMENTS` - Description of what was just implemented

## Instructions

### Part 1: Analyze

Ask yourself: **"What are the next steps?"** Look for:

1. **Missing wiring** — dead code, unconnected imports/exports, unused endpoints, interfaces defined but not consumed
2. **Unhandled fields** — type fields or interface properties defined but never checked/used in the implementation
3. **Polish** — error messages that could be clearer, edge cases not handled, inconsistent naming
4. **Integration gaps** — new modules not exported from index.ts, new types not used by existing code, new functions not called anywhere
5. **Follow-up features** — small, natural extensions that complete the feature (e.g., if you added a query engine but forgot query validation)

### Part 2: Implement

For each item found:
1. Implement the fix or addition
2. Verify it compiles (`npx tsc --noEmit` or equivalent)
3. Add tests if the change is non-trivial

If no items are found, report "No next steps identified" and finish.

### Part 2.5: Offer to register a coord gate for a deferred follow-up

*(canonical spec: `_gate-registration` — keep copies in sync)*

If a next-step item **cannot be done now because it waits on an observable
condition** (an upstream PR must merge, a deploy/CI must go green, a metric must
cross a threshold, a time window must elapse, or an operator must approve) rather
than being implementable immediately, offer to register a coord gate for it — so
coord watches the condition and can auto-resume the follow-up after every session
closes. A follow-up with no observable trigger (an open-ended idea) is NOT a
gate; just list it.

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
  `phase_name` from the relevant phase/section heading. Anchor = (work_unit_id,
  phase_name). The `unit_ready`/`unit_status` predicates carry this UUID, not the
  slug.
- **Register:** prefer MCP `coord_register_gate` (kinds: `pr_merged`,
  `deploy_healthy`, `claim_terminal`, `operator_approval`, `ci_green`, `pr_ci_green`,
  `pr_ci_red`, `pr_conflicting`,
  `release_in_sync`, `branch_reapable`,
  `ref_exists`, `metric_threshold`, `time_elapsed`, `unit_ready`,
  `migration_at_head`, `infra_drift_clear`, `file_exists`, `content_matches`, `sql_count`,
  `unit_status`, `gate_cleared`, `commit_live`, `runner_served_sha`, `allocation_available`,
  `schema_object_exists`, `alert_open`, `repo_intake`; plus — **exception cases only,
  see the Continuation bullet below** — an optional typed `continuation` or legacy
  `continuation_prompt`). **HTTP fallback** when MCP is unavailable — for a
  plan-anchored gate it is now TWO device-authed calls on coord's `require_jwt`
  sub-router (device/agent/service JWT all work): (1)
  `POST $COORD_HTTP_URL/coord/work-units/upsert {slug, title?, status?}` →
  **capture `work_unit_id`**; (2)
  `POST $COORD_HTTP_URL/coord/work-units/<slug>/register-gate`
  `{predicate, phase_name (required), continuation_spawn?, clearance_audience?, gate_class?}` —
  `register-gate` does NOT upsert (404s `work_unit_not_found` if you skip step 1).
  Reach the two routes over a held device JWT, the `/coord-mcp` proxy (injects a
  device JWT), or the acting-user-service token (`coord-acting-bearer.sh`); MCP
  `coord_register_gate` now works from a device session too. A claim-anchored gate
  (no slug) uses MCP or `POST $COORD_HTTP_URL/coord/gates/register` (default
  `https://coord.qontinui.io`). Tenant derives server-side — never pass it.
  (Canonical: `_gate-registration`.)
- **Continuation = OFF by default.** Register the gate, but **omit the
  continuation ENTIRELY — no `continuation` and no `continuation_prompt` (MCP
  `coord_register_gate`), and no `continuation_spawn` (HTTP `register-gate`)**.
  All three spellings are the SAME knob: coord materializes both MCP fields into
  the DB's `continuation_spawn` column and both spawn, so passing
  `continuation_prompt` while faithfully "omitting `continuation_spawn`" still
  produces the duplicate run. The default is **omission** (`continuation_spawn`
  NULL) — *not* the typed `{"action":"notify_only"}`, which STORES a payload and
  is a different DB state (use that only for a deliberate typed no-op). Under
  charter rule 10 ("Finish to zero") this session finishes its own follow-ups, so
  a redundant continuation queues a duplicate, parallel run of the same work (the
  concurrent-WIP clobber the coordination layer exists to prevent). Attach one
  only when the follow-up will **outlive** this session: a follow-up that can
  only run after the watched event (a session never stays alive to wait —
  operator decision 2026-10-17 — so every such follow-up outlives it); this
  session ending WITHOUT dispatching the follow-up
  itself; an `operator_approval` / human-decision gate (unbounded in time;
  sensitive subject matter changes nothing here); or a cross-session chain
  owned by a different work unit or device (**out-of-graph only** — a purely
  in-graph dependency on another work unit is a DAG edge + `metadata.dispatch`,
  not a gate). Sessions also die exogenously (usage limit, crash, reboot) — if
  you are *stopping* incomplete-because-WAITING, that is `/blocked`'s
  session-close protocol and it DOES take a continuation. **Clearance stays
  record-only:** a continuation-less gate produces no dispatch and no
  `coord.alerts` row on clear — the gate row + dashboard + `all_cleared` event
  are the clear-time signal. **Failure now alerts regardless of continuation:**
  a gate going `failed`/`misconfigured` raises a `gate_unclearable_terminal`
  alert (`misconfigured` pages critical immediately; `failed` pages warning
  after a 15-min grace), and a gate rotting open past ~7 days surfaces via the
  gate doctor / info-level non-paging alerts. And if you DO
  rely on a spawn, delivery is a live defect — continuations are being dispatched
  but never consumed, and coord's 7-day pending window drops them permanently — so
  treat it as best-effort and read the gate's `continuation_consumed_outcome`
  (a **null** outcome means never claimed, which is worse than a recorded
  `spawn_failed`). (Canonical: `_gate-registration` → "Continuation policy".)
- **If you attach one, populate `hint` — it is the only field that can carry
  *why*.** coord flattens the continuation to `run /<skill> <args>` and appends
  `\n\n<hint>` only if a hint is present; coord's own dispatch-time `brief`
  carries only the references coord can resolve (the work unit's slug, the PR the
  predicate names, its block reason, finding ids) and a fixed end-of-session
  step, never what this session tried or why it stopped. Six labelled lines,
  **references before bodies**, **≤2000 characters**: `Plan: <plan-stem>` /
  `Why: <≤2 sentences>` / `PR: <owner/repo#N>` /
  `Blocked: <block_reason_code>[ ×N since <ISO8601>]` /
  `Resource-keys: <keys a peer's coord_recent_findings would match>` /
  `Tried: <what this session did, and what it deliberately did NOT do>`. Omit a
  line you have no value for; never write `unknown`. Nothing enforces the cap and
  nothing truncates for you — cut prose, keep references, and end a cut brief
  with
  `[hint truncated at 2000 chars -- full context: <plan-stem> / <owner/repo#N>]`.
  `continuation_prompt` has no hint field: append the brief after a blank line.
  (Canonical: `_gate-registration` → "The brief — a continuation with no `hint`
  is a fresh agent with no context" — keep copies in sync.)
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
  a deployment can register **more than one** device id (count your own rather
  than assuming one), and the ladder — `gates_authority.rs::non_author_verdict`, formerly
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
  `deploy_healthy`; wait-on-CI → `ci_green`; burn-in → `time_elapsed`; metric →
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

**Attest-on-completion (close the loop).** If a next-step item instead COMPLETES
work that a registered gate was watching (a previously-deferred follow-up now
finishes), it MUST attest that gate — otherwise an agent-fact gate rots open
until a human clicks it.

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
  value expanded from your own environment first — `mcp_expand_env_ref_for_url <var> <door url> <value>` from
  `<session-workdir>/.claude/skills/coord-revive/_scripts/lib/mcp-env-ref.sh`, handed the SAME url you send to: it reads the environment only for `127.0.0.1:$QONTINUI_RUNNER_API_PORT` and gives every other door the file's own default (never the plain `mcp_expand_env_ref`, which reads it for any destination), never sent literally — no body bearer; maskless fallback), then the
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

### Part 3: Verify

After implementing all items, run the full test suite to ensure nothing broke:

```bash
npx tsc --noEmit && npx vitest run
```

Report what was found and fixed.

## Context

$ARGUMENTS
