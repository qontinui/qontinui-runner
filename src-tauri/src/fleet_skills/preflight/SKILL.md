---
name: preflight
description: "Reserve-before-you-code protocol — run at the START of any plan or task, before writing the first line. Reserves the plan in coord, checks the durable plan registry for already-shipped work, flags a shared checkout parked on a branch whose PR already concluded, derives concrete globs, runs conflict_check + the merged-branch out-of-band search, declares intent with the plan slug, and acquires + heartbeats file-glob claims. If any overlap signal is non-empty, coordinate instead of proceeding. Prevents two agents from silently duplicating the same plan (the #564/#565-vs-#567 incident) — and, via its merged-branch search alone, from duplicating a peer's already-landed fix to a no-plan-file dispatch like a post-merge follow-up."
user-invocable: true
---

# preflight

**Mandatory "reserve before you code" protocol.** Run this checklist at the
START of any plan/task — *before* writing the first line of code. Its purpose is
to make duplicate plan work impossible to start silently: by the time you write
code, you have either (a) reserved the plan and confirmed no peer / merged work
overlaps, or (b) found an overlap and stopped to coordinate.

Every step below is verified-correct against live coord source — the tool names,
endpoints, and result fields are real. Do them in order; do not skip a step
because it "looks like a one-liner."

## Why this exists

The `#564/#565`-vs-`#567` incident: a completed, tested, pushed PR turned out to
duplicate already-merged work. coord — whose entire purpose is to let N agents
work a shared repo without colliding — surfaced **no** overlap signal at any
point (intent declaration, claim acquisition, or pre-push). The two agents never
saw each other, because:

- nobody reserved the plan key, so the live-concurrency mutex never fired;
- `conflict_check` (the one fleet-wide path check) was never run — and even if it
  had been, it scans only *unmerged* branches, so #564/#565 had already merged +
  deleted and dropped out of the signal;
- `declare_intent` derived **empty** globs server-side and warned about nothing,
  so the declared scope was invisible to every path-overlap check;
- claims were opaque `kind:resource_key` strings (not globset paths), 90s TTL,
  never heartbeated → unmatchable and expired.

This skill closes each of those gaps with steps the agent runs itself, no coord
server change required.

## Environment

- `COORD_HTTP_URL` — defaults to `https://coord.qontinui.io`. HTTP fallbacks
  below assume this base.
- **Plan slug** — the canonical cross-agent key. It is the plan filename **stem**
  (drop the `.md` and any leading date is part of the stem as stored, but match
  what `coord.plans` / `coord.sessions.plan_slug` / `plan_ready` gates use). For
  `plans/2026-06-13-coord-parallel-duplication-prevention.md` the slug is
  `2026-06-13-coord-parallel-duplication-prevention`. This single key is shared
  by `coord.plans`, `coord.sessions.plan_slug`, and `plan_ready` gates — one key
  space, not two.

## The checklist

### 0. Reserve the plan (free today — do this FIRST)

Call the coord reserve primitive, keyed on the plan **slug**:

```
coord_reserve_resource(kind="plan", name="<plan-slug>")
```

HTTP fallback (when the coord MCP tool is unreachable — and note this door is
**unauthenticated**, verified `422`-on-empty-body 2026-08-25, which is exactly
why it survives a dead MCP transport):

```bash
# Resolve identity ONCE, before the call. device_id is the canonical local key;
# machine_id is the legacy spelling. The WIRE field on /claims/* is machine_id
# regardless of which local key supplied the UUID.
MACHINE_ID="${QONTINUI_MACHINE_ID:-$(python3 -c 'import json;d=json.load(open("'"$HOME"'/.qontinui/machine.json"));print(d.get("device_id") or d.get("machine_id",""))')}"
AGENT_SESSION_ID="${QONTINUI_AGENT_SESSION_ID:-${CLAUDE_CODE_SESSION_ID:-}}"

curl -s --max-time 120 -X POST "$COORD_HTTP_URL/claims/acquire" \
  -H "Content-Type: application/json" \
  -d "{\"kind\":\"semantic_resource\",\"resource_key\":\"plan:<plan-slug>\",\
       \"machine_id\":\"$MACHINE_ID\",\"agent_session_id\":\"$AGENT_SESSION_ID\"}"
```

> ⚠️ **The `machine_id` + `agent_session_id` pair is load-bearing — do not drop
> it back out of this call.** Together they form the session-scoped **owner
> token** `<machine_id>:<agent_session_id>`. Without it the claim is *unowned*,
> and a SECOND session on the SAME machine silently **renews** the first
> session's reservation instead of seeing `held` — which is this checklist
> failing open on the single commonest collision shape in the fleet (both
> documented incidents were same-machine). That is precisely the bug plan
> `2026-06-03-coord-session-scoped-claim-owner-plan.md` fixed for `phase` claims
> (SHIPPED 2026-06-03, coord PR #271: `acquire` SETs/compares the token,
> heartbeat/release match on it, `Held`/`Stolen`/`ClaimHolder` carry the holder
> session). This fallback shipped without it, one key space over.
>
> Omit `agent_session_id` **only** if it resolves empty (older Claude Code) —
> send no key rather than an empty string; coord's `None` fallback then
> preserves the old machine-only behaviour. Any later
> `/claims/heartbeat` or `/claims/release` MUST replay the SAME
> `agent_session_id`, or it will not match. **The two doors spell that
> token non-match differently, and only one of them says `not_held` for it:**
> `/claims/release` answers `not_held`; `/claims/heartbeat` answers `stolen`,
> because coord's `HEARTBEAT_LUA` (`claims.rs`) finds the key PRESENT and the
> token different, so `heartbeat` reports a holder - and the holder it names is
> your OWN machine and session, since you are still the stored owner. On that
> door an EXPIRED claim answers `not_held` - qontinui/qontinui-coord#2206,
> landed 2026-09-17 and deployed - and `stolen` always names a holder. A coord
> predating #2206 folded the expiry into `stolen` with `current_holder: null`;
> `coord-claim-heartbeat.sh` maps both spellings to `lapsed`.
> `scripts/coord-claim-heartbeat.sh` (step 6) replays the pair for you on every
> tick — **and a HAND heartbeat must too.** A hand-rolled `curl` that drops the
> owner token does not fail loudly: it answers `stolen` naming YOU as the
> holder, while the claim quietly ages out - the same unprotected-work outcome
> as never heartbeating at all.

**The `--max-time 120` is a floor, not a target — and it is load-bearing.** This
reserve used to pay a fleet-wide collision scan on top of the SET-NX, and that
scan was *volatile*: the same call, on the same code, measured **43.8 s cold on
2026-08-26** (47.3 s also observed) and **7.75 s cold on 2026-08-30**, warm
readings spread 2.4-6.0 s inside a single minute. A budget under the cold cost
does not report "slow" — it reports a **timeout**, which the lifecycle commands'
fail-closed arm correctly reads as an unreachable coord, so **a short timeout
turns a healthy coord into an abort** (two runs at 20 s failed exactly that way).
Since plan
`2026-08-26-mandatory-plan-reserve-cold-cost-trips-its-own-fail-closed-arm`
Phase 2 moved the scan off the synchronous reserve path, this call is expected to
answer at plain-acquire speed — a scan-free `phase` acquire on the same door
measured **0.33 s**. If it takes tens of seconds again, the cost has regressed:
report the number, do not raise the floor.

**The MCP arm's timeout is NOT settable from here.** `coord_reserve_resource`
runs on the MCP client's budget, so a failure of it that arrives *faster than the
`--max-time` floor above* is a suspected **client-side budget**, not evidence
that coord is down. Re-issue over the `/claims/acquire` fallback **with the
explicit `--max-time`** BEFORE concluding coord is unreachable — the timed
fallback is the cheap disambiguator between *slow* and *gone*. Only when the
explicitly-timed fallback also fails is the answer UNKNOWN. `/vet-plan` 0.2,
`/vet-imp` 1.1 and `/implement-plan` 0.48 state the same contract and the
fail-closed verdict it feeds.

The reserve mints a `semantic_resource:plan:<slug>` claim with an atomic SET-NX
and returns exactly one of:

- **`granted`** — you are the first agent on this plan. Proceed (run the rest of
  the checklist anyway — the reserve is the live layer, not the whole guard).
