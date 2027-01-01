---
name: coord-revive
description: Recover a dead coord-mcp transport with a TYPED verdict instead of the client's "Command failed with no output" mask. Runs the door cascade (L1 re-read own .mcp.json key, L2 sibling-key sweep, L3 acting-bearer fallback, L4 device-JWT bearer from $COORD_DEVICE_JWT / ~/.qontinui/coord-device-jwt / a runner mint, L5 the runner-independent bootstrap credential — an anonymous POST to coord's dedicated /agents/credential route, measured LIVE on this tenant 2026-09-04 (HTTP 200, a device-subject agent JWT) and on that day the ONLY live rung), reports which door is LIVE and whether that LIVE is PARTIAL, and enforces the lost-write doctrine — a "no output" coord write is presumed LOST; re-issue over the live door and verify by read. Two execute verbs — `coord-revive.sh call <tool> '<json>'` and `coord-revive.sh tools` — run a coord MCP tool over the session's OWN .mcp.json nonce (never minting one), so a diagnosed session can act, not only diagnose.
user-invocable: true
---

# coord-revive

Revive a session whose coord-mcp transport died mid-session. The native client
reads `.mcp.json` **once at startup and never again**, and it collapses every
transport failure — evicted proxy key, dead port, credential refresh, timeout —
into the single undifferentiated string **"Command failed with no output"**
while keeping the tools listed. This skill replaces that mask with a typed
diagnosis and finds the door that actually works right now.

## The lost-write doctrine (why you MUST run this)

**When ANY coord MCP tool returns "Command failed with no output", treat the
write as LOST.** The 2026-07-26 flake investigation adjudicated every such
write against prod rows: **8 of 8 prod-adjudicable "no output" writes were
LOST** (`coord_work_unit_add_citation` ×2, `coord_register_gate` ×4,
`coord_post_finding` ×2) — zero landed, every healthy-transport retry returned
a NEW id, and coord's app layer never emits that string (healthy doors always
return typed results). The recovery contract:

1. Treat the write as **LOST** — never as "slow but landed".
2. Run `/coord-revive` (the script below).
3. **Re-issue** the call over the door it reports LIVE.
4. **If it reports `DEAD`, do not stop there.** That verdict covers only the
   out-of-band doors and never probes your native `coord_*` tools (see
   "`DEAD` is scoped" below). Issue one cheap native read — `coord_gate_inspect`
   on any known gate_id. If it answers, coord is REACHABLE: re-issue over the
   native tools and continue to step 5. Only `DEAD` *plus* a failed native call
   means you are actually blocked.
5. **Verify by read** — an independent read of the resulting state (list the
   gate / finding / citation and see the row) is the ONLY trustworthy closure.
   For CAS-guarded writes (`work_unit_transition` with `from_status`) read the
   current state first: the write may be moot. For last-writer-wins tools
   (`report_status`, `claims/*`) re-issue freely, but the retry's success is
   never evidence the original landed.

Memory: `reference_coord_no_output_write_is_presumed_lost_verify_by_read`
(REVERSES the retired "post_finding returns no output but succeeds" belief).

## What the script does

Run `coord-revive.sh` (it sits next to this SKILL.md) with Bash from your REAL
working directory — L1 depends on `$PWD`:

```bash
bash <path-to-this-skill-dir>/coord-revive.sh
```

Cascade — stops at the first LIVE door:

| Step | Door | Why it can win when the session's transport is dead |
|---|---|---|
| L1 | Own cwd's `.mcp.json`, re-read fresh — a proxy-shaped entry, or a STDIO `coord-mcp-shim.py --credential <file>` entry (the shape the runner provisions), opened through the shim's own `--print-door` parser exactly as `call` does and reported as `transport=loopback-stdio-credential` | A re-provision from the same workdir+terminal rewrites this file in place; the FILE holds the current key while the session still holds its startup snapshot (the client reads `.mcp.json` ONCE). On the stdio shape the key lives in the credential file, which the shim and this rung re-read per request, so `door=` names a `.mcp.json` holding no nonce — never borrow a sibling's for a hand call |
| L2 | Sibling sweep: `<workspace-root>/.mcp.json` + every `<workspace-root>/*/.mcp.json` | A sibling repo's config often holds the live key/port when yours was evicted (same loop as `/gate` Step 2) |
| L3 | `coord-acting-bearer.sh` → direct coord MCP over HTTPS | Independent of the whole `.mcp.json` family; needs `$COORD_AGENT_JWT` |
| L4 | **Device-JWT bearer**, three sources in the fleet's documented order — `$COORD_DEVICE_JWT`, then `~/.qontinui/coord-device-jwt`, then a **mint** from the runner: its **in-process invoke door first** — `POST /ui-bridge/invoke/get_coord_device_token` (no tier gate; `Dispatch::InProcess`, so it answers headless), sent `{"args": {"tenantId": "<the session's tenant>"}}` when that is known — the tenant goes INSIDE `args`, because the runner's `InvokeRequestBody` reads only `args` and drops a top-level key (see "The session's tenant" below), then `POST /ui-bridge/invoke/get_access_token_for_websocket` for a build carrying only the older entry — and the WebView eval mint (`/ui-bridge/control/page/evaluate`) **only** when the build answers the allowlist 400 for *both*. The eval door is refused outright on a CSP-enforcing build (see `RUNNER_EVAL_CSP_BLOCKED`), so it is a legacy rung, not a safety net. All against the same public coord MCP door; the door name says which answered (`source=runner-invoke:<command>` / `source=runner-eval`) | Independent of BOTH: none of them cares that every proxy key rotated, and none needs `$COORD_AGENT_JWT` (unset on this fleet) |
| L5 | **Bootstrap credential** — an anonymous `POST $COORD_HTTP_URL/agents/credential` carrying a `device_id` read from a static local file (plus the session's `tenant_id` when known), then a **control read** to prove the token before it is called LIVE. ✅ **Measured LIVE 2026-09-04** — `200` with a device-subject agent JWT | The only rung that needs **no runner at all** — every rung above it either IS the runner (L1/L2) or spends a credential the runner minted (L4 source 3/4), and L3 needs `$COORD_AGENT_JWT`, unset on this fleet. On 2026-09-04 it was the **only** live rung on merytshost: static device JWT `401`, invoke mint `400`, eval mint `400` |
| L6 | **The WEB host** — `GET $QONTINUI_WEB_HTTP_URL/api/v1/plan-library?kind=plan&limit=1` (default `https://api.qontinui.io`), first anonymously (is a program answering?), then with a **`user_id`-bearing device JWT** from `$COORD_DEVICE_JWT` / `~/.qontinui/coord-device-jwt` — the same two static sources as L4 sources 1-2, shape-tested and sent; the host's `401` is the freshness gate, exactly as at L4 (no local `exp` decode). Emits **typed faults on the credential axis** (`WEB_HOST_NO_USER_JWT`, `WEB_HOST_JWT_UNAUTHORIZED`) and a host-level one only for a transport failure (`WEB_HOST_UNREACHABLE`) | It is a **different program on a different host**: plan-library and memory live there, behind `get_audit_actor_user`, which wants a `user_id` claim the agent-minted tokens (L5, `/agents/allocate`) never carry. Measured 2026-09-06: the same device JWT `coord.qontinui.io` answered `200` to also answered `200`/`422` here — one credential, two hosts, two capabilities — and this file named `api.qontinui.io` nowhere. A `LIVE` here is `PARTIAL`: it proves the host axis, not a coord door |

**L4 is the rung that was missing.** On 2026-08-08 all 14 probeable doors
answered 401 — every config's key had been superseded — and L3
answered `NO_TOKEN`, so the cascade printed `VERDICT: DEAD`. coord was reachable
the whole time: a device JWT minted from the runner's UI Bridge drove
`withdraw_gate`, `register_gate` and `add_citation` to completion moments later.
L3's helper calls `$COORD_AGENT_JWT` "the ONLY source", which is true of *that
helper* and false of the *session*. Since this skill sells its `DEAD` line as
honest blocked-evidence, a rung that recovers where the others fail belongs in
the cascade rather than in an agent's head.

L4's mint takes its runner origins from the configs L1/L2 already read, so a
runner on a non-default port is found without configuration;
`$QONTINUI_RUNNER_URL` overrides and `http://127.0.0.1:9876` is the documented
default.

**L4's two STATIC sources are tried before the mint**, which is the fleet's
canonical device-JWT order (`CLAUDE.md`; `scripts/render-memory-cache.ps1`
implements the same three). L4 used to implement only the mint, so on a box
with **no runner but a valid `$COORD_DEVICE_JWT`** — a CI box, a headless
agent, a session that exported one deliberately — the cascade printed
`VERDICT: DEAD` **over a credential sitting in the environment**: the same
false-`DEAD` class L4 was created to close, reached by a different route.

Because those two sources are *static* while device JWTs live ~4h, **a 401 from
one of them is expected and is NOT terminal** — it is recorded and the cascade
falls through to the next source. Only the runner mint's 401 ends L4.

### Which copy you are running, and the ONE exit that carries no verdict

**The copy does not matter; the cwd does.** L1 reads `$PWD/.mcp.json` and L2
derives the workspace root from the cwd's `git rev-parse --git-common-dir`, so
`bash <path-to-this-skill-dir>/coord-revive.sh` answers for the directory you
run it *from*, whichever checkout's skill dir that path names. What the
script's own location decides is only where it finds the helpers it needs
from the config repo's `scripts/`. (The list is check #64's
roster, starting with `lib/envelope.sh`;
it is not restated here because a copy of it has gone stale before.) Since #814 /
#845 that lookup is ONE resolver (`__resolve_fleet_script` in
`.claude/skills/coord-revive/coord-revive.sh`) that works from any checkout: the
original three fixed rungs first (`$HERE/../../../scripts/`, the same with
`$HERE` resolved physically, `$QONTINUI_ROOT/qontinui-claude-config/scripts/`),
then `$HERE` and every ancestor of it — logical and physical — tested for
`scripts/` and for `qontinui-claude-config/scripts/`, then the
`--git-common-dir` workspace root, and LAST the bundled render described below
(`$HERE/_scripts/`, and a sibling skill's `$HERE/../coord-revive/_scripts/`). The three fixed rungs alone assumed `$HERE` sat three levels
below the config repo, which holds for `<workspace-root>/.claude` (a symlink
into it) and for a config-repo checkout new enough to ship `scripts/lib/` — and
for nothing else: every other checkout carries its own REAL copy of the bundle,
so `pwd -P` had no symlink to resolve, and a config-repo worktree parked on a
commit older than `scripts/lib/envelope.sh` refuses the same way while holding
a provisioned bundle newer than its own tree (the walk's
`<ancestor>/qontinui-claude-config/scripts/` rung is what reaches past both).
Measured 2026-09-06 on the operator box: **31 of 32** checkouts carrying this
skill refused to run at all.

**Exit 127 is the one exit that reached NO door.** Four local faults end the
script before its first probe, each on stderr, each saying `LOCAL fault` in so
many words, and none of them followed by a `VERDICT:` line: `curl` missing;
neither `jq` nor a working `python` to read JSON; `scripts/lib/envelope.sh` not
found (the message names every rung the resolver searched, and says which of
its two conditional rungs — `$QONTINUI_ROOT`, the git root — emitted no
candidate); and `mktemp -d` failing. A caller told to "branch on the `VERDICT:`
line" has nothing to branch on here, and that is the honest shape — **read a
127 as UNKNOWN about coord, never as `DEAD`**. In the session that measured the
31 of 32, every coord door was LIVE throughout; the refusal was the script's
own.

**A copy that predates the resolver is still the common case on a box whose
runner has not been rebuilt, and it refuses with the OLD message.** The runner
bundle is a render of this directory that lags its source
(`knowledge-base/qontinui-specific/fleet-skill-bundle-authority.md`), and the
copy a session finds in a product checkout is whatever the RUNNING runner build
unpacked there. Re-measured 2026-09-12 on the operator box, six days after the
fix landed: **31 of 33** checkouts still carried a pre-resolver copy, because
the running build (`fea16af05-1789184319940`) predates it. Tell them apart
without running anything:

```bash
grep -c '__resolve_fleet_script' <path-to-this-skill-dir>/coord-revive.sh
# 0 -> pre-resolver copy: refuses from every checkout but the config repo and
#      the workspace root, with "envelope.sh not found beside this skill"
# >0 -> carries the resolver

# The SECOND tell, and the one that matters on a device with no checkout: a
# copy carrying the resolver still exits 127 there unless the render came with
# it. The two are independent -- the resolver landed in #814/#845, the render
# in a later bundle carry -- so read both.
[ -r <path-to-this-skill-dir>/_scripts/lib/envelope.sh ] \
  && echo "render present: runs with no config repo in reach" \
  || echo "render ABSENT: needs a qontinui-claude-config checkout, or exits 127"
```

Never restart the runner to refresh a copy (served policy `production-and-cost`
`runner-lifecycle`). The recovery is the third fixed rung, which every copy
ever shipped carries — set the variable and all the rostered helpers resolve through
it. The same variable is also L2's sweep-root override (see "Worktree-safe"
below), so it must be the directory the checkouts sit in — the workspace root,
not the config repo and not a worktree container:

```bash
QONTINUI_ROOT=<workspace-root> bash <path-to-this-skill-dir>/coord-revive.sh
```

Measured on a pre-resolver copy from `qontinui-coord` on 2026-09-12: exit 127
and no `VERDICT:` line without the variable, a `VERDICT:` line with it.

**The device with no checkout at all, and the render that serves it.** The
resolver finds a config-repo checkout; it cannot conjure one. So every rung
above answers nothing on the one population the fleet-served-skills bundling
was built for — a device with no `qontinui-claude-config` anywhere — and there
EVERY copy, resolver or not, used to exit 127 at the `envelope.sh` lookup
before probing a single door (coord finding
`92219d86-db0b-42c8-9e4d-d2cf7b2d2666`, plan
`2026-09-12-fleet-skills-bundle-ships-coord-revive-without-the-helpers-it-cannot-run-without`).

That is what `_scripts/` is. The rostered helpers are rendered into this skill's own
directory, one level down so the resolver's relative argument is reused
unchanged (`_scripts/lib/envelope.sh`), and they therefore travel in the
mechanism that already carries `SKILL.md` and `coord-revive.sh` — the runner
walks the skill directory recursively and provisions each file at its own
relative path. `pr-status.sh` carries the resolver block byte for byte and
reaches this render through the sibling candidate, so the bundle ships each
helper once, not twice.

Three properties of it, stated so the render is not over-read:

- **`scripts/` is the source; `_scripts/` is a render.** It is regenerated by
  copying, never edited, and check #64
  (`scripts/lint-skill-script-render.py`) is red on a one-byte difference — and
  red again when the runner bundle is missing any file of the roster, which is
  the arm that keeps the carry from being silently skipped.
- **The rung is LAST.** A checkout, wherever one is in reach, always wins: it
  is the source of truth and may carry a fix the render does not have yet,
  because the bundle lags by construction.
- **The render lags exactly as the bundle does.** A device served through it
  runs the helpers as of its runner build's carry date. That is the existing
  bundle contract, not a new one. A copy whose `_scripts/` is absent altogether
  is a build predating the carry — the second tell above reads it — and there
  the 127 is still the honest answer.

### The AXES table: every verdict names what it did not ask

The terminal line is emitted **from a table**, never beside one. Every rung is a
row over **host × prefix × credential**, marked `LIVE`, `PROBED` (with the
verdict tokens recorded for it in brackets — one per sub-source, so #785's four
`RUNNER_EVAL_*` sub-verdicts read as L4 sub-rows), `SKIPPED` (a skip was
recorded: the sweep budget, an env opt-out such as `COORD_REVIVE_NO_WEB_HOST=1`),
`UNPROBED` (never reached — a `LIVE` door above it short-circuited the sweep) or
`NOT APPLICABLE` (the session's own native `coord_*` tools, a transport this
script cannot reach). Under it comes the machine-readable roster:

```
axes: hosts=127.0.0.1,coord.qontinui.io,api.qontinui.io prefixes=/coord-mcp,/mcp,/agents/credential,/coord/agent-,/api/v1 credentials=proxy-nonce,acting-bearer,device-jwt,bootstrap-agent-jwt,user-device-jwt unprobed=<keys>
```

**`DEAD` is structurally unprintable while a probeable row is not `PROBED`.** A
sweep that skipped an axis prints `VERDICT: UNKNOWN - … unprobed=<keys>` with the
axis named — the `BUDGET_EXCEEDED` posture, generalised from the budget case to
every unprobed axis. The native-tools row is the one standing exclusion (the
`SCOPE:` epilogue) and does not by itself withhold `DEAD`. The rows are
**derived** from the recorded outcomes, so a rung that grows a sub-source is in
the table with no edit. Ten recorded occurrences reached "coord is unreachable"
honestly by walking this cascade to its end while a live door answered on a host
the cascade never named; the table is what stops the eleventh (plan
`2026-09-06-coord-reachability-verdicts-omit-the-host-axis`, Phases 2–3;
check #58 pins that every terminal emission sits beside this roster).

### Executing over the door — `call` and `tools`

Diagnosis used to be where this skill stopped: it reported which door is LIVE
and a session that had diagnosed correctly still had no way to **act** in bash
short of hand-rolling a JSON-RPC client (the 2026-09-02 session did exactly
that). The two verbs are that client, once — a port of
`lib/coord-credential.psm1`'s `Invoke-CoordProxyTool`, so there is one JSON-RPC
shape per language and no third. Plan
`2026-09-02-steering-layers-unreadable-without-a-credential`, Phase 1c.

```bash
bash <path-to-this-skill-dir>/coord-revive.sh tools
bash <path-to-this-skill-dir>/coord-revive.sh call coord_memory_search '{"query_text":"DOSSIER coord-merge-throughput","kinds":["mental_model"]}'
```

- **The door is the NEAREST `.mcp.json` above `$PWD` — checked against the
  session's own tenant, not assumed to be the session's own.** The verbs read
  the nearest coord-mcp `.mcp.json` walking **up** from `$PWD` (a linked
  worktree's config sits one or two levels above it), accept both header shapes
  (`Authorization: Bearer <nonce>` and the legacy `X-Coord-Mcp-Proxy-Key`), and
  replay it verbatim. The nonce is staged into a private header file, never
  argv, never stdout. Run from ANOTHER session's worktree, that is another
  session's nonce — and on a device bound to several tenants, another
  session's tenant (coord finding `2791c71f`). The tenant guard below is what
  bounds that.
- **The tenant guard: every `call` / `tools` names the tenant it acts in, and a
  cross-tenant or unknown-tenant WRITE is refused unsent (exit `8`).** Plan
  `2026-11-23-coord-revive-call-acts-in-an-unchecked-tenant`; the code is
  `scripts/lib/coord-revive-call-tenant.sh` (rendered under `_scripts/lib/`).
  - **Acting tenant.** Before each POST attempt the verb sends ONE
    `coord_query_identity` over the SAME door and header file (a copy marked
    `x-qontinui-reporter-step: probe`), and prints `coord-revive: TENANT:
    acting <slug> (<uuid>) …; expected …; tool <name> classed read|write`. The
    stdio-to-proxy retry re-reads its own acting tenant before it sends. A
    `call coord_query_identity` has no pre-flight: its own answer names the
    tenant.
  - **Expected tenant**, first that answers: `$QONTINUI_TENANT_ID` (NAMED); the
    runner's session census row for `$QONTINUI_TERMINAL_ID` —
    `tenancy.row.tenantId`, `tenancy.repoExpected.callerNamedTenantId`,
    `tenancy.repoExpected.tenantId` when its status is `resolved`,
    `tenancy.row.spawnDeviceDefaultTenantId` when recorded (FROZEN at spawn);
    else UNKNOWN. Deliberately NOT `tenancy.credential.tenantId`: that is
    computed by the same per-request decision being checked, so it drifts with
    the acting tenant and could never disagree.
  - **Read or write.** A tool is a READ only when it is listed in
    `scripts/lib/coord-read-only-tools.txt`; every other tool — including one
    shipped tomorrow — is a write. `tools` is a read.
  - **Verdicts.** Named tenant ≠ acting: refused, reads too
    (`TENANT_MISMATCH`). A named tenant whose acting tenant is UNREAD refuses
    reads too, by whichever of the four arms below applies, exactly as a write
    is refused: `TENANT_UNKNOWN` when the door answered without a tenant; the
    door's own verdict when it did not carry the read;
    `NOT_STARTED_LOCAL_RESOURCE` (`7`) for a local fault;
    `CALL_BUDGET_EXHAUSTED` (`1`) for a spent budget. A `$QONTINUI_TENANT_ID`
    that is set but is not a uuid (a slug, say) is `TENANT_INVALID`, exit `8`,
    before any `.mcp.json` or credential is read and before any request,
    `call coord_query_identity` included: it names a tenant nobody can honour,
    and reading it as "nothing named" would let a read run unguarded (the
    PowerShell twin refuses it at the same point, exit `2`). Both twins read
    the named value through one rule: surrounding ASCII whitespace (space,
    tab, LF, CR, VT, FF) trimmed, so a uuid read from a CRLF file is that
    uuid, and case folded. A no-break or other Unicode space is NOT trimmed,
    in any locale, so a uuid padded with one is `TENANT_INVALID` in both.
    The acknowledgement (`--tenant-ok` / `-TenantOk`) is read through the same
    trim: one that is not a uuid after it is refused with exit `4` in both,
    nothing sent (bash names it `BAD_ARGUMENTS`; PowerShell prints a usage
    error).
    Census-derived ≠ acting: a read runs and prints
    `TENANT DIFFERS from expected …`; a write is refused (`TENANT_MISMATCH`).
    Expected UNKNOWN: runs when coord lists the device as bound to exactly the
    acting tenant; otherwise a read runs and a write is refused
    (`TENANT_UNKNOWN`). The door ANSWERED the identity read but named no
    tenant (a JSON-RPC error, no `tenant_id`): an unnamed read runs (`acting
    UNKNOWN (<reason>)`), a write is refused (`TENANT_UNKNOWN`, with no `--tenant-ok`
    remedy - there is no read tenant to acknowledge). The door did NOT carry
    the identity read (a curl failure or timeout, a stale nonce's `401`, a
    `5xx`, a `200` that is not JSON-RPC): an unnamed read runs and meets that
    door itself; a WRITE, or any call under a named tenant, is not sent and
    the verb prints the DOOR's own verdict and recovery (`COORD_MCP_PROXY_UNAUTHORIZED`, `UNREACHABLE`, `TIMEOUT`,
    ...) with its exit - `1`, or `7` when this box lost the answer - never
    `8`, because no tenant remedy could clear a dead door. A stdio door whose
    identity read is not carried first moves to the proxy entry above it, as
    for a not-carried call. Every `TENANT_MISMATCH` names both tenants; every
    refusal names the tool and its class, the `.mcp.json` (and credential
    file) and the remedy. A pre-flight that could not run or be read for a
    LOCAL reason (its header file could not be staged, no python to read the
    answer) refuses a write, or any call under a named tenant, as
    `NOT_STARTED_LOCAL_RESOURCE`, exit `7`.
    `COORD_REVIVE_CALL_TIMEOUT` is ONE deadline for the session census, the
    identity read(s) and the call together: each spends what is left of it
    (the census and identity read also stay under
    `COORD_REVIVE_PROBE_TIMEOUT`), and the call POST gets the remainder. When
    nothing is left before a request, that request is not sent. The verb then
    answers `CALL_BUDGET_EXHAUSTED`, exit `1`, and the call was NOT sent - or,
    when a stdio door had already refused it, NOT carried, and the line says so;
    an identity read may have been sent. (A budget spent on an identity read the door
    did not carry gets the door's own verdict instead, unless there is still
    a proxy entry to move to.) The census is read
    BEFORE the identity read (as in the PowerShell twin), so a slow identity
    read cannot starve the census into a `TENANT_UNKNOWN` (exit `8`); a census
    that spends the whole budget leaves the identity read nothing, and the
    verdict is `CALL_BUDGET_EXHAUSTED`. So a caller's call cap bounds the verb's
    requests, not just the last one (door resolution before them is outside
    it, as before).
  - **Override:** `--tenant-ok <uuid>` before the verb, or
    `COORD_REVIVE_CALL_TENANT_OK=<uuid>`. It must EQUAL the acting tenant read
    on this call — it acknowledges one tenant, it is not an off-switch: a
    different uuid is refused (`8`), a non-uuid is `BAD_ARGUMENTS` (`4`). The
    other remedies are statements too: run from this session's own working
    directory, or name the tenant with `$QONTINUI_TENANT_ID`.
  - **Residual race, stated.** The identity read and the call are two
    requests; an unpinned nonce can re-resolve between them. When coord stamps
    the answer (`_meta["io.qontinui/answered_by"]`, qontinui-coord#2582) the
    verb compares it and prints `TENANT CHANGED DURING CALL` on a difference;
    absent, it prints `TENANT: answer unstamped`. The runner proxy's own
    `io.qontinui/tenant_notice` is echoed (`TENANT: runner notice: …`), never
    used as the expectation — it compares against the nonce OWNER's repo, so
    another session's nonce reads as agreeing.
  - **The OK line's `source=`** says whose `.mcp.json` it was:
    `own-mcp-json` / `own-mcp-json-stdio-shim` ONLY when the walk from the
    session's own census `placement.workingDir` finds the same file;
    otherwise `nearest-mcp-json-above-pwd (NOT this session's: its workdir
    <dir> resolves <path>)`, or `(ownership UNKNOWN: <reason>)` when the census
    does not answer — never `own`.
- **A STDIO `.mcp.json` rides too** — the shape the runner now provisions,
  `{"command": <python>, "args": [<…>/coord-mcp-shim.py, "--credential", <file>]}`.
  The verbs ask the shim itself (`coord-mcp-shim.py --credential <file>
  --print-door <outfile>`): it reads that credential file exactly as its own
  rung 1 does — url normalised to `127.0.0.1`, only the allowlisted headers, a
  non-loopback or provision-session url refused — writes the headers to a 0600
  file inside this script's private temp dir for `curl -H @file`, and prints only
  the url. One credential grammar, not a second copy in bash. The file is read
  afresh by every call, so a rotated nonce does not kill the door.
  `X-Coord-Caller-Session` is appended exactly as on the proxy path. Typed
  failures, nothing sent: `STDIO_CREDENTIAL_UNUSABLE` (the shim refused the file,
  or the `--credential` path is not a readable file, with its reason),
  `STDIO_SHIM_FAILED` (the shim did not run — says nothing about the
  credential), `AUTH_HEADER_STAGING_FAILED` (it ran but could not write its
  header file, exit 4 — a local write fault), `STDIO_SHIM_PARSER_ABSENT` (no reachable shim carries
  `--print-door` — pull this repo), `STDIO_DOOR_NO_PYTHON` (no Python >= 3.6). When a
  proxy-shaped `.mcp.json` sits ABOVE the stdio one, the verbs fall back to it,
  as they did before, in exactly two cases: the stdio door cannot be opened (any
  verdict above — nothing was sent), or the stdio request was provably **not
  carried** — HTTP 401 (refused before dispatch, e.g. a stale credential) or a
  curl connect failure (exit 6/7, no connection). That retry happens once, is
  announced on stderr, and the proxy's outcome is the one reported. A carried
  answer — any JSON-RPC result or error, another HTTP status, or a timeout — is
  never retried, because the call may have reached a handler and a retry could
  double a write. The shim run is the one this script resolves
  for itself (the fleet config checkout's `scripts/`), **never** the
  path the `.mcp.json` entry names — that file comes from whatever repo `$PWD`
  is in. The skill's `_scripts/` render carries the shim (check #64's
  roster), so a device with no checkout resolves that copy once the runner
  bundle carries the render — until then, and wherever neither a checkout nor
  the render is in reach, it reads `STDIO_SHIM_PARSER_ABSENT`. The cascade's L1 rung opens
  the same door the same way. Plan
  `2026-10-01-coord-revive-call-cannot-ride-a-stdio-shim-mcp-json`.
- **They NEVER mint.** `POST /coord-mcp/provision-session` re-provisions this
  workdir+terminal's key and evicts the live peer's binding — the failure class
  Phase 1a of that plan exists to end. The cascade's own mint (L4 source 3) is
  bounded to run only after L1 and L2 have *probed* this workdir's key dead; a
  verb that runs on every call has no such bound, so it has no mint at all.
- **They execute whatever the nonce is allowed — writes included.** `call` is
  not a read: a `coord_memory_record` or `coord_work_unit_upsert` over it is a
  real write, and the lost-write doctrine above is yours — verify by read.
- **Output and exit codes.** The JSON-RPC `result` on stdout (pipe to `jq`); a
  one-line `coord-revive: <verb> -> OK …` on stderr naming the file and header
  the nonce came from. `0` the tool answered; `3` the tool answered with a
  JSON-RPC **error** (printed verbatim on stderr — that is *its* answer, the
  door carried the call); `1` the door did not carry the call, with a typed
  reason: `NO_PROXY_CONFIG` (neither a proxy-shaped nonce nor a stdio shim
  entry naming `--credential` on the walk up — a statement about this
  filesystem), the four `STDIO_*` verdicts above, `COORD_MCP_PROXY_UNAUTHORIZED` (below),
  `CONNECT_REFUSED` / `TIMEOUT` / the classifier's other verdicts; `4` usage
  (arguments must be ONE JSON **object**, parsed and refused locally before any
  request is sent); `6` **`CARRIED_ANSWER_UNREAD`** — the request was sent and
  the door answered, but this box could not store the answer or its status
  (curl exit 23, or a lost `-w` status write: a full or nearly full `TMPDIR`).
  The call **may have been applied**: read the state it would have written
  before re-issuing, never blindly re-send a non-idempotent write. `7` nothing
  left this box because of a LOCAL fault — `NOT_STARTED_LOCAL_RESOURCE` (the
  verb could not stage its own request, status, error or shim-output file, or
  a write's tenant pre-flight failed on this box),
  `AUTH_HEADER_STAGING_FAILED` on the proxy path (its header file; on the stdio
  path that verdict is the shim's own exit 4 above and falls back to a proxy
  entry when one exists, else exits `1`), or `CONFIG_UNREADABLE` (the
  NEAREST `.mcp.json` is present but this run could not read it — not
  readable, or a scratch-file write failed while reading its entry; the walk
  stops there instead of answering for a further config). Re-issuing after a
  `7` is safe. A `METHOD_NOT_ALLOWED` verdict prints `cause=<token>
  status=<http> remedy=…`: `cause` is one `[a-z_]` token or `invalid` (body
  text never shapes the line), and `status` lets a caller require the runner's
  own `403`. Plan
  `2026-11-08-coord-revive-call-misreports-carried-requests-and-copies-body-text-into-its-verdict`;
  suite `call-verdict-honesty-test.sh`. `8` nothing was sent **by decision** —
  the tenant guard's `TENANT_MISMATCH` / `TENANT_UNKNOWN` / `TENANT_INVALID`
  (above). For `TENANT_MISMATCH` and `TENANT_UNKNOWN` the door ANSWERED the
  identity read (so it is live), and the tenant it named differs from the
  expected one, or no tenant could be settled for a write or for a call under
  a named tenant. `TENANT_INVALID` is the one exception: the named
  `$QONTINUI_TENANT_ID` is not a uuid, refused before any door was resolved,
  so it says nothing about any door. Never a local fault (`7`) and
  never a dead door: a door that did not carry the identity read gets its own
  verdict and exit (`1`, or `7`), with the call unsent. Suite
  `call-tenant-guard-test.sh`.
- **An interrupted verb still answers — `INTERRUPTED`, exits `143` / `130` /
  `129`.** A TERM, INT or HUP that lands before the verdict (a caller's
  `timeout`, a Ctrl-C, a closed terminal) prints ONE line on stderr instead of
  nothing: `coord-revive: <call|tools|observe|cascade> -> INTERRUPTED
  (SIG<name> after <n>ms, phase=<phase>[, door resolution <n>ms, in flight
  <n>ms]; <sent clause>)`, and the script exits `128+n` (`143` TERM, `130` INT,
  `129` HUP; a caller's `timeout` itself still reports `124`). The phase says
  how far it got and the clause says what that means for a write:
  `startup` / `door_resolution` — *nothing was sent*; `rpc` — the request was in
  flight, so its delivery is **UNKNOWN**. The line names when this client would
  have stopped waiting (`-m $COORD_REVIVE_CALL_TIMEOUT` after it started), but a
  server that already received the request may still apply it after that, so
  for a WRITE read back before any re-issue, read again later if the first read
  misses, and prefer an idempotent re-issue; `reading_result` — rendered from
  what the POST returned (*reached no handler* for `0:401` / curl `6` / `7`,
  *the door answered* for any other `0:<code>`, the `rpc` UNKNOWN clause for
  anything else, e.g. curl `28`). The in-flight curl is sent the same TERM, so
  the CLIENT stops at once; that bounds nothing on the server side. An
  interrupted `observe` whose arguments were already validated is **counted** —
  one `interrupted_<phase>` line in
  `~/.qontinui/logs/coord-rung-unreported.jsonl` — and says so; one the door had
  already answered 2xx is not counted (it was received), and one whose log
  directory does not exist says `LOST` (the handler creates nothing). The **cascade**
  (no verb, or `--floor-claim`) opens every run with `coord-revive: cascade
  started (budget <n>s)` on stderr; interrupted before a verdict
  (`startup` / `probing`) it prints `VERDICT: INTERRUPTED (... doors probed:
  <list>; doors not probed: <rest>; in flight: <rung>)` on **stdout** — UNKNOWN,
  never `DEAD`; interrupted after one (`verdict`, or `drain` while the closeout
  spool is replayed — those rows' delivery is UNKNOWN, re-run
  `scripts/drain-closeout-spool.sh`) it prints the stderr line alone, saying the
  VERDICT above stands, so stdout never carries two verdicts. Between deciding
  a verdict and printing it the phase is `verdict_pending`: the stderr line
  alone again, saying a VERDICT may or may not be above, that one, if
  printed, stands, and that no second verdict follows. An unrecognised first argument
  runs as mode `usage` (`coord-revive: usage -> INTERRUPTED (...,
  phase=startup; nothing was sent)`), so even a mistyped verb answers when it
  is interrupted. A kill no handler
  can see (SIGKILL, Windows `TerminateProcess`, a harness background limit)
  still prints nothing: name `$COORD_REVIVE_TIMING_FILE` and read its last
  `phase <name> <epoch ms>` line for a post-mortem (its lines are token-keyed —
  `rpc_send_ms <ms>` per POST, `phase <name> <ms>` per phase — so select by
  token, never by position). A `call` or `tools` run killed that way also
  skips its cleanup, leaving its private temp dir behind with the staged nonce
  in it (in `vhdr`, or only in `vdoorhdr` when the kill landed while a
  stdio-shim door was being read). A later run of any mode removes such a dir
  silently once no file in it has changed for a day. `cr_reap_stale_staging` in
  the script states every condition, the per-run time budget
  (`COORD_REVIVE_REAP_BUDGET_MS`, default 500), why a killed cascade's or
  `observe`'s leftover is not matched, and where the sweep reaps nothing
  (BSD/macOS `mktemp` names) or its owner test probably bounds nothing
  (Git for Windows' `noacl` mount; unmeasured).
- **A 401 names its recovery, per caller.** The binding was superseded or
  never registered while the transport stayed healthy. A hand-rolled caller
  re-reads `.mcp.json` — the verb just did, so the key on disk is stale too:
  run the cascade (`coord-revive.sh` with no verb) for a sibling key or a
  bearer. The native MCP client **cannot** re-read the file (served policy
  `coordination` `mcp-reconnect-is-not-agent-invocable`), so for it the
  recovery is a **new session** — **never** a runner restart.
- `COORD_REVIVE_CALL_TIMEOUT` (default 60s) bounds one call's REQUEST; a tool
  can be legitimately slow, and this is not a probe. It does **not** bound door
  resolution (finding the `.mcp.json`, reading it, the shim's `--print-door`),
  which on a starved box can take longer than the request itself. So:
  - **An outer `timeout N` must EXCEED the budget plus door resolution.** With N
    at or below the budget the verb's own typed `TIMEOUT` can never print first
    and you get `INTERRUPTED` instead (a command-trap row warns on that
    spelling). Set both when you need a bound: `COORD_REVIVE_CALL_TIMEOUT=<M>
    timeout -k 5 <N> bash coord-revive.sh call ...` with N comfortably above M.
  - **Never pipe a verb through `head`** when its exit status matters: the
    pipeline's status is head's, so a timeout's `124` reads `0` — read
    `PIPESTATUS`.
  - **On Windows a slow verb is first a BOX symptom.** Measure the box before
    the door: `python3 scripts/kernel-object-gauges.py` and `Measure-Command {
    cmd /c exit }` (`knowledge-base/qontinui-specific/machine-resources.md` §8 —
    the kernel Token leak makes every process creation cost about a second).

The PowerShell twin is `scripts/coord-read.ps1 call` / `tools`, over the same
own-config rule (`Get-CoordOwnProxyConfig`), for pi, Codex and CI.

### Every call DECLARES its transport rung — and `observe` counts a mirror read

The fleet's first-rung metric cannot tell the rungs apart by watching them, so
each call says which one carried it (plan
`2026-09-20-first-rung-coord-reachability-is-unmeasured-then-unfixed`). The
header names and values are qontinui-runner `coord_transport_rung.rs`'s closed
vocabulary, pinned by the config repo's lint check #89:

- **`call` / `tools` always send `x-qontinui-transport: loopback_proxy`** and
  `x-qontinui-reporter: coord-revive` — they ride only this session's own
  nonce, so the rung is fixed by construction.
- **Every cascade probe sends `x-qontinui-reporter-step: probe`**, with the rung
  the door IS (`loopback_proxy` for a loopback URL, `remote_mcp` for coord's
  `/mcp`). A probe is not a coord read, and coord's fold excludes it once
  that plan's Phase 3 coord half lands (the `reporter_step IS DISTINCT FROM
  'probe'` filter). The filter is read-time, so once deployed it excludes
  every probe row, older ones included; the change that added this tagging is
  merge-ordered after it.
- **A LIVE `VERDICT:` is followed by a `DECLARE:` line** — the headers a
  verified re-issue over that door carries: its rung (`loopback_proxy` for
  L1/L2 and the L4 nonce mint, `remote_mcp` for the L3/L4 bearers on `/mcp`,
  `bootstrap_credential` for L5), and `x-qontinui-transport-attempted` naming
  the rungs this run was refused by, in order. A bearer spent on the
  hand-written `${COORD_HTTP_URL}/coord/...` REST routes instead of `/mcp`
  declares `http_agent_door`: the door actually used decides. Not printed for
  the web host (not a coord door) or under `--floor-claim`.
- **`coord-revive.sh observe <steering_cache|file_mirror> <reporter>`** records
  that a read was served from a local mirror, which reaches no server and so is
  otherwise uncountable: one side-effect-free `tools/list` over this session's
  own nonce declaring the mirror rung (exit `0`), or — when that door does not
  carry it — one JSON line in `~/.qontinui/logs/coord-rung-unreported.jsonl`
  (exit `2`; `$QONTINUI_RUNG_UNREPORTED_LOG` overrides). Both arguments are
  checked against closed lists before anything is sent (exit `4`). `/policy`
  Steps 4c and 5 call it; `coord-read.ps1`'s steering-cache fallback calls the
  PowerShell twin, `Send-CoordMirrorRungObservation`.

### The floor claim — `--floor-claim`, and why a session never writes "unavailable" itself

`bash coord-revive.sh --floor-claim` runs the SAME cascade and changes only what
stdout carries at the end: one pasteable block headed by a machine-shaped line,

```
FLOOR-CLAIM: verdict=<LIVE|FLOOR|UNKNOWN> probed_at=<ISO8601Z> runner_build=<buildId|UNKNOWN — unrecorded> load=<1m>/<nproc> build_procs=<n> health_ms=<n|timeout|UNKNOWN> doors=<n> live=<n>[ reason=…][ envelope=UNKNOWN(key not confirmed)]
  <one line per door: <rung> <host+prefix or name> -> <verdict token>>
```

Plan `2026-09-03-capability-floor-claims-carry-their-probe` (dossier
`stale-capability-floor`). The sentence a session writes — "coord was
unavailable this session" — carries no probe, no time and no load context, so
nothing downstream can tell a fresh measurement from a stale one, or a real
floor from one the session's own `cargo` builds manufactured (occurrence 9:
`/health` timed out behind the session's builds, "the write doors are dead"
went to the operator in writing, and every door answered 30 minutes later).
So the session stops authoring the sentence: this script emits it, stamped,
and check #60 (`scripts/lint-capability-floor-stamp.py`) refuses the unstamped
form in every durable text it reaches. The line prints on EVERY run, with or
without the flag; the flag suppresses the surrounding prose so the block pastes
on its own.

- **`verdict=LIVE`** — a door answered (`live=1`); the `VERDICT: LIVE …` line
  still prints above it. Phase 2's control read can qualify it to `live=0
  envelope=UNKNOWN(key not confirmed)` when a 2xx parsed to zero rows under
  every known list key — that is not "present but empty", it is an unconfirmed
  key.
- **`verdict=FLOOR`**, exit 1 — every door dead **and** the box was not under
  heavy local load: `load/nproc <= $COORD_REVIVE_LOAD_RATIO` (default `1.0`),
  same-user `rustc|cargo|cc1|cc1plus|ld|lld` processes `<=
  $COORD_REVIVE_BUILD_PROCS` (default `0`; counted with `pgrep`, or on Git
  Bash — which ships none — box-wide with `tasklist`, so a Windows box can
  reach `FLOOR` at all), and `/health` not slower than
  `$COORD_REVIVE_HEALTH_SLOW_MS` (default `5000`) nor timed out. This is the
  ONLY verdict that licenses the word "unavailable".
- **`verdict=UNKNOWN reason=sampled-under-own-load (…)`**, **exit 5** — every
  door dead, but the sample was taken under this box's own load; re-run after
  the builds finish. A load or process count that could not be READ is
  `UNKNOWN` and blocks `FLOOR` the same way (`reason=load-unreadable`, served
  policy `verification-and-evidence` `silent-empty-is-unknown`). A peer's build
  blocks your `FLOOR` too — the correct direction of error. `BUDGET_EXCEEDED`
  renders `UNKNOWN reason=budget-exceeded` and keeps exit 1.
- **`runner_build=`** and **`health_ms=`** come from the SAME `/health` read
  the headless arm keys on (`scripts/coord-provision-nonce.sh frontend-state`,
  which prints `buildId=` and `healthMs=` beside `frontendReady=`), so the
  claim is bound to a read that ran; when it did not, the literal
  `UNKNOWN — unrecorded` (the arm check #44 already accepts), never an id.

Exit codes are otherwise unchanged: `0` LIVE, `1` DEAD/FLOOR/BUDGET_EXCEEDED,
`3`/`4` the verbs, `127` local fault. No consumer maps the cascade's exit status
(measured 2026-09-11: every scripted caller uses the `call`/`tools` verbs). The
line's grammar is `FLOOR_CLAIM_LINE_RE` in the script — exported so
`floor-claim-test.sh` parses a real run back with it and #60 copies the same
one.

### The session's tenant — what both mints send, and the two refusals it answers

Plan `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential`. What a
door does depends on the BUILD that answers, so every behaviour below is scoped
to one: a runner build carrying qontinui-runner PR #1558 (P1, which also serves
the census `tenancy` block), a runner build carrying the runner P2/P3 change (plan `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential`), and a coord
carrying P5a. The script does not assume any of them: it sends the tenant, and
then checks what came back. On a device bound to more than one tenant, a build
carrying these changes can no longer be asked for "a" credential without saying
whose:

- **The runner's nonce mint (L4 source 3).** On a runner build carrying the P2/P3
  change, `POST /coord-mcp/provision-session` takes an optional `tenant` (the runner's field name; a
  build from qontinui-runner `6b2346280` on also takes `tenant_id` and refuses any other key, an
  older one ignores unknown keys) and pins the minted nonce to it; the script passes it through
  `coord-provision-nonce.sh --tenant` when that helper's `--capabilities` line
  lists `tenant`. A runner build without that change **ignores** the field and mints for the machine's tenant with a plain `200`,
  so a nonce minted for a known tenant is never called LIVE on the mint's word:
  after the door probe, `coord_query_identity` is called over the nonce and its
  top-level `tenant_id` (the tenant whose credential the proxy forwarded) must
  name the tenant asked for. A mismatch is `NONCE_MINT_WRONG_TENANT`; an answer
  that names no tenant is `NONCE_MINT_UNVERIFIED_TENANT`; neither is LIVE, and the
  cascade moves on. P2's refusals are typed: `403 COORD_MCP_PROVISION_TENANT_NOT_PAIRED` →
  `NONCE_MINT_TENANT_NOT_PAIRED`, `403 COORD_MCP_PROVISION_TENANT_WORKDIR_DECLARES_OTHER`
  → `NONCE_MINT_TENANT_WORKDIR_DECLARES_OTHER`, `503
  COORD_MCP_PROVISION_CREDENTIAL_STORE_UNREADABLE` → `NONCE_MINT_TENANT_UNKNOWN`
  (a non-UUID tenant is none of these: the runner rejects the body as
  `400 …INVALID_BODY`, an ordinary `MINT_REFUSED`) — none of them is `MINT_REFUSED`, which stays the
  opt-in/handshake verdict. With no tenant known the body is `{cwd}`; the acting
  tenant is still read back, so the LIVE names it (`TENANT:` line) or says it is
  UNKNOWN.
- **The runner door.** On a runner build carrying the P2/P3 change,
  `get_coord_device_token` takes an optional tenant —
  `{"args": {"tenantId": "<uuid>"}}` over `/ui-bridge/invoke` (`tenant_id` is
  accepted as an alias inside `args`), `tenantId` over Tauri IPC. **The envelope
  is load-bearing:** the invoke route's request body (`InvokeRequestBody`) has ONE
  field, `args`, defaulted to `{}`, and silently drops every top-level key — so
  `{"tenantId": "<uuid>"}` at the top level is a TENANT-LESS call (a second `409
  tenant_required` on a multi-slot runner, the default slot on a one-slot one;
  a runner carrying that plan's Phase 7 refuses it instead, with `400
  get_coord_device_token:tenant_misplaced` naming the envelope).
  This script sent exactly that until plan
  `2026-10-05-fleet-scripts-act-for-an-unnamed-tenant-on-a-multi-bound-device`
  Phase 3, and its test stub read the top-level key, so the suite was green
  against the defect; `tenant-arg-test.sh` now models the real contract and a
  mutant restoring the top-level body reddens it. **With a tenant** it answers THAT tenant's
  device JWT — its own slot, or the default slot only when that tenant is the
  default binding — and `null` for a tenant this runner is not paired for; it
  never substitutes another tenant's token. **Without one**, a runner holding
  credentials for more than one tenant **refuses**: HTTP `409`,
  `get_coord_device_token:tenant_required` (runner kill switch
  `QONTINUI_DEVICE_TOKEN_DOOR_DEFAULT_SLOT=1` restores the default-slot answer).
  A single-tenant runner answers the default slot exactly as before.
  `get_access_token_for_websocket` is unchanged and takes no tenant. A build
  without the change ignores the argument and answers its default slot; the
  script catches that by the token's own claim (below). A named tenant answered
  `null` is `RUNNER_MINT_TENANT_NOT_PAIRED`, never `RUNNER_SIGNED_OUT` — and an
  EXPIRED credential is no longer that `null`: a build carrying plan
  `2026-10-09-runner-credential-expires-when-coord-is-down-across-its-only-refresh-window`
  answers HTTP `401` `DEVICE_TOKEN_EXPIRED: …` on both names and on the tenant
  arm, which the script reports as `RUNNER_MINT_EXPIRED` (an older build's
  expired-JWT success is decoded and reported the same way). On a
  tenant-less call both names read the legacy `access_token` slot. A source read
  of that slot's writers (2026-09-17: `pair::persist_pairing`, `pair::reconcile`,
  the device-JWT refresher's pair / self-refresh / machine-key paths) finds only
  coord-minted device JWTs for the **default binding** there — not a Cognito
  token, which is what this file used to call it. The runner's own doc comment
  says "Cognito" in any build that lacks the P2/P3 change's doc fix.
- **The coord door.** On a coord carrying P5a, `POST /agents/credential` accepts
  an optional `tenant_id` validated against the device's bindings: an unbound one
  is **`400 tenant_not_bound`** (`BOOTSTRAP_TENANT_NOT_BOUND` — a stale
  `$QONTINUI_TENANT_ID` is the usual cause). In coord's `live` mode
  (`COORD_ALLOCATE_TENANT_RESOLUTION_MODE`) a device bound to several tenants
  that sends none gets **`422 tenant_ambiguous`** instead of a token for the
  legacy pointer's tenant. A coord without P5a ignores the field and mints for
  the legacy pointer, so the minted token's `tenant_id` claim is checked before
  anything is called LIVE: a different tenant is `BOOTSTRAP_WRONG_TENANT`, no
  claim is `BOOTSTRAP_UNVERIFIED_TENANT`.

**How the script resolves the tenant** — ONCE per run, lazily, for every mint
and for L5, and never overwritten afterwards:

1. `$QONTINUI_TENANT_ID`, when it is a uuid (a malformed value is noted and not sent);
2. the session census of the runner that SPAWNED this session,
   `GET http://127.0.0.1:<port>/control/sessions/info` — `$QONTINUI_RUNNER_URL`
   if set, else the port the spawning runner exported as
   `$QONTINUI_RUNNER_API_PORT`, else 9876 — and ONLY that runner's census: the
   entry whose `identity.terminalId` is
   `$QONTINUI_TERMINAL_ID` — `tenancy.row.tenantId`, else
   `tenancy.credential.tenantId` when `tenancy.credential.status` is `resolved`;
3. otherwise **no tenant is sent**, and the reason is kept for the verdict
   (`$QONTINUI_TERMINAL_ID is unset`, `terminal_not_listed`,
   `tenancy_block_absent` — a runner build without PR #1558, never read as
   agreement — `tenant_unstated:…`, `census_unavailable:<reason>`, or a census
   that did not answer).

A door that later answers from a DIFFERENT runner (one a sibling `.mcp.json`
names) does not re-read the census there: that runner does not list this
terminal, and re-reading it once turned a known tenant into "none", skipped every
tenant check, and reported another tenant's credential LIVE. Both runner mints
try the spawning runner's origin FIRST (`coord-provision-nonce.sh` tries the
origins it is handed ahead of an ambient `$QONTINUI_RUNNER_URL` or
`$QONTINUI_RUNNER_PORT`), so a sibling is reached only when the
spawning runner cannot mint — and its answer is still checked against the tenant
resolved here. Each mint records the tenant it actually SENT, and its
`TENANT:` / `PARTIAL:` line says so.

**Decided, not overlooked: no fallback to the census row's older
`identity.tenantId`.** On a runner build without the `tenancy` block that field is
the coord row stamp, which for a tenant-less spawn is the default the registry
chose, not a tenant the session named. Sending it would turn that build's working
default-slot answer into a `WRONG_TENANT` refusal and buy nothing.

**Every LIVE from a bearer door names the tenant it acts for, by slug AND id**
(the L1/L2 proxy doors are unchanged). L3's acting bearer and L6's web-host
token are named from the token's own `tenant_id` claim alone — neither is spent
on a coord identity read — so their slug reads `slug UNKNOWN` unless an earlier
read in the run named it; they print the same `TENANT:` and `TENANT DIFFERS`
lines. The nonce
mint prints a `TENANT:` line with the acting tenant `coord_query_identity`
reported (or UNKNOWN and why). The bearer doors — the static `$COORD_DEVICE_JWT`
and `~/.qontinui/coord-device-jwt`, the invoke mint, and L5 — ask
`coord_query_identity` over the bearer itself (read-only) and print
`TENANT: acting tenant <slug> (<uuid>) (<basis>); expected <slug> (<uuid>) from <source>; <what was sent>`,
the slugs coming from that answer's `tenant_slug` and `device_tenant_bindings`;
when the identity read fails the token's own claim is used and the slug reads
`slug UNKNOWN`, never a guess. The invoke mint also keeps its
`PARTIAL: tenant established:` line, now with the slug. When the acting tenant is
not the session's expected one (resolved as below), the next line is

    TENANT DIFFERS from expected <slug> (<uuid>): this door acts as <slug> (<uuid>), …

which is how a STATIC token for another tenant — which no mint check reaches —
becomes visible: every tenant-scoped read or write over that door answers about
the tenant it names, not the session's.

Omitting it is exactly today's call, so a single-tenant device, an older runner
and an older coord all keep working. **A runner that ignores the argument is
caught, not trusted:** when a tenant was asked for, the minted token's own
`tenant_id` claim must name it, or the rung fails `RUNNER_MINT_WRONG_TENANT`
without ever sending the token — a pre-P3 build answers its default slot, which
would otherwise probe LIVE for the wrong tenant. The refusals are typed (see the
verdict table): `NONCE_MINT_WRONG_TENANT`, `NONCE_MINT_UNVERIFIED_TENANT`,
`NONCE_MINT_TENANT_NOT_PAIRED`, `NONCE_MINT_TENANT_WORKDIR_DECLARES_OTHER`,
`NONCE_MINT_TENANT_UNKNOWN`, `RUNNER_MINT_TENANT_REQUIRED`,
`RUNNER_MINT_TENANT_INVALID`, `RUNNER_MINT_TENANT_NOT_PAIRED`,
`RUNNER_MINT_WRONG_TENANT`, `BOOTSTRAP_TENANT_AMBIGUOUS`,
`BOOTSTRAP_TENANT_NOT_BOUND`, `BOOTSTRAP_WRONG_TENANT`,
`BOOTSTRAP_UNVERIFIED_TENANT`. None of them is a
sign-in problem, and a `tenant_required` refusal never falls through to the
default-slot `get_access_token_for_websocket` door. Both runner mints and L5 are pinned by
`tenant-arg-test.sh` beside this file.

### L5 — the bootstrap credential: WIRED, PROBED, and LIVE

> ✅ **L5 works. Measured against production coord 2026-09-04 from
> `merytshost`: the anonymous `POST /agents/credential` answered **`200`**.**
> Body `{token, token_exp, token_jti}`; the token an EdDSA JWT claiming
> `iss=qontinui-coord`, `sub=device:<device_id>`, `sub_type=agent`, a resolved
> `tenant_id`, **no `agent_id` claim**, **all scopes empty/false**, TTL 14400s
> (~4h). The control read `GET /coord/agent-findings?limit=1` answered `200`
> over it (`401` with no bearer), so `coord-revive.sh` reports
> **`L5: bootstrap-credential -> LIVE`**.
>
> ⚠️ **Until 2026-09-04 this section, the skill description, the script's own
> comments and three other documents all said the route was NOT DEPLOYED and
> that L5 "always" answers `BOOTSTRAP_ROUTE_ABSENT`.** That was measured wrong
> — and it had *already* been corrected a day earlier in
> `.claude/commands/manual-test-coord.md` (measured twice 2026-09-03, coord
> finding `d315ad53-4d8a-4d22-851d-4e21641792a4`, naming
> `narrow_for_anonymous_mint` in `jwt.rs` for the empty scopes), which was the
> only copy telling the truth. It is the same defect class as a stale citation:
> a rung documented as permanently shut is a rung nobody tries. On the day it was corrected here, a
> full cascade run to exhaustion on this box had L5 as the **only** live door —
> the static `~/.qontinui/coord-device-jwt` `401`, the UI-Bridge invoke mint
> `400` (not on the build's allowlist), the WebView eval mint `400` (CSP
> `unsafe-eval`). The file was telling a stranded session not to bother.
>
> Re-measure before trusting either direction. `BOOTSTRAP_ROUTE_ABSENT` is
> still a wired arm below, because another deployment or a rollback can answer
> `404`/`405` — but on this tenant reaching it is a **regression**, not the
> norm.

**L1–L4 are only nominally four deep.** L1 and L2 *are* the runner (it serves the
loopback proxy); L4 sources 3 and 4 are credentials the runner mints; L3 needs
`$COORD_AGENT_JWT`, which this skill's own L3 text says is unset on this fleet.
So one wedged runner takes the whole cascade down at once, and the two static
device-JWT sources — the only survivors — hold a **~4h** token, i.e. they are
expired more often than not. Measured 2026-08-28 during an `/unattended` closeout
on a box whose runner had wedged: MCP tools absent, the loopback proxy HTTP 000
on all 5 `.mcp.json` candidates, `https://coord.qontinui.io` + device JWT
`401 invalid token` with the runner mint timing out at 60s / 0 bytes, and the
policy mirrors answering **read-only**. The session had to report its own work as
DROPPED. (Plan
`2026-08-28-closeout-has-no-durable-store-when-the-runner-is-offline`.)

**L5 is the rung whose only input is a file on disk.** Resolve a `device_id` —
env `QONTINUI_MACHINE_ID` first, else `~/.qontinui/machine.json` `"device_id"`,
falling back to the legacy `"machine_id"` spelling — and POST it **anonymously**
(no `Authorization` header of any kind) to
`$COORD_HTTP_URL/agents/credential`, the dedicated credential-only route.
`$COORD_HTTP_URL` defaults to `https://coord.qontinui.io`.
`COORD_REVIVE_NO_BOOTSTRAP=1` turns L5 off entirely.

**That route answers `200` here.** Measured against production coord
2026-09-04: `POST /agents/credential` with `{"device_id": "<uuid>"}` and no
`Authorization` header of any kind returns **`200`** and a usable bearer (claim
shape above). The 2026-09-02 reading of **`405` with an empty body** that this
section used to assert is superseded — whatever it measured, the door is open
today.

**The `404`/`405` arm is kept, and "absent" is still spelled `405` when it
happens.** `POST /agents/definitely-not-a-route` returns an identical empty
`405` (re-confirmed 2026-09-04), so an unregistered POST anywhere under
`/agents/` gets 405 rather than 404 on this router. Reading that as a refusal
would be a confidently wrong verdict about the *device* for a fact about the
*router*, so both codes still classify as `BOOTSTRAP_ROUTE_ABSENT` — but on
this tenant that arm now means a regression, a rollback or a different
deployment, and should be reported as one. (`GET /agents/credential` answered
`403 tenant_not_resolved` on 2026-09-02 and `405` on 2026-09-04; either is a
router artefact and not a device verdict — this rung only ever POSTs.)

**`coord-revive.sh` probes that route and NOTHING else.** In particular it does
not substitute `POST $COORD_HTTP_URL/agents/allocate`, which mints the same class
of token today. Three shipped documents forbid carrying a coord rung on that door
(`/gate` and `/policy` both carry it on their **generic remote MCP** rung, and
`knowledge-base/qontinui-specific/coord-gates-and-access.md` restates it), and
whether it may
ever be used this way is **UNKNOWN — neither gated nor cleared**. It was escalated
as coord gate **`ece99898-30c6-4f8c-be8e-1de5f09abebc`** (`operator_approval`,
`gate_class: security-surface`), which reads **`withdrawn`** — re-verify with
`coord_gate_inspect` before citing it; its successor
`3c9b18ca-3300-4dbe-a2f4-1d6db5e5a6d5` is withdrawn too (read 2026-09-11:
*"DECIDED, not escalated: do NOT clamp"*) and names allocate's anonymity as the
residual for the narrower MintCaller route. UNKNOWN is not permission.

**So what IS the honest outcome when the cascade is exhausted?** With L5 live,
an exhausted cascade should now be rare — L5 answering `LIVE` *is* the outcome
in the ordinary runner-wedged case, and the recovery is to spend that bearer on
the device-authed `${COORD_HTTP_URL}/coord/...` REST routes. When L5 too comes
back dead (`BOOTSTRAP_ROUTE_ABSENT`, `BOOTSTRAP_UNREACHABLE`,
`BOOTSTRAP_TOKEN_UNVERIFIED`, no device_id), the answer is a `DEAD` verdict
**plus a durably recorded blocker** — not a token from the forbidden door. And
the only form that verdict takes in a durable text is the `FLOOR-CLAIM:` block
`--floor-claim` prints (the section above): `verdict=FLOOR` with its probe
time, runner build, load and per-door table, pasted verbatim. A
`verdict=UNKNOWN` sampled under this box's own load (exit 5) is not an
exhausted cascade — it is a sample to retake after the builds finish.
Write the gate or finding SPEC verbatim so a peer with a working transport can
carry it, exactly as `_gate-registration`'s transport-floor rule already
requires, and **name the verdict L5 actually returned**. **That is a materially
different report from "coord is down."**

**Why the shape is right — and it DOES work.** (This heading read "even though
it does not work yet" until 2026-09-13; L5 has answered `200` from three boxes
since 2026-09-04.) The design question
this rung answers is whether a *credential-minting* route may be anonymous at
all. Shipped plan `2026-08-14-runner-unauthenticated-coord-writers` drove bare
coord writes 63 → 0 and left `crates/runner-repo-tests/tests/coord_auth_pin.rs` as the durable
guard — and it sanctioned exactly one carve-out shape,
coord's own anonymous device-pairing surfaces — `post_pair_start` / `post_pair_complete` / `post_pair_cli` (`crates/coord/src/routes_phase3.rs`), registered ungated at `/coord/devices/pair-start|pair-complete|pair-cli` in `crates/coord/src/routes.rs`, which are anonymous **because they mint the
credential, so requiring one is circular.** (That sentence cited
`pair.rs::pair_via_browser` until 2026-09-13; no such symbol exists in coord —
verify a route by name in `routes.rs` before citing it as precedent.) A credential-only route is that
shape, and the pin objects to an unauthenticated *write*, not to *using an issued
token*: everything L5 would do after a mint carries a bearer. The exposure that
remains open is a property of the **sibling** `/agents/allocate` route, not of
this shape — it is unauthenticated by deliberate, documented design and mints a
~4h agent JWT with a real `agent_id`. (Measured 2026-09-04, that token's
`merge_propose` is `false` and its `git_push` is scoped to the reserved branch
alone, plus agent NATS subjects — narrower than "carrying `merge_propose` and
`git_push`" implied, and still wider than the bootstrap token's all-empty
scopes.) Plan
`2026-08-31-coord-mcp-credential-selection-by-binding-provenance` Phase 8
surfaced that and refused to close it; the gate above is the escalation that
asks for the ruling. Full chain and citations:
`knowledge-base/qontinui-specific/coord-gates-and-access.md` → "The
`/agents/allocate` exposure, and why it stays prohibited".

**The credential is verified with a control read before L5 is called LIVE — and
that arm now runs for real.** (Measured 2026-09-04: mint `200`, control read
`200`, verdict `LIVE`.) A minted token that does not actually authenticate is a false green, and this whole rung
exists because a false green cost a closeout its output. The control read is
`GET $COORD_HTTP_URL/coord/agent-findings?limit=1`: `200` with a good bearer,
`401` without one (registered behind `require_jwt`, coord `routes.rs`
`agent_findings_authed`). It is cheap, it is read-only, and it proves the exact
property the rung asserts — that this bearer authenticates against coord *now*.
**A mint that answered `200` and a control read that did not is `BOOTSTRAP_TOKEN_UNVERIFIED`,
not LIVE.**

**Every fall-through TO L5 is counted, because the fleet cannot see this
frequency any other way.** Detection of the underlying wedge already exists — the
supervisor's `health_cache.rs` step 3e emits `RUNNER WEDGED: …` every ~5 min and
refuses to auto-restart by contract — so what is missing is not a detector but an
**aggregate**: nothing counts "closeouts that could not write". Reaching L5 means
the ordinary doors already failed, so the counter must not depend on one of them.
It is therefore the **local** breadcrumb the guard component already ships,
`scripts/lib/guard-decision-log.sh` → `guard_decide`, whose records land in
`~/.qontinui/logs/guard-decisions.log` (`$QONTINUI_GUARD_DECISION_LOG` /
`$QONTINUI_LOG_DIR` override) and whose `tag` field is documented there as *"the
field you grep and count"*. It spawns nothing, it never fails, and
`rotate_log_if_large` in `scripts/session-id-stamp.sh` already bounds the file at
SessionStart. **The count is the point whatever the rung ends in** —
`l5-reached` fires on entry, before any probe, so a
rising rate measures how often a session is driven this far regardless of what
the last rung can do about it. That rate is precisely the signal the plan asks
for. Two records per run:

| Record | When | What it counts |
|---|---|---|
| `coord-revive  warn  l5-reached` | L1–L4 all missed and L5 is about to run | **the rate this rung is needed** — a rising count is itself the signal that something upstream is wedging |
| `coord-revive  allow\|unknown  l5-<outcome>` | after L5 resolves | which arm it ended in (`l5-live`, `l5-route-absent`, `l5-device-rejected`, `l5-token-unverified`, `l5-no-device-id`, `l5-unreachable`) |

Count them with `cut -f5 ~/.qontinui/logs/guard-decisions.log | grep -c '^l5-reached$'`.
A missing log is **UNKNOWN, not zero** — the same reading `guard-shadow-report.sh`
prints for its own absent log.

**Worktree-safe:** the workspace root L2 sweeps is derived from
`git rev-parse --git-common-dir`, so running from a linked git worktree
(`agent-worktrees/<uuid>/…`, `.claude/worktrees/…` — the fleet default under
`QONTINUI_AGENT_WORKTREE_MODE=1`) still resolves to the real workspace root
rather than the worktree container. Set `$QONTINUI_ROOT` to override; from a
non-git cwd the script says so on stderr and assumes `$PWD`.

Every failed probe prints a **typed verdict** (the local substitute for the
client's mask):

| Verdict | Meaning | Next move |
|---|---|---|
| `COORD_MCP_PROXY_UNAUTHORIZED` | Stale/evicted/superseded proxy key (HTTP 401). **Read the rotation log before you name a cause** — see "Diagnosing a 401: read the rotation log FIRST" | Use the door the cascade finds; the file that 401'd is stale. Do NOT re-provision on this alone |
| `RUNNER_CREDENTIAL_<POSTURE>` | **The other 401, and the opposite fault.** `EXPIRED` / `ABSENT` / `UNREFRESHABLE` / `DARK`: the runner answered the call **itself** instead of forwarding it, because its OWN coord device JWT cannot answer — body `{"code":"runner_credential_<posture>","since","remedy"}`, read BEFORE the nonce arm. **Your nonce is FINE**, and so is the `.mcp.json` the runner wrote beside this fault: a valid config plus a dead credential is precisely the combination this verdict exists to name | **The nonce is fine; the runner's credential is `<posture>`; the L4/L5 doors will work and a re-provision will NOT.** Re-issue over L4 (`$COORD_DEVICE_JWT`, `~/.qontinui/coord-device-jwt`, the runner mint) or L5 (the bootstrap credential) — they carry their own credentials and never traverse this forwarder. Do **not** rotate the key, do **not** re-provision (a fresh nonce for a credential that stays dead, and it evicts this workdir's live slot), do **not** start a new session (every session on the box shares the refusing runner), and do **not** restart it (served policy `production-and-cost` `runner-lifecycle`) |
| `CREDENTIAL_REFRESHING` | Proxy up, deliberately withholding while its device JWT refreshes (HTTP 503) | Retry-safe — the script itself re-probes once; transient |
| `CONNECT_REFUSED` | Dead port, no listener | Runner gone/moved; a sibling config or L3 must carry it |
| `TIMEOUT` | **Nothing reached this box** inside the curl budget the verdict names — `the connect bound (Ns)` (the connect phase — TCP or TLS handshake — did not complete), `the total bound (Ns)` (connected, no complete response; or a total bound at or below the connect bound that expired during the connect phase), or both when curl did not say which. The budget is the one THAT call used: the probe budget on the cascade, `COORD_REVIVE_CALL_TIMEOUT` on `call` / `tools`. The request was abandoned client-side, so whether the proxy answered at all is UNKNOWN | Retry-safe; the script re-probes once. Often saturation. Do not hammer it, and do NOT restart the runner on this alone |
| `TIMEOUT_UPSTREAM` | The opposite half of the same word: the **proxy ANSWERED** (`408`/`504`) and reported that ITS upstream did not. The local door is provably alive; the hop behind it hung | Retry-safe (it shares the `TIMEOUT*` prefix deliberately, so it inherits the one re-probe). The local proxy is **not** the fault — do not touch the key or the runner |
| `PROXY_LIVE_UPSTREAM_DEAD` | HTTP `502` carrying one of the runner's typed upstream codes (`COORD_MCP_PROXY_UPSTREAM_UNREACHABLE` / `_READ_FAILED` / `_NON_JSON_ERROR`). **Proxy LIVE, coord `/mcp` hop DEAD** — the F2 class. Matched on the envelope's `code` field, never on its message text | Re-probed once; a second `502` is final and the door is **not** offered as working. Retryable-unknown: coord's side, not your key's. Move down the cascade, and re-run in a few minutes |
| `LIVE_APP_ERROR` | **A LIVE verdict, not a failure.** The end-to-end `tools/call` was carried and the TOOL answered `isError:true` | Re-issue over this door. See "`isError` is the TOOL's verdict" below — never read it as a dead door |
| `PROXY_LIVE_E2E_UNVERIFIED` | **Also LIVE**, and honest about how far it was measured: `tools/list` answered and the end-to-end probe did not run (`$COORD_REVIVE_E2E=0`) | Usable, but read the ANSWER to your re-issued call rather than treating this as end-to-end proof. Unset `$COORD_REVIVE_E2E` to measure it |
| `SKIPPED_SHARED_UPSTREAM_REFRESHING` | **A skip, not a verdict about that door** — nothing probed it. A sibling on the same `host:port` already settled on `CREDENTIAL_REFRESHING` after its own retry, and they share one upstream process | Nothing to do: the fact is already established by the sibling. `$COORD_REVIVE_NO_UPSTREAM_SKIP=1` probes every sibling anyway |
| `SKIPPED_BUDGET_EXCEEDED` | **Also a skip** — the `$COORD_REVIVE_TOTAL_BUDGET` sweep budget ran out before this door was reached. UNKNOWN, never dead. L5 never reads this once the same sweep measured the runner's credential dead (`CREDENTIAL_REFRESHING` settled, or `RUNNER_CREDENTIAL_*`): it is probed past the budget instead | Raise the budget to finish the sweep, or probe the named door by hand |
| `NO_RUNNER` | L4 mint: nothing answered at that origin (connection refused, or no status at all) | Runner down, moved, or never started; set `$QONTINUI_RUNNER_URL` |
| `RUNNER_TIMEOUT` | L4 mint: the port **accepted** the connection but produced no response within `COORD_REVIVE_MINT_TIMEOUT` (60s) | Often **saturation**, not a dead runner — do NOT restart it on this alone (served policy `production-and-cost` `runner-lifecycle`). Re-run, or use another door |
| `RUNNER_EVAL_FAILED` | L4 mint (the door name says which of the two — `source=runner-invoke` or `source=runner-eval`): the runner **answered**, but not with a well-formed mint result — a non-2xx, a route-absent 404, or a `success:false` body. The verdict quotes the response's own error string **when the body carried one** | **Not** a sign-in problem. Read the quoted error. A 4xx means the route moved or something else answers on that port; a 5xx means the route is present and failed server-side |
| `RUNNER_EVAL_CSP_BLOCKED` | L4 mint, eval door only: the runner's WebView **Content-Security-Policy** refused to evaluate a string as JavaScript. The bundled app ships `script-src 'self'` with no `'unsafe-eval'` and the frontend evaluator uses `new Function`, so the refusal is independent of the expression, of the command, and of sign-in state — measured 2026-09-01 on build `58414a05`, where even `1+1` was refused | A **broken door on this build**, not a credential state and **not transient**. Do not retry, do not read it as a sign-in problem, and do **not** restart the runner over it (served policy `production-and-cost` `runner-lifecycle`). Use the eval-free invoke door, the in-process nonce mint, a static device JWT, or L5 |
| `RUNNER_EVAL_STATIC_GUARD` | L4 mint, eval door only: the runner's frontend **static blocklist** rejected the expression *before* evaluating it (`Expression rejected: contains prohibited pattern (…)`) | About what was **sent**, not about the runner's health or sign-in state. Send a plain expression — never one that wraps its own `eval(`/`new Function(`, which is rejected here before CSP is ever consulted |
| `INVOKE_MINT_ROUTE_ABSENT` (stderr line, not a final verdict) | L4 mint: the in-process invoke door answered the allowlist **400** (or 404) for that command name — this runner build does not carry that entry. Emitted once per command tried | The verb moves to the next command name, then falls back to the WebView eval mint on its own. An allowlist entry lives in the **binary**, so a runner start picks up only a build that has it; never restart a running runner over it |
| `RUNNER_TIER_TOO_LOW` | L4 mint: the runner is **Tier 0/1** (`Local` / `LocalProvider`), where the Qontinui account commands do not exist at all | Change the runner's tier (Settings → Account), or use another door. The runner is **not** signed out and signing in will not help |
| `RUNNER_TIER_UNKNOWN` | L4 mint: the runner could not resolve its own tier — a corrupt or unreadable `settings.json`. Its account state is unchanged | Repair `settings.json`. A sign-in CTA here is the exact mistake the runner's own `NO-DOWNGRADE (C4)` comment records |
| `NONCE_MINT_WRONG_TENANT` | L4 source 3: a nonce minted for a known tenant answers, and `coord_query_identity` over it names a DIFFERENT tenant — a runner build predating the provision-session `tenant` field minted for the machine's tenant | NOT used; the cascade moves on. Use a runner build carrying P2; never restart a running runner over it |
| `NONCE_MINT_UNVERIFIED_TENANT` | L4 source 3: the minted nonce answered, but its acting tenant could not be read back (the line names why) | Not reported LIVE — an unverified tenant on a multi-tenant device is exactly the silent wrong-tenant write. Another door, or re-run |
| `NONCE_MINT_TENANT_NOT_PAIRED` / `_WORKDIR_DECLARES_OTHER` / `_UNKNOWN` | L4 source 3: the runner refused the tenant sent — `403 …TENANT_NOT_PAIRED`, `403 …TENANT_WORKDIR_DECLARES_OTHER` (this directory's own `.mcp.json` declares a coord-mcp for another tenant), `503 …CREDENTIAL_STORE_UNREADABLE`. Nothing was minted | NOT_PAIRED: pair this device for that tenant, or name the tenant the session acts for. WORKDIR_DECLARES_OTHER: a workdir fault, not a pairing one — run from a directory whose `.mcp.json` is not for another tenant, or name the tenant it declares. UNKNOWN: the runner's credential store was unreadable — not "unpaired"; re-run and read the runner log |
| `RUNNER_MINT_TENANT_REQUIRED` | L4 mint: the runner holds credentials for **more than one tenant** and refused a tenant-less `get_coord_device_token` (`409 get_coord_device_token:tenant_required`); the line also says why no tenant was sent | NOT a sign-in problem. Set `$QONTINUI_TENANT_ID` to the tenant this session acts for, or run in a runner terminal whose session census names it. Never "fix" it by asking the default-slot websocket door — that is the wrong-tenant write the refusal exists to stop |
| `RUNNER_MINT_TENANT_NOT_PAIRED` | L4 mint: `get_coord_device_token` was asked for a named tenant and answered `null` — this runner holds no usable credential for THAT tenant (it may hold others) | NOT signed out. Pair this device for that tenant, or name the tenant the session actually acts for |
| `RUNNER_MINT_TENANT_INVALID` | L4 mint: the runner rejected the tenant sent as malformed (`get_coord_device_token:tenant_invalid`) | A LOCAL input fault — check `$QONTINUI_TENANT_ID` / the census value it names |
| `RUNNER_MINT_EXPIRED` | L4 mint: the runner answered with its typed **expired-credential** refusal — HTTP `401`, `success:false`, an error carrying the stable prefix `DEVICE_TOKEN_EXPIRED:` (on either command name, and on the named-tenant arm, where an expired-but-paired runner used to answer `null`). A runner build predating that answer returns the expired JWT as a success instead; the rung decodes its `exp` and reports the same verdict **without sending it** | **The runner's coord credential has expired — sign in to the runner.** It is still paired, so this is **never** "pair this device", and **never** a reason to retry the mint (both command names read the same credential). A terminal fall-through: the cascade moves on to the next rung (L5 needs no runner credential at all) |
| `RUNNER_MINT_WRONG_TENANT` | L4 mint: a tenant was asked for and the token that came back claims a different one (or none) — a runner build predating the `tenantId` argument answered its default slot | The token is NOT sent. Use L5, or a runner build carrying P3; never restart a running runner over it |
| `RUNNER_SIGNED_OUT` | L4 mint, on a tenant-less call: it answered and genuinely holds no token — a non-JWT-shaped value, its own `Not authenticated` error, or a 2xx `null` from `get_coord_device_token` asked for no tenant, which is that command's documented "this device is unpaired" result rather than a fault (a `null` for a NAMED tenant is `RUNNER_MINT_TENANT_NOT_PAIRED`) | Sign the runner in. The shape check fires before the token is ever sent, so this is never reported as coord rejecting you |
| `ENV_UNSET` / `FILE_ABSENT` | L4: that static credential source is simply not present — a statement of **absence**, not a fault | Nothing to do unless you meant to provide one; the cascade moves to the next source |
| `HOME_UNRESOLVED` | L4: neither `$HOME` nor `$USERPROFILE` is set, so source 2 has no path to read | A **local** environment fault; it says nothing about whether the credential exists |
| `DEVICE_JWT_ENV_MALFORMED` | L4: `$COORD_DEVICE_JWT` is set but is not JWT-shaped (3 dot-separated base64url parts) | Not sent — an unshaped bearer would draw a 401 this script would then blame on coord. Fix or unset the variable |
| `DEVICE_JWT_FILE_MALFORMED` | L4: `~/.qontinui/coord-device-jwt` is readable but its contents are not JWT-shaped — a whole JSON response left in the file fails here too, by design | Same treatment — not sent. Re-mint the file, or delete it |
| `DEVICE_JWT_UNAUTHORIZED` | L4: coord rejected a device JWT | Expired, or bound to another tenant. From a **static** source this is expected and **not terminal** — the cascade falls through to the next source |
| `BOOTSTRAP_NO_DEVICE_ID` | L5: no `device_id` resolvable — `$QONTINUI_MACHINE_ID` unset **and** `~/.qontinui/machine.json` absent or unreadable. A statement of **absence**, and a LOCAL one | Nothing about coord. Export `$QONTINUI_MACHINE_ID`, or pair this machine so the runner writes `machine.json`. Nothing is sent — an empty `device_id` would draw a 4xx this script would then blame on coord |
| `BOOTSTRAP_MACHINE_FILE_MALFORMED` | L5: `~/.qontinui/machine.json` is readable but carries neither a `device_id` nor the legacy `machine_id` (or is not JSON) | Also LOCAL, and kept apart from the row above on purpose: "the file is not there" and "the file is there and says nothing" have different fixes. Repair the file; nothing was sent |
| `BOOTSTRAP_TENANT_NOT_BOUND` | L5: `400 tenant_not_bound` — a coord carrying P5a refused the `tenant_id` sent because this device is not bound to it | A stale `$QONTINUI_TENANT_ID` is the usual cause: unset it, or set the tenant this device is paired for. The `device_id` is fine |
| `BOOTSTRAP_WRONG_TENANT` | L5: a tenant was asked for and the minted token's `tenant_id` claim names another — a coord without P5a minted for the legacy pointer | Not used, and no control read is made with it. The honest outcome is another door, or UNKNOWN |
| `BOOTSTRAP_UNVERIFIED_TENANT` | L5: a tenant was asked for and the minted token carries no readable `tenant_id` claim | Not used — which tenant it acts in is UNKNOWN |
| `BOOTSTRAP_TENANT_AMBIGUOUS` | L5: `422 tenant_ambiguous` — this device is bound to more than one tenant and no `tenant_id` was sent, so coord (in `live` resolution mode) will not mint for a guessed tenant | Name the tenant: set `$QONTINUI_TENANT_ID`, or run in a runner terminal whose session census names it. The `device_id` is fine; nothing about coord is broken |
| `BOOTSTRAP_ROUTE_ABSENT` | L5: the dedicated `POST /agents/credential` answered **404 or 405** — the route is not answering on this coord. `405` is how an unregistered POST under `/agents/` reads on this router (measured 2026-09-02 and re-confirmed 2026-09-04 with `POST /agents/definitely-not-a-route`), so it is classified here and NOT as a refusal. ⚠️ **This is NOT the expected outcome any more** — the same POST answered `200` against production coord on 2026-09-04, so hitting this arm means a regression, a rollback, or a different deployment | Report it as a regression, naming the code you saw. Still **not a licence to substitute `POST /agents/allocate`** — three shipped documents forbid carrying a coord rung on that door, and whether it may ever be used this way is **UNKNOWN, not an open ruling**: gate `ece99898-30c6-4f8c-be8e-1de5f09abebc` was **withdrawn** 2026-09-02 as over-broad — four of its five arms were resolved by policy (`security-and-autonomy` `implement_tier: proceed`, "tightening is ordinary work"; `decision_record/operational-work-is-autonomous`); the dedicated route and the anonymous-mint tightening are qontinui-coord#1850 (ff-landed, `5dd99cc3`); the ONE arm still the operator's is gate `3c9b18ca-3300-4dbe-a2f4-1d6db5e5a6d5` (arm (b), `agent_tool_access` rows), which gates no cascade rung. UNKNOWN is not permission. With no other door, report `DEAD` **plus a durably recorded blocker**: write the gate/finding SPEC verbatim for a peer with a working transport |
| `BOOTSTRAP_DEVICE_REJECTED` | L5: the route answered and **refused this device** — a non-2xx that is neither 404 nor 405, and not `400 tenant_not_bound` (`BOOTSTRAP_TENANT_NOT_BOUND`) or `422 tenant_ambiguous` (`BOOTSTRAP_TENANT_AMBIGUOUS`): an unknown or unregistered `device_id`, or a malformed UUID | A verdict about the DEVICE, not about coord's health. Check the `device_id` you resolved is the one coord knows; the response's own error string is quoted in the verdict |
| `BOOTSTRAP_NO_TOKEN_IN_RESPONSE` | L5: the route answered `2xx` but the body carried no JWT-shaped token (3 dot-separated base64url parts) | The route's response shape changed, or something else answers on that host. NOT sent onward — an unshaped bearer would draw a 401 this script would then report against coord |
| `BOOTSTRAP_TOKEN_UNVERIFIED` | L5: a token WAS minted, and the control read `GET /coord/agent-findings?limit=1` did not answer `200`. **The whole point of the rung's verification half** | Never report LIVE on this. A mint is not an authentication: say the mint succeeded AND the credential did not verify, and name the control read's status — the two facts together are the diagnosis |
| `BOOTSTRAP_UNREACHABLE` | L5: the mint POST never completed — connect refused, DNS, TLS, or a timeout on `$COORD_HTTP_URL`. Carries curl's own `[curl: …]` line | The one L5 verdict that IS about coord (or this box's network). Every other L5 verdict is about a local file, the device, or the token |
| `WEB_HOST_UNREACHABLE` | L6: the anonymous (or the credentialed) `GET` on the web host never completed — connect refused, DNS, TLS, or a timeout on `$QONTINUI_WEB_HTTP_URL` | The **one** L6 verdict that is about the host. Nothing was learned about any credential |
| `WEB_HOST_NO_USER_JWT` | L6: the host is **UP** (it answered) and either no `user_id`-bearing credential resolved from the two static sources, or the one sent was refused for **lacking the claim** (`401 Device token missing user_id claim.`) | A **credential** fact about this box, never a host verdict. Pair the device (a fresh `~/.qontinui/coord-device-jwt`); an agent-minted token (L5, `/agents/allocate`) can never open this axis |
| `WEB_HOST_JWT_UNAUTHORIZED` | L6: the host is UP and refused the bearer with a `401` that does not name `user_id` — expired is the normal cause (device JWTs live ~4h); the same shape-test-then-`401` freshness gate L4 applies | Refresh the device JWT. A credential fact, never a host verdict |
| `WEB_HOST_HTTP_<code>` | L6: served, and answered something else to the credentialed read (a `403`, a `5xx`) | Read the code: a `403` is an authorization fact, a `5xx` is the host's |
| `UNKNOWN` (terminal, not per-door) | No door answered among the axes this run asked **and at least one probeable axis was not asked** — the `axes: … unprobed=` line names it | **Not `DEAD`.** Probe the unprobed axis (drop the opt-out, raise the budget, or probe it by hand) before writing "coord is unreachable" anywhere |

**Why the last five rows exist: `RUNNER_SIGNED_OUT` used to absorb all of them.**
The response reader returns the **empty string** for every body it cannot parse
into a token (`.data.value`, then `.data.result.value` as a fallback), and an
empty string reads at the call site as a
*value* rather than as an error. So three genuinely different faults all
reported "sign the runner in":

- an evaluate fault — measured 2026-08-13, the UI Bridge answers
  `HTTP 400 {"success":false,"error":"JS evaluation error: …"}`;
- a **route-absent 404**, whose body is *non-empty*, so the `NO_RUNNER`
  fast-path does not fire either;
- a genuinely signed-out runner — the only one for which the advice was right.

Worse, `get_access_token_for_websocket_impl` calls `require_tier_2()` as its
**first statement, before any keychain read**
(`qontinui-runner/src-tauri/src/commands/auth.rs`), and that gate has two
failure arms — Tier 0/1 (`AuthError`) and unresolvable tier (`ConfigError`).
Both arrive here as the same `success:false` shape, so a **perfectly healthy
Tier-1 runner was told to sign in**, which cannot help. The runner's own
`NO-DOWNGRADE (C4)` comment documents exactly that wrong-CTA mistake and fixed
it internally; this script was reproducing it one layer out. The error string
is now matched (on a stable ASCII substring) **before** the status code is
consulted, because the tier errors arrive on a non-2xx. A CSP refusal and a
static-guard rejection are likewise matched on their own stable substrings
(`RUNNER_EVAL_CSP_BLOCKED` / `RUNNER_EVAL_STATIC_GUARD`) — the first says the
eval door cannot work on this **build** at all, the second says the **expression**
was refused, and neither is a credential state. Only a genuinely unrecognised
error falls back to `RUNNER_EVAL_FAILED` with the error quoted — never back to
`RUNNER_SIGNED_OUT`.

⚠️ **L4's eval rung does not make a false `DEAD` impossible, and has not since
CSP enforcement reached this fleet's builds.** L4 was added so that a reachable
coord could never be reported `DEAD`; on a CSP-enforcing build the eval mint
answers nothing, for any expression. What carries the rung now is the **invoke**
door above it — and only on a runner build whose `UI_BRIDGE_COMMANDS` carries
the entry. On a build that carries neither, L4 has no working mint and the
guarantee is L5's, not L4's. Plan
`2026-08-30-every-runner-credential-door-goes-through-one-csp-forbidden-eval`.

### The spawn-time breadcrumb: the runner's own reason, read before L1

Every run now reads **`.coord-mcp-status`** in your cwd and reports it **with
an age** — as a `BREADCRUMB (age …, verdict …, workdir …):` line on stderr
before L1, and again inside the `DEAD` verdict block, so a pasted verdict
carries both the reason and how old it is.

That file is the **runner's** record that it could not give this workdir a
working coord-mcp (`coord_mcp.rs`, `write_degraded_breadcrumb`;
`/gate` and `/policy` tell an agent to read it and `qontinui-pr` points at it in
its no-credential error — none of them writes it, and none of them opens it the
way this script does). It matters here because **six of its fourteen reasons
say that provisioning pass wrote no `.mcp.json`**: no device JWT in the runner's
access_token slot, a bearer whose `sub_type` is neither `device` nor `agent`, a
workdir the non-clobber guard refused, an unresolvable
bound API port (device or agent path), or an agent JWT with no parseable `sub`.
In those cases L1 reporting nothing in your own cwd is not a second mystery to
chase — it is the documented consequence of a fault the runner already
diagnosed. (The non-clobber reason is the one worth holding separately: it
covers a foreign `.mcp.json`, an unparseable one, and — at a secondary runner's
umbrella root — no file at all, because the shared-root arm is checked before
the file is read. Look at what is on disk rather than assuming the first.)

**Count the reasons from the source, never from this paragraph.** Two of the six
landed in runner `38c337ba5` on 2026-08-19 and were missing from every document
in this repo until 2026-08-28 — including this one, which said "four of its
five". The seven typed probe verdicts below took it to thirteen when the runner
started writing them in #1441 (landed 2026-09-11); `270a9b65f` (landed
2026-09-16) added the eighth, the runner-credential verdict, taking it to
fourteen.
`scripts/breadcrumb-reason-drift.py` re-derives the set in one command, and
since 2026-09-06 it runs in CI (`.github/workflows/doc-transcription-parity.yml`)
against runner `main`, so this count now reddens a PR instead of rotting.

**That is "this pass wrote none", not "there is no config".**
`coord_mcp_safe_to_write` passes a workdir whose file is absent *or* holds only
our own `coord-mcp` config. The sixteen call sites split FOUR ways against that
guard, and which way is PATH-DEPENDENT rather than flat. Three write without it
being consulted at all: `provision_coord_mcp_for_session`, the early return at
`provision_coord_mcp_with_jwt`'s bearer check, and `agent_runtime.rs`'s. One is
written only when the guard returned FALSE -- the non-clobber row, inside the
refusal block itself. Four are reached only after it returned true: three later
arms of `provision_coord_mcp_with_jwt`, plus
`breadcrumb_runner_credential_if_dark`, which writes on the SUCCESS path right
after a valid `.mcp.json` rather than refusing anything. The eight in `apply_probe_verdict` are either, according to
the caller -- after the guard from the provisioning arms, with no guard from the
recovery seams or from `agent_runtime.rs`; either way none
deletes anything — so a
re-provision leaves an earlier, stale `.mcp.json` sitting there. L1 probing it
into a `CONNECT_REFUSED` or a `COORD_MCP_PROXY_UNAUTHORIZED` while the
breadcrumb says "NOT written" is a consistent pair, not a contradiction.

The remaining **eight** reasons are the probe-family verdicts, and they mean the
opposite: a `.mcp.json` WAS written. Seven say the probe got no usable answer at
spawn; the eighth says the RUNNER's own credential is dark, and its
provision-time writer runs before any probe at all. They are
`TIMEOUT` (the 12 s budget expired — *NOT known dead*; the runner may merely be
saturated), `CONNECT_REFUSED`, `UNAUTHORIZED (401)`,
`CREDENTIAL_REFRESHING (503)`, some other `HTTP <status>`, `HTTP_200_NOT_MCP`,
an unclassified `TRANSPORT` error, and the runner-credential verdict — the one
that is not about this session at all: the `.mcp.json` and its nonce are FINE,
the RUNNER's own coord credential is what cannot answer, and a new session will
not help. Those are the words on **line 1**; line
2's JSON `verdict` field carries the machine token, which differs for two of
them: `UNAUTHORIZED (401)` is `PROXY_UNAUTHORIZED` there, and `HTTP <status>`
is `HTTP_<code>` (for example `HTTP_502`). The other six read the same on both
lines. The seven PROBE verdicts reuse the same vocabulary this script's own
per-door table uses, rather than being invented twice — and since this change
the runner-credential verdict does too: `RUNNER_CREDENTIAL_<POSTURE>` is a row
in that table, and `classify()` prints it when the forwarder answers
`401 {"code":"runner_credential_<posture>"}` rather than forwarding. The
breadcrumb's `BREADCRUMB_VERDICT_RUNNER_CREDENTIAL_*` and this script's verdict
are the same word on purpose, so one grep spans the artifact and the live door,
and the recovery is the same from either: L4/L5, never a re-provision and never
a new session.
Fourteen
reasons in all, across **sixteen** call sites in the writer's two files.

**A breadcrumb whose parenthetical instead GUESSES a three-way cause — a dead
port, or a stale-nonce 401, or coord being down — came from a runner build
predating those verdicts, and it is not a diagnosis.** (Described, not quoted:
the verbatim disjunction is what a runner test now asserts is unreconstructible,
and a reader should not re-seed it.) That string was written on a **3-second**
budget with every transport error collapsed to "not reachable", so *the runner
was merely slow* was a fourth cause it never named, on a box where CLAUDE.md
records `:9876/health` sampled between 296 ms and 10120 ms. On 2026-08-20 it named a dead port while `:9876` answered
`/health` `derived_status healthy` with 59 live terminals in the same session
(plan `2026-08-20-worktree-spawn-autonomy-and-trust-preconditions`, finding 18).
Read the legacy string as "no 2xx within 3s" and nothing more — which cause it
actually was is exactly what the typed verdicts settle, and that is the
cascade's whole job.

**It never changes the verdict, and it is not a probe.** Three limits, all
stated in the output rather than left for the reader to infer:

- **Presence is spawn-time — and this script now says HOW OLD.** The runner
  clears it on a successful probe, but whether anything re-evaluates it between
  provisioning passes is a property of the runner **build**, so a session that
  recovered on its own can keep a stale file; a session that lost coord later
  grows no new one either way. (A re-provision of the same workdir — a second
  terminal, a looping agent — can clear or rewrite it on any build; on a newer
  build a boot reconcile and a periodic sweep can clear or re-date one too, but
  neither ever CREATES one.)
- **Freshness is read from line 2, and an unaged breadcrumb is UNKNOWN.** A
  stamping runner appends one JSON object — `written_at`, `workdir`, `port`,
  `verdict`, `build_id`, `schema`. The script reads line 1 and line 2
  **separately**, because the flattening helper it used to pipe the whole file
  through maps every newline to a space, which would paste raw JSON onto the end
  of the `BREADCRUMB:` line and into the `DEAD` block that gets pasted as
  evidence. Then: **within 30 minutes** it prints the age and the breadcrumb
  stays spawn-time evidence about one provisioning pass; **older than 30
  minutes** it prints `STALE - NOT evidence of the current state`; **no line 2,
  or a `written_at` that will not parse** it prints `LEGACY` / `UNSTAMPED AGE`
  and treats it identically — UNKNOWN age, never fresh, which is the common case
  while older builds are still on the fleet. A stale breadcrumb is never
  rendered as a fault and never as health: the cascade probes, the breadcrumb
  only explains. If line 2's `workdir` is not your cwd the script says so, since
  that is another directory's evidence.
- **Absence is UNKNOWN, never health.** A healthy provision writes nothing —
  and so does a hand-typed session, a workdir the runner never provisioned, and
  a runner build predating the breadcrumb. One silence is *deliberate*: when the
  non-clobber guard declines a workdir that already declares a coord-mcp (a
  foreign agent-JWT config, or a secondary runner leaving alone a primary
  shared-root config that declares one) the runner writes nothing on purpose,
  so an absent breadcrumb beside an `.mcp.json` L1 could not revive is a
  diagnosed shape rather than an unexplained one. *Declared* is not
  *answering* — the predicate is a `/mcpServers/coord-mcp` key test — which is
  why a dead entry lands in exactly this silence. A bearer whose `sub_type` is neither `device`
  nor `agent` is **not** an absence case — that arm breadcrumbs unconditionally,
  and this list said the opposite until 2026-08-28. The absent case is reported
  in those words for that reason; "no breadcrumb, so coord-mcp was fine at
  spawn" is the silent-empty-is-unknown error this script exists to stop
  making.
- **The reader looks in your cwd only, deliberately.** L2 sweeps siblings for
  `.mcp.json` because any live door serves you; a breadcrumb is the opposite —
  it describes ONE workdir's provisioning, so quoting a sibling's copy would be
  another session's evidence. But the runner writes into the workdir IT
  provisioned, which from a linked worktree is often the primary checkout, and
  the worktree copy is the less durable one (finding 18 measured it gone 29 h
  later while the checkout's survived). The absent-case line says so rather than
  implying the file exists nowhere.

Full reason table and the writer's call sites:
`qontinui-claude-config/knowledge-base/qontinui-specific/coord-gates-and-access.md`
→ "`.coord-mcp-status` — the runner's degraded-provisioning breadcrumb".

### The APPROVAL half: a LIVE door is not a loaded tool

Every rung of the cascade probes the **declaration** half of the wiring — a
`.mcp.json` naming a door, and whether that door answers. There is a second
half. Claude Code will not load a **project-scoped** MCP server it has not
**approved**, that approval lives in a settings key rather than in `.mcp.json`,
and the two halves fail independently. Only the declaration half leaves a
`.coord-mcp-status` breadcrumb, so an absent `coord_*` tool has at least two
causes and everything above this section distinguishes exactly one of them.

That gap was named, not discovered: PR #370 restored the approval key after
PR #256 deleted it and closed by recording that **`/coord-revive` could not name
this failure mode** — "its L1 door re-reads `.mcp.json`, which comes back healthy
in exactly this case, so the cascade would report a LIVE transport while tools
stay masked". A recovery tool reporting LIVE at the moment an agent has no coord
tools is the client's mask wearing a success label: the same defect class as the
false `DEAD`s L4 and the `--git-common-dir` fix closed, with the sign flipped.

Every run now reads the approval half and prints `APPROVAL:` lines — the
per-layer readings on stderr before L1, and the summary again on **stdout**
beside the verdict, `LIVE` as well as `DEAD`, so a pasted verdict carries it.

<!-- APPROVAL-SUMMARY-ROSTER: begin. Every token `coord-revive.sh` can assign to
     $APPROVAL_VERDICT must have a row here, and every row must name a token the
     script can actually emit. `approval-half-test.sh` asserts BOTH directions
     against these markers -- located by marker rather than by document shape,
     because a table found by "the first table after a heading" silently
     re-points itself the first time someone adds a heading above it. -->

| Summary | Meaning | Next move |
|---|---|---|
| `REJECTED` | `coord-mcp` is named in a `disabledMcpjsonServers`. This rejects the server in every permission mode **and in an untrusted folder**, so it outranks any approval beside it | Remove the entry. No door in the cascade can work around it |
| `NOT_APPLICABLE` | No `coord-mcp` declared in this cwd — nothing here for a settings key to approve | The missing half is the **declaration**; read the breadcrumb line, not this one |
| `DECLARATION_UNKNOWN` | This cwd's `.mcp.json` was absent, unreadable or unparseable, so whether there is anything here to approve could not be established | A statement about **this directory only**; the per-layer `APPROVAL:` readings above the summary still stand. Running from a sibling repo with no `.mcp.json` reaches this legitimately |
| `APPROVED_UNGATED` | An approval sits in a layer workspace trust does not gate — the **user settings file** (`$CLAUDE_CONFIG_DIR/settings.json`, else `~/.claude/settings.json`) | The approval half is fine. Keep reading the doors |
| `APPROVED_TRUST_GATED` | The only approval found is repository-supplied, and this folder **is** trusted, so it counts | Fine here — and it would stop counting in a folder that is not |
| `APPROVAL_HELD_UNTRUSTED` | The only approval found is repository-supplied and the folder **has** a `projects` entry whose `hasTrustDialogAccepted` is not `true`. Interactively, "the repository's own approvals don't count" | Trust the folder, or move the approval to a layer trust does not gate. **Not** a prediction that your tools are masked — see below |
| `APPROVAL_TRUST_UNKNOWN` | The only approval found is repository-supplied and the folder's trust could not be established at all — no `projects` entry, no readable map, or unparseable | **UNKNOWN, not a refusal**: nothing here observed a withheld trust. Read the `APPROVAL: trust` line for which of the three it was |
| `NO_APPROVAL_FOUND` | Declared, and no readable layer names it | UNKNOWN, not proof: managed settings and a `--settings` file are real approval sources this script does not guess at a path for |

<!-- APPROVAL-SUMMARY-ROSTER: end -->

**`APPROVAL_TRUST_UNKNOWN` and `APPROVAL_HELD_UNTRUSTED` are kept apart on
purpose.** A folder Claude Code has no record of being started in is not a folder
whose trust was refused, and only the second is evidence of anything. Collapsing
them — which the summary did until pre-PR review — would report a never-visited
path as a refusal in the one token an agent greps for.

**The user store (`.claude.json`) counts as an approval but is *not* ungated.**
It is where the interactive approval lands and it is plainly user-level, so
filing it beside the user settings file is tempting — but what is *documented* as
still applying in an untrusted folder is `~/.claude/settings.json`, managed
settings and `--settings`, and not this. An approval found only in the store
therefore reports `APPROVAL_TRUST_UNKNOWN` rather than a confident
`APPROVED_UNGATED`: the conservative direction, and it names the fact it is
missing instead of extending a citation.

**Both user-level files move with `$CLAUDE_CONFIG_DIR`, and they do not move
together.** Unset, the settings file is at `~/.claude/settings.json` while the
store is at `~/.claude.json` — a directory apart. Set, **both** sit directly in
`$CLAUDE_CONFIG_DIR`. Reading the home-derived paths on a machine that sets it is
not a near miss but a different file: measured on the operator box 2026-08-30,
`~/.claude.json` was six weeks stale with 7 `projects` and no entry for this repo,
while the live store had 12 entries and this repo trusted. The summary read the
stale one until that date, reporting `APPROVAL_TRUST_UNKNOWN` for a folder whose
trust *is* recorded.

**The layer readings are unioned, not precedence-resolved.** An approval in any
readable layer counts, so a higher-precedence `enableAllProjectMcpServers: false`
is printed and then not subtracted; only `disabledMcpjsonServers` is decisive,
and only because it is documented as rejecting the server from any settings file.
Where the layers disagree, read the per-layer lines rather than the token.

**Three things it deliberately does not do.**

- **It never changes the verdict**, for the same reason the breadcrumb does not:
  the doors are a different transport from your native `coord_*` tools, and the
  approval half governs only the latter. A LIVE door beside a withheld approval
  is a coherent pair — and it is the pair no line here could print before.
- **It does not reproduce Claude Code's resolution.** It reports what it read.
  In a `claude -p` run or an SDK session the trust dialog never appears and
  project servers are "connected without asking, approved or not", so
  `APPROVAL_HELD_UNTRUSTED` is a statement about one input in a session type a
  shell cannot observe from the inside.
- **It does not guess a path for managed settings or `--settings`.** Both are
  genuine approval sources whose locations are platform- and
  invocation-specific; inventing one to report "absent" for would be a
  named-but-wrong cause, which the named-cause invariant does not buy.

**Trust is keyed on the repository root — and from a linked worktree, on the
MAIN checkout's root.** That is why the trust key is resolved from
`--git-common-dir` rather than from `$PWD`, and it is a *deliberate divergence*
from the `resolve_root()` used by L2: that helper falls back to `$HERE` because
any anchor that finds the fleet's workspace root is as good as another, while
trust is a property of the folder the **session** is in. `$HERE` is always
inside `qontinui-claude-config`, so accepting it would report that repository's
trust for a session running elsewhere. Outside a repository the key is the
directory you started from. Reading the worktree's own path instead would look
up a `projects` key that has never existed and report `noentry` — "no record of
this folder", which the output states as UNKNOWN and never as a refusal — for a
repository whose trust was granted long ago.

Self-test: `.claude/skills/coord-revive/approval-half-test.sh`, on the guard
roster. Every summary token is paired with a negative control, because a
classifier that only ever answers "yes" is indistinguishable from one that
cannot answer "no" — a disable list naming *another* server must not reject, a
string-valued `enabledMcpjsonServers` must report `badtype` rather than approve,
and two runs differing only in the approval fixture must agree on the `VERDICT`
line and the exit code. It runs only from a `qontinui-claude-config` checkout:
it reads the shared isolation helper `scripts/lib/coord-revive-test-isolation.sh`
from that checkout, which the skill bundle does not carry, and refuses to run
without it. So does every other suite beside this file that runs the script as a
process: `floor-claim-test.sh`, `tenant-arg-test.sh`, `interrupt-verdict-test.sh`
and `call-verdict-honesty-test.sh`.

It also pins **the table above against the script, in both directions** — a
token the script can emit with no row here is an undocumented output, and a row
naming a token the script cannot produce sends a reader hunting for a string that
never appears. That check exists because this table shipped two tokens short:
`DECLARATION_UNKNOWN` and `APPROVAL_TRUST_UNKNOWN` were added to the summary
during pre-PR review and never reached the roster, leaving the most common
reading on this fleet as the one an agent could not look up.

### A MIXED verdict set on ONE port is a RUNNER WEDGE, not a key fault

**Read the verdict SET before acting on any single verdict.** The table above
maps each verdict in isolation, and for a single-cause fault that is correct.
But the runner can fail in a way that produces *several different verdicts on
the same port within seconds*, and the per-verdict reading is then actively
harmful.

Observed on the operator box during a runner wedge (2026-08-08), probing the
**same port** inside ~60 s:

    401  →  TIMEOUT (15s)  →  CONNECT_REFUSED  →  TIMEOUT  →  401

**That set is non-monotonic and self-contradictory, and no key or config fault
can produce it.** A stale key 401s *every* time. A dead port refuses *every*
time. Mixing HTTP-level answers (`401`, `200`) with transport-level failures
(`TIMEOUT`, `CONNECT_REFUSED`) means the process is **intermittently
accepting** — i.e. the runner is up and its HTTP surface is starved, not gone
and not misconfigured.

| If the probes show | Verdict | Next move |
|---|---|---|
| The **same** verdict every time | Trust the table above | Per-verdict move |
| A **transport-plane** verdict (`TIMEOUT` / `CONNECT_REFUSED` / `UNREACHABLE` — no HTTP status came back at all) **interleaved** with an **HTTP-plane** one (a `401`-class answer, a `LIVE`-class answer, `503`, `TIMEOUT_UPSTREAM`, any `HTTP_<code>`) on one `host:port` | **`RUNNER_WEDGED`** | Do NOT re-provision the key. See below. |

**The script now computes this itself and prints `VERDICT: RUNNER_WEDGED
endpoint=<host:port>`** — accumulated from the per-endpoint verdicts the sweep
already pays for, so it costs no extra probe. It is a **second verdict, about a
PORT**, printed beside the primary one, which is about a **door**; it never
suppresses a door and never changes the primary verdict, and it is emitted on
the `LIVE` path too (another door carrying your call does not un-wedge the
wedged one). **On that path the re-provision advice is suppressed** — the `Next:`
line stops naming `/coord-mcp/provision-session` at all, because naming the route
is what a reader acts on, and acting on it during a wedge evicts a live peer's
key to fix a key that was never broken.

Until 2026-09-05 this section was a **promise the tool could not keep**: PR #259
landed the doctrine and the table row, and the string `RUNNER_WEDGED` appeared
**nowhere in `coord-revive.sh`**, so a reader who followed this page waited for
output that would never arrive. Note the plane split is what the detector keys
on, and `TIMEOUT_UPSTREAM` is read as an **HTTP**-plane answer despite the name:
a `504` is the proxy *answering*, so counting it as transport evidence would
manufacture wedges that are not happening.

**Scoped to LOOPBACK endpoints, deliberately.** The verdict is a statement about
*the runner*, which serves the proxy on its own loopback port. `L3`/`L4` probe
the **public coord host** under several different credentials, where a `401`
from one bearer beside a timeout from another is ordinary internet — labelling
that a wedged runner would be a confident verdict about a machine nobody
measured. The stated cost: a runner reached over a non-loopback address is never
reported wedged. That is the safe direction — a missed wedge costs a diagnosis,
a fabricated one costs a live peer's key.

**Why this matters more than a nicer error message.** The default reading of
that leading `401` is `COORD_MCP_PROXY_UNAUTHORIZED`, whose remedy is to
re-provision the proxy key — **which evicts a live peer's key** (this skill's
own peer-eviction warning). So during a wedge the diagnostic actively makes things
worse: it breaks a working peer session to fix a key that was never broken.
That is a false *dead-key* verdict, the mirror image of the false *live*
verdict the coord-mcp corpus already tracks as F1.

**On `RUNNER_WEDGED`, the correct moves are:**

1. **Do not re-provision or rotate any proxy key.** The key is fine.
2. **Do not restart or kill the runner** — served policy
   (`production-and-cost` `runner-lifecycle`), and a restart destroys
   in-flight sessions and the wedge evidence with them.
3. **Probe `/livez`** on the runner port. It is dependency-free, so it
   discriminates "one handler is stuck" from "the whole runtime is starved".
   A `404` means the runner predates that endpoint — inconclusive, not
   healthy.
4. **Treat every in-flight coord write as LOST.** The coord-mcp proxy is
   served *by* the runner, so a wedge takes coord-mcp down for every session
   on the box at once. Verify by independent read and re-issue — the standard
   no-output-write doctrine, for a cause the doctrine did not previously name.
5. **Expect self-recovery.** Observed wedges have resolved without
   intervention. Waiting is a legitimate move; re-provisioning is not.

Additional typed verdicts: `HTTP_200_NOT_MCP` (HTTP 200 without a JSON-RPC
result — a broken door, never LIVE), `UNREACHABLE` / `HTTP_<code>`
(unclassified), and L3-specific causes `NO_TOKEN` / `MINT_FAILED` /
`PRESENTER_NOT_ADMITTED` (exit 4: coord refused the presenter; L5 mints its
own bootstrap credential) / `HELPER_NOT_FOUND` / `HELPER_DEPS_MISSING`
(mapped from `coord-acting-bearer.sh`'s exit codes). Every non-LIVE verdict carries curl's
own one-line explanation as `[curl: …]`.

**LOCAL faults are named as local and never dressed up as a coord verdict** —
`AUTH_HEADER_STAGING_FAILED` (the script could not write its own header file)
and `AUTH_HEADER_UNREADABLE` (curl could not open it). Both mean *this script's
plumbing broke* and say nothing about coord — re-run, and if it repeats check
`$TMPDIR`. The script also refuses to probe a door with an empty header file:
that would draw a 401 and get misreported as a stale proxy key on a door that
is fine. A diagnostic that blames the remote for its own broken plumbing is
worse than no diagnostic.

On success it prints `VERDICT: <live-verdict> door=<file> url=<url>
transport=...`, where the verdict is one of **three live-class names** — `LIVE`,
`LIVE_APP_ERROR` or `PROXY_LIVE_E2E_UNVERIFIED` (the two sections below) — and
never a bare `LIVE` the run has not earned. Exit `0` means the same thing it
always did: a door works. Then
re-issue your lost call as a raw JSON-RPC `tools/call` against that door (for a
loopback door, the proxy nonce from that file — carried as
`X-Coord-Mcp-Proxy-Key: <nonce>` on older configs and as
`Authorization: Bearer <nonce>` on ones written after the header move, and
expanded from your own environment when written as
`${QONTINUI_COORD_MCP_NONCE_<K>:-<nonce>}` — the script does that itself; the
script reports which header name it used. The minted bearer for L3), then
verify by read. On total failure it prints `VERDICT: DEAD` naming
every exhausted door and its typed reason; run `coord doctor` next.

### A `tools/list` green is NOT an end-to-end green

`tools/list` is answered by the **proxy**. It proves the local hop, the nonce and
the JSON-RPC framing, and it says **nothing whatever** about whether coord is
behind them. A door can list its whole tool surface and then `502` on every
actual call — the F2 class — and a `tools/list`-only cascade reports that as a
clean `LIVE`.

So every probe now runs a **second, end-to-end step**: `tools/call
coord_query_identity {}` over the same door. The tool choice is measured, not
incidental — zero required arguments (so `{}` is a valid call rather than a
validation error), a cheap read (~0.34 s), and present in both the device tool
set and the runner's proxy allowlist, so it is callable over every rung the
cascade probes. `coord_can` was the obvious candidate and is **wrong**: with `{}`
it answers `isError:true`, which would make every healthy door report
`LIVE_APP_ERROR` and teach readers to ignore that verdict.

- **`LIVE`** — the end-to-end call answered `isError:false`. Proven end to end.
- **`LIVE_APP_ERROR`** — it answered `isError:true`. Still proven; see below.
- **`PROXY_LIVE_E2E_UNVERIFIED`** — the end-to-end step did not run
  (`$COORD_REVIVE_E2E=0`). Live as far as it was measured, and it says so
  instead of overstating. **Never a bare `LIVE`.**
- **`PROXY_LIVE_UPSTREAM_DEAD`** — the proxy answered `502` with a typed
  upstream code. Re-probed **once**; a second `502` is final. This one is *not*
  live-class: the proxy is up and no call can be carried over it.

All three live-class verdicts take the same exit-0 path. That is stated here
because it is the trap: the script's own `probe_door()` had a single
`[ "$verdict" = "LIVE" ]` comparison, and adding verdicts without widening it
would have dropped two of the three on the floor and reported `DEAD` **over a
door that had just answered** — the exact false-`DEAD` class this whole skill
exists to prevent, reintroduced by the change meant to sharpen it.

### `isError` is the TOOL's verdict, never the DOOR's

**Rule: an MCP tool answering `isError: true` is evidence the transport WORKS.**
The door carried the call, coord ran the tool, and the tool declined — on its
arguments, on this principal's authority, or on its own state. Reading that as a
dead door is a category error, and it is a *tempting* one: the obvious way to
"harden" a liveness check is to stop counting a failed response as a result.

Do not do it, in this script or anywhere else that classifies a coord door. The
classifier requires a well-formed envelope (an object carrying `content` **and**
`isError == true`) precisely so a tool whose own *data* happens to contain a
field named `isError` cannot be mistaken for one — and it maps the match to
`LIVE_APP_ERROR`, a **live** verdict, never to a dead one.

The same rule has a caller-side half: `/pr-status` used to classify such a
response `LIVE` and then print `result.content[0].text` — the tool's **error
message** — on stdout, where its caller renders PR status cards. A status
surface must never render an error string as if it were a card. It now reports
"transport OK, the tool declined" and stops.

### Tool counts: measure the surface, never cite a number

**Never write down how many tools a coord door exposes.** Sampled on this
tenant, the same door's `tools/list` has returned **50, then 56, then 58, then
59** across four samplings — the surface grows with every shipped tool, and a
number written into a document is wrong within days while reading like a fact.

A count is not evidence of anything anyway: a door listing "the right number" of
tools can still `502` on every call (see the F2 section above), and a door
listing fewer than you expected is reporting the **running build's** allowlist,
not a boundary. So when the count matters — proving a tool is reachable, or
diagnosing a `-32601` — **measure it, at the moment you need it**:

```bash
bash <path-to-this-skill-dir>/coord-revive.sh tools
```

and say what you measured, when. Cite the measurement, never a remembered
number.

### `LIVE` can be `PARTIAL` — a device-JWT door does NOT carry fleet authority

**If the verdict line ends in `PARTIAL`, the door works but its *reach* is
limited, and the `PARTIAL:` lines under it say how.** `L1`/`L2`/`L3` print an
unqualified `LIVE`; the L4 device-JWT doors and L5 qualify it.

For the **runner mint** the limit is measured, not hypothetical. Get the
terminology right, because it is what makes the caveat land. Both runner names
return a **coord device JWT scoped to ONE tenant** — the one `tenantId` named,
else the device's default binding (`AuthManager`'s legacy `access_token` slot;
a 2026-09-17 source read of every writer of that slot finds only coord-minted
device tokens there, while this section used to call it "the runner's Cognito
access token"; the `tenantId` argument exists only on a runner build carrying
the runner P2/P3 change (plan `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential`)). coord accepts
it as a **device principal in that tenant** — not as a fleet service identity.
That is precisely why the fleet's `canonical_repos` authority rows are absent
over it when that tenant does not hold them. The door is real; the **identity**
is narrower.

Measured 2026-08-13 over a live L4 mint door:

| Call class | Result over the L4 door |
|---|---|
| `coord_query_merge_economics` (tenant-scoped **authority** read) | `"qontinui-<repo> is not in your tenant's coord authority (canonical_repos tenant/global rows ∪ tenant_repos) — no economics computed"` — for **all six** fleet repos |
| `coord_pr_status` (**path-keyed** read) | normal |
| `POST /pr-merge/prs/qontinui/qontinui-web/956/reevaluate` (**path-keyed**) | normal — `refreshed_from_github: true` |

**The adjudication rule, and it is the whole point of the marker: a vacuous or
empty authority answer over this door is UNKNOWN, NEVER ZERO.** An agent that
reads `no economics computed` as "no merge activity" draws exactly the wrong
conclusion — it will report a healthy train as idle, or an idle one as fine.
Re-ask over a door that *has* fleet authority, or say UNKNOWN. This is the same
rule as served policy `verification-and-evidence` `silent-empty-is-unknown`, and
the same class as memory
`reference_coord_query_metric_follower_zero_is_vacuous_for_leader_gated_counters`.

For the two **static** sources the `PARTIAL` block is deliberately weaker and
says so: a token in `$COORD_DEVICE_JWT` or `~/.qontinui/coord-device-jwt` may be
a genuine coord-issued device JWT with fleet authority, or a copy of the same
operator-tenant token — the script cannot tell from the bearer alone and does
not guess. Check the answer itself before trusting any authority read over it;
the UNKNOWN-never-zero rule applies unchanged.

**L5's `PARTIAL` block says something different again, and it is about PROVENANCE
rather than reach — starting with the fact that its `url=` is the MINT, not a
door to re-issue a write over.** This rung hands back a *bearer*; spend it on
`$COORD_HTTP_URL/mcp` (coord tools by name) or on the device-authed hand-written
`/coord/…` REST routes, which `/gate`'s **write-forwarder REST** rung spells
out. `$COORD_HTTP_URL/mcp` **does** accept it — as `principal_kind: agent`,
not `device` (measured 2026-10-02 with `coord_query_identity` and
`coord_work_unit_list_citations`, each HTTP 200 `isError:false`; a 2026-09-26
measurement used `coord_work_unit_refresh_citations`, which coord has refused
to this principal since qontinui-coord#3363 landed on 2026-10-18). This section used to say the opposite ("not carried
onto `/mcp`: that door's device-JWT-only constraint is unchanged"); no such
constraint answers today. Which tools that principal may call is `tools/list`'s
answer over the same bearer, never this page's. The bootstrap token is an **agent** principal minted against
a device UUID, not a device principal — so it is scoped by whatever coord grants
an agent in this tenant, and this script asserts nothing beyond what its control
read measured: that the bearer authenticates. It verified `GET
/coord/agent-findings`; the script does **not** probe `$COORD_HTTP_URL/mcp` with
it, so a `401` or a `-32601` there is that door's own verdict about that tool for
this principal, not a refutation of L5. And it is a
**short-lived** credential (~4h). It is **not** over-broad, whatever this page
used to say: measured 2026-09-04, every scope in the minted token was empty or
false, narrower than the sibling `/agents/allocate` token — the same reading
`PARTIAL_BOOTSTRAP` prints, and the two must report in one spelling. Use it for
the write you came for and discard it.

A bare `LIVE` that overstates its own reach is the same defect as a false
`DEAD`, one level down: `DEAD` was made falsifiable by L4 and by the `SCOPE:`
epilogue, while nothing cross-checked a `LIVE` verdict against what that door
can actually *do*. The `PARTIAL` marker is the reach half of the same honesty
property the failure half already enforced.

### `DEAD` is scoped: it never probes your NATIVE tools

L4 closed the missing-*door* gap. This is the separate, remaining one — what
`DEAD` actually licenses you to conclude.

**`DEAD` means "no OUT-OF-BAND door". It is NOT by itself proof that coord is
unreachable.** Every rung here probes a loopback proxy or an HTTPS bearer; none
of them touches the session's own `coord_*` MCP tools, which are a *different
transport*. The two genuinely disagree. On a **stdio-configured** session (root
`.mcp.json` is `{"mcpServers":{"coord":{"command":…}}}`) the whole `.mcp.json`
proxy family can be dead — L1 cannot match an entry naming no `--credential`
file (a runner-provisioned shim entry it now opens), every sibling nonce
evicted by a runner restart, no `$COORD_AGENT_JWT` — while the native tools
answer normally, because they never went through any of it. Observed 2026-08-08:
`VERDICT: DEAD` and a successful `coord_gate_inspect` in the same minute.

So `DEAD` is honest blocked-evidence only *together with* a failed native call —
and, since Phases 2–3 of the host-axis plan, only when every other row of the
AXES table reads `PROBED`: the native-tools row is the *one* axis `DEAD` may
leave unprobed, and it says so on the `axes: … unprobed=` line every time.
Before applying the lost-write doctrine, issue one cheap native read
(`coord_gate_inspect` on any known gate_id). If it answers, coord is REACHABLE —
re-issue over the native tools and verify by read, rather than presuming the
write lost. This is the same principle L4 was added for: a false `DEAD` is the
worst thing this script can emit, and "no door" reported as "no coord" is a false
`DEAD` reached by inference instead of by a missing rung.

A corollary worth stating outright, because it is the most common reason someone
runs this skill: **`/coord-revive` can never restore native coord-mcp.** The MCP
client reads `.mcp.json` once at launch and never re-reads, so no in-band action
reconnects it. This skill finds a door to keep working *through*; it does not
repair the client's own transport.

### `/mcp` → Reconnect is NOT the recovery — it makes things worse

**Do not tell the operator to run `/mcp` and reconnect.** That instruction stood
here (and in served policy `coordination` →
`mcp-reconnect-is-not-agent-invocable`) until it was measured, and the
measurement falsified it. Spike `2026-08-20-coord-mcp-dcr-phase1-spike`
(client **2.1.236**, re-confirmed at **2.1.237** on 2026-08-20) reproduced the
operator's 2026-08-19 failure byte-for-byte:

1. The runner's dead-key rejection is a **bare `401` with no `WWW-Authenticate`
   and no protected-resource metadata**, and the `.mcp.json` carries a *custom*
   header (`X-Coord-Mcp-Proxy-Key`), which makes the client attach an OAuth auth
   provider. A `401` therefore does not fail — it **escalates**.
2. The client probes four discovery URLs
   (`/.well-known/oauth-protected-resource/mcp`,
   `/.well-known/oauth-protected-resource`,
   `/.well-known/oauth-authorization-server`,
   `/.well-known/openid-configuration`), finds nothing, and falls back to
   **RFC 7591 Dynamic Client Registration against the URL origin**:
   `POST http://127.0.0.1:<port>/register`.
3. The runner's axum router has no `/register`, so its fallback answers
   **`404 {"success":false,"error":"No route for POST /register","code":"NOT_FOUND"}`** —
   which is exactly the string the operator saw.

So a reconnect from a stale-credential `401` terminates in a DCR 404, not in a
working transport. Two further measured facts close the door:

- **The client's automatic in-process reconnect does not re-read `.mcp.json`.**
  Measured end-to-end: with the config file rewritten on disk to a *fresh valid*
  key between turns, the very next request still carried the **old** key. A
  runner restart therefore orphans a running session permanently.
- **A failed DCR persists an `mcpOAuth` entry** into
  `<CLAUDE_CONFIG_DIR>/.credentials.json`, keyed
  `<serverName>|sha256({type,url,headers}).slice(0,16)`. **Today's nonce lives
  *inside* that hashed `headers` map**, so every nonce rotation mints a
  *brand-new* entry against the same server. The 17 live `coord-mcp|<hash>`
  entries are therefore **one unbounded accumulator, not 17 separate
  incidents** — and nothing prunes it.

**UNVERIFIED, and deliberately not asserted either way:** whether the operator's
manual `/mcp` → **Reconnect** *button* re-reads `.mcp.json` from disk. It is not
drivable non-interactively (`claude mcp list` rejects `--mcp-config`; `-p "/mcp"`
exposes no Reconnect action; `winpty` aborts with no console), and a
SendKeys-driven console was declined — this box runs ~9 concurrent sessions and a
mis-targeted `AppActivate` types into a live one. Everything above is measured
about the *automatic* reconnect and about the 401→DCR escalation, which the
manual button shares. Do not upgrade this to "Reconnect works".

### What actually recovers a session

In priority order, and none of them is `/mcp`:

1. **Keep working through a door.** Run this skill; re-issue over whatever it
   reports `LIVE` and verify by read. This is the in-session answer.
2. **Start a new session for native coord-mcp.** The client reads `.mcp.json`
   exactly once, at launch, and the runner writes a fresh proxy config on every
   session/agent/terminal spawn (`coord_mcp.rs` →
   `provision_coord_mcp_for_session`). A new session is therefore the only thing
   that puts a *live* key into a *live* client. **Never restart the runner to
   force this** — served policy `production-and-cost` `runner-lifecycle`.
3. **Only if the client reports the server as `needs-auth` and sends it zero
   requests** — i.e. a poisoned credential cache — clear it with
   **`claude mcp logout coord-mcp`**. Verified 2026-08-20 at client 2.1.237
   against a throwaway server in an isolated `CLAUDE_CONFIG_DIR`: it deletes the
   `mcpOAuth` entry and the *next* launch connects on the first attempt, where
   the run before it sent the healthy server **no requests at all**. Three
   limits, all measured: it removes **only the entry whose hash matches the
   header currently in the config**, so the accumulator's earlier-nonce siblings
   survive it; it does **not** touch `mcp-needs-auth-cache.json`; and it refuses
   a server supplied by `--mcp-config` (`No MCP server named "…"`), so it only
   reaches servers registered in a config the CLI manages.

**When does the poisoned cache actually bite?** Measured at 2.1.237, the
connection is skipped only when **all** of these hold: the server is
`type: http`/`sse`; its config carries **no `headers` and no `headersHelper`**;
and the stored entry has no token and `discoveryState.oauthMetadataFound: true`.
A coord-mcp proxy config always carries `headers` (`X-Coord-Mcp-Proxy-Key`, or
`Authorization: Bearer <nonce>` after the header move), and the runner serves no
OAuth metadata — so at **2.1.237** the 17 stale entries are **inert**, verified
by a control run that connected normally with a poisoned entry in place. That is
a **version-pinned** result, exactly like the `headersHelper` negative before it:
the gate is client-internal and can change in any release. Step 3 stays in the
list because the *symptom* — `needs-auth` with zero outbound requests — is
observable, and it is the only thing that clears it.

## Diagnosing a 401: read the rotation log FIRST

*(Plan `2026-09-09-coord-mcp-evicted-nonce-and-restart-falls-through-both-nets`,
Track A item A3.)*

**Before this section existed, this skill mentioned the rotation log zero
times** — and it is the artifact that makes a coord-mcp 401 *provable* instead
of merely plausible. Read it before you reach for any door, and certainly
before you name a cause.

> ⚠️ **Cheapest discriminator first, and it needs no log at all: compare the
> workdir `.mcp.json`'s MTIME to this session's start.** If the file is NEWER,
> the MCP CLIENT is holding a key it read at spawn while the file on disk
> carries a fresher one — the client's cache is stale, the proxy is fine. L1 and
> L2 read the FILE's key and speak raw JSON-RPC to `/coord-mcp`, so that key
> still works and the verdict is **"client cache stale"**, never "proxy dead".
> The raw workdir-key path is not a rung to add — it IS L1, and `/gate` Step 2 —
> so say so rather than reaching for a new door. (Dossier contribution
> `9206bde5-2d3e-4cf4-ab7c-c5d526b6d995`, "Mechanism 4".)

```
~/.local/share/qontinui-runner/dev-logs/coord-mcp-rotations.jsonl
```

> ⚠️ **That path is ONE resolution, not the path.** `paths.rs:41-70` resolves the
> dev-logs dir as `dirs::data_local_dir()/qontinui-runner/dev-logs`, subject to a
> settings override, and then through `instance::scope_path()` for a SECONDARY
> runner. So it is `%LOCALAPPDATA%\qontinui-runner\dev-logs` on Windows — this
> fleet's operator box — and a secondary runner writes under an
> `instance-<name>/` subdirectory (both present on this Linux box today:
> `instance-bw-probe`, `instance-vetimp-paths-*`). **Finding nothing at the path
> above is UNKNOWN, not "no rotation log"** — the absence-is-not-zero error, inside
> the skill that exists to enforce that discipline. Resolve yours before
> concluding: `knowledge-base/qontinui-specific/debugging-logs.md` owns the
> dev-logs dir resolution.

One flat JSON object per line (`rotation_log_line_with`, in the runner's
`coord_mcp` module): `ts` (RFC3339, UTC), `event`, `workdir`, `key_prefix` (the first
**8** chars — `ROTATION_KEY_PREFIX_LEN`), `cause`, `runner_id`, `pid`,
plus per-event extras. The emitter is `log_rotation_event_with`,
one `write_all` per line so lines never interleave.

**Event kinds.** The emitter can produce `mint`, `evict`, `grace`, `adopt`,
`reuse`, `revoke`, `reject`, `upstream-reject`, `restore`, `persist`, `write`,
`clear-device-jwt-slot`, `agent_binding_census` and `agent_binding_liveness`.
Do not treat that list as what your file contains — measured on one device
2026-09-09, only ten of them had ever fired, and `adopt` had fired **zero**
times in 8,758 rows. Count your own:

```bash
jq -r .event ~/.local/share/qontinui-runner/dev-logs/coord-mcp-rotations.jsonl \
  | sort | uniq -c | sort -rn
```

**The join that answers "why did MY key 401".** A `reject` row's `workdir`,
`principal` and `terminal_id` are **usually** the literal string `"unknown"` —
but **not always, and do not skip the field when it is populated.**
`reject_attribution_for_nonce` checks the **live map first** and
returns the real `workdir` / `principal` / `terminal_id` on a hit; on a
grace-map hit it can still name `principal: "device"`. It falls back to
`"unknown"` only when the nonce matched neither — which is the ordinary case
for the failure this section is about, and was 265 of 265 reject rows in one
17-day log measured 2026-09-09, but is a property of that log rather than of
the code. A populated `workdir` on a reject row is the single most useful
attribution field there is; read it before reaching for the join.

When it IS `"unknown"`, the source states the intended route in
`log_proxy_nonce_rejected`'s doc comment:
**join on `key_prefix`.** An `evict` line and a later `reject` line carrying
the same prefix are the same key, and the `evict` line supplies the workdir
this one — in its own words — *"usually cannot"*.

```bash
# The nonce lives in the HEADER, not the url -- `url` is the bare
# http://127.0.0.1:<port>/coord-mcp. Post-Phase-2 configs carry it under
# `Authorization: Bearer <nonce>`; older ones under X-Coord-Mcp-Proxy-Key.
LOG=~/.local/share/qontinui-runner/dev-logs/coord-mcp-rotations.jsonl   # resolve yours -- see the warning above
# A value written as `${QONTINUI_COORD_MCP_NONCE_<K>:-<nonce>}` is an env
# reference: expand it from this shell's environment (what Claude Code sent),
# never take the prefix of the literal reference text.
PREFIX=$(python3 -c "
import json, sys
sys.path.insert(0, sys.argv[1])
from mcp_env_ref import expand_env_ref
h = json.load(open('.mcp.json'))['mcpServers']['coord-mcp'].get('headers', {})
tok = expand_env_ref(h.get('Authorization', h.get('X-Coord-Mcp-Proxy-Key', '')))
print(tok.split()[-1][:8] if tok else '')
" "<workspace-root>/qontinui-claude-config/scripts/lib")
[ -n "$PREFIX" ] || echo "no nonce in .mcp.json headers -- resolve it by hand"
grep -F "\"key_prefix\":\"$PREFIX\"" "$LOG" | jq -c '{ts,event,workdir,cause,pid}'
```

(`grep -F` on the compact form is correct: `serde_json` emits unspaced JSON, so
`"key_prefix":"<8 chars>"` matches a real line verbatim.)

**Read the `pid` column.** A change of `pid` between the `mint`/`grace` rows
and the `reject` rows is a **runner restart**, and it is a distinct failure
from a rotation — see below.

### The framing this skill used to carry, and why it was wrong

This document said, in several places, that *"the one-slot workdir key
rotated"*. That is **imprecise for the device path**, and the imprecision
pointed readers at the wrong remedy.

- The `PROXY_NONCES` static in the runner's `coord_mcp` module is a
  `HashMap<String, NonceBinding>` keyed **by nonce**, not one slot per workdir.
- Eviction is scoped by `(workdir, terminal_id)` **and** class (the eviction
  rule in `mint_and_register_nonce`'s doc comment); an *ephemeral* mint evicts
  nothing at all, and two terminals sharing a cwd each keep their own key.
- That same doc comment says so outright: **"Two live persistent nonces for
  one workdir is therefore a sanctioned state."**
- Device bindings are **persisted** across a restart (default ON).

Why it mattered: "the one slot rotated" reads as *"re-provision to get a fresh
one"* — and re-provisioning is the very thing this skill warns evicts a live
peer. For the failure below it is the wrong move.

### The failure this framing hid: evicted + RESTART

An evicted key is graced for `DEVICE_EVICTED_NONCE_GRACE_TTL` (6 h), but on a
runner build predating qontinui-runner `e919bf7c0` (2026-09-02) **grace is
process-local and forgotten across a restart** — `GRACED_NONCES` never reached
disk there, delegating cross-restart continuity to the adopt-on-disk path. That
path structurally cannot take this case: it adopts what is *on disk*, and an
evicted key is by construction the one no longer there. From `e919bf7c0` on,
the graced set rides the persisted nonce store with its remaining window
(`graced_nonce_snapshot` → `restore_proxy_nonces_from`), so what follows is the
failure of the older builds; settle which one a box runs with
`merge-base --is-ancestor e919bf7c0 <gitSha>` against `/health`. Measured 2026-09-01: a key
graced for 21600 s at 21:49 began 401ing at 22:19 — thirty minutes into a
six-hour grace, seven minutes after a restart.

**The signature, and the one thing not to do.** During that outage the door was
LIVE throughout — in the same log, a successful `mint` landed **one second**
after a 401, on the same pid, for a different workdir. A live door beside dead
native tools is the signature of the **MCP client's auth latch**, not of a dead
transport: the client never re-reads `.mcp.json`, and once latched into
`needs-auth` it stops sending requests for the session's lifetime, so the door
recovering changes nothing. **Do not re-provision on this signal** — it will
evict a live peer and will not unlatch your client. Use
`coord-revive.sh call <tool> '<json>'`, which is exactly what that door is for.

## Hard bounds and guarantees

- **Self-bound:** max 2 attempts per stage, and the second fires only on a
  retry-safe verdict — `CREDENTIAL_REFRESHING`, `TIMEOUT` since 2026-09-02
  (a curl exit 28 says nothing about the door, only that this box got no answer
  inside the budget), or `PROXY_LIVE_UPSTREAM_DEAD` since 2026-09-05. There are
  now two stages (`tools/list`, then the end-to-end `tools/call`), and the second
  **suppresses the outer retry** once it has run, so a door costs at most **3
  requests**: 2 `tools/list`, or 1 `tools/list` + 2 `tools/call`. Worst case per
  timing-out door is `2 × PROBE_TIMEOUT + 3s` = 33s at the default. Note the dedup added with it
  collapses only LOOPBACK candidates: L3 and the L4 bearer sources all probe the
  same `${COORD_URL}/mcp`, but under DIFFERENT credentials, so they carry
  distinct signatures and each still pays its own budget. The 2026-08-08 shape
  described above — 14 doors with the keys ROTATED under all of them — is
  precisely the case nothing dedups. No loops, no polling —
  coord has no auth-path rate limiting, so the bounding lives client-side.
- **Four time budgets, not one — and all four are env-overridable.** Three bound
  ONE call; the fourth bounds the whole sweep. A cheap
  loopback probe and a WebView-driven mint are orders of magnitude apart, so
  spending one number on both is what produced a `VERDICT: DEAD` over a healthy
  credential (fixed 2026-08-31, #547):

  | Variable | Default | What it bounds |
  |---|---|---|
  | `COORD_REVIVE_CONNECT_TIMEOUT` | 5s | TCP connect only, every rung |
  | `COORD_REVIVE_PROBE_TIMEOUT` | 15s | one `tools/list` or end-to-end `tools/call` probe, start to finish — L1/L2 loopback and the L3/L4 bearer probes against `$COORD_HTTP_URL/mcp` |
  | `COORD_REVIVE_MINT_TIMEOUT` | 60s | the L4 source-4 WebView eval mint, and nothing else |
  | `COORD_REVIVE_TOTAL_BUDGET` | 60s | **the whole sweep.** Sampled between doors (never mid-request — killing a probe in flight would leave a door with no verdict at all, which is the silence this script replaces) |

  Raise `COORD_REVIVE_MINT_TIMEOUT` on a saturated box; raise
  `COORD_REVIVE_PROBE_TIMEOUT` only if you mean to make a dozen-door sweep that
  much slower. **A trip on any of the first three is reported AS a timeout**,
  with the budget that expired named in the verdict string — never as a
  credential verdict, which is the whole point of splitting them.

  A trip on the **fourth** is reported as `VERDICT: BUDGET_EXCEEDED`, naming the
  doors probed and the doors skipped — **never as `DEAD`**, because `DEAD`
  asserts every door was probed and a budget trip means some were not. The
  skipped doors appear in the same list as `SKIPPED_BUDGET_EXCEEDED`. Stated
  honestly: the bound is the budget **plus at most one door's worst case**, since
  a door already in flight when the budget runs out is allowed to finish rather
  than be cut off mid-request — plus L5's one attempt in the single state the
  next paragraph exempts.

  **One door is exempt from the fourth, and only in one state: L5.** When this
  sweep has already measured the runner's own credential dead — a loopback door
  settled on `CREDENTIAL_REFRESHING` or answered `RUNNER_CREDENTIAL_<POSTURE>` —
  a spent budget no longer skips L5. Every rung the budget was spent on (L1, L2,
  the L4 runner mints) carried that same dead credential, so L5, the
  runner-independent bootstrap credential, is the one door left, and skipping it
  there reported `BUDGET_EXCEEDED` in exactly the state L5 exists for (one fleet
  device, 2026-10-07: a default-budget run never reached L5; a 600 s run
  reached it LIVE). The exemption prints a `sweep budget … spent, probing
  anyway: <why>` line. It costs one bounded attempt: the session-tenant read
  (a runner GET, only when `$QONTINUI_TERMINAL_ID` is set and L4 did not
  already resolve it), the POST and the control read, each under
  `COORD_REVIVE_PROBE_TIMEOUT`. So in this state alone the bound above grows by
  up to three `PROBE_TIMEOUT`s. A sweep that ran out on `TIMEOUT`s gets no
  exemption, because a hang says nothing about the credential.
  `$COORD_REVIVE_NO_BOOTSTRAP` still wins.

  **Every run that reaches L5 prints one gate line first**, on stderr:
  `L5: gate -> budget elapsed=<N>s mono=<S.CC>s budget=<N>s spent=<yes|no>`.
  `elapsed=` is bash's `$SECONDS` (a wall clock), `mono=` is `/proc/uptime`
  (`UNAVAILABLE` where that file is unreadable, e.g. macOS), and `spent=` is the
  one budget evaluation the gate itself acted on — the exemption and the skip
  read that same answer, so the line cannot disagree with what L5 did. Two
  clocks that disagree mean the wall clock stepped during the sweep. It is a
  witness, not a door verdict: it never enters the failure list.

  **The budget runs on the monotonic clock where one exists.** `$SECONDS` is
  NOT monotonic — bash derives it from the wall clock, and a backward step
  during the L1 retry sleep was measured (2026-10-21) to leave real time spent
  and the budget unspent. The budget therefore judges `/proc/uptime` elapsed
  (measured on Linux; WSL2 is the same kernel; MSYS2/Git Bash emulates the file and is expected,
  not measured, to be step-free) and falls back to `$SECONDS` only where that is
  unreadable. `COORD_REVIVE_UPTIME_FILE` overrides the path for tests only.
- **The correlated case is short-circuited, and that is the real fix — the budget
  is only the backstop.** Every canonical door on this fleet now resolves to the
  **same runner port**, so a device-JWT refresh makes all ~12 answer
  `CREDENTIAL_REFRESHING` together, each paying `15 + 3 + 15 ≈ 33s` for a fact
  the first one already established — ~400 s to learn one thing. Once a door
  **settles** on `CREDENTIAL_REFRESHING` (still says so *after* its own retry),
  siblings resolving to that `host:port` are reported
  `SKIPPED_SHARED_UPSTREAM_REFRESHING` instead of re-probed. "Settled" and not
  "once" is deliberate: a door that says `503` and then something else on the
  retry is not a withholding proxy, it is a **wedge**, and a wedge must not be
  collapsed into one skipped verdict — its evidence *is* the mixed set.
  `$COORD_REVIVE_NO_UPSTREAM_SKIP=1` probes every sibling anyway.
- **`$COORD_REVIVE_E2E=0` turns the end-to-end probe off**, and that choice is
  reported as one: the verdict becomes `PROXY_LIVE_E2E_UNVERIFIED`, never an
  unearned `LIVE`.
- **Read-only:** the script only READS `.mcp.json` files; it never writes any
  config — including the one the L4 mint returns, which is used in memory and
  never persisted.
- **Mints only at L4, and only for this workdir.** This bullet used to read
  "never mints", because minting re-provisions this workdir+terminal's key and
  would evict a live peer's — the exact failure class this skill exists to
  recover from. It is now **narrowed, not dropped**, and the narrowing is what
  keeps it safe: L4 source 3 is reachable only after L1 (this workdir's own
  `.mcp.json`) and L2 (every sibling) have each been probed and found **dead**,
  and it mints for `$PWD` — the very workdir whose key L1 just measured dead, so
  there is no live slot here left to evict. Sibling workdirs are untouched (the
  slot is per-cwd). `COORD_REVIVE_NO_MINT=1` restores the absolute guarantee.
  It was narrowed because the alternative was worse: on a **headless** runner
  the UI-Bridge mint cannot answer at all, so a box holding a live device
  credential with no sibling `.mcp.json` lying around had no door whatsoever and
  this skill printed `DEAD` — confidently wrong. What the mint hands back is a
  **nonce**, never a bearer: a local capability token paired to this runner's
  own bound port, with the runner injecting a freshly-read device JWT per
  forwarded request. (Plan
  `2026-08-24-headless-box-has-no-working-coord-credential-door`.)
- **L5 mints too — from COORD, not from the runner, and it evicts nothing.**
  The peer-eviction warning above is a property of the runner's per-workdir+terminal
  proxy key and has no analogue here: `POST /agents/credential` issues a fresh token and
  disturbs no peer session's credential. What it does have is the opposite
  hazard — the token is a real coord credential in your hands, so it never
  touches disk, never reaches argv, and is discarded after the write. L5 runs
  only after L1–L4 have each been probed and failed; `COORD_REVIVE_NO_BOOTSTRAP=1`
  turns it off. The script probes the dedicated credential route and **nothing
  else** — it never substitutes `/agents/allocate`, which three shipped documents
  forbid and whose status is UNKNOWN — the gate that carried the question,
  `ece99898-30c6-4f8c-be8e-1de5f09abebc`, reads withdrawn (re-verify with
  `coord_gate_inspect`), and so does its successor `3c9b18ca`; UNKNOWN is not
  permission.
- **A LIVE bearer rung DRAINS the closeout spool before it exits.** When the
  winning transport is L4 (a device JWT, from any of its three sources) or L5
  (the bootstrap credential), `live_exit` runs
  `scripts/drain-closeout-spool.sh` over that same bearer and prints its table
  under the verdict. That is the whole point of the rung on the box this skill
  exists for: a session whose runner is GONE has its gates and findings sitting
  unsent in `~/.qontinui/runner/session-outbox.jsonl` — and every named
  `instance-*/` sibling — with nothing left that will ever replay them.

  The drainer is **push-only**: it never writes the outbox and never advances
  the cursor. Advancing it fails twice over, both silently — `local_store.rs`
  `validate_cursor_locked` RESETS a cursor whose anchor no longer matches, and a
  wedged-but-alive runner still holds its cursor in memory, so writing the file
  races it. Safety comes from the SINK instead: coord de-duplicates an identical
  live finding (`findings::post`) and an identical gate (`register_gate_core`),
  which makes *every* replayer free rather than careful, the runner's own drain
  after a partial ACK included. So a row shows up again on the next run and
  re-sending it is not a second row.

  **L1/L2 do NOT run it, by design** — a live loopback proxy means a live
  runner, whose own drain owns that file; draining from here would be a second
  writer where the first one is healthy. L3 and L6 reach neither
  `/coord/work-units` nor `/coord/agent-findings`, so neither could carry the
  rows. `COORD_REVIVE_NO_DRAIN=1` opts out. The drainer is found through the
  same fleet-script resolver as the L3/L4/L5 helpers, so from a checkout
  carrying its own `.claude/` copy (a worktree of any other repo) it walks up to
  a config checkout, as well as resolving from the config repo and the
  workspace-root symlink — provided that checkout is new enough to ship the
  drainer. When none in reach does, the script prints `DRAIN: not attempted`
  with what it searched — a statement about THE CHECKOUTS IN REACH, never about
  whether the spool is empty. After a run it prints the drainer's exit code with
  its meaning, because the indented table alone does not carry it: `3` no
  readable spool or no python to parse one; `4` at least one row refused (4xx)
  or unsendable — and since 4 outranks 5, other rows may still be undelivered,
  so read the table; `5` at least one row undelivered and none refused
  (retryable).
- **Reaching L5 is COUNTED, and the counter is local.** Two `guard_decide`
  records per run into `~/.qontinui/logs/guard-decisions.log` (see the L5
  section's table). A counter that had to reach coord would be missing in
  precisely the outage it exists to measure, which is why it is a breadcrumb and
  not a finding.
- **A headless runner is named as such, never as "signed out".** A
  `page/evaluate` timeout used to land in the same bucket as a signed-out
  runner. L4's `RUNNER_HEADLESS` arm keys on `/health.frontendReady` — a fact
  the runner states — and deliberately not on the timeout string, which cannot
  tell a WebView-less runner apart from one that is merely slow to boot its
  WebView. A `/health` probe that failed leaves the verdict `unknown`, and
  `unknown` never suppresses the mint. Since 1f the arm is scoped to the eval
  **fallback**: the in-process invoke door is tried on every runner first,
  headless or not, and only a build that lacks the entry reaches the arm.
- **The `call` / `tools` verbs never mint, and never print the nonce.** They
  ride the caller's own `.mcp.json` key only (or, for a stdio shim entry, the
  credential file it names, read by the shim's `--print-door`); a missing one is
  `NO_PROXY_CONFIG`, a rejected one is a 401 with its recovery named — never a
  `/coord-mcp/provision-session` mint, which would evict the live peer holding
  that workdir slot.
- **Never prints key material** — file paths and URLs only. Nothing that reads a
  credential ever echoes it: the L4 shape checks report only *that* the value
  was not JWT-shaped, never the value, and the response reader that names an
  evaluate failure reads error fields exclusively, never the token fields
  (`.data.value` / `.data.result.value`).
- **A qualified `LIVE` always names its limit** — `LIVE … PARTIAL` is never
  emitted without `PARTIAL:` lines saying what the door cannot do. That is the
  reach-side half of the script's own named-cause invariant ("every path returns
  a NAMED cause"); a `PARTIAL` with no reason would be the client's mask wearing
  a success label.