- **`fork_risk`** — **no longer returned; the reserve answers exclusion only.**
  The fleet-wide collision scan that produced this outcome moved off the
  synchronous reserve path (plan
  `2026-08-26-mandatory-plan-reserve-cold-cost-trips-its-own-fail-closed-arm`
  Phase 2 — it was 87-96 % of the reserve's cost, and it was already best-effort,
  degraded to an empty sibling list on any error), and `fork_risk` was a
  *discriminator computed from* that sibling list, so it cannot fire. Do not wait
  for it. A caller that wants fork risk asks for it explicitly:
  **`coord_predict_resource_collisions`** — the same predictor reserve used to
  call, reached directly. Its named siblings are overlap candidates; inspect them
  in step 4, exactly as this bullet used to say. If an older coord build still
  answers `fork_risk`, read it the same way — advisory overlay, not a hard
  holder — and proceed.
- **`renewed`** — your owner token already holds the reservation, and coord
  extended it. Proceed, but you are **not** its owner: whatever reserved it first
  (typically `/vet-imp`, in this same session) heartbeats and releases it, so
  start no heartbeat and release nothing. The owner token is only as narrow as
  the door: `<machine_id>:<agent_session_id>` on the HTTP `/claims/acquire`
  fallback; over `coord_reserve_resource` the result's `owner_scope` says which.
  `"session"` — the token is your verified session, so a second session on this
  box would read `held`, and this `renewed` is yours. `"device"` — the runner did
  not resolve your session on that call, the token is the bare DEVICE, and a
  second session on this box also reads `renewed`; an absent `owner_scope` (coord
  predating qontinui-coord#2697) means the same. On `"device"` or absent, if
  nothing earlier in THIS session reserved the plan, treat it as a same-box peer
  holding it (see `held`). The reverse needs the holder session: after an
  earlier `"device"` reserve, a `"session"` re-reserve answers `held` naming
  THIS machine (`holder`; coord's acquire compares tokens exactly). Read its
  `current_holder_session` — equal to your own session id = yours, different =
  that peer. With none it is a bare-device hold: yours only if THIS session, or
  the chain enclosing it, received `granted` on a device-scoped reserve of this
  key (a `renewed` does not count); otherwise a same-box peer. A coord
  predating qontinui-coord#3213 sends no `current_holder_session` on a reserve
  `held`, so read every such `held` as a same-box peer. A coord build predating the `renewed` outcome answered `granted`
  here on both doors, so an older coord cannot tell you this case apart.
- **`held`** — a peer is **already implementing this plan** (the response carries
  the holder identity). Do **not** start. Coordinate (hand off / sequence behind
  them) or stop. The one exception: a `held` whose `current_holder_session`
  equals your own `agent_session_id` is YOUR hold — read it as `renewed`.

> Verified 2026-08-25: `coord_reserve_resource` is registered at
> `qontinui-coord/crates/coord/src/mcp/tools.rs:13575` (`reserve_resource_tool`),
> handler at `:13634`, and returned granted / held / fork_risk — the
> `fork_risk` arm is gone as of the Phase 2 change above, leaving granted /
> held. It maps
> `(kind, name)` onto a `ClaimKind::SemanticResource` claim keyed
> `format!("{class}:{name}")` (`:13669`). (The former citation
> `qontinui-coord/crates/coord/src/mcp/tools.rs:3183` was wrong on both the path — the crate
> lives under `crates/coord/` — and the line.)

### 0b. Is this checkout a sane place to start? (advisory — never gating)

Steps 1-7 all ask whether the *plan* is free. This step asks the different
question the reserve cannot: whether the *tree you are standing in* is somewhere
sane to begin from. A shared checkout can be byte-current with `origin/main` —
the axis `scripts/refresh-served-config.sh` and the SessionStart staleness
advisory already cover end to end — and still be parked on a feature branch
whose PR merged a week ago. Nothing else in this fleet reports that, and the
reserve in step 0 will happily grant a plan onto a dead branch.

> ⚠️ **This is the one step in this checklist whose door is not yet live.** It
> ships in the sibling `qontinui-coord` PR of plan
> `2026-08-28-shared-checkout-branch-provenance-and-reclaim-signal`; until that
> lands, the read 404s. That is a fail-open skip (see the last paragraph), not a
> reason to hold the checklist — but do not read the opening
> "verified-correct against live coord source" as covering this step yet.

**Run it only in a shared / primary checkout.** Inside a coord-allocated
worktree the branch already has provenance, written at allocate time by
`POST /agents/allocate`; this step would add nothing there and must stay out of
the way. The mechanical test is that a linked worktree's own git dir is not the
repo's common one:

```bash
# Skip 0b entirely unless this is the repo's canonical checkout. Each dir is read
# ONCE with its status tested: outside a repo both reads print nothing, and two
# empty strings compare equal -- "canonical" from a probe that never ran.
if GIT_DIR_OWN=$(git rev-parse --absolute-git-dir) \
   && GIT_DIR_COMMON=$(git rev-parse --path-format=absolute --git-common-dir) \
   && [ "$GIT_DIR_OWN" = "$GIT_DIR_COMMON" ]; then
  REPO=$(basename "$(dirname "$GIT_DIR_COMMON")")
  BRANCH=$(git rev-parse --abbrev-ref HEAD)
  DEFAULT=$(git symbolic-ref --short refs/remotes/origin/HEAD 2>/dev/null | sed 's|^origin/||')
  [ -n "$DEFAULT" ] && [ "$BRANCH" != "$DEFAULT" ] && echo "0b applies: $REPO $BRANCH"
fi
```

`origin/HEAD` is written once at clone time and `git fetch` never refreshes it,
so a repo whose default branch was renamed still reads the old name here. That
errs toward calling a branch non-default, which costs one extra read on a step
that is fail-open anyway — it is not a reason to skip the read.

Then ask coord what that branch's PR actually did. Native tool when it is
visible:

```
coord_primary_tree_branch_status(repo="<repo>", branch="<branch>")
```

HTTP twin — **device-authed**, unlike step 0's door. Resolve the device JWT
through the cascade the `/gate` command's device-JWT residual documents
(`scripts/lib/coord-credential.psm1` is the shipped implementation, and it
reports a headless runner as a dead transport rather than a missing credential),
and stage it OFF argv with the same `printf`-into-a-header-file idiom every
other authed door in this corpus uses. `COORD_HTTP_URL` is the base from
**Environment** above:

```bash
COORD_HTTP_URL="${COORD_HTTP_URL:-https://coord.qontinui.io}"
AUTH=$(mktemp) || exit 0
trap 'rm -f "$AUTH"' EXIT
printf 'Authorization: Bearer %s\n' "$DEVICE_JWT" > "$AUTH"
AUTHP=$AUTH; command -v cygpath >/dev/null 2>&1 && AUTHP=$(cygpath -w "$AUTH")
curl -fsS --connect-timeout 5 -m 15 -H @"$AUTHP" \
  "$COORD_HTTP_URL/coord/agent-trees/branch-events?repo=$REPO&branch=$BRANCH"
```

> The `agent-` prefix is load-bearing. The unprefixed `GET /coord/trees/...` is
> the operator dashboard's `TenantId`-tier route and answers a device JWT
> `403 tenant_not_resolved` — the same operator/agent door split the gate verbs
> have, on a different surface.

The response has **three** states, not two:

| Response | Meaning | What to do |
|---|---|---|
| a row whose `terminal_outcome` is `pr_merged` or `pr_closed` | this branch's PR **concluded** — both values mean that same one thing here | surface the advisory below |
| a row whose `terminal_outcome` is null | the PR is still open, or none was ever opened | nothing to say |
| **no row at all** | **UNKNOWN** — nobody observed a checkout of this branch | **say nothing** |

**No row is UNKNOWN, and UNKNOWN is silent.** The events come from
`pre-checkout-coord-guard.sh` (qontinui-stack) observing a `git checkout -b` /
`git switch -c` — **not** from `git-guard.sh`, which has carried no
`checkout`/`switch` arm since qontinui-claude-config #567 narrowed it to coord's
merge authority. So a machine whose harness
installs no PreToolUse hooks (pi, Codex) and a branch a human created in a
terminal outside any Claude Code tool each produce nothing at all. Do **not**
emit "no concluded PR found", or any other reassuring line, on an empty read:
that converts "nothing was looking" into "I looked and it was clean" — the same
false-all-clear this checklist already refuses at step 4b's exit `3`, and the
`silent-empty-is-unknown` discipline served policy `verification-and-evidence`
states for every other cache in this fleet.

When `terminal_outcome` IS set, surface exactly one line:

> this checkout is parked on a branch whose PR already concluded
> (`<outcome>`, PR #`<n>`) — consider switching to `<default>` before starting

**Then proceed.** Advisory here means advisory: this step never switches a
branch, never deletes one, never stashes, and runs no other command against the
tree — and it does not offer to. Every piece of this fleet's tooling that
touches a shared checkout draws that same line, because the tree may be a peer's
live WIP and the judgement is the reader's, not this checklist's:
`scripts/refresh-served-config.sh` refuses rather than forces, and the coord
worktree-claim guard warns and allows.

It is also **non-gating and fail-open on every failure**: no credential, a
`403`, a coord that is unreachable, an unparseable body, or a coord build that
does not serve this route yet all mean the same thing — skip the step and start
work. The `--connect-timeout 5 -m 15` above is what keeps a black-holed host
from stalling the checklist. Nothing this step reads may delay or block step 1.

### 0c. Phase-aware reserve (only for a phase-claimable plan)

*(Plan `2026-09-06-multi-phase-plans-have-no-per-phase-lifecycle-in-vet-plan-preflight-and-coord`
Phase 1 — canonical spec; `/vet-plan` §0.2 and `/vet-imp` Step 1.1 cite this
section rather than re-deriving it.)*

A plan is **phase-claimable** iff its body carries a `How to take a phase` /
`independently claimable` declaration, or a `Phase-Claimable: yes` line in its
status block — **parse it, do not infer it** from the mere presence of multiple
phases. Most plans are not phase-claimable; step 0 above is the whole story for
them.

On a phase-claimable plan, and only then, reserve the SPECIFIC phase you are
about to take, in addition to step 0's whole-plan reserve — never instead of it:

1. **The key is `plan:<plan-slug>:phase:<n>`** — the identical spelling and
   `kind: "phase"` claim primitive `/implement-plan` Step 0.6 has used since
   before this section existed (`.claude/commands/implement-plan.md:1258-1260`).
   This is not a new mechanism; it is reusing the one that already exists, at
   vet time and at preflight time as well as at implement time — so a vetter
   taking Phase 3 and an implementer taking Phase 3 collide on the SAME row,
   and a vetter taking Phase 2 and an implementer taking Phase 5 do not.
2. **Reserve it with the SAME call shape as step 0**, `kind: "phase"` in place
   of `kind: "semantic_resource"`, `plan:<plan-slug>:phase:<n>` in place of
   `plan:<plan-slug>`, same owner token (`machine_id:agent_session_id`):
   ```bash
   . <workspace-root>/qontinui-claude-config/scripts/lib/envelope.sh
   R=$(mktemp)
   curl -s --max-time 120 -X POST "$COORD_HTTP_URL/claims/acquire" \
     -H "Content-Type: application/json" \
     -d "{\"kind\":\"phase\",\"resource_key\":\"plan:<plan-slug>:phase:<n>\",\
          \"machine_id\":\"$MACHINE_ID\",\"agent_session_id\":\"$AGENT_SESSION_ID\"}" > "$R"
   # claimed | renewed | held; topic_conflict / topic_unknown / invalid_topic /
   # tenant_not_bound are surfaced verbatim (forking_sibling is retired and never sent).
   # An absent `result` is UNKNOWN (exit 3), never "free".
   RES=$(envelope_require claims_acquire result "$R"); rc=$?
   echo "result=$RES"
   case "$RES" in
     '"claimed"'|'"renewed"') echo "ttl_seconds=$(envelope_require claims_acquire ttl_seconds "$R")" ;;  # step 4's --ttl
     '"held"') # coord omits current_holder_session for a bare-machine (legacy) holder
               echo "holder_session=$(envelope_require claims_acquire current_holder_session "$R" 2>/dev/null || echo '<absent: bare-machine holder>')"
               echo "holder_machine=$(envelope_require claims_acquire current_holder "$R")" ;;
     *) [ "$rc" -eq 0 ] && { cat "$R"; echo; } ;;
   esac
   rm -f "$R"; [ "$rc" -eq 0 ] || echo "UNKNOWN: phase reserve unanswered (rc=$rc)"
   ```
3. **Treat a foreign `held` on step 0's PLAN key as advisory only** — name the
   holder, do not stop — and **STOP only on a foreign `held` of the SAME phase
   key**. A different session vetting or implementing a DIFFERENT phase of the
   same plan is expected and correct concurrency, not a collision; the plan key
   is shared by design on a phase-claimable plan, so its `held` carries no
   information about whether YOUR phase is free.
4. Add the phase key to the same heartbeat ledger step 0 uses
   (`scripts/coord-claim-heartbeat.sh add --kind phase --key
   "plan:<plan-slug>:phase:<n>" --ttl <ttl_seconds>`), and release it the same
   way, on the same try/finally, when this session's work on that phase ends.

**Never invent a different spelling** (`#phase-N`, `:phase-N`, or any other
suffix) — a spelling that differs from `/implement-plan` Step 0.6's shares no
row with it, and two sessions on the SAME phase then fail to collide either.
That was the exact defect this section closes (`2026-09-04` five-session
incident on `2026-09-04-plan-status-drift-reconciliation-and-sweep-selection-repair`,
which used both `#phase-3` and `:phase-2` and neither collided with the other
or with an implementer's `kind:phase` claim).

### 0d. Which tenants must the recon reads consult? (before steps 1, 3, 4a, 5)

*(Plan `2026-09-17-a-sender-cannot-see-its-ack-and-recon-reads-answer-for-the-credentials-tenant`, D2.)*
Most reads below are TENANT-SCOPED. On a device bound to several tenants the
session's MCP proxy credential resolves the DEFAULT binding, so each of them can
answer *clear* correctly for one tenant while the peer sits in another — two
sessions implemented one plan in parallel on exactly that (coord finding
`c376a90e`, as cited by the plan). The repo OWNER's tenant is not enough: a peer's intent, gates and
(on older runner builds) work units are written under whichever tenant ITS
credential resolved. So a clear must hold in **every tenant this device is bound
to**. Ask which those are, from the SAME cwd whose `.mcp.json` serves this
session's coord tools (from anywhere else the verdict describes a different
door):

```bash
bash <workspace-root>/qontinui-claude-config/scripts/recon-tenant.sh <owner/repo>...   # every one of the plan's Repo(s)
```

- **`MATCH <tenant>`** (exit 0) — one tenant in play: run the reads as written.
- **`MULTI read=<t> plan=<t> tenants=<t1,t2,...> set=<h>`** (exit 1) — one
  `bearer <tenant>=<path>` line follows per listed tenant. Re-issue each READ
  below under EACH bearer — including the read tenant's, so every answer comes
  through one door. MCP reads go over coord's generic MCP door (the same door
  `/gate` uses with a device JWT):
  `curl -sS -X POST https://coord.qontinui.io/mcp -H "@<path>" -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"coord_conflict_check","arguments":{...}}}'`.
  Then **union** the answers: a read is *clear* only when every listed tenant
  answered and none found anything; any tenant that failed makes it UNKNOWN.
  Fold them with
  `printf '<tenant> clear|found|unknown\n…' | bash <workspace-root>/qontinui-claude-config/scripts/recon-tenant.sh --union --tenants <t1,t2,...> --set <h>`,
  copying `tenants=` and `set=` off the MULTI line verbatim (`CLEAR` exit 0,
  `FOUND in=<t>` exit 1, `UNKNOWN` exit 3 — including for a tenant list that does
  not match its `set`). Then **delete the bearers**: `rm -rf` the directory
  the printed bearer paths sit in — recon-tenant.sh's own per-run directory,
  even when you exported `CTC_TMP` (it is created INSIDE yours), so this never
  touches anything else.
- **`UNKNOWN <why>`** (exit 3) — ownership is not proven, the identity read or
  the device's binding list failed, or a bound tenant could not be staged.
  Every *clear* from steps 1, 3, 4a and the overlap reads is then **UNKNOWN,
  never clear**; say so, and do not write the first line on it.
- **No verdict line** (exit 2, a usage error, e.g. bare repo names instead of
  `owner/repo`) — the same as `UNKNOWN`: fix the argument and re-run. A missing
  verdict is never `MATCH`.

**Which reads are re-issued per tenant under MULTI, and which are not:**

| Read | Per tenant? | Why |
|---|---|---|
| Step 1's work-unit read | **yes** | `GET https://coord.qontinui.io/coord/agent-work-units/<plan-slug>` with `-H "@<path>"`: the handler takes the tenant from the bearer's `tenant_id` claim (step 1 says what to read in it). |
| Step 3's `coord_conflict_check` | **yes** | tenant-scoped MCP read |
| Step 4a's `coord_query_train_health` candidates | **yes** | tenant-scoped MCP read |
| `coord_who_is_working_on` over the plan slug and globs (with `session_id`, as in step 3), and any `coord_session_worktrees` / `coord_orient` read you add | **yes** | tenant-scoped MCP reads, and with step 3 the ONLY place a peer declared in ANOTHER tenant shows up |
| Step 0's plan reserve (`coord_reserve_resource` / `POST /claims/acquire`) | **no** | Exempt, because a `held` there is FLEET-GLOBAL: coord keys the claim as `claim:<kind>:<resource_key>` with no tenant in it (`qontinui-coord` `crates/coord/src/claims.rs` `key()`, and `acquire` builds its key from it), while the optional `tenant_id` is only validated and stamped into the audit row. One reserve already collides across tenants, and acquiring it N times would be N writes. |
| Step 5's `coord_declare_intent` | **no** | A WRITE. Declare ONCE, under the session's own door. Its `overlapping_peers` covers the session's tenant only; peers in the other bound tenants come from the `coord_who_is_working_on` and `coord_conflict_check` rows above. |

**Record every tenant consulted beside every verdict** (`consulted=` from
`--union`, or the stderr detail line's `read_tenant=… plan_tenant=… bound=…`).
A verdict with no tenant beside it cannot be told apart from one read under the
wrong credential. On a single-bound device this costs one identity read and
answers `MATCH`.

**The residual, stated so a clear is not over-read:** a peer writing under a
tenant this device is NOT bound to is invisible to all of this. That is why a
clear here licenses starting work, never adopting someone else's — adoption
needs `/vet-plan`'s positive dead-or-done signal ("Case 2 across machines"),
IN ADDITION to that case's worktree check and its PR/branch checks (or case
2c's per-product ownership checks), never instead of them.

### 1. Durable cross-time check (catches already-merged work)

The reserve claim in step 0 is **TTL'd** — it expires and is released on
completion, so it does **not** survive a peer's merge+delete. It catches
*concurrent* agents, not *finished* work. For the cross-time signal, read the
durable work-unit registry. The `GET /coord/plans/<slug>` route this step used
to name was REMOVED from coord (P4 Phase 3, `crates/coord/src/routes.rs`, the
"`/coord/plans*` HTTP surface ... was REMOVED" block); it answers `404
no_such_route` for every caller, so a read of it proves nothing either way.
The device door that replaced it is `GET /coord/agent-work-units/<plan-slug>`,
which takes the tenant from the caller's bearer (`require_jwt`, then the
`tenant_id` claim — `work_unit_registry::get_by_slug_agent` via
`agent_desired_state::caller_tenant`):

- Under step 0d's `MULTI`, read it under EACH bearer:
  `curl -sS -H "@<path>" https://coord.qontinui.io/coord/agent-work-units/<plan-slug>`.
  Classify each tenant's answer with `/vet-plan` §0.25's per-tenant fold (by
  response shape) and fold the results with
  `recon-tenant.sh --union --tenants <…> --set <h>`,
  never with a two-way "404 or not" rule:
  - `404 no work-unit with that slug` (arm 4), or a `200` whose `delivery` is a
    clean arm 5 and whose `work_unit.status` is not terminal → `clear`;
  - a `200` whose `work_unit.status` is terminal, or whose `delivery` reads
    arm 1 → `found` — **STOP**, the plan is already done in that tenant;
  - a `200` carrying `delivery_error` / `citations_error`, a top-level
    `merged_degraded_reason`, `evidence_complete: false`, or no `delivery`;
    any other status; or no answer at all → `unknown`.
- Under `MATCH`, read the same row through the session's own door, which
  carries MCP tools but not a raw HTTP GET: `coord_work_unit_list` with
  `slug_prefix: "<plan-slug>"` for `status`, keeping only the row whose `slug`
  equals the stem exactly. The list PAGES and answers `count` / `limit` /
  `offset`, so "no such row" is `clear` only off the LAST page, the one whose
  `count < limit`. On a full page (`count == limit`), page on with
  `offset = offset + count` until a short page arrives, and a page that cannot
  be read makes it `unknown`. Read `delivery` with
  `coord_work_unit_list_citations(<plan-slug>)`. Both read the
  `coord.work_units` row the HTTP route serves, so the same STOP applies on a
  single-bound device. The HTTP route itself works too under a device bearer
  whose `tenant_id` claim is that tenant. Classify the answer exactly as above
  (`delivery_error` / `citations_error` → `unknown`).

If `work_unit.status` is `shipped` (or otherwise terminal), or `delivery` reads
`/vet-plan` §0.25 arm 1, in ANY tenant, the plan is **already done** — STOP.
This is the durable signal the TTL'd claim and the path-based tools miss.

A unit that is NOT done can still carry the phase you are about to take, and
the reserve cannot see that either: it lapses two hours after the session that
held it dies, while that session's branch survives for days. So when you are
taking ONE phase of the plan, read two more things off the citations answer:
`coord_work_unit_list_citations(<plan-slug>)` under `MATCH`, or under `MULTI`
its device-authed twin, read under each bearer as above:
`curl -sS -H "@<path>" https://coord.qontinui.io/coord/agent-work-units/<plan-slug>/citations`.
A failed or unparseable read is UNKNOWN for both checks, never "nothing
landed". Name each hit in your first text turn:

1. **The phase you are taking already landed.** Ask it the way the tool's own
   description says to: `phases_delivered` contains N, OR
   `phases_complete_scope` is `true`. For a lettered phase (`Phase B`), ask
   whether `phases_delivered_labels` contains `B`, OR `phases_complete_scope`
   is `true` (a landed `complete` scope adds no labels). A phase listed in
   `phases_attested` is done too, without a PR: read `phase_attestations` for
   its evidence. A landed phase means a peer
   already shipped it: find its PR among the `merged: true` citations (its
   `Plan:` marker names the phase), diff your intended change against that PR,
   and coordinate rather than re-implement. This is the case behind plan
   `2026-09-20-two-sessions-shipped-one-plan-phase-and-coord-held-the-evidence`:
   on 2026-09-19 a session adopted a dead peer's branch for Phase B of
   `2026-09-17-tenant-rename` while a third session's Phase B had already
   merged as qontinui-coord#2228, and re-implemented the whole phase as #2270.
   The converse does NOT hold. A phase absent from `phases_delivered` is not
   proven free: `phases_delivered` counts only PRs whose `Plan:` marker
   carried a `phases:` or `delivers:` scope, so a merged PR with no scope delivers a phase
   coord cannot see. A null `phases_remaining`, or `phases_delivered_labels`
   reading null, is UNKNOWN. When the phase matters, read the `Plan:` markers
   of the `merged: true` citations yourself.
2. **A PR for this plan is in flight.** A citation row reading `merged: false`
   and `closed_unmerged: false`, with `delivery_state_unknown_reason` null, on
   an answer carrying no top-level `merged_degraded_reason`, whose
   `delivery.evidence_complete` is not `false` and whose `evidence_gaps` name no stale
   cached row for that PR, is an open PR on `branch`. The read is select-only
   and never re-reads GitHub, so a stale row can show a landed or closed PR as
   unmerged: when a gap names one, the row is UNKNOWN until
   `coord_work_unit_refresh_citations(<plan-slug>)` re-reads it. If you are about to adopt that branch, you are adopting, not
   starting. If it is not yours, it belongs to a peer, who may still be live:
   coordinate before writing a line. Any other row that is neither
   definitively merged nor definitively closed-unmerged (`merged: null`, a
   non-null `delivery_state_unknown_reason`, or a not-merged row on a degraded
   answer) is UNKNOWN. It is neither in flight nor done, so say so. A
   `merged: true` row stays definitive even on a degraded answer.

### 2. Derive concrete globs from the plan (not free text)

Read the plan's cited files / prior-art table and turn them into a **globset path
list**, e.g.:

```
qontinui-runner/src/components/terminal/*
qontinui-coord/crates/coord/src/mcp/tools.rs
```

Derive these from the plan content, not from a free-text summary. These exact
paths feed steps 3, 5, and 6 — server-side glob derivation is unreliable (it
returned `[]` in the incident), so you supply them explicitly everywhere.

### 3. `coord_conflict_check` with those globset paths

```
coord_conflict_check(  # envelope-ok: an agent-issued MCP call whose answer the session reads by the signals the next paragraph names, not a script parsing a response
    paths=["<glob>", "<glob>", ...],
    session_id="<value of $CLAUDE_CODE_SESSION_ID>",   # MCP args are not shell-expanded; omit when unset
)
```

Pass the same `session_id` to `coord_who_is_working_on` (step 0d). On these
two reads it only tells coord which intent rows are YOUR OWN, so it can skip
them and count another session on this device as a peer. Neither read binds
it or checks it against anything (the reply's `caller_self.provenance` reads
`supplied` when coord took it from the argument), so never pass another
session's id: coord would then hide that session's rows as yours. Each read
refuses a malformed or nil id, and one that disagrees with the runner-injected
caller-session header. That header alone proves you when it is present.

Inspect every signal in the response:

- `conflicting_branches` — unmerged branches touching the paths.
- `claim_holders` — live claims on the paths.
- `overlapping_peers` — peers with overlapping declared intent, on this device
  as well as others (step 5 says how to read a same-device row).
- `staleness_warning` — if present, the branch index is stale (>10m old); treat
  the response as **advisory** and lean harder on step 4 — do **not** trust a
  stale `clear`.

> Verified: `conflict_check` looks up claims as `ClaimKind::FileGlob` keyed on
> each requested path — a claim of a different kind/shape never matches, which is
> why steps 5/6 use globset path form.

### 4. Cover the merged-branch blind spot out-of-band

`conflict_check` scans only *unmerged* branches (`pr_state IN ('open','draft')`)
— the moment a peer merges and deletes its branch, the signal vanishes. Cover it
yourself:

```bash
gh pr list --state all --search "<plan-keywords>"
git log --all --grep "<plan-path>" --since=14d -- <changed-dir> [<changed-dir> ...]
```

A recent PR or commit citing this plan path → the work is **done**; stop. (In the
incident, the merged commits cited `Plan: plans/...` — exactly what this search
catches.)

**No plan path to grep for (e.g. a "post-merge follow-up" dispatch — see the
section below)?** Use the range-diff form instead, against the commit your
worktree/dispatch names as the starting point:

```bash
git fetch origin main
git log <branch-point>..origin/main --oneline
gh pr list --state all --search "<the target PR's own title keywords>"
```

A commit or PR in that range already addressing the diagnosed gap → the work is
**done**; stop. This is the SAME check as the plan-path grep above, adapted for a
dispatch with no plan file to cite — not a different, weaker substitute.

### 4a. Read the merge train's in-flight candidates for the repo

*(Plan `2026-09-02-touching-another-sessions-work-needs-a-policy-not-a-taboo`,
Phase 4.)* `declare_intent` sees only sessions currently DECLARING, and its
`prior_plan_realizations` is empty (UNKNOWN, not absent) whenever
`prior_realizations_status != "ok"` — a prose `work_unit_id` returns
`not_slug_shaped` and the lookup never runs. Neither sees an OPEN PR from a
finished session. `coord_query_train_health` does: read its
`candidates_in_flight[].branch` AND its `queued_conflicting_head_details[].branch`
for each repo the work touches and scan the branch names against your intent.
Both lists, because a queued proposal whose PR GitHub reports conflicting at its
own head is parked by the dequeue claim and is listed ONLY in the second one (plan
`2026-10-31-conflicting-head-exclusion-is-invisible-to-the-reads-that-report-the-queue`);
a parked PR is still open work by a peer. A coord build that serves no
`queued_conflicting_head_details` key still lists parked rows in
`candidates_in_flight`, so reading the one list there loses nothing. A key that
is PRESENT but `null` is different: that build already dropped parked rows from
`candidates_in_flight`, and the advisory read that lists them failed
(`queued_conflicting_head_details_error` says why) — so the parked half of the
scan is UNKNOWN, and an empty scan is not "no peer branch". The list is also
bounded (50 rows): when `queued_conflicting_head` exceeds its length, a branch
absent from it proves nothing. A branch such as
`fix/untimed-subprocess-isolated-edit` beside an intent to fix that very
function means the work is already in flight — stop and coordinate. On
2026-09-02 a session wrote a duplicate fix to `claude_tree_is_repo_authored`
while two PRs on that function sat queued for 10.4h and 7.2h, both named in
plain text by exactly this read. Then list the repo's open PRs and filter by
your files CLIENT-SIDE (`gh pr list --json number,headRefName,files`); never
`gh pr list --search`, which is tokenised full text and has returned `[]` for a
PR a plain listing finds. An unanswered read is UNKNOWN, never clear.

### 4b. Cover the uncommitted-WIP blind spot on disk

Step 4 covers work that is already **merged**. This step covers the other end of
the same timeline: work a peer has not published. Between them sits
`conflict_check`, which scans unmerged branches carrying an open/draft PR — so a
branch with commits but no PR, and a checkout with no commits at all, both fall
through every net in steps 0–4. The scanner covers both: uncommitted changes
(staged, unstaged, untracked, and unmerged/conflicted), and commits that exist
but have not been pushed.

```bash
bash <workspace-root>/qontinui-claude-config/scripts/scan-worktree-wip.sh \
     "<glob>" "<glob>" ...        # the same globs from step 2
```

The exit status is **three-state**, and the third state is the one that matters:

| Exit | Meaning | What to do |
|---|---|---|
| `0` | Looked everywhere asked; found no intersection. | Proceed. |
| `1` | A peer holds work intersecting your paths. The report names the checkout, its branch, and the intersecting files — tagged `WIP` for uncommitted changes or `UNPUSHED` for committed-but-unpushed commits. | **Stop and coordinate** (step 7). |
| `3` | **INCOMPLETE** — something could not be looked at (a `git` call failed, output was unparsable, the `--max` cap truncated the walk, or nothing was examined at all). | **Not an all-clear.** Fix the cause or widen `--max`, then re-run. Treating a `3` as a `0` reproduces the exact defect this step exists to prevent. |
| `2` | Usage error (bad option, no workspace root, or a glob the bash `case` dialect would silently under-match: `{a,b}` brace alternation, or a `[id]` bracket expression — which `case` reads as a character class, so a Next.js route glob would match nothing). | Fix the invocation and re-run. |

Only exit `0` clears this step. An INCOMPLETE scan tells you the answer is
UNKNOWN, not that the paths are free — and a false all-clear here is worse than
no scan at all, because it carries the authority of a check that was run.

Pass the globs — the unfiltered census walks every checkout in the workspace and
is far slower, and a census's exit status answers "does anyone have work?", not
"is *my* path free". The walk is bounded by `--max <n>` (default in the script's
`--help`); when the cap bites, the scan says so and exits `3` rather than
reporting a truncated walk as clean.

**What it cannot see**, since none of these registers as INCOMPLETE: a checkout
outside the workspace root (another drive, another machine), `.gitignore`d
files, and a peer's unsaved editor buffer. `--help` carries the same list.

**Then RECORD THE BASELINE — same globs, one more command** *(plan
`2026-09-05-a-verification-report-never-states-the-tree-it-read` Phase 5)*:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/landed-since.sh record \
     "<glob>" "<glob>" ...        # the same globs as the scan above
```

The scan above reads disk once, now. The question *"did a peer LAND work in my
paths while I was building?"* needs a starting point taken before the work
begins — a baseline recorded later silently excludes everything that landed
before it. `/implement-plan` Step 0.45 carries the same command; this is it for
every task that starts here instead (a post-merge follow-up, a no-plan
dispatch), which otherwise reaches its rebase with no baseline at all.

- **Record whenever a task reaches a repo the session has not recorded yet;
  a second `record` MERGES, per repo and per ref.** A repo already in the
  baseline under the same ref keeps its sha (a baseline never moves forward
  past what a peer landed in between), a repo recorded under a different ref
  has only its own entry replaced (`replaced <repo>: ref Y -> X`), a repo
  named for the first time is added at the sha just fetched, and the globs are
  unioned — `kept <repo> <sha>` names each baseline left alone. A repo whose
  default branch is not `main` (e.g. `master`) needs no `--ref`: each repo is
  recorded at its own default branch. Until
  2026-09-19 this bullet said *"record ONCE per session — a second record
  overwrites"*, which left a session running a second plan in a second repo
  with no baseline it was allowed to take (measured on a `/vet-imp` session:
  round-1 runner globs, a round-3 coord plan, `check` INCOMPLETE).
- `record` exits `0` when every glob's repo was fetched and pinned, `3`
  (INCOMPLETE) when, e.g., a glob reached no checkout, a repo's default branch is
  unresolvable, a fetch failed or the file could not be written — the baseline
  then covers less than you asked, which is UNKNOWN rather than clear — and `2`
  on usage errors, including **no session id**.
- The matching `landed-since.sh check` (no globs: it reuses these) runs **before
  every rebase**: exit `1` names the commits, files and PR numbers that landed
  into your paths; exit `3` is INCOMPLETE and never an all-clear. It reads each
  repo at the ref it was recorded under; an explicit `--ref` overrides that for
  every repo in the run, and must be `origin/<branch>` (anything else exits 2).
- The baseline lives at `~/.qontinui/landed-since/<session-id>.json`, keyed on
  `$QONTINUI_AGENT_SESSION_ID`, else `$CLAUDE_CODE_SESSION_ID`. A `check` from a
  different session — or the same work under the other variable — reads no
  baseline and exits `3`; with neither variable set both verbs exit `2`. Pass
  `--baseline <path>` to name the recording session's file explicitly. Report
  either outcome as UNKNOWN; never read it as clean.

**Why this step exists.** Every registry read in steps 0–3 answers *"has a peer
REGISTERED an interest?"*, not *"is anyone working here?"*. On 2026-08-19
`who_is_working_on` returned `verdict: "clear"` **twice** for paths a peer held
as ~30 staged files in a hand-made worktree with no claim, no intent row and no
PR; `coord_session_worktrees` returned zero rows for the same paths, because
nothing registers a hand-made worktree. A plan was authored and fully vetted
against a premise that peer had already implemented, and better. The information
was never missing — nothing was looking.

The scanner covers main checkouts as well as worktrees. That is not incidental:
in the same session the *other* live blocker was uncommitted edits sitting in a
shared main checkout on an unpushed branch.

**It reports, it does not judge.** File mtimes are printed as observations, never
as liveness claims — a reader's own `git status` rewrites `.git/index`, so an
abandoned tree can look seconds old. If the scan flags a peer, establish
liveness some other way (ask on the session bus, check for a PR) before deciding
whether to wait or take over.

### 5. `declare_intent` with the plan SLUG as `work_unit_id`

```
coord_declare_intent(
    intent_text="<one line: what this run will change>",   # required
    work_unit_id="<plan-slug>",
    intent_globs=["<glob>", "<glob>", ...],   # the explicit list from step 2
    session_id="<value of $CLAUDE_CODE_SESSION_ID>",   # MCP args are not shell-expanded; omit when unset
)
```

Also set `plan_slug` on the session.

Then record the same context where the WIP-custody Stop hook can read it, so
this worktree's custody record names the plan it belongs to instead of the
`null` it has carried for 100% of worktrees:

```
bash qontinui-claude-config/scripts/custody-intent-write.sh <this worktree> \
    plan_slug=<plan-slug> \
    intent='<the same intent_text>'   # single quotes: a backtick or $ in it is not expanded; write ' as '\''
```

- **Deliberately no `work_unit_id=` here.** This step performs no upsert and no
  UUID comes back — the `work_unit_id` argument above IS the slug — so passing
  one from this call site could only ever repeat the slug. The real UUID is
  written by the step that mints it (`/vet-plan` §5.4, `/implement-plan`
  Step 0.48); the writer merges, so that later call adds the UUID without
  erasing the slug this one wrote.
- It exits 0 on every path and prints to stderr when it could not write. A
  session that cannot record its plan context is not blocked by that.

- Use the plan **slug** as `work_unit_id` — the same canonical cross-agent dedup
  key `coord.plans` / `sessions.plan_slug` use.
- Pass `session_id` (the VALUE of `$CLAUDE_CODE_SESSION_ID`, never the
  literal text). Without it, coord still collects the `resource:` messages
  parked against your globs but stamps each copy to its guess at this device's
  most recently seen session, which may be a sibling, unless it can prove your
  session from the runner's caller-session header (a coord flag and a device
  check both gate that). coord checks `session_id` against your device before
  it records your intent (an id coord has never seen is bound to your device on
  first use), so a refused `session_id` declared nothing: send the call again
  without it rather than leave your scope undeclared.
- **Same-device sessions are peers in the three overlap reads**: this call's
  own reply, step 3's `coord_conflict_check` and `coord_who_is_working_on`
  (step 0d). coord excludes only YOUR OWN session's rows, so a sibling session
  on this device can be a peer. Each reply's `caller_self` names the session
  coord excluded and how it knew it. On the two reads `provenance` is `header`
  (the runner proved it) or `supplied` (your unchecked `session_id`). On the
  declare it is `header` or `explicit` (your `session_id`, checked against
  this device). Read these reply fields:
  - **`session_id_provenance` on each peer.** `declared` means the row
    carries that session's own stamp. A same-device peer (`same_device: true`)
    is reported only this way. `device_recent_guess` means coord filled in that
    device's most recent session, which on a busy box may not be the declarer:
    address it by `handle:` or confirm before you rely on a `session:` message.
    A same-device peer carries no `stalled_session_count`, because its device
    is yours; read `stalled_sessions` instead.
  - **`matched_queried_globs` on each peer**: `[{glob, basis}]`. `basis` is
    `explicit` (a path you passed) or `derived` (a glob coord derived from
    `intent_text`). A peer matched only through a derived glob is often a broad
    repo-wide match rather than a real overlap. The verdict still counts it as
    an overlap.
  - **`unattributed_same_device_rows`, with reason `same_device_unattributed`
    in `overlap_completeness.reasons`.** These are rows on this device that
    overlap your query, or recorded no scope, and that coord cannot attribute
    to a session: legacy rows written without a stamp, or any row when coord
    has no session for you. Such a row never yields `clear` and never fires
    `collision` by itself: it makes the read incomplete, so a reply with no
    other collision reads `unknown`. A `collision` from an attributed peer in
    the same reply still stands. Each entry lists its `work_unit_id` and
    `updated_at` (with `overlapping_intent_globs` when it recorded scope), so
    you can recognise your own. When
    coord had no session for you (no `caller_self.session_id`), re-run the
    read with `session_id`. When it had one, the row carries no session stamp.
    If the row is yours, re-declare that work unit with `session_id`. If it is
    not yours, it belongs to an unattributed sibling: coordinate as for any
    `unknown`. A same-device row that recorded scope and does not overlap
    your globs changes nothing.

  The routing readers count a same-device sibling too (the plan's Phase 4,
  serving since coord `7fc365cc3`). They take your session from the
  runner-injected caller-session header only, because these tools take no
  session argument:
  - *`resource:` routing's intent arm* delivers each overlapping row to the
    session that declared it, a same-device sibling included, and never to
    you. A same-device row coord cannot attribute is skipped and counted in
    the receipt's `unattributed_same_device_rows_skipped`. Without the header,
    every same-device row is skipped this way, siblings included. A non-zero
    count means a sibling may not have received the message.
  - *`coord_push_to_branch`'s concurrent-editor check* sees a sibling's
    overlapping intent. When coord cannot prove your session, an
    unattributable overlapping same-device row counts as a concurrent editor,
    so the push fails closed. `acknowledge_concurrent_editors` is still the
    way past it, once you have checked that the row is yours or coordinated.
  - *`coord_request_handoff`* to a same-device sibling is queued to that
    session's own mailbox and returns `request_id: null`. No device wait-for
    edge is recorded for it. Read `queued`: it is `false`, with a note, when
    the holder is not promptable (waiting on a human, finished or closed) or
    coord's mailbox table is not provisioned.

  Limits that remain, each with its own end marker (plan
  `2026-11-11-intent-overlap-excludes-the-callers-whole-device` Phases 5-6):
  - *`coord_orient`'s `you` list is device-grain* until it returns a
    `same_device_sessions` list: it shows every live intent row on this
    device, a sibling's included, with no session attached.
  - *Same plan slug, one row*: two sessions on one device that declare the
    same plan slug (step 0c's concurrent phase-takers are the usual case)
    share one row, and whichever declares last replaces the other's globs.
    Under the plan-slug convention nothing keeps both rows until the plan's
    Phase 6 (a phase-qualified `work_unit_id` spelled `<plan-slug>:phase:<n>`
    would, at the cost of exact-match readers such as `coord_request_handoff`;
    a hyphen join loses `prior_plan_realizations`); your step-6 `file_glob` claims
    are separate keys and are not affected. coord now reports the takeover.
    A declare that replaced a LIVE row another session held carries an
    `intent_row_shared_with_sibling:` warning naming that session. That is a
    collision: coordinate with the session it names before proceeding. A
    declare that replaced a LIVE unstamped row that had recorded globs adds a
    `same_device_unattributed` reason naming that row's work unit,
    `updated_at` and globs: always when coord proved your session (`header`,
    or your `session_id`), and otherwise only when the stored globs differ
    from yours. That reason is an `unknown`, not a collision: compare the row
    with your own earlier declaration before treating it as a sibling's. An
    unproven re-declare with the SAME globs as the row it replaces is not
    reported, which is one more reason this step passes `session_id`.

  Also sees a same-device sibling: step 3's `claim_holders` (exact
  keys only), `resource:` routing's exact-key claim arm (a session-scoped
  holder only), the session-scoped
  reserves of steps 0 and 0c, and step 4b's disk scan.
- Pass **explicit** `intent_globs` — never rely on server-side derivation alone.
  An **empty** `intent_globs` in the response, or one that lost scope (the next
  bullet says exactly when), is an **error → re-declare once with paths**
  (next bullet), not a no-op. (Empty globs are why the incident's intent was invisible.)
- **Read what was recorded, not what you sent.** coord keeps a PREFIX of the
  explicit list (8 before plan
  `2026-10-23-coord-declare-intent-silently-keeps-only-the-first-eight-explicit-globs`
  Phase 1, up to 64 after), and every dropped path is invisible to peers: their
  overlap check on it reads no overlap from you, and a `resource:` message for it
  parks instead of reaching you. The scope is **NOT fully declared** when any of
  these holds:
  - the response carries a `warning`, or an `intent_globs_dropped` entry whose
    `reason` is scope-losing — `absolute`, `overlong`, `over_cap`,
    `invalid_glob`. A `duplicate` or `blank` drop alone loses no scope and does
    NOT trigger a re-declare;
  - the response has **no** `intent_globs_supplied` key — a fixed build always
    sends one, so its absence means a coord build predating that fix, a
    per-deployment property, so check every time — and its
    `intent_globs` is shorter than your own trimmed, de-duplicated list. Compare
    against the de-duplicated list, so a duplicate or blank you sent never reads
    as truncation;
  - the response carries `explicit_globs_rejected: true` — every explicit entry
    was rejected and derivation replaced them, on any build — unless the list you
    sent was all blanks, which lost no scope;
  - an old build answers an uncompilable entry with a tool error naming an
    invalid glob, after the row persisted — treat it as the `invalid_glob` arm,
    not as a failed declare.

  Then re-declare ONCE. First rewrite each dropped entry — by its `reason`, or by
  comparing the two lists on an old build, which sends none, or when
  `intent_globs_dropped_truncated` is true, because the rows then may not name
  every lost path. On the tool-error arm, read the glob from the error; it names
  only the first bad entry, so check the rest of your list before re-sending.
  By reason: `absolute` → workspace-relative `<repo>/<path>`; `invalid_glob` → fix
  the syntax. An `overlong` path cannot be recorded exactly and a covering glob is not a
  substitute (below), so leave it out and treat it as a path not recorded. Then
  send **exact** globs ordered by collision risk — hub files
  and cross-repo entries first, because the server keeps a prefix — and at most
  the cap (64 on a fixed build, 8 on an old one). Spend a trailing `<repo>/**`
  only on a repo that would otherwise vanish from the recorded scope: it keeps
  the repo present for repo-level checks (`coord_push_to_branch`, `resource:`
  routing) but, like any covering glob, matches no narrow-path check. **Never replace an exact glob with a covering
  one** (`<repo>/<dir>/**`): overlap matching is one-directional, so a covering
  glob is invisible to a peer's narrow-path `conflict_check`, and the re-declare
  REPLACES the row — you would trade away visibility the short row still had.
  After that one re-declare, stop re-declaring even if paths still did not fit
  (a scope larger than the cap): for each path that was not recorded, run
  `coord_conflict_check` on it directly and take its step-6 `file_glob` claim,
  and never read an empty `overlapping_peers` from the declare as covering that
  path.

### 6. Acquire `file_glob` claims in globset path form — and heartbeat them

```
# ttl_seconds=900 is deliberate: the file_glob kind defaults to 90s, and the
# heartbeat below renews each row every min(max(its ttl/3, 60 s), ttl/2) — so
# accepting the 90s grant would mean one request PER GLOB every 45 s for the
# whole run, a rate that scales with N globs across the fleet. Requesting 900s
# makes it one request per glob every 300 s.
coord_claim_acquire(kind="file_glob", resource_key="<glob>", ttl_seconds=900)   # one per path
```

- Use **globset path form** (`qontinui-runner/src-tauri/src/session/*.rs`),
  matching what `conflict_check` scans — **not** opaque `kind:resource_key`
  strings or `{a,b,c}` brace lists (those are stored opaquely and never match a
  path-based collision query).
- **Heartbeat** the claims for the work's lifetime — with the helper, not by
  hand. The incident's claims were 90s TTL and never heartbeated → they expired
  and left the work unprotected, which is the failure this step exists to stop.
  `scripts/coord-claim-heartbeat.sh` runs the loop:

  ```bash
  CLAIM_LEDGER="$HOME/.qontinui/claim-ledger/${AGENT_SESSION_ID:-nosession}.ledger"

  # One `add` per glob. --ttl is the `ttl_seconds` THAT glob's acquire response
  # returned — the TTL coord granted, never a guess. A ledger TTL larger than
  # the grant can pace the loop past the grant, so the claim lapses before its
  # first beat (the cap is half the LEDGER ttl, not the grant); `add` refuses
  # without --ttl.
  bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh add \
    --ledger "$CLAIM_LEDGER" --kind file_glob --key "<glob>" --ttl "<ttl_seconds>"

  # --max-runtime 21600 (6h): the extension period. The loop extends it while
  # the owner is demonstrably alive, so it binds only an UNKNOWN owner, and
  # --max-runtime-hard (default 7 days) is the absolute bound.
  bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh start --ledger "$CLAIM_LEDGER" --max-runtime 21600
  ```

  `start` detaches a background loop that re-heartbeats each row when THAT row
  falls due, every min(max(its own TTL/3, 60 s), TTL/2). The trade
  `ttl_seconds=900` buys: a
  helper that dies leaves a `file_glob` claim lingering up to 15 minutes instead
  of 90 seconds — bounded
  by `stop` in your try/finally and by the helper's own runtime bound
  (`--max-runtime` for an owner whose liveness is UNKNOWN, `--max-runtime-hard`
  for any owner).

- **`status` is the contract — read it, do not assume the loop lives.**

  ```bash
  bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh status --ledger "$CLAIM_LEDGER"
  ```

  One line per row, each carrying a `state=`, plus a verdict on the **exit
  code**: `LIVE` (0) — pid alive and every row heartbeated within half its TTL;
  `STALE` (3) — pid alive but a row is past half its TTL, still inside it;
  `DEAD` (4) — no loop at all; `STOLEN` (5) — a row's last answer did not rule
  out another holder; `LAPSED` (7) — a row's grant is gone (an expired answer,
  aged past its TTL, never confirmed, or a malformed TTL); `EMPTY` (8) — the
  loop lives but the ledger holds no rows, so nothing is renewed (an `add` was
  refused or never ran); `MAX_RUNTIME` (9) — the loop itself ended on its own
  runtime bound (the `--max-runtime` cap with the owner's liveness UNKNOWN, or
  the `--max-runtime-hard` ceiling), not a coord verdict (these grants may still be live
  at coord for up to their remaining ttl); `OWNER_GONE` (11) — the loop saw its
  owning session die, released every row and ended. A row the loop records
  as `stolen`, `lapsed`, `max_runtime` or `owner_gone` is terminal and never beaten again,
  while the loop
  keeps renewing the others; when no renewable row is left the loop ends, and
  `status` reads `STOLEN` if any row was stolen, `MAX_RUNTIME` if its runtime
  bound ended it, `OWNER_GONE` if the loop released its rows because the owner was gone (its pid died, its transcript went idle or missing, or coord closed or finished the session), otherwise `DEAD`.
  **Only `LIVE` means the claims are held.** The other seven mean the claim is
  **UNKNOWN** (`STALE` usually self-heals on the next beat; re-acquiring
  anyway is harmless — a held claim answers `renewed`), which is a re-acquire and a line in the report, never a shrug — a
  dead loop and a healthy one look identical to anything that never asks. After
  re-acquiring a key, **re-`add` it** with `--ttl` set to the new response's
  `ttl_seconds` — that overwrites its terminal row, and `start` alone does not —
  **then run `start`**: it is idempotent (`already-running` when the loop lives)
  and required whenever the loop has ended (`DEAD`, or `STOLEN` with no live
  pid), because a ledger with no renewable row ends the loop — then re-read
  `status` and require `LIVE` before launching.

- **Release symmetrically**: `remove` each glob row, then `stop` the loop, then
  release the claims. A loop still running past the release renews keys nobody
  holds. `stop` reports only what it observed: `6` refuses while rows remain,
  and — for `stop` or a `remove` of the last row, which returns `stop`'s exit
  code — `9` means the loop outlived KILL or the signal was refused, and `10` is
  UNKNOWN. None of them means "stopped". On a 9 or a 10, quote the `stop-failed …` / `unknown=1 …`
  line in your report, still release the claims, and name a loop that outlived
  KILL as left behind: it is not known to have ended, and no wake of its own can
  be relied on to end it. Line-by-line meanings:
  `scripts/README.md` → "`stop` reports only what it observes".

### 7. If any signal is non-empty → coordinate, don't proceed

`held` in step 0, a non-empty `conflicting_branches` / `claim_holders` /
`overlapping_peers` in step 3, a matching PR/commit in step 4, or **exit 1** from
the WIP scan in step 4b all mean the same thing: **stop and coordinate.** Request
a handoff, yield, sequence behind the peer, or pick a different work unit.

An **exit 3** (INCOMPLETE) from step 4b is not that signal and is also not an
all-clear — it says the sweep has a hole in it. Close the hole and re-run; do not
convert "I could not look" into "I looked and it was clean."

Step 0b's branch advisory is not on this list either, in the other direction: it
is a fact about the checkout you are standing in, not a signal about the plan,
and it never withholds the first line. Surface it and carry on.

A *clear* read under a step 0d verdict of `MULTI` (before every listed tenant
answered clear) or `UNKNOWN` is not a clear either: it answered for one tenant of
several, or for one nobody could name. Step 0's `held` is the exception that needs no
re-issue: the reserve key carries no tenant, so one answer is already
fleet-wide (step 0d's table). Step 5's `overlapping_peers` is the other way
round: it is the session's tenant only, so it never stands alone as "no peer".

Only an all-clear sweep — every gating step run, and step 4b at exit 0 — lets you
write the first line.

## Layer B conventions (apply these alongside the checklist)

- **Repo-default correlation topic.** All agents on repo `R` use the
  deterministic topic `repo:<R>` (e.g. `repo:qontinui-runner`) so `coord_orient`
  sees every peer on the repo without both sides guessing the same ad-hoc string.
  Reserve ad-hoc sub-topics for genuinely-scoped sub-efforts, layered on top.
- **Always pass explicit globs** to `declare_intent`, exact and ordered by
  collision risk. An empty `intent_globs` return, a `warning`, a scope-losing
  `intent_globs_dropped` entry, `explicit_globs_rejected` on anything but a
  blank-only list, or (on an old build) a return shorter than your de-duplicated
  list or an invalid-glob tool error is a one-time re-declare trigger, not a
  no-op (step 5).
- **Claim keys in globset path form**, consistent with what `conflict_check`
  scans (step 6).
- **Scan disk, not just the registry.** A clear `who_is_working_on` /
  `conflict_check` means no peer REGISTERED — never that no peer is working
  (step 4b).
- **Cite the plan path in every commit body and PR body** (e.g.
  `Plan: plans/<plan-slug>.md`) so the work is reliably indexable by the
  merged-branch search in step 4 and the durable plan→PR edge. Indexability is
  all the marker claims — it is not a delivery claim: now that plan
  `2026-09-04-docs-only-plan-marker-prs-derive-shipped` Phase 1 is deployed
  (qontinui-coord#1924, `483659578` on `origin/main`; the plan is stamped
  SHIPPED 2026-09-07), coord classifies a citation whose PR changed only plan
  documents as a *document citation*, which neither derives nor blocks
  `shipped`.

## Applies to "post-merge follow-up" and other non-plan-slug dispatches too

A second, distinct incident (2026-09-01, finding `a7e34abf-aaab-4f6d-978a-2f26742eed51`):
a session dispatched with "PR #N just merged, do the post-merge follow-up" —
no plan file, no plan slug, so this skill did not obviously apply — diagnosed a
gap in the merged PR and implemented a fix that duplicated another session's PR,
merged ~7h earlier, which had already closed the identical gap more completely.
The worktree was checked out at PR #N's own merge commit, and the session never
compared that commit against the CURRENT `origin/main` before diagnosing "what's
missing" — so a peer's already-landed fix, sitting a few commits ahead, was
invisible to it.

Steps 0, 1 and 5 are genuinely keyed on a plan **slug** and do not apply to this
dispatch shape. **Step 4 is not** — run it (the range-diff form above) for ANY
task that starts from "diagnose gaps in / complete the follow-up to X": a
just-merged PR, a shipped feature, a closed issue, before writing the diagnosis
or the fix. A merge commit named in a dispatch is a snapshot of main at *that*
moment, not a live pointer to main's current state, and coord's advisory
overlap tools (`declare_intent`, `who_is_working_on`) only see currently-declared
work — they are blind to a peer's fix that has already shipped and dropped out
of `conflict_check`'s unmerged-branch scan, exactly as in the #564/#565/#567
incident above, just discovered later (at PR-open time, via a CONFLICTING
`coord_pr_status` verdict) rather than never.

Steps 2/3/6 are not slug-dependent either (they run on globset paths, not a
plan's content) and remain worth running if you can derive globs some other
way — e.g. from the target PR's own changed-file list — though step 4 is the
one that would have caught this specific incident.

## Verification (incident replay)

- With the peer branch **open**, step 3 returns `conflicting_branches` naming it.
- With the peer branch **merged+deleted**, step 0 returns `held` (if
  concurrent — the `fork_risk` overlay is no longer part of the reserve
  response), step 1 reports the plan `shipped`, and step 4's plan-path search
  finds the merged citation.

Either way, the second agent stops **before** implementing.

## See Also

The tool-shape reference below lives in a repo you may not have checked out
(`qontinui-coord`); skip it when that repo is absent under `<workspace-root>/`.

- Qontinui's plan `2026-06-13-coord-parallel-duplication-prevention` — the
  source plan (Layer A pre-flight + Layer B conventions + Layer C server work).
  It is held in the maintainers' plan corpus, not yours, and nothing above
  depends on reading it.
- `<workspace-root>/qontinui-coord/crates/coord/src/mcp/tools.rs` — `coord_reserve_resource`
  (`:3183`), `coord_conflict_check`, `coord_declare_intent` (single source of
  truth for the tool shapes above).
- `coord-pr-label` skill — declare cross-repo PR dependencies once you're cleared
  to proceed and have a PR open.
