#!/usr/bin/env bash
# coord-revive.sh — typed transport triage + recovery for a dead coord-mcp door.
#
# WHEN TO RUN: any coord MCP tool call returned "Command failed with no output"
# (the client-side mask for a dead cached transport), or the coord tools read as
# unknown/masked. Findings 2026-07-26 §3: 8 of 8 prod-adjudicable "no output"
# writes were silently LOST — treat the write as LOST, run this script, re-issue
# the call over the door it reports, then VERIFY BY READ.
#
# Cascade (stop at the first LIVE door; self-bound — max 2 probes per door,
# and the second probe fires ONLY on a retry-safe verdict (CREDENTIAL_REFRESHING or TIMEOUT); no loops.
# coord has no auth-path rate limiting, so the bounding lives here):
#   L1  own cwd's .mcp.json    — re-read the key: the file may hold a NEWER key
#                                than the session's startup snapshot (the client
#                                reads .mcp.json once at startup, never again)
#   L2  sibling-key sweep      — <workspace-root>/.mcp.json plus every
#                                <workspace-root>/*/.mcp.json (a sibling repo's
#                                config often holds the live key/port)
#   L3  acting-bearer fallback — coord-acting-bearer.sh ($COORD_AGENT_JWT) ->
#                                direct coord MCP over HTTPS
#   L4  device-JWT bearer      — the fleet's documented THREE-source device-JWT
#                                cascade, in order: $COORD_DEVICE_JWT, then
#                                ~/.qontinui/coord-device-jwt, then a mint from
#                                a live runner's UI Bridge — used as a bearer
#                                against the SAME public coord MCP door as L3.
#                                Independent of every proxy key AND of
#                                $COORD_AGENT_JWT, which is unset on this
#                                fleet's sessions.
#
# The two STATIC sources are tried before the mint because they are the fleet's
# canonical order (CLAUDE.md; scripts/render-memory-cache.ps1 implements the
# same three). L4 previously implemented only the third: on a box with no runner
# but a valid $COORD_DEVICE_JWT the cascade printed VERDICT: DEAD over a
# credential sitting in the environment — the same false-DEAD class L4 was
# created to close, reached by a different route. Static tokens are static while
# device JWTs live ~4h, so a 401 from one is EXPECTED and must NOT end the
# cascade: it falls through to the runner mint. Only the mint's 401 is terminal.
#
# jwt-cascade-selection: every source is PROBED against coord and a rejection
# falls through to the next, so no local `exp` decode is needed and no static
# token can shadow the source behind it. Declared for
# scripts/lint-jwt-cascade-parity.py check E.
#
# Why L4 exists (2026-08-08): every one of the 14 probeable doors answered 401
# (the one-slot workdir key had rotated under all of them) and L3 answered
# NO_TOKEN, so the cascade printed VERDICT: DEAD — while coord was reachable the
# whole time. A device JWT minted from the runner's UI Bridge drove
# withdraw_gate, register_gate and add_citation to completion moments later.
# L3's helper treats $COORD_AGENT_JWT as "the ONLY source", which is true of
# THAT helper and false of the session: the runner holds a device JWT and hands
# it over on request. A false DEAD is the worst output this script can produce
# (SKILL.md sells the DEAD line as honest blocked-evidence), so the rung that
# was actually load-bearing belongs in the cascade.
#
# Every failed probe gets a TYPED verdict instead of the client's mask:
#   COORD_MCP_PROXY_UNAUTHORIZED — stale/evicted proxy key (HTTP 401): the
#                                  one-slot workdir key rotated under you
#   RUNNER_CREDENTIAL_<POSTURE>  — ALSO an HTTP 401, and NOT about your nonce.
#                                  The runner answered the call ITSELF rather
#                                  than forwarding it, because its OWN coord
#                                  device-JWT posture is EXPIRED, ABSENT,
#                                  UNREFRESHABLE or DARK (the 401 body carries
#                                  {"code":"runner_credential_<posture>",
#                                  "since","remedy"}). The key in your
#                                  .mcp.json is FINE and a re-provision mints a
#                                  fresh nonce for a credential that is still
#                                  dead — so it is NOT offered on this verdict.
#                                  L4 (device JWT) and L5 (the bootstrap
#                                  credential) carry their own credentials and
#                                  DO work. Arrives with Phase 3 of plan
#                                  2026-09-12-runner-loads-with-an-expired-coord-credential-and-tells-nobody
#   CREDENTIAL_REFRESHING        — proxy up, deliberately withholding while its
#                                  device JWT refreshes (HTTP 503; the ONLY
#                                  retry-safe verdict — earns the second probe)
#   CONNECT_REFUSED              — dead port, no listener (runner gone or moved)
#   TIMEOUT                      — no answer reached this box inside the budget.
#                                  UNKNOWN, not dead; earns the second probe
#   TIMEOUT_UPSTREAM             — the proxy ANSWERED (408/504) that ITS upstream
#                                  hung. Shares the TIMEOUT* prefix, so it earns
#                                  the same retry, and is an HTTP-plane answer
#   PROXY_LIVE_UPSTREAM_DEAD     — HTTP 502 carrying one of the runner's typed
#                                  upstream codes: the proxy is LIVE and the
#                                  coord /mcp hop is not (the F2 class). Probed
#                                  twice; a second one is final
# and three verdicts that are NOT failures at all — the live-class set, see
# is_live_verdict(): LIVE (the end-to-end tools/call answered isError:false),
# LIVE_APP_ERROR (…answered isError:true — the TOOL complained, the transport is
# proven) and PROXY_LIVE_E2E_UNVERIFIED (tools/list answered, the end-to-end
# probe was not run). Two SKIPS that are statements of absence rather than
# verdicts about a door — SKIPPED_BUDGET_EXCEEDED and
# SKIPPED_SHARED_UPSTREAM_REFRESHING — and one verdict about a PORT rather than
# a door: RUNNER_WEDGED (below).
# plus HTTP_200_NOT_MCP (200 without a JSON-RPC result — treat as dead),
# UNREACHABLE / HTTP_<code>, typed L3 causes (NO_TOKEN / MINT_FAILED / PRESENTER_NOT_ADMITTED /
# HELPER_NOT_FOUND / HELPER_DEPS_MISSING) and typed L4 causes:
#   NO_RUNNER                    — nothing answered at that origin
#   RUNNER_TIMEOUT               — the port answered but never responded; often
#                                  SATURATION, not a dead runner
#   RUNNER_EVAL_FAILED           — it ANSWERED, but not with a well-formed
#                                  evaluate result (non-2xx / route absent /
#                                  success:false). NOT a sign-in problem
#   RUNNER_EVAL_CSP_BLOCKED      — the WebView CSP forbids evaluating a string
#                                  as JavaScript, so the eval mint cannot work
#                                  on this BUILD for any expression. A BROKEN
#                                  DOOR, not a credential state; never transient
#   RUNNER_EVAL_STATIC_GUARD     — the frontend blocklist rejected the
#                                  expression before evaluating it. About what
#                                  was SENT, not about the runner
#   RUNNER_TIER_TOO_LOW          — the runner is Tier 0/1, where the Qontinui
#                                  account commands do not exist at all
#   RUNNER_TIER_UNKNOWN          — the runner could not resolve its own tier
#                                  (corrupt/unreadable settings.json)
#   RUNNER_SIGNED_OUT            — it answered, and holds no JWT-shaped token
#   ENV_UNSET / FILE_ABSENT      — that static credential source is simply not
#                                  present (a statement of ABSENCE, not a fault)
#   HOME_UNRESOLVED              — neither $HOME nor $USERPROFILE is set, so
#                                  source 2 has no path to read (LOCAL fault)
#   DEVICE_JWT_ENV_MALFORMED     — $COORD_DEVICE_JWT set but not JWT-shaped
#   DEVICE_JWT_FILE_MALFORMED    — ~/.qontinui/coord-device-jwt likewise
#   DEVICE_JWT_UNAUTHORIZED      — coord rejected the device JWT
# and typed L6 causes, about the WEB host (api.qontinui.io — a different
# program on a different host; see the L6 block):
#   WEB_HOST_UNREACHABLE         — the ONE L6 verdict about the host itself
#   WEB_HOST_NO_USER_JWT         — the host is UP; no user_id-bearing credential
#                                  resolved, or the one sent lacks the claim.
#                                  A CREDENTIAL fact, never a host verdict
#   WEB_HOST_JWT_UNAUTHORIZED    — the host is UP and refused the bearer for
#                                  another reason (expired is the normal one)
#   WEB_HOST_HTTP_<code>         — served, answered something else
#
# THE TERMINAL LINE IS EMITTED FROM AN AXIS TABLE, not beside one. Every rung
# is a row over host x prefix x credential, marked PROBED / SKIPPED / UNPROBED
# / NOT APPLICABLE, followed by a machine-readable `axes: ... unprobed=` line.
# DEAD is printable ONLY when every probeable row is PROBED; a run that skipped
# an axis (the sweep budget, an env opt-out) prints VERDICT: UNKNOWN with that
# axis named, never DEAD. The rows are DERIVED from the recorded outcomes, so
# a rung that grows a sub-source (L4 in #785) is in the table with no edit.
#
# Why RUNNER_EVAL_FAILED and the two tier verdicts exist (2026-08-13): the
# response reader returns the EMPTY STRING for every body it cannot parse, so an
# evaluate fault ({"success":false,"error":"JS evaluation error: …"}), a
# route-absent 404 (whose body is NON-empty, so the NO_RUNNER fast-path does not
# fire either) and a genuinely signed-out runner all landed on
# RUNNER_SIGNED_OUT — i.e. "sign the runner in", which is useless advice for two
# of the three and actively misleading for the route-absent one. Worse,
# get_access_token_for_websocket_impl calls require_tier_2() as its FIRST
# statement, BEFORE any keychain read (qontinui-runner
# src-tauri/src/commands/auth.rs), so a perfectly healthy Tier-1 runner was told
# to sign in. The runner's own NO-DOWNGRADE (C4) comment documents exactly that
# wrong-CTA mistake internally; this script was reproducing it one layer out.
#
# PARTIAL: a LIVE verdict can be QUALIFIED. `live_exit` takes an optional second
# argument naming a limit on what the winning door can actually DO, and appends
# a ` PARTIAL` marker plus PARTIAL: lines. Only the device-JWT doors use it —
# L1/L2/L3 pass no second argument and print an unqualified LIVE, exactly as
# before. A bare LIVE that overstates its own reach is the same defect the DEAD
# verdicts here are written to avoid, one level down.
#
# LOCAL faults are named as such and never dressed up as a coord verdict —
# AUTH_HEADER_STAGING_FAILED (the header file could not be written) and
# AUTH_HEADER_UNREADABLE (curl could not open it). A diagnostic tool that
# blames the remote for its own broken plumbing is worse than no tool.
#
# READ-ONLY GUARANTEE: this script only READS .mcp.json files — it never writes
# any config, and in particular it never writes a .mcp.json.
#
# MINTING, and the exact bound on it. This script used to promise it would NEVER
# call /coord-mcp/provision-session, because minting re-provisions the ONE-SLOT
# workdir key and would evict a live peer's — the exact failure class this
# script exists to recover from. That promise is now NARROWED rather than
# dropped, and the narrowing is what makes it safe:
#
#   * L4 source 3 mints, and it is reachable ONLY after L1 (this workdir's own
#     .mcp.json) and L2 (every sibling) have each been PROBED and found dead.
#   * It mints for $PWD — the very workdir whose key L1 just measured dead. A
#     peer sharing this workdir shares that dead key, so there is no live slot
#     here left to evict. Sibling workdirs are untouched: the slot is per-cwd.
#   * $COORD_REVIVE_NO_MINT=1 disables it outright, for an operator who wants
#     the old absolute guarantee back.
#
# Measured against the runner source while reviewing this change, and stronger
# than the bound argued above: an EPHEMERAL mint cannot evict ANY peer, in this
# workdir or another. `provision_session_proxy_config` ->
# `register_session_proxy_nonce` mints `NonceLifetime::Ephemeral`, and
# `coord_mcp.rs` states outright "do NOT re-add cwd-scoped eviction, which caused
# the sibling-DoS" — that eviction was deliberately REMOVED. Ephemeral bindings
# are also never persisted, so they never push against the 256-entry
# MAX_PERSISTED_DEVICE_NONCES cap either; each mint simply ADDS a binding that
# dies on its own TTL (12h). The operator's revoke is global and instant:
# deleting ~/.qontinui/allow-session-coord-identity, re-checked per request.
# Do not "restore" an eviction here on the strength of the first paragraph's
# wording — the hazard it names is historical, not live.
#
# It is narrowed because the alternative was worse. On a HEADLESS runner the
# UI-Bridge mint below CANNOT answer at all (no WebView), so a box with a live
# device credential and no sibling .mcp.json lying around had no door whatsoever
# and this script printed DEAD — confidently wrong. Plan
# 2026-08-24-headless-box-has-no-working-coord-credential-door.
#
# What the mint returns is a NONCE, never a bearer: a local capability token
# paired to this runner's own bound port, worthless off-box, with the runner
# injecting a freshly-read device JWT per forwarded request.
#
# L4's other outbound POSTs are the runner's UI-Bridge token GETTERS
# (`get_coord_device_token`, then `get_access_token_for_websocket`), which
# return a credential the runner already holds and mutate nothing; the second is
# the same call render-memory-cache.ps1 makes on every session boot.
#
# L4 source 4 mints its bearer through TWO runner doors, in order:
#   invoke  POST <origin>/ui-bridge/invoke/get_coord_device_token  {"args":{"tenantId":<t>}}|{}, then
#           POST <origin>/ui-bridge/invoke/get_access_token_for_websocket  {}
#           THE SESSION'S TENANT rides on the first (plan
#           2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential
#           P3): a runner holding credentials for more than one tenant REFUSES a
#           tenant-less get_coord_device_token (409
#           get_coord_device_token:tenant_required), because a skill cannot see
#           whose token it got. It is resolved ONCE by resolve_session_tenant
#           below from the spawning runner's census, sent when known, ignored by
#           a build that predates P3 - and whichever name answers, the token is
#           then checked against that tenant rather than trusted.
#           an IN-PROCESS arm of the invoke proxy - no WebView hop, so it
#           answers on a headless runner. Two names for ONE credential slot;
#           the ungated one is tried first because the other calls
#           require_tier_2() and would turn a Tier-1 runner's live token into a
#           tier refusal. A build without the allowlist entry answers HTTP 400
#           "not in UI Bridge allowlist" (or 404 for the whole route); ONLY that
#           answer moves on to the next name, and only both of them failing that
#           way opens the eval fallback.
#   eval    POST <origin>/ui-bridge/control/page/evaluate - the WebView mint,
#           CSP-refused on the builds measured refusing (58414a05-1788118917383,
#           2026-09-02; an unrecorded build, 2026-08-31 - it ANSWERED on
#           546e9e024-1788209530736, 2026-09-01, so per-build, never every
#           build) and kept solely for a build that predates the invoke entry; never attempted when /health says the
#           runner is headless.
# Whichever answered is named on the door (`source=runner-invoke:<command>` /
# `source=runner-eval`). Both names read the SAME `access_token` slot -
# "one slot, two names, both shipped" (coord-gates-and-access.md) - so neither
# spelling upgrades the token's authority. What comes back is the DEFAULT
# binding's coord device JWT - a device principal in that tenant, not a fleet
# service identity (see PARTIAL_RUNNER_MINT below). The eval door additionally CANNOT ANSWER AT
# ALL on a CSP-enforcing build - see RUNNER_EVAL_CSP_BLOCKED - which is why the
# eval-free invoke door above is the one that has to carry this rung.
#
# TWO VERBS, no cascade: `coord-revive.sh call <tool> '<json-args>'` and
# `coord-revive.sh tools` EXECUTE over the door L1 would find - the caller's
# OWN .mcp.json nonce, walked up from $PWD - and print the JSON-RPC result.
# They never mint (see the block below the helper functions).
#
# WEDGE AND BUDGET, the two verdicts that are not about one door:
#   RUNNER_WEDGED    ONE endpoint answered on BOTH planes inside one sweep — a
#                    transport-level verdict interleaved with an HTTP-level one.
#                    No key or config fault can produce that set; the runner's
#                    HTTP surface is starved. The re-provision advice is
#                    SUPPRESSED on this path: re-provisioning during a wedge
#                    evicts a live peer's key to fix a key that was never broken.
#   BUDGET_EXCEEDED  the $PROBE_TOTAL_BUDGET wall clock ran out mid-sweep. It
#                    replaces DEAD rather than joining it, because DEAD asserts
#                    every door was probed and this run skipped some. The skipped
#                    doors are named in the same list.
#
# Output: probe log on stderr; the final "VERDICT: ..." on stdout.
# Exit: 0 = LIVE door found; 1 = cascade exhausted; 127 = missing curl, or
#       neither jq nor python available to read JSON (both LOCAL faults).
#       For the two verbs: 0 = the tool answered (result on stdout);
#       1 = the door did not carry the call (typed reason on stderr: no
#       provisioned nonce, 401, dead port, timeout); 3 = the tool answered
#       with a JSON-RPC error (its answer, printed on stderr); 4 = usage.

set -u

# ----- INTERRUPTED: every catchable termination ends in a typed line ----------
# Plan 2026-10-23-coord-revive-prints-nothing-when-interrupted-before-its-verdict.
# Every verdict below prints just before its `exit`, so a signal that lands
# earlier -- a caller's `timeout`, a Ctrl-C, a closed terminal -- used to leave
# ZERO bytes on both streams: the client's "no output" mask this script exists
# to replace, reproduced by the script itself (finding 5f546e6c, a starved
# Windows box where door resolution alone outlived the caller's `timeout 60`).
#
# Installed HERE, at `set -u`, so the preamble is covered too: on a slow box that
# is where the time goes. The EXIT trap further down stays the cleanup; it cannot
# do this job, because `$?` reads 0 inside it after a SIGTERM (measured on MSYS),
# so it cannot tell an interruption from a success.
#
# The handler is BUILTINS ONLY -- no `$( )`, no `date`, no `mkdir`. On the box it
# exists for, every process creation costs about a second, and a fork here would
# delay the very line it exists to print. It exits 128+n rather than re-raising:
# on MSYS a re-raise skips the EXIT trap and leaks $TMPD, and a bash parent reads
# the same `$?` either way.
#
# CR_PHASE is advanced at the seams by cr_phase (startup -> door_resolution ->
# rpc -> reading_result for the verbs; startup -> probing -> verdict / drain for
# the cascade). When $COORD_REVIVE_TIMING_FILE is named, every move also appends
# `phase <name> <epoch ms>` there, so a caller can read the last phase reached
# after a kill no handler sees (TerminateProcess, SIGKILL). Lines in that file are
# TOKEN-keyed (`rpc_send_ms <ms>`, `phase <name> <ms>`): select by token, never by
# position.
CR_T0="${EPOCHREALTIME:-}"
# The caller's STDERR, duplicated before any redirection exists. A trap runs
# inside whatever redirection is active when the signal lands -- e.g.
# `build_rpc ... 2>"$TMPD/rpcerr"`, or a header-staging group sent to
# /dev/null -- so a handler writing to plain stderr can print its one line INTO
# A TEMP FILE the EXIT trap then deletes (measured: a TERM during the slow `jq`
# inside build_rpc printed nothing). Builtins only: `exec` opens no process.
# Duplicated BARE: if stderr is closed the failure prints nowhere and leaves the
# name unset (never trust an inherited value), and /dev/null stands in.
# Bash sets no close-on-exec on it, so the two BACKGROUNDED verb POSTs close it
# (`{CR_ERR_FD}>&-`): a curl orphaned by a kill no handler sees must not hold
# the caller's pipe open. Every other child (a cascade probe's `$( )` subshell,
# say) already held the caller's stderr as its own fd 2, so the copy adds no
# new hold there.
# stdout is deliberately NOT duplicated: a copy would be a NEW hold on a
# stdout-only caller's pipe (`| head`, `v=$(...)`) by every `$( )` probe child
# under a SIGKILL of bash alone. The cascade's stdout VERDICT therefore goes to
# fd 1 as it stands when the signal lands -- the caller's stdout everywhere the
# cascade spends its time.
unset CR_ERR_FD
exec {CR_ERR_FD}>&2
[ -n "${CR_ERR_FD:-}" ] || exec {CR_ERR_FD}>/dev/null
CR_PHASE=startup
CR_CHILD=""
CR_RPC_T0=""
CR_RPC_BUDGET=""
CR_RUNG=""
case "${1:-}" in
  call|tools|observe) CR_MODE="$1" ;;
  ''|--floor-claim)   CR_MODE=cascade ;;
  *)                  CR_MODE=usage ;;
esac
# cr_ms <epochrealtime> -> CR_MS, whole milliseconds, or empty when the shell
# has no $EPOCHREALTIME (a bash older than 5). Empty is UNKNOWN, never zero.
cr_ms() {
  local v="${1/[.,]/}"
  case "$v" in ''|*[!0-9]*) CR_MS="" ;; *) CR_MS="${v%???}" ;; esac
}
# cr_phase <name>: advance the phase. NEVER call it between a command and the
# `$?` capture that reads that command's status -- it resets `$?`.
cr_phase() {
  CR_PHASE="$1"
  [ "$1" = rpc ] && CR_RPC_T0="${EPOCHREALTIME:-}"
  if [ -n "${COORD_REVIVE_TIMING_FILE:-}" ]; then
    cr_ms "${EPOCHREALTIME:-}"
    if [ -n "$CR_MS" ]; then
      { printf 'phase %s %s\n' "$1" "$CR_MS" >> "$COORD_REVIVE_TIMING_FILE"; } 2>/dev/null
    fi
  fi
  return 0
}
# cr_rpc_unknown -> CR_SENT, the clause for a request that may be in flight.
cr_rpc_unknown() {
  local until="UNKNOWN (no \$EPOCHREALTIME)" s b
  cr_ms "$CR_RPC_T0"
  if [ -n "$CR_MS" ] && [ -n "$CR_RPC_BUDGET" ]; then
    # The budget is what is left of the ONE deadline (ct_remaining), so it is
    # fractional ("59.992"): bash arithmetic refuses that, which killed the
    # INTERRUPTED line itself. Round UP - curl -m stops no earlier than that.
    b="${CR_RPC_BUDGET%%.*}"; b="${b:-0}"
    case "$b" in *[!0-9]*) b=0 ;; esac
    [ "$b" = "$CR_RPC_BUDGET" ] || b=$(( b + 1 ))
    s=$(( CR_MS / 1000 + b ))
    TZ=UTC printf -v until '%(%Y-%m-%dT%H:%M:%SZ)T' "$s" 2>/dev/null || until="its start + ${CR_RPC_BUDGET}s"
  fi
  CR_SENT="the request was in flight, so whether the door received it is UNKNOWN; this client would have stopped waiting at $until, but a server that already received it may still apply it after that - for a WRITE, read back before any re-issue, read back again later if the first read misses, and prefer a re-issue that is idempotent"
}
cr_interrupted() {
  # FIRST statement: the state read below is created much later than this trap
  # is installed (FAILS / DOORS_PROBED, O_LOG, VCE / VCODE), and under nounset a
  # handler that expands an unset name aborts -- one that expands
  # ${#FAILS[@]} was measured SWALLOWING the signal and running on to exit 0.
  set +u
  local sig="$1" rc="$2" el="" t0="" now="" timing="" ce="" code="" rung st probed="" notprobed="" obs="" ts=""
  # One-shot: `timeout` delivers TERM twice (to the pid and to its group).
  trap '' TERM INT HUP
  # Forward TERM -- never INT, which a background job of a non-interactive shell
  # starts with ignored -- to the in-flight POST, so it cannot outlive this line.
  # (A signal landing between the `&` and `CR_CHILD=$!` finds no child to
  # forward to: that curl is bounded by its own -m and nothing else.)
  [ -n "$CR_CHILD" ] && kill -0 "$CR_CHILD" 2>/dev/null && kill -TERM "$CR_CHILD" 2>/dev/null
  cr_ms "$CR_T0"; t0="$CR_MS"
  cr_ms "${EPOCHREALTIME:-}"; now="$CR_MS"
  if [ -n "$t0" ] && [ -n "$now" ]; then el="$((now - t0))ms"; else el="UNKNOWN ms"; fi
  case "$CR_PHASE" in
    startup|door_resolution)
      CR_SENT="nothing was sent" ;;
    rpc)
      cr_ms "$CR_RPC_T0"
      if [ -n "$CR_MS" ] && [ -n "$t0" ] && [ -n "$now" ]; then
        timing=", door resolution $((CR_MS - t0))ms, in flight $((now - CR_MS))ms"
      fi
      cr_rpc_unknown ;;
    reading_result)
      if [ "$CR_MODE" = observe ]; then ce="$OCE"; code="$OCODE"; else ce="$VCE"; code="$VCODE"; fi
      case "${ce:-}:${code:-}" in
        0:401|6:*|7:*) CR_SENT="the request provably reached no handler (curl exit $ce, HTTP ${code:-000})" ;;
        0:?*)
          if [ "$CR_MODE" = observe ]; then
            # The uninterrupted path reports only 0:200 WITH a JSON-RPC result,
            # and the body was not yet checked: receipt is UNKNOWN, so it is
            # counted, exactly as that path counts every other answer.
            CR_SENT="the door answered (HTTP $code) but its body was not yet checked, so whether the observation was received is UNKNOWN"
          else
            CR_SENT="the door answered (HTTP $code) but its result was not printed in full"
          fi ;;
        *)             cr_rpc_unknown ;;
      esac ;;
    probing)
      CR_SENT="probes may have been sent; an L4/L5 credential mint may have been issued; no verdict was reached" ;;
    verdict_pending)
      CR_SENT="a VERDICT line may or may not have been printed above, and if one was it stands; no second verdict follows" ;;
    verdict)
      CR_SENT="the VERDICT line above stands; this run was interrupted after it, while printing what follows it" ;;
    drain)
      CR_SENT="the VERDICT line above stands; closeout rows were being replayed and their delivery is UNKNOWN - re-run scripts/drain-closeout-spool.sh (push-only; coord de-duplicates)" ;;
    *)
      CR_SENT="whether anything was sent is UNKNOWN" ;;
  esac
  if [ "$CR_MODE" = observe ]; then
    if [ -z "${O_LOG:-}" ]; then
      obs="; not counted: arguments not yet validated"
    else
      TZ=UTC printf -v ts '%(%Y-%m-%dT%H:%M:%SZ)T' -1 2>/dev/null
      if { printf '{"ts":"%s","transport":"%s","reporter":"%s","reporter_step":"mirror","reason":"interrupted_%s"}\n' \
             "$ts" "$O_RUNG" "$O_REPORTER" "$CR_PHASE" >> "$O_LOG"; } 2>/dev/null; then
        obs="; COUNTED in $O_LOG as interrupted_$CR_PHASE"
      else
        obs="; LOST: $O_LOG could not be appended, so the observation is neither reported nor counted"
      fi
    fi
  fi
  echo "coord-revive: $CR_MODE -> INTERRUPTED (SIG$sig after $el, phase=$CR_PHASE$timing; $CR_SENT$obs)" >&"$CR_ERR_FD"
  # The cascade's own channel is the stdout VERDICT, once per run: before a
  # verdict this IS the verdict; after one, the stderr line above says it stands.
  if [ "$CR_MODE" = cascade ]; then
    case "$CR_PHASE" in
      startup|probing)
        for rung in L1 L2 L3 L4 L5 L6; do
          # axis_row_status_to is DEFINED far below this trap, so a startup
          # interrupt (e.g. TMPD's `mktemp -d`) reaches it before the function
          # exists. Calling it then is a PATH search plus a fork per rung --
          # the non-builtin work this handler forbids -- and it was the only
          # cascade-specific step between the stderr INTERRUPTED line and this
          # VERDICT when main's i8/c8 case read a SIGKILL at the 10 s backstop
          # (run 42156245884). `declare -F` is a builtin; nothing is probed in
          # startup anyway, so the answer is UNPROBED either way.
          if declare -F axis_row_status_to >/dev/null; then
            axis_row_status_to st "$rung" 2>/dev/null || st=UNPROBED
          else
            st=UNPROBED
          fi
          case "$st" in
            PROBED|LIVE) probed="${probed:+$probed, }$rung" ;;
            *)           notprobed="${notprobed:+$notprobed, }$rung" ;;
          esac
        done
        echo "VERDICT: INTERRUPTED (SIG$sig, after $el; doors probed: ${probed:-none}; doors not probed: ${notprobed:-none}; in flight: ${CR_RUNG:-none}). UNKNOWN, NOT dead: this run asserts nothing about a door it did not finish asking." ;;
    esac
  fi
  exit "$rc"
}
trap 'cr_interrupted TERM 143' TERM
trap 'cr_interrupted INT 130' INT
trap 'cr_interrupted HUP 129' HUP

RPC_LIST='{"jsonrpc":"2.0","id":1,"method":"tools/list"}'

# THE END-TO-END PROBE, and why a `tools/list` green is not one.
#
# `tools/list` is answered by the PROXY: it proves the local hop, the nonce and
# the JSON-RPC framing, and it says nothing whatever about whether coord is
# behind it. A door can list 50-odd tools and then 502 on every call — the F2
# class this cascade kept reporting as a clean LIVE. So a `tools/list`-only
# green is downgraded to PROXY_LIVE_E2E_UNVERIFIED, which is still a LIVE-CLASS
# verdict (the transport IS proven, as far as it went) but never a bare LIVE.
#
# THE TOOL IS `coord_query_identity` AND THE CHOICE IS MEASURED, not obvious:
#   * zero required arguments, so `{}` is a VALID call rather than a validation
#     error. `coord_can` was the first candidate and is WRONG for exactly this
#     reason — with `{}` it answers isError:true, which would make every healthy
#     door report LIVE_APP_ERROR and teach readers to ignore that verdict.
#   * a READ, and a cheap one (~0.34s measured), so a diagnostic never mutates.
#   * present in the device tool set AND in the runner's proxy allowlist, so it
#     is callable over every rung this script probes, not just the loopback ones.
# Verified live 2026-09-05: HTTP 200, isError:false.
#
# $COORD_REVIVE_E2E=0 turns it off. That is a CHOICE and it is reported as one —
# the verdict stays PROXY_LIVE_E2E_UNVERIFIED, never an unearned LIVE.
RPC_E2E='{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"coord_query_identity","arguments":{}}}'
PROBE_E2E="${COORD_REVIVE_E2E:-1}"
COORD_URL="${COORD_HTTP_URL:-https://coord.qontinui.io}"
# THE SECOND REMOTE HOST. Until 2026-09-11 this file named exactly one remote
# host, and that single token WAS the whole host axis (plan
# 2026-09-06-coord-reachability-verdicts-omit-the-host-axis). api.qontinui.io
# is a DIFFERENT PROGRAM - the qontinui-web backend: plan-library, memory,
# /api/v1 - on a different host. A 401 on coord.qontinui.io says nothing about
# it: measured 2026-09-06 the same device JWT answered 200/422 there while
# every coord.qontinui.io rung was refused. L6 probes it, and the AXES table
# at the end names it whether or not L6 ran.
WEB_URL="${QONTINUI_WEB_HTTP_URL:-https://api.qontinui.io}"
# FOUR budgets, not one (three per-call, one for the whole sweep — the fourth is
# defined below MINT_TIMEOUT). Until 2026-08-31 a single PROBE_TIMEOUT=15 was spent
# on two calls that are orders of magnitude apart: the cheap JSON-RPC
# `tools/list` probe (loopback, answers in milliseconds) and the WebView-driven
# device-JWT mint at L4 source 4 (`POST <origin>/ui-bridge/control/page/evaluate`,
# which bounces through a Tauri WebView to reach the Rust process holding the
# credential). 15s was the SHORTEST budget any door in the fleet gave that mint,
# and when it tripped this script printed VERDICT: DEAD - a false "no credential
# available" for a box whose credential was fine, which is exactly the
# confidently-wrong output this script exists to replace.
#
# Every value is env-overridable, following the $COORD_HTTP_URL idiom above.

# The runner that SPAWNED this session: $QONTINUI_RUNNER_URL wins; else the port
# the spawning runner exported into the session ($QONTINUI_RUNNER_API_PORT - a
# secondary runner on 9877 is not the one on 9876); else the documented default.
# Spelled as the IPv4 loopback (lint check #14). It is tried FIRST by both
# runner mints and the /health read, ahead of any origin a sibling .mcp.json
# names, and it is the ONLY runner whose session census is read.
case "${QONTINUI_RUNNER_API_PORT:-}" in
  ''|*[!0-9]*) RUNNER_DEFAULT_ORIGIN="${QONTINUI_RUNNER_URL:-http://127.0.0.1:9876}" ;;
  *) RUNNER_DEFAULT_ORIGIN="${QONTINUI_RUNNER_URL:-http://127.0.0.1:$QONTINUI_RUNNER_API_PORT}" ;;
esac

# TCP connect ONLY. A loopback connect either happens at once or the port is
# dead; 5s is already generous, and its only real job is to stop a black-holed
# remote host from hanging the whole cascade before the transfer even starts.
PROBE_CONNECT_TIMEOUT="${COORD_REVIVE_CONNECT_TIMEOUT:-5}"

# The whole `tools/list` probe in probe_door(), start to finish. Cheap by
# construction on the L1/L2 loopback rungs; it also carries the L3/L4 bearer
# probes against ${COORD_URL}/mcp, which answer a tool catalog over ONE HTTPS
# POST with no session handshake. 15s leaves headroom for a cold TLS handshake
# on a loaded box while still failing fast enough that sweeping a dozen
# candidate .mcp.json files stays cheap - and a trip here is reported AS a
# timeout by classify(), never as a credential verdict.
PROBE_TIMEOUT="${COORD_REVIVE_PROBE_TIMEOUT:-15}"
DOOR_SCRIPT_NAME="coord-revive"

# The L4 source-4 BEARER mints - the in-process invoke door and the WebView
# eval fallback behind it - and nothing else. 60s, aligned with the most generous
# budget the fleet already gives this exact call (`/gate` residual (b) spends
# -TimeoutSec 60 on it) - deliberately aligned UPWARD rather than to the median
# of the fleet's 15/20/20/60 spread, because this is the door that actually has
# to succeed: below it there is nothing left but the honest-failure report. The
# measurement that forces the size is quoted at the mint itself - /health on
# this same runner has been sampled from 296ms to 10120ms on a loaded box, and
# the mint is a strictly longer call than /health (it adds the WebView hop).
MINT_TIMEOUT="${COORD_REVIVE_MINT_TIMEOUT:-60}"

# FOUR budgets now, and this one bounds the SWEEP rather than a call. The three
# above each bound ONE request, which bounds nothing in aggregate: the cascade
# probes as many doors as the filesystem hands it, so the total is a product
# nobody chose. 60s is the size a human waits for a diagnostic before assuming it
# has hung - and it is deliberately SMALLER than the arithmetic worst case,
# because reporting which doors went unprobed is strictly better than a complete
# answer nobody stayed to read. A trip is reported as BUDGET_EXCEEDED naming the
# doors probed and the doors skipped; it is never reported as DEAD, which would
# be a verdict about doors this run never touched.
#
# The measurement that forces a bound at all: every canonical door on this fleet
# now resolves to the SAME runner port, so a device-JWT refresh makes all ~12
# answer CREDENTIAL_REFRESHING together, each paying 15 + 3 + 15 = 33s ~= 400s
# for one correlated fact. The budget is the backstop; the SHARED-UPSTREAM
# short-circuit below is the actual fix.
PROBE_TOTAL_BUDGET="${COORD_REVIVE_TOTAL_BUDGET:-60}"
# The budget is evaluated in $((...)) arithmetic, so a non-integer would abort
# the sweep with no verdict at all; refuse it once, loudly, and keep the default.
case "$PROBE_TOTAL_BUDGET" in
  ''|*[!0-9]*)
    echo "coord-revive: COORD_REVIVE_TOTAL_BUDGET='$PROBE_TOTAL_BUDGET' is not a whole number of seconds - using 60" >&2
    PROBE_TOTAL_BUDGET=60 ;;
esac
# Base 10 explicitly: a leading zero would otherwise read as octal (08 aborts).
PROBE_TOTAL_BUDGET=$((10#$PROBE_TOTAL_BUDGET))
# The cascade's FIRST stderr byte, as early as the budget is known (D3 of plan
# 2026-10-23-coord-revive-prints-nothing-when-interrupted-before-its-verdict):
# finding c368142e recorded a cascade printing NOTHING for 30 minutes on a
# starved box, which never reached L1 or even the BREADCRUMB line, so only a
# line here would have shown it started. Builtins only.
if [ "$CR_MODE" = cascade ]; then
  echo "coord-revive: cascade started (budget ${PROBE_TOTAL_BUDGET}s)" >&2
  cr_phase startup
fi
HERE="$(cd "$(dirname "$0")" && pwd)"

# ============================ SHARED COORD-DOOR CLASSIFIER v1 ============================
# BYTE-IDENTICAL COPY. Lives in BOTH .claude/skills/coord-revive/coord-revive.sh and
# .claude/skills/pr-status/pr-status.sh, pinned equal by CI check #35
# (scripts/lint-shared-door-classifier.py). Edit ONE and CI reds until you edit BOTH.
#
# WHY A COPY AND NOT A SOURCED LIBRARY
# (plan 2026-07-31-extract-shared-coord-door-classify-helper):
#   qontinui-runner bundles fleet command files into its BINARY via `include_str!`
#   (src-tauri/src/fleet_commands.rs). `include_str!` embeds the text of ONE file at
#   compile time, so a bundled copy has no sibling files and no filesystem to resolve
#   them against — a `source` line in a bundled script is not fragile, it is
#   STRUCTURALLY IMPOSSIBLE. The bundle already carries gate.md and policy.md, i.e. it
#   is growing along exactly this coord-door axis. scripts/lib/ is good precedent for
#   code that always has a filesystem; these two scripts are about to stop having one.
#
# CALLER CONTRACT — set these BEFORE this block:
#   DOOR_SCRIPT_NAME  this script's name, for LOCAL-fault preflight errors.
# The curl budgets are NOT a global: every classify() call passes the connect and
# total budgets ITS OWN curl was given, so the TIMEOUT verdict names the bound that
# was actually applied (plan 2026-09-26-coord-revive-timeout-verdict-names-the-wrong-budget
# — a global PROBE_TIMEOUT made a 60 s `call` report "within 15s").
#
# VERDICT STRINGS ARE AN INTERFACE. coord-revive.sh's probe_door() branches on
# `CREDENTIAL_REFRESHING*` as a PREFIX match to decide whether to retry (it appends a
# "[curl: …]" suffix to every non-LIVE verdict, which is why the match is a prefix).
# A one-character change silently removes that retry, with no error anywhere.
#
# THREE MORE PREFIXES ARE LOAD-BEARING, added by plan
# 2026-08-06-coord-mcp-post-remediation-plan Phase 1:
#   TIMEOUT*                     both carriers retry it once. `TIMEOUT_UPSTREAM` is
#                                DELIBERATELY spelled to share that prefix, so a
#                                proxy-reported upstream stall inherits the retry.
#                                It is separately classified as an HTTP-PLANE answer
#                                by coord-revive.sh's wedge detector, which reads
#                                TIMEOUT_UPSTREAM* BEFORE TIMEOUT*; swap that order
#                                and every 504 starts corroborating a runner wedge
#                                that is not happening.
#   LIVE_APP_ERROR*              TRANSPORT-LIVE. The door carried the call and the
#                                TOOL complained. Any caller comparing `verdict` to
#                                the literal "LIVE" drops it on the floor and reports
#                                a dead door over a demonstrably live one.
#   PROXY_LIVE_UPSTREAM_DEAD*    the proxy is LIVE and its coord hop is not. Both
#                                carriers re-probe it once; a second one is final.
#                                It is NOT a live-class verdict: no call can be
#                                carried over it.
# ========================================================================================
: "${DOOR_SCRIPT_NAME:?must be set before the shared coord-door classifier}"

if ! command -v curl >/dev/null 2>&1; then
  echo "$DOOR_SCRIPT_NAME: ERROR: curl is required (LOCAL fault, not a coord verdict)." >&2
  exit 127
fi

# jq is NOT guaranteed to exist — it is ABSENT on the Windows operator box
# (verified 2026-08-06 by the /policy + /gate fix, and again 2026-08-07 when THIS
# script hard-exited 127 during a real dead-transport recovery). Requiring it
# outright is worse here than anywhere else in the fleet: this script is the
# documented recovery path for "Command failed with no output", so an agent hits
# it precisely when coord is already unreachable — and got a bare
# "jq is required" with no door probed and no typed verdict. The recovery tool
# must not be the thing that fails.
#
# Pick a reader up front and fail LOUD naming it a LOCAL fault, so a missing
# binary can never read as a coord verdict (same rule as AUTH_HEADER_* below).
# Inherited from the /policy and /gate fix rather than diverging from it.
# `command -v python` proves a NAME resolves, not that it WORKS. Windows ships
# App Execution Alias stubs at %LOCALAPPDATA%/Microsoft/WindowsApps/python{,3}.exe
# which resolve, print nothing and exit non-zero — and both names are the same
# stub, so a python3 fallback cannot rescue it. Accepting one would make every
# read_cfg return empty, every candidate be rejected as "no proxy-shaped
# coord-mcp entry" (a message that blames the CONFIG), and the cascade print
# VERDICT: DEAD over live doors. That is the missing-binary-reads-as-empty-field
# bug this fix exists to kill, reintroduced one layer up. Smoke-test instead.
# unstamped-floor-ok: a counterfactual about a missing JSON reader, not a measured floor 2026-09-11
JSON_READER=""
if command -v jq >/dev/null 2>&1; then
  JSON_READER=jq
else
  for c in python python3; do
    # Check the OUTPUT, not just the exit code. A python that prints at
    # interpreter start (sitecustomize/usercustomize, a printing .pth, a conda
    # or venv shim) exits 0 and would pass an exit-code-only probe -- then
    # shifts read_cfg's positional two-line pair by one, emptying every value
    # and printing DEAD over live doors. That is the same
    # missing-binary-reads-as-empty class this selection exists to close,
    # entering through stdout instead of the status. tr strips the CR a native
    # Windows python appends.
    if command -v "$c" >/dev/null 2>&1 \
       && [ "$("$c" -c 'import json;print(1)' </dev/null 2>/dev/null | tr -d '\r\n')" = "1" ]; then
      JSON_READER="$c"; break
    fi
  done
fi
if [ -z "$JSON_READER" ]; then
  echo "$DOOR_SCRIPT_NAME: ERROR: neither jq nor a working python can read JSON — cannot probe any door (LOCAL fault, not a coord verdict)." >&2
  exit 127
fi

# rpc_has_result — reads a JSON-RPC body on STDIN; 0 iff it carries a real
# `result` and no `error`. A JSON-RPC surface answers HTTP 200 even for in-band
# errors, so LIVE requires the result object itself, or the caller re-issues its
# lost write into a broken door.
rpc_has_result() {
  if [ "$JSON_READER" = jq ]; then
    jq -e '(.error == null) and (.result != null)' >/dev/null 2>&1  # envelope-ok: a two-key PRESENCE predicate (exit status only, no value leaves it); rpc_print_result is the typed reader
  else
    "$JSON_READER" -c 'import json,sys
try: d=json.load(sys.stdin)
except Exception: sys.exit(1)
sys.exit(0 if (d.get("error") is None and d.get("result") is not None) else 1)' >/dev/null 2>&1  # envelope-ok: same presence predicate, python arm
  fi
}

# rpc_error_code — reads a JSON body on STDIN; prints the typed ERROR CODE the
# envelope carries (`.error.code`, else a top-level `.code`), or nothing.
#
# READ THE CODE, NEVER THE MESSAGE. The runner's proxy error text is due to grow
# a source chain, so a classifier keyed on message text would stop matching on
# the day it does — a live 502 silently re-reading as an unclassified `HTTP_502`,
# i.e. the undifferentiated mask this whole block exists to replace, restored by
# a wording change nobody would think to check. The code token is the contract;
# the message is prose.
#
# Anything that is not a STRING comes back empty, so a numeric JSON-RPC `code`
# (the -32601 family) cannot collide with the proxy's symbolic ones.
rpc_error_code() {
  if [ "$JSON_READER" = jq ]; then
    jq -r 'if type == "object" then (((.error? | objects | .code?) // .code?) // "") else "" end
           | if type == "string" then . else "" end' 2>/dev/null  # envelope-ok: reads ONLY the typed code token, never the message text, and a non-string is "" rather than a value
  else
    "$JSON_READER" -c 'import json,sys
try: d=json.load(sys.stdin)
except Exception: print(); sys.exit(0)
e=d.get("error") if isinstance(d,dict) else None
c=e.get("code") if isinstance(e,dict) else None
if not isinstance(c,str):
    c=d.get("code") if isinstance(d,dict) else None
print(c if isinstance(c,str) else "")' 2>/dev/null  # envelope-ok: same typed code token, python arm
  fi
}

# rpc_is_app_error — reads a JSON-RPC body on STDIN; 0 iff `.result` is a
# WELL-FORMED MCP TOOL ENVELOPE reporting a TOOL-level error: an object carrying
# `content` whose `isError` is true.
#
# READ THIS BEFORE TOUCHING IT — THE TRAP IS THE WHOLE POINT. `isError` is a
# property of the TOOL's answer, never of the transport: the door carried the
# call, coord ran the tool, and the tool complained. The obvious edit — folding
# an `isError` test into `rpc_has_result` above so a "failed" response stops
# counting as a result — turns that into a DEAD verdict over a door that just
# demonstrated it works end to end. That is the worst output this family of
# scripts can produce (coord-revive's SKILL.md sells its DEAD line as honest
# blocked-evidence), so the caller maps this to LIVE_APP_ERROR, which is a
# LIVE-CLASS verdict, and NEVER to a dead one.
#
# `content` is required alongside `isError` on purpose: without it, any tool
# whose own DATA happens to carry a field named `isError` would be read as an
# envelope. Requiring both keeps the predicate about the MCP envelope shape.
rpc_is_app_error() {
  if [ "$JSON_READER" = jq ]; then
    jq -e '((.result | objects | (has("content") and (.isError == true))) // false)' >/dev/null 2>&1  # envelope-ok: a two-key PRESENCE predicate over the tool envelope (exit status only, no value leaves it)
  else
    "$JSON_READER" -c 'import json,sys
try: d=json.load(sys.stdin)
except Exception: sys.exit(1)
r=d.get("result") if isinstance(d,dict) else None  # envelope-ok: a PRESENCE test, not a read - the value never leaves this function, only the exit status does
sys.exit(0 if (isinstance(r,dict) and "content" in r and r.get("isError") is True) else 1)' >/dev/null 2>&1  # envelope-ok: same presence predicate, python arm
  fi
}

# rpc_result_rows — reads a JSON-RPC body on STDIN; prints the ROW COUNT the
# `result` carries under the FIRST PRESENT key of a closed list, or `-1` when
# no listed key is present. Not a verdict by itself (plan
# 2026-09-03-capability-floor-claims-carry-their-probe, D3): a 2xx whose list
# is empty under a key the caller GUESSED is indistinguishable from an empty
# corpus at the call site, and it fails toward a false negative about a
# capability — occurrence 10 read `.records`/`.results` off a body whose key
# was `.hits` and reported 0 hits four times, including for a bare `DOSSIER`.
# So the rule is: zero rows under every known key is UNKNOWN(envelope) until a
# control read against a known-present record confirms the key.
#
# An MCP tool result arrives boxed — `result.content[0].text` holding the
# tool's JSON as a string — so that box is opened first when it is present; a
# bare `result` object (tools/list's `tools`) is read directly. The closed
# list, in order: hits, records, results, items, findings, documents,
# work_units, gates, tools, alerts (the agent alert queue's rows key, plan
# 2026-09-18-notifications-are-agent-actions-and-alerts-are-agent-work). Anything
# that is not an array under the matched key is `-1`, never a count.
rpc_result_rows() {
  if [ "$JSON_READER" = jq ]; then
    jq -r '
      def rows: . as $r
        | (["hits","records","results","items","findings","documents","work_units","gates","tools","alerts"]
           | map(select(. as $k | $r | has($k)))) as $present
        | if ($present | length) == 0 then -1
          else ($r[$present[0]] | if type == "array" then length else -1 end) end;
      (.result? // null) as $res
      | if ($res | type) != "object" then -1
        elif (($res.content? | type) == "array") and (($res.content[0]?.text? | type) == "string")
          then (($res.content[0].text | try fromjson catch null) as $inner
                | if ($inner | type) == "object" then ($inner | rows) else -1 end)
        else ($res | rows) end' 2>/dev/null  # envelope-ok: a COUNT under the first present key of a closed list, -1 when none is present; no row value leaves it
  else
    "$JSON_READER" -c 'import json,sys
KEYS=("hits","records","results","items","findings","documents","work_units","gates","tools","alerts")
def rows(r):
    for k in KEYS:
        if k in r:
            v=r[k]
            return len(v) if isinstance(v,list) else -1
    return -1
try: d=json.load(sys.stdin)
except Exception: print(-1); sys.exit(0)
res=d.get("result") if isinstance(d,dict) else None  # envelope-ok: the PRESENCE/shape walk that picks a list to count; the count is the only value that leaves
if not isinstance(res,dict): print(-1); sys.exit(0)
c=res.get("content")
if isinstance(c,list) and c and isinstance(c[0],dict) and isinstance(c[0].get("text"),str):
    try: inner=json.loads(c[0]["text"])
    except Exception: print(-1); sys.exit(0)
    print(rows(inner) if isinstance(inner,dict) else -1); sys.exit(0)
print(rows(res))' 2>/dev/null  # envelope-ok: same closed-list count, python arm
  fi
}

# runner_credential_field <body> <field> -> the TOP-LEVEL field's string value,
# or "" when it is absent, non-string, or the body will not parse.
#
# The runner's OWN 401 (plan 2026-09-12-runner-loads-with-an-expired-coord-credential-and-tells-nobody,
# DD4) carries {"code":"runner_credential_<posture>","since":…,"remedy":…} at the
# TOP LEVEL, and DD4 also has coord's `credential_free_doors` catalogue riding
# along in the same object — an array of door records whose keys this script does
# not get to constrain, because they are copied from coord's last answer.
#
# A TEXTUAL read cannot be made safe against that, and the first cut of this
# function proved it. `grep -o … | head -1` was chosen over a greedy `sed` so a
# first-match beats a last-match, which is right — but it only helps for a key
# that sorts BEFORE the catalogue. serde_json here is a BTreeMap (1.0.149, no
# `indexmap`, so `preserve_order` is off), so the refusal body serializes SORTED:
# cause, code, credential_free_doors, error, layer, next_door, posture,
# posture_cause, probed_at, remedy, retryable, since, since_unix, success.
# `code` sorts before the catalogue; `since`, `remedy`, `posture` and `next_door`
# all sort AFTER it. Measured against a decoy catalogue, the textual reader
# returned coord's catalogue entry for every one of those four.
#
# So the read is a real top-level parse, exactly as the METHOD_NOT_ALLOWED arm
# below reads `error.data.cause`. `$JSON_READER` is guaranteed non-empty — this
# script exits 127 at startup when neither jq nor a working python is present —
# so there is no rung here that can silently degrade to the textual guess.
runner_credential_field() {
  if [ "$JSON_READER" = jq ]; then
    printf '%s' "$1" | jq -r --arg k "$2" '((.[$k]?) // "") | if type == "string" then . else "" end' 2>/dev/null | tr -d '\r\n'  # envelope-ok: one TOP-LEVEL key of the runner's own 401 body; a nested catalogue entry is unreachable from `.[$k]`, which is the whole point
  else
    printf '%s' "$1" | "$JSON_READER" -c 'import json,sys
try: d=json.load(sys.stdin)
except Exception: print(); sys.exit(0)
v=d.get(sys.argv[1]) if isinstance(d,dict) else None  # envelope-ok: same TOP-LEVEL read, python arm; a non-object body reads as absent, never as a value
print(v if isinstance(v,str) else "")' "$2" 2>/dev/null | tr -d '\r\n'
  fi
}

# runner_credential_code_textual <body> -> the `code` value, read without a parser.
#
# The ONE fallback, and only for `code`, because only `code` has a bound that
# makes a textual read exact: it sorts before `credential_free_doors`, so
# everything up to the catalogue is a region the catalogue cannot contaminate.
# It exists so a body that will not PARSE — truncated mid-transfer, or an
# envelope shape this script has not seen — still yields the posture rather than
# collapsing the class verdict to `unstated`. `since` and `remedy` get no such
# fallback: there is no safe textual read for a key that sorts after the
# catalogue, and inventing one is how the defect above happened.
runner_credential_code_textual() {
  local head
  head="${1%%\"credential_free_doors\"*}"
  printf '%s' "$head" | tr -d '\n\r' \
    | grep -o '"code"[[:space:]]*:[[:space:]]*"[^"]*"' \
    | head -1 \
    | sed 's/.*"\([^"]*\)"$/\1/'
}

# classify <curl_exit> <http_code> <body> <connect_budget> <total_budget> <curl_err> [unauth-wording]
#   -> typed verdict.
# <connect_budget> / <total_budget> are the seconds THIS call's curl was given
# (`--connect-timeout` / `-m`), and <curl_err> is that curl's own stderr text. All
# three are positional and REQUIRED so no caller can forget them: the budget used
# to be a global, and the one global was wrong for every non-probe caller.
# 401 wording is parameterized because on a loopback proxy it means "stale
# proxy key" while on the direct bearer door it means "rejected bearer".
#
# INVARIANT: every path returns a NAMED cause. A verdict that names nothing is
classify() {
  local ce="$1" code="$2" body="$3" connect_budget="$4" total_budget="$5" curl_err="$6" unauth="${7:-COORD_MCP_PROXY_UNAUTHORIZED (stale/evicted proxy key)}"
  # curl can fail BEFORE the transfer starts (unopenable `--header @file`, bad
  # URL). It then never writes its `-w` output, so $code arrives EMPTY — not
  # "000", which is what curl reports for a failure during the transfer. An
  # empty code fell through every branch below into the "HTTP_$code
  # (unclassified: …)" tail and printed a bare `HTTP_ (unclassified: )`:
  # exactly the undifferentiated mask this script exists to replace. Normalize
  # first so the pre-transfer failures reach the same named causes.
  [ -n "$code" ] || code="000"
  # THE DOOR ANSWERED AND THIS BOX LOST THE ANSWER. Decided BEFORE any body
  # match and before the no-status UNREACHABLE arm, because both of those read a
  # carried request as one that never arrived (plan
  # 2026-11-08-coord-revive-call-misreports-carried-requests-and-copies-body-text-into-its-verdict,
  # Phase 1; coord finding 02ff5a17). Two shapes, both measured with a full or
  # nearly full $TMPDIR:
  #   * curl exit 23 - curl could not WRITE data it had RECEIVED. curl opens
  #     `-o` lazily on the first body byte, so a 23 means the request went out
  #     and the door answered; whatever $code reads, the answer is gone.
  #   * curl exit 0 with no three-digit status - a successful HTTP transfer
  #     always has one, so a `000`, an empty or a short `-w` read means the
  #     STATUS write was lost, not that nothing answered. Without this arm the
  #     non-2xx guard below would substring-match its markers anywhere in a
  #     served 200 body (a finding title, a gate reason) and print a refusal.
  # Either way the call MAY have been applied: never a "not carried" verdict.
  case "$ce:$code" in
    23:*|0:000|0:[!0-9]*|0:?|0:??|0:?[!0-9]*|0:??[!0-9]*|0:????*)
      echo "CARRIED_ANSWER_UNREAD (curl exit $ce, status read '$code' - the request was SENT and the door ANSWERED, but this box could not store the answer: a LOCAL write failure, typically a full or nearly full TMPDIR. The call MAY have been applied - verify by read, and do NOT blindly re-issue a non-idempotent write)"; return ;;
  esac
  if [ "$ce" = "7" ]; then echo "CONNECT_REFUSED (dead port - no listener)"; return; fi
  # THE PROXY DID NOT ANSWER. Nothing came back inside the budget, so whether the
  # proxy ever answered is UNKNOWN — this box abandoned the request. Deliberately
  # NOT the same statement as TIMEOUT_UPSTREAM below, which is the proxy ANSWERING
  # that its own upstream hung. Collapsing the two loses the one bit that decides
  # what to do next: a door that never answered may still be alive and loaded,
  # while a door that answered 504 is provably alive and its coord hop is not.
  # WHICH bound fired is read from curl's own stderr, which names the PHASE it was
  # in when time ran out, not the timer: `Operation timed out` is the transfer
  # phase, so the -m total bound; `Connection timed out` is the connect phase
  # (TCP AND, in curl 8, the TLS handshake), which is cut short by whichever of
  # --connect-timeout and -m is SMALLER -- `--connect-timeout 5 -m 1` prints
  # "Connection timed out after 1001 milliseconds". So that arm names the
  # smaller budget. Anything else (a resolve timeout, an empty stderr, a budget
  # that is not a number) names BOTH rather than guessing -- elapsed time is not
  # used, local load blurs it.
  if [ "$ce" = "28" ]; then
    local bound connect_limit
    connect_limit="$(awk -v c="$connect_budget" -v t="$total_budget" 'BEGIN {
      if (c !~ /^[0-9]+(\.[0-9]+)?$/ || t !~ /^[0-9]+(\.[0-9]+)?$/) { print "unknown"; exit }
      if (c + 0 == 0) { print (t + 0 > 0 && t + 0 < 300 ? "total" : "unknown"); exit }  # curl: 0 = its ~300 s default
      if (t + 0 > 0 && t + 0 <= c + 0) print "total"; else print "connect" }')"
    case "$curl_err:$connect_limit" in
      *"Connection timed out"*:connect)
        bound="the connect bound (${connect_budget}s) fired: the connect phase (TCP or TLS handshake) did not complete" ;;
      *"Connection timed out"*:total)
        bound="the total bound (${total_budget}s) fired during the connect phase (TCP or TLS handshake) - the connect phase is cut short by whichever bound is smaller, and this one was (connect bound ${connect_budget}s; 0 means curl's own ~300 s default)" ;;
      *"Operation timed out"*:*)
        bound="the total bound (${total_budget}s) fired: connected, but no complete response reached this box" ;;
      *) bound="a curl bound fired - the connect bound (${connect_budget}s) or the total bound (${total_budget}s); curl did not say which" ;;
    esac
    echo "TIMEOUT ($bound - the request was abandoned client-side, so whether the proxy answered at all is UNKNOWN; this is NOT the proxy reporting a stalled upstream, which is TIMEOUT_UPSTREAM). Often SATURATION rather than a dead door - do NOT restart the runner on this alone; re-run, or use another door"; return
  fi
  # 26 = "couldn't open/read the local data file", i.e. the auth-header file.
  # This is a LOCAL fault and must never read as a coord verdict — the same
  # rule coord-acting-bearer.sh states for its mint ("a 'Failed to open' here
  # must not masquerade as 'coord down'").
  if [ "$ce" = "26" ]; then
    echo "AUTH_HEADER_UNREADABLE (curl could not open the staged header file - LOCAL fault, says nothing about coord)"; return
  fi
  # Also "the proxy did not answer", by a different route: the transfer failed
  # before any status line arrived (DNS, TLS, a reset). `000` is curl's own
  # no-status marker, so it is a statement about THIS BOX's reach, never about
  # the upstream behind the proxy.
  if [ "$ce" != "0" ] && [ "$code" = "000" ]; then echo "UNREACHABLE (curl exit $ce - the transfer never completed and NO HTTP status came back, so nothing here observed the proxy answering)"; return; fi
  # Non-2xx guard on the body-marker match (asymmetry 2). Without it a healthy
  # 200 whose payload merely CONTAINS the marker — a tool description or a PR
  # body discussing this very verdict — classifies as CREDENTIAL_REFRESHING
  # instead of LIVE: a confidently wrong DEAD verdict about a live door.
  # Adopted from pr-status.sh's `[[ "$code" != 2* ]]`, which guarded it first.
  # Latent, not live, when written: a real tools/list against the live loopback
  # door returned 200 / 101499 bytes with 0 occurrences of either marker
  # (measured 2026-07-31). The guard closes it before it becomes live.
  case "$code" in
    2*) ;;
    *)
      case "$body" in
        *COORD_MCP_PROXY_CREDENTIAL_REFRESHING*|*CREDENTIAL_REFRESHING*)
          echo "CREDENTIAL_REFRESHING (retry-safe - proxy up, withholding while its device JWT refreshes)"; return ;;
        *runner_credential_*)
          # READ BEFORE the nonce arm, and that order is the whole point. This
          # 401 is the runner refusing the call out of its OWN credential state
          # while the nonce it was handed is perfectly good; classified as
          # COORD_MCP_PROXY_UNAUTHORIZED it would send the reader to rotate a
          # key that is fine, and — worse — to re-provision, which evicts the
          # live slot and still leaves the runner's dead device JWT dead. The
          # runner's own breadcrumb spells the same fact RUNNER_CREDENTIAL_<POSTURE>;
          # the verdict word is shared with it on purpose.
          local rc_posture rc_since rc_remedy
          rc_posture="$(runner_credential_field "$body" code)"
          # Parser first, text only when the body would not parse at all.
          [ -n "$rc_posture" ] || rc_posture="$(runner_credential_code_textual "$body")"
          rc_posture="${rc_posture#runner_credential_}"
          rc_since="$(runner_credential_field "$body" since)"
          rc_remedy="$(runner_credential_field "$body" remedy)"
          # An UNPARSEABLE posture is still this class — the marker matched —
          # so it gets the class verdict with the posture named UNSTATED rather
          # than silently falling through to the nonce arm.
          [ -n "$rc_posture" ] || rc_posture="unstated"
          # The posture becomes part of the verdict WORD, so body text must not
          # shape it: one [a-z_] token, else `invalid` (same rule as `cause`).
          case "$rc_posture" in *[!a-z_]*) rc_posture="invalid" ;; esac
          echo "RUNNER_CREDENTIAL_$(printf '%s' "$rc_posture" | tr '[:lower:]' '[:upper:]') (HTTP 401 from the RUNNER, not from coord and NOT about your nonce: the forwarder refused to carry this call because its own coord credential is $rc_posture since ${rc_since:-unstated}. The key in this .mcp.json is FINE - do NOT rotate it and do NOT re-provision, which mints a new nonce for a credential that stays dead and evicts whatever holds this workdir's slot. L4/L5 carry their own credentials and DO answer. remedy=${rc_remedy:-unstated})"; return ;;
        *COORD_MCP_PROXY_UNAUTHORIZED*)
          echo "$unauth"; return ;;
        *COORD_MCP_PROXY_METHOD_NOT_ALLOWED*)
          # A `-32601` from the proxy has three causes -- stale binary, drift,
          # deliberate -- and since plan 2026-09-03-coord-mcp-403-names-its-own-cause
          # the refusal NAMES which one in `data.cause` (`stale_binary` | `drift`
          # | `deliberate` | `unknown`; `method_not_allowed` for a refused
          # METHOD) with a one-sentence `data.remedy`. Print exactly what the
          # body carries: the `-32601` posture discloses nothing about coord's
          # upstream grant, and neither does this verdict. A runner built before
          # that plan emits only `data.code`; then the cause is UNSTATED -- not
          # "drift", not "boundary" -- and the reader runs the by-hand lookups
          # (GET /coord-mcp/tool-policy, /health buildDrift) instead.
          local mna_cause mna_remedy
          if [ "$JSON_READER" = jq ]; then
            mna_cause=$(printf '%s' "$body" | jq -r '((.error? | objects | .data? | objects | .cause?) // "") | if type == "string" then . else "" end' 2>/dev/null | tr -d '\r')  # envelope-ok: reads the typed `cause` token the refusal body carries; an absent field is "" and prints as UNSTATED, never as a default cause
            mna_remedy=$(printf '%s' "$body" | jq -r '((.error? | objects | .data? | objects | .remedy?) // "") | if type == "string" then . else "" end' 2>/dev/null | tr -d '\r\n')  # envelope-ok: same typed read for the one-sentence `remedy`
          else
            mna_cause=$(printf '%s' "$body" | "$JSON_READER" -c 'import json,sys
try: d=json.load(sys.stdin)
except Exception: print(); sys.exit(0)
e=d.get("error") if isinstance(d,dict) else None
x=e.get("data") if isinstance(e,dict) else None  # envelope-ok: the JSON-RPC error data object; a non-object reads as absent, never as a value
v=x.get(sys.argv[1]) if isinstance(x,dict) else None
print(v if isinstance(v,str) else "")' cause 2>/dev/null | tr -d '\r')
            mna_remedy=$(printf '%s' "$body" | "$JSON_READER" -c 'import json,sys
try: d=json.load(sys.stdin)
except Exception: print(); sys.exit(0)
e=d.get("error") if isinstance(d,dict) else None
x=e.get("data") if isinstance(e,dict) else None  # envelope-ok: same typed read for the one-sentence `remedy`, python arm
v=x.get(sys.argv[1]) if isinstance(x,dict) else None
print(v if isinstance(v,str) else "")' remedy 2>/dev/null | tr -d '\r\n')
          fi
          # NO BODY TEXT SHAPES THIS LINE (plan
          # 2026-11-08-coord-revive-call-misreports-carried-requests-and-copies-body-text-into-its-verdict,
          # Phase 3). `cause` is a closed token vocabulary, so anything that is
          # not one token prints `invalid`: a cause carrying a line break plus a
          # whole forged verdict line, or `drift remedy=x`, must not reach the
          # line a caller branches on. `status=` sits right after that token, so
          # it cannot be forged either, and a caller can require the runner's
          # own 403 rather than any non-2xx that happens to carry the marker.
          # `remedy` is free prose and is last; it is stripped of line breaks.
          # `cause` keeps any EMBEDDED line feed (only the reader's trailing one
          # is lost to the command substitution), so a broken-up token prints
          # `invalid` rather than being glued back into a valid one.
          case "$mna_cause" in
            '') ;;
            *[!a-z_]*) mna_cause="invalid" ;;
          esac
          if [ -n "$mna_cause" ]; then
            echo "METHOD_NOT_ALLOWED (cause=$mna_cause status=$code remedy=${mna_remedy:-unstated})"
          else
            echo "METHOD_NOT_ALLOWED (cause=unstated status=$code (runner build predates the discriminator - read GET /coord-mcp/tool-policy and buildDrift))"
          fi
          return ;;
      esac ;;
  esac
  case "$code" in
    200)
      # A JSON-RPC surface answers 200 even for in-band errors — LIVE requires
      # an actual result object, or the caller re-issues into a broken door.
      if printf '%s' "$body" | rpc_has_result; then
        # …and a result that IS a tool envelope reporting isError:true is still a
        # result: the transport is PROVEN end to end and the TOOL declined. See
        # rpc_is_app_error's header for why this must never become a dead verdict.
        if printf '%s' "$body" | rpc_is_app_error; then
          echo "LIVE_APP_ERROR (transport PROVEN end to end - the door carried the call, coord ran the tool, and the TOOL answered isError:true. That is the tool's verdict, not the door's: treat this as LIVE)"
        else
          echo "LIVE"
        fi
      else
        echo "HTTP_200_NOT_MCP (200 without a JSON-RPC result - treat as dead)"
      fi
      return ;;
    401) echo "$unauth"; return ;;
    408|504)
      # THE PROXY ANSWERED, and what it answered is that its own upstream did
      # not. Spelled to share the TIMEOUT* prefix so both carriers' retry picks
      # it up; classified on the HTTP plane, not the transport one, because a
      # status line came back.
      echo "TIMEOUT_UPSTREAM (HTTP $code - the proxy ANSWERED and reported that ITS upstream did not: a live local door in front of a hop that hung. Distinct from TIMEOUT, where nothing answered at all and this box abandoned the request. Retry-safe)"; return ;;
    502)
      # The F2 class: proxy LIVE, coord /mcp hop DEAD. Matched on the envelope's
      # typed `code`, deliberately NOT on its message — see rpc_error_code.
      # An unrecognised 502 deliberately FALLS THROUGH to the unclassified tail
      # below rather than borrowing this verdict: this script names causes it has
      # tested, and a 502 from something that is not the coord-mcp proxy has not
      # been.
      case "$(printf '%s' "$body" | rpc_error_code | tr -d '\r')" in
        COORD_MCP_PROXY_UPSTREAM_UNREACHABLE|COORD_MCP_PROXY_UPSTREAM_READ_FAILED|COORD_MCP_PROXY_UPSTREAM_NON_JSON_ERROR)
          echo "PROXY_LIVE_UPSTREAM_DEAD (proxy answered, the coord /mcp hop failed - the F2 class; re-probe once, then treat as retryable-unknown)"; return ;;
      esac ;;
    503) echo "CREDENTIAL_REFRESHING (retry-safe - HTTP 503)"; return ;;
  esac
  local snippet
  snippet=$(printf '%s' "$body" | tr -d '\r\n' | head -c 120)
  echo "HTTP_$code (unclassified: ${snippet:-<empty body>})"
}

# ========================== END SHARED COORD-DOOR CLASSIFIER v1 ==========================

# scripts/lib/envelope.sh: the typed envelope reader (an absent key is exit 3
# with an `UNKNOWN:` line on stderr and NOTHING on stdout, never ""). It
# inherits the reader chosen above rather than choosing its own. WHERE it is
# found is the resolver's business, immediately below; the 31-of-32 measurement
# that forced the walk is quoted there, once, rather than here as well.
#
# ONE resolver, and it spends NO subprocess per lookup.
#
# This file looks for FOUR sibling files under the config repo's `scripts/` --
# lib/envelope.sh just below, coord-acting-bearer.sh at L3,
# coord-provision-nonce.sh at L4 and lib/guard-decision-log.sh at L5 -- and each
# carried its OWN copy of the rule for finding them. So when the walk was fixed
# it was fixed for envelope.sh ONLY: the same 31-of-32 checkouts that could not
# find the library went on reporting HELPER_NOT_FOUND for the acting-bearer and
# nonce-mint helpers, and silently dropped the L5 counter. That is a LOCAL path
# fault rendered as a named CREDENTIAL verdict -- precisely the
# confidently-wrong answer this whole cascade exists to eliminate. pr-status.sh
# looks for a fifth and carries its own copy of this block for the same reason.
#
# The rule the two fixed rungs get wrong: they assume $HERE sits THREE levels
# below a directory that ALSO contains `scripts/` -- i.e. that this `.claude/`
# is the config repo's own, or a symlink into it. True for
# <workspace-root>/.claude and for qontinui-claude-config itself; FALSE for
# every other checkout, because each carries its OWN REAL `.claude/` copy of
# the skills bundle. `pwd -P` then has no symlink to resolve and lands back on
# the first rung's non-existent path, leaving only $QONTINUI_ROOT -- routinely
# unset. So walk UP instead of assuming a depth, testing each ancestor for
# `scripts/<rel>` (the config repo at whatever depth) and for
# `qontinui-claude-config/scripts/<rel>` (the workspace root, reached from a
# sibling checkout). The fixed rungs are kept FIRST, so every layout that
# resolved before still resolves on the first test.
#
# WHY IT IS WRITTEN THIS WAY rather than the obvious way: on Windows/MSYS a
# FORK is the expensive operation, and the obvious spelling forks per ancestor.
# Measured on the operator box, same process, same $HERE, $QONTINUI_ROOT unset:
# the walk as first written took 32907 ms for ONE resolution, this one 4908 ms
# cold and 157 ms for three further lookups. A fork measured 1098 ms against
# ~22 ms for a `[ -f ]`, so the forks were ~50x the cost of the stat work they
# surrounded. A diagnostic whose own door probes are budgeted at 15-20 s cannot
# spend 33 s deciding where its library lives.
#
# So, in descending order of what it bought: this ASSIGNS to $__RFS_PATH instead
# of printing, so no call site needs the `X="$(...)"` fork; `${var%/*}` replaces
# `dirname`; first-hit return replaces materializing a candidate list (no
# command substitution, no heredoc); and the only two facts that genuinely need
# a subprocess -- the physical $HERE and the --git-common-dir workspace root --
# are resolved ONCE into globals by __fleet_script_init rather than per lookup.
# Steady state is zero forks per lookup and two for the whole script run.
__FLEET_SCRIPT_INIT=""
__FLEET_HERE_PHYS=""
__FLEET_GIT_ROOT=""
__RFS_PATH=""

__fleet_script_init() {
  [ -n "$__FLEET_SCRIPT_INIT" ] && return 0
  __FLEET_SCRIPT_INIT=1
  # The PHYSICAL $HERE, kept only when it actually differs -- <workspace-root>/
  # .claude is a symlink into the config repo, and that is the layout this rung
  # exists for. Equal to $HERE (every real checkout) it would only re-test paths
  # the logical walk already covers.
  #
  # The `|| __FLEET_HERE_PHYS=""` is LOAD-BEARING, not defensive habit. Under
  # `set -e` an assignment inherits the exit status of its command substitution,
  # and `cd "$HERE" && pwd -P` exits non-zero whenever $HERE is no longer
  # enterable -- a pruned worktree, a broken Windows junction, an ancestor that
  # lost search permission. Without it the script DIES HERE, silently (the
  # `2>/dev/null` hides the message but not the status) and with the same exit
  # code it uses for "every door refused": a purely local path fault rendered as
  # a door verdict, which is the exact class this whole resolver exists to stop.
  __FLEET_HERE_PHYS="$(cd "$HERE" 2>/dev/null && pwd -P)" || __FLEET_HERE_PHYS=""
  [ "$__FLEET_HERE_PHYS" = "$HERE" ] && __FLEET_HERE_PHYS=""
  # The workspace root, derived the way this file's own root resolution and
  # /policy Step 2 both derive it:
  # `--git-common-dir`, NEVER `--show-toplevel`, which inside a LINKED WORKTREE
  # returns the worktree path -- so the walk would climb the worktree container
  # (`agent-worktrees/<uuid>`) instead of the workspace root. Sessions run under
  # QONTINUI_AGENT_WORKTREE_MODE=1, so that is the common path, not the corner.
  #
  # TWO spellings, because `--path-format=absolute` needs git >= 2.31 (Mar 2021)
  # and this fleet has Linux boxes on distro git -- Ubuntu 20.04 ships 2.25.
  # There, the option is REJECTED and this rung would silently vanish. So fall
  # back to the older `--git-common-dir` plus `cd && pwd`, which is what the
  # code being replaced used and works on any git; it costs one extra fork, and
  # only on the machines that need it.
  __fleet_gc="$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" || __fleet_gc=""
  case "$__fleet_gc" in
    /*|[A-Za-z]:[/\\]*) ;;
    *) __fleet_gc="$(git rev-parse --git-common-dir 2>/dev/null)" || __fleet_gc=""
       [ -n "$__fleet_gc" ] && { __fleet_gc="$(cd "$__fleet_gc" 2>/dev/null && pwd)" || __fleet_gc=""; }
       ;;
  esac
  if [ -n "$__fleet_gc" ]; then
    __fleet_gc="${__fleet_gc%/}"      # <checkout>/.git
    __fleet_gc="${__fleet_gc%/*}"     # <checkout>
    # The checkout IS the workspace root when it holds the config checkout (a
    # workspace root that is its own git repo); otherwise its parent is. Plain
    # parent-of-checkout landed one level too high there (plan
    # 2026-11-02-gate-and-policy-loopback-sweeps-skip-a-stdio-shim-door, Phase 2).
    # The test is the checkout's own .git, never the bare directory: a repo
    # can TRACK a docs-only directory of that name, and a -d test resolved
    # ROOT to that repo itself.
    if [ -e "$__fleet_gc/qontinui-claude-config/.git" ]; then __FLEET_GIT_ROOT="$__fleet_gc"
    else __FLEET_GIT_ROOT="${__fleet_gc%/*}"; fi
  fi
  unset __fleet_gc
  return 0
}

# __rfs_try <path> -- record it in $__RFS_PATH iff it is a READABLE REGULAR file
# and nothing has been found yet. `-f` AND `-r`, never `-x`: every target is
# either `.`-sourced or run as `bash <path>`, both of which need it readable and
# neither of which needs the exec bit -- routinely dropped on Windows/MSYS
# checkouts, where testing for it would skip an available helper in silence.
# Always exits 0: the callers run under `set -e`.
__rfs_try() {
  [ -n "$__RFS_PATH" ] && return 0
  [ -f "$1" ] && [ -r "$1" ] && __RFS_PATH="$1"
  return 0
}

# __resolve_fleet_script <rel> -- set $__RFS_PATH to the resolved path for
# `scripts/<rel>`, or to the EMPTY STRING when there is none.
#
# It ASSIGNS rather than PRINTS, and every call site reads the variable on the
# SAME LINE rather than spelling `X="$(__resolve_fleet_script ...)"`. Two
# reasons, both of which bite here: a command substitution is a FORK, measured
# at 1098 ms on the operator box, which is more than twice the ~440 ms of actual
# stat work a lookup does -- so the idiom would cost more than the search; and a
# `$( )` whose command exits non-zero aborts a `set -e` script before it can
# reach its own HELPER_NOT_FOUND branch, which is the branch that exists to
# explain the failure. This function is therefore never non-zero either.
__resolve_fleet_script() {
  __rfs_rel="$1"
  __RFS_PATH=""
  __fleet_script_init
  # Rungs 1 and 2: the original fixed depth, logical then physical.
  __rfs_try "$HERE/../../../scripts/$__rfs_rel"
  [ -n "$__FLEET_HERE_PHYS" ] && __rfs_try "$__FLEET_HERE_PHYS/../../../scripts/$__rfs_rel"
  # Rung 3: only when the variable is actually set. Unset, it degenerates to an
  # absolute path off the filesystem root -- a candidate that could never exist,
  # which would make the "searched" list in the refusal message a lie.
  [ -n "${QONTINUI_ROOT:-}" ] && __rfs_try "${QONTINUI_ROOT}/qontinui-claude-config/scripts/$__rfs_rel"
  # The walk: every ancestor of $HERE, logical and physical.
  for __rfs_base in "$HERE" "$__FLEET_HERE_PHYS"; do
    [ -n "$__RFS_PATH" ] && break
    [ -n "$__rfs_base" ] || continue
    __rfs_d="$__rfs_base"
    while [ -n "$__rfs_d" ] && [ -z "$__RFS_PATH" ]; do
      __rfs_try "$__rfs_d/scripts/$__rfs_rel"
      __rfs_try "$__rfs_d/qontinui-claude-config/scripts/$__rfs_rel"
      # `${var%/*}` is `dirname` without the fork. `*/?*` stops the walk at the
      # filesystem root rather than testing `/scripts/<rel>`: on MSYS `/` is the
      # Git installation, whose `scripts/` is not ours.
      case "$__rfs_d" in */?*) __rfs_d="${__rfs_d%/*}" ;; *) __rfs_d="" ;; esac
    done
  done
  [ -z "$__RFS_PATH" ] && [ -n "$__FLEET_GIT_ROOT" ] \
    && __rfs_try "$__FLEET_GIT_ROOT/qontinui-claude-config/scripts/$__rfs_rel"
  # THE BUNDLED RENDER, and it is LAST on purpose. Every rung above is a way of
  # finding a qontinui-claude-config CHECKOUT, which is the source of truth and
  # may carry a fix this render does not have yet -- the bundle lags by
  # construction. So a checkout, wherever it is, always wins; this rung answers
  # only for the population none of them can serve, which is the population the
  # runner's skill bundle exists for: a device with no checkout at all, where
  # `lib/envelope.sh` used to be unresolvable and this script exited 127 before
  # probing a single door.
  #
  # `_scripts/` mirrors `scripts/` one level down, so `$__rfs_rel` is reused
  # unchanged and `_scripts/lib/envelope.sh` is where `collect_text_files`
  # provisions it. Check #64 (scripts/lint-skill-script-render.py) holds the
  # render byte-identical to `scripts/` and gates the bundle's copy of it.
  __rfs_try "$HERE/_scripts/$__rfs_rel"
  # The physical twin, for uniformity with rungs 1 and 2. Unlike those this
  # candidate contains no `..`, so it names the same file whenever $HERE is
  # enterable; it costs one stat, and only on the path where everything else
  # has already missed.
  [ -n "$__FLEET_HERE_PHYS" ] && __rfs_try "$__FLEET_HERE_PHYS/_scripts/$__rfs_rel"
  # A SIBLING skill's render. `pr-status.sh` carries this block byte for byte
  # and resolves `coord-acting-bearer.sh` through it, so this rung is what
  # spares the bundle a second copy of the same rostered files. `..` here is
  # resolved by the kernel after any symlink, so it lands in the same
  # `skills/` directory the running copy was provisioned into.
  __rfs_try "$HERE/../coord-revive/_scripts/$__rfs_rel"
  return 0
}

# __fleet_script_searched <rel> -- that same search as ONE line, for a refusal
# message. A "not found" that does not say what it looked for cannot be told
# apart from a "did not look", and this script's whole contract is that its
# verdicts name their cause rather than leaving the reader to guess one. This
# one DOES print, and its `$( )` fork is deliberate: it runs only on the failure
# path, where one fork buys the entire diagnosis.
#
# Every rung it names is one that actually emitted a candidate. THREE of them are
# CONDITIONAL -- $QONTINUI_ROOT, the git root, and the physical-$HERE twin (which
# rung 2 and the render rung share) -- and a message that claimed them
# unconditionally would be the very defect this function exists against, worse
# for the git rung because a reader cannot check that one by hand.
__fleet_script_searched() {
  __fss_rel="$1"
  __fleet_script_init
  if [ -n "${QONTINUI_ROOT:-}" ]; then
    # The CONCRETE path, not the literal "$QONTINUI_ROOT" -- the git rung below
    # names its resolved root, and a message that names one rung by variable and
    # the other by value makes the reader expand the first one by hand. This
    # message exists to say what was actually looked at.
    __fss_qr="${QONTINUI_ROOT}/qontinui-claude-config/scripts/$__fss_rel"
  else
    __fss_qr="(the \$QONTINUI_ROOT rung emitted no candidate: it is UNSET)"
  fi
  # The physical-$HERE twin is emitted by rung 2 and by the render rung, and by
  # BOTH only when $__FLEET_HERE_PHYS is non-empty -- i.e. when $HERE reached
  # here through a symlink. Naming it unconditionally is the same defect as
  # naming an unset $QONTINUI_ROOT rung: on the ordinary path (logical ==
  # physical) the message would claim two candidates the resolver never emitted.
  if [ -n "$__FLEET_HERE_PHYS" ]; then
    __fss_ph="the same path with \$HERE resolved physically"
    __fss_ph2=" and the same path with \$HERE resolved physically"
  else
    __fss_ph="NOT the physical-\$HERE twin, which emitted no candidate: \$HERE is already physical"
    __fss_ph2=""
  fi
  if [ -n "$__FLEET_GIT_ROOT" ]; then
    __fss_gr="and $__FLEET_GIT_ROOT/qontinui-claude-config/scripts/$__fss_rel, the --git-common-dir workspace root"
  else
    __fss_gr="and NOT the --git-common-dir workspace root, which emitted no candidate: git did not resolve one from this cwd"
  fi
  printf '%s' "searched \$HERE/../../../scripts/$__fss_rel, $__fss_ph, $__fss_qr, every ancestor of HERE=$HERE both logical and physical for scripts/$__fss_rel and qontinui-claude-config/scripts/$__fss_rel, $__fss_gr, and LAST the bundled render at \$HERE/_scripts/$__fss_rel$__fss_ph2 and a sibling skill's at \$HERE/../coord-revive/_scripts/$__fss_rel"
}

ENVELOPE_READER="$JSON_READER"
__resolve_fleet_script "lib/envelope.sh"; ENVELOPE_LIB="$__RFS_PATH"
if [ -z "$ENVELOPE_LIB" ]; then
  echo "$DOOR_SCRIPT_NAME: ERROR: scripts/lib/envelope.sh not found — $(__fleet_script_searched "lib/envelope.sh"). Cannot read any door's answer (LOCAL fault, NOT a coord verdict: this says NOTHING about whether coord is reachable — probe a door directly before concluding anything about it)." >&2
  exit 127
fi
# shellcheck source=../../../scripts/lib/envelope.sh
. "$ENVELOPE_LIB"

# The call/tools verbs' TENANT guard, and the tenant helpers the cascade shares
# with it (is_uuid, tenant_label, the identity-answer parse, the census row).
# Plan 2026-11-23-coord-revive-call-acts-in-an-unchecked-tenant, D6: a module,
# because the verb block below runs and exits before the cascade defines its
# helpers. Required exactly as envelope.sh is: without it neither the verbs
# nor the cascade can name a tenant.
__resolve_fleet_script "lib/coord-revive-call-tenant.sh"; CALL_TENANT_LIB="$__RFS_PATH"
if [ -z "$CALL_TENANT_LIB" ]; then
  echo "$DOOR_SCRIPT_NAME: ERROR: scripts/lib/coord-revive-call-tenant.sh not found — $(__fleet_script_searched "lib/coord-revive-call-tenant.sh"). Cannot establish which tenant any door acts in (LOCAL fault, NOT a coord verdict: this says NOTHING about whether coord is reachable)." >&2
  exit 127
fi
# shellcheck source=../../../scripts/lib/coord-revive-call-tenant.sh
. "$CALL_TENANT_LIB"

# `${NAME:-default}` expansion for every nonce read out of a .mcp.json (read_cfg
# below): the runner writes the coord-mcp entry as
# `Bearer ${QONTINUI_COORD_MCP_NONCE_<K>:-<workdir nonce>}`, and this script must
# expand it from ITS OWN environment exactly as Claude Code does, or it would
# replay the literal reference as a bearer and read the 401 as a stale nonce.
# Plan 2026-09-22-one-coord-mcp-nonce-per-terminal-so-the-terminal-leg-engages.
# NOT fatal when unresolvable (a bundle that predates the render): a literal
# nonce needs no expansion, so only a value that actually carries a reference is
# refused - typed, and never sent.
__resolve_fleet_script "lib/mcp-env-ref.sh"; MCP_ENV_REF_LIB="$__RFS_PATH"
if [ -n "$MCP_ENV_REF_LIB" ]; then
  # shellcheck source=../../../scripts/lib/mcp-env-ref.sh
  . "$MCP_ENV_REF_LIB"
else
  mcp_expand_env_ref_to() {
    case "$2" in
      *'${'*'}'*)
        echo "UNEXPANDED_ENV_REF (helper absent): the .mcp.json value carries a \${...} reference and scripts/lib/mcp-env-ref.sh was not found - $(__fleet_script_searched "lib/mcp-env-ref.sh"). Refusing to send it literally (LOCAL fault, not a coord verdict)." >&2
        printf -v "$1" '%s' ""; return 4 ;;
    esac
    printf -v "$1" '%s' "$2"
  }
  mcp_env_ref_default_to() { mcp_expand_env_ref_to "$@"; }
  # No helper, no loopback predicate: refusing every reference is the safe
  # reading for any URL, so the URL is ignored here.
  mcp_expand_env_ref_for_url() { mcp_expand_env_ref_to "$1" "$3"; }
fi

# ----- REAPING the staging dirs a SIGKILL left behind -------------------------
# The `call` and `tools` verbs write the JSON-RPC body to `$TMPD/rpc` and stage
# the proxy nonce in `$TMPD/vhdr` (headers for `curl -H @file`). They delete
# `vhdr` once the POST returns, and only the EXIT trap below removes $TMPD
# itself. A SIGKILL runs no trap: a caller's `timeout -s KILL`, a harness
# killing the process group, a Python caller's subprocess timeout. A kill
# between staging and that delete leaves a `tmp.XXXXXXXXXX` directory behind
# with the nonce still in `vhdr`. Over a stdio-shim `.mcp.json` entry there is
# an earlier window too: the shim writes the door's headers, nonce included, to
# `$TMPD/vdoorhdr` before `vhdr` exists, and the forks between the two (the
# shim's exit, `stdio_door`'s `sed|tr` and `printf|grep`, `ct_deadline_start`'s
# `awk`) each cost about 1 s on a starved box. A kill there leaves `rpc` and a
# nonce in `vdoorhdr`, with no `vhdr`. Counted 2026-12-09 on one box (coord
# finding b82b43f6-ff1a-44fa-8009-3cef6177e651), as directories holding a
# `vhdr` under each account's TMPDIR and /tmp, before they were removed by
# hand: 221 of them across six accounts, dated 2026-10-30 to 2026-12-06. That
# count missed the `vdoorhdr` shape, and one such directory, dated 2026-11-02,
# was found and removed later the same day. No trap can fix that, because
# nothing runs at a SIGKILL; the NEXT run can, so each run reaps the leftovers
# of earlier runs in the parent of its own $TMPD.
#
# What is NOT reaped: the cascade stages its nonce in `hdr` (L1 over a
# stdio-shim entry first in `l1stdiohdr`) and `observe` in `ohdr`/`odoorhdr`,
# and neither writes `rpc`, so a SIGKILL in the middle of one of their probes
# leaves a directory this signature never matches. Those modes delete their
# header after each probe, so the window is that probe's own. A `call` or `tools` directory killed before either nonce file was
# written holds no nonce, and is left alone too.
#
# A directory is removed only when ALL of these hold, and each test is written
# so that a doubt KEEPS the directory:
#   - its name is exactly `tmp.` plus 10 ASCII letters or digits: the default
#     `mktemp -d` template, the only name this script creates;
#   - it is not this run's own $TMPD;
#   - it is a directory and not a symlink. `rm` would remove a link without
#     following it, but the nonce files are named to `rm` FIRST (below), and
#     those paths WOULD be followed into a target that is not ours to judge;
#   - it is owned by the current user (`[ -O ]`): a shared /tmp holds other
#     users' directories under the same template. On Git for Windows the
#     default `noacl` mount probably makes `[ -O ]` true for every file
#     (unmeasured; the suite's Windows row reads UNMEASURED), so there the
#     protection against another user's directory is the per-user %TEMP% and
#     its NTFS ACLs, not this test. On BSD and macOS `mktemp -d` names
#     `tmp.` plus 8 characters, so the name test matches nothing and the
#     sweep reaps nothing there: the safe direction;
#   - it carries the verbs' signature: `rpc` and one of the two nonce files,
#     `vhdr` or `vdoorhdr`, are listed in it,
#     and every entry, dot-files included, is a regular file (not a symlink)
#     whose name is ONE word of `names` below: the `$TMPD/<name>` files this
#     script and its sourced call-tenant module write, plus `reapnow` and
#     `reapref`. A name is matched as a substring of that space-separated
#     list, so it must also be spelled only in the list's own alphabet; a name
#     with a space in it could otherwise span two words. Another program's
#     `mktemp -d` directory holds some other file, so it is left alone;
#   - no file in it was modified within `age` seconds (24 h). This script has
#     no hard upper bound on a run: CALL_TIMEOUT, PROBE_TIMEOUT, MINT_TIMEOUT
#     and the cascade's PROBE_TOTAL_BUDGET are each env-overridable with no
#     ceiling, and door resolution runs outside all of them (finding c368142e:
#     a cascade on a starved box printed nothing for 30 minutes). A day is 48
#     times that, so a running process does not leave every file in its $TMPD
#     unchanged for a day. A host suspend, a VM pause or a forward clock
#     correction longer than the bound CAN make a live run's $TMPD look stale,
#     and a peer may then reap it under that run. The run then fails loudly
#     rather than wrongly: its header or answer file is gone, so its curl
#     fails, and it reports a typed verdict (CARRIED_ANSWER_UNREAD says
#     verify by read).
#
# COST, bounded twice. On a starved Windows box a fork costs about 1 s and a
# stat about 22 ms (see __resolve_fleet_script), so a directory COUNT does not
# bound the time: one stale signature directory costs dozens of stats. So:
#   - at most `max` directories are examined per run, starting at a random
#     offset in the listing, so a TMPDIR crowded with other programs' `tmp.*`
#     directories cannot hide this script's leftovers behind the same first
#     hundred on every run;
#   - and no further directory is STARTED once `budget_ms`
#     ($COORD_REVIVE_REAP_BUDGET_MS, default 500) has passed since the sweep
#     began, read from bash's own $EPOCHREALTIME. Every run examines at least
#     one directory, which may be another program's, so a single run can reap
#     nothing; the random offset moves the window, so leftovers are reached
#     over successive runs. Whatever was judged stale before the budget ran
#     out is still removed: a sweep cut short reaps what it found instead of
#     leaving the next call to repeat the same work.
# Every test is a bash builtin, and the first stat, `[ -f "$d/rpc" ]`, is a
# cheap prefilter that rejects nearly every other program's directory at once
# (the listing below is what decides). So a TMPDIR holding no signature
# directory costs no fork. Bash has no builtin that reads an mtime, so `-nt`
# needs a reference file: ONE `touch -t` makes it, and only once a directory
# has passed every other test. Then ONE `rm` removes everything reaped.
#
# `touch -t [[CC]YY]MMDDhhmm[.SS]` is in POSIX touch
# (https://pubs.opengroup.org/onlinepubs/9799919799/utilities/touch.html);
# `-d @<epoch>` is a GNU extension. The timestamp comes from bash's own
# `printf %()T`, so there is no `date` fork, and both sides read the same TZ. A
# reference stamped with the CURRENT time would make every file look stale, so
# the reference is proved old before it is used: `reapnow` is created by a
# builtin redirection just BEFORE the touch, and the reference must exist and be
# older than it. A touch that is absent, or that ignored `-t`, leaves no
# reference or one at least as new as `reapnow`, and nothing is reaped. The
# comparison is with a file made before the touch, never with $TMPD: creating
# the reference updates $TMPD's mtime from a second clock read, which can land
# one tick later and let a current-time reference pass for an old one. `reapnow`
# and `reapref` are in `names` because they are written into $TMPD, and a later
# kill of THIS run must still leave a directory the next run can reap. `reapnow`
# is made by `printf`, not `:`: under POSIX mode a failed redirection on the
# special builtin `:` ends the whole script.
#
# NEVER FAILS THE RUN, AND IS SILENT. Its caller sends stderr to /dev/null and
# discards the status. It runs before any verdict exists, so it cannot change a
# verdict line or an exit code. It writes nothing to stdout, and stdout is NOT
# redirected at the call: a TERM that lands here runs cr_interrupted inside
# whatever redirection is active, and the cascade's stdout VERDICT must still
# reach the caller. Two caller-set shell options would break it, so either one
# makes it return at once. `failglob` turns an unmatched glob into an error that
# ends the whole SCRIPT (measured: bash 5.2 exits 1, not just this function).
# `nocasematch` would let a `VHDR` pass for `vhdr`. A set GLOBIGNORE could
# hide a foreign file from the listing, so that also returns at once.
#
# Every `*hdr` file of a reaped directory is named to `rm` BEFORE the
# directories. A kill in the middle of the `rm` then leaves no nonce in a
# directory that has lost the signature that would let a later run find it.
# The cost of that order: those paths resolve through `$d` when `rm` runs, so a
# `$d` swapped for a symlink after it was tested would have its target's `*hdr`
# files removed. Only a process of the same user can make that swap here (or
# another user, in a parent that is world-writable and not sticky).
cr_reap_stale_staging() {
  local age=86400 max=100 budget_ms=500
  local names=" bid-body bid-hdr body bootbody booterr boothdr build-procs ctl-body ctl-err ctl-hdr ctrlbody ctrlerr dat-body dat-err dat-hdr drainhdr envref.err err hdr l1stdiohdr l1stdiowhy merr nact-src obody ocode odoorhdr ohdr reapnow reapref rpc rpcerr sessinfo vbody vcode vdoorerr vdoorhdr vdoorurl verr vhdr webbody weberr webhdr "
  local alnum=ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789
  local word=abcdefghijklmnopqrstuvwxyz0123456789.-
  local parent own n i start d base sfx e en saw ref="" now stamp t0 tn
  local -a dirs=() ents=() reap=() nonces=()
  shopt -q failglob && return 0
  shopt -q nocasematch && return 0
  [ -z "${GLOBIGNORE:-}" ] || return 0
  # A $TMPD with no parent component names no directory to sweep.
  case "${TMPD:-}" in ?*/?*) ;; *) return 0 ;; esac
  case "${COORD_REVIVE_REAP_BUDGET_MS:-}" in
    ''|*[!0-9]*) ;;
    *) budget_ms=$(( 10#$COORD_REVIVE_REAP_BUDGET_MS )) ;;
  esac
  # Microseconds from $EPOCHREALTIME (bash 5); without it there is no budget
  # to keep, so nothing is swept.
  t0="${EPOCHREALTIME:-}"; t0="${t0/[.,]/}"
  case "$t0" in ''|*[!0-9]*) return 0 ;; esac
  parent="${TMPD%/*}"; own="${TMPD##*/}"
  dirs=( "$parent"/tmp.?????????? )
  n=${#dirs[@]}
  [ "$n" -gt 0 ] || return 0
  start=$(( (RANDOM * 32768 + RANDOM) % n ))
  for (( i = 0; i < n && i < max; i++ )); do
    if [ "$i" -gt 0 ]; then
      tn="${EPOCHREALTIME:-}"; tn="${tn/[.,]/}"
      case "$tn" in ''|*[!0-9]*) break ;; esac
      [ $(( (10#$tn - 10#$t0) / 1000 )) -lt "$budget_ms" ] || break
    fi
    d="${dirs[$(( (start + i) % n ))]}"
    base="${d##*/}"; sfx="${base#tmp.}"
    # An unmatched glob stays literal; its `?`s fail this test.
    [ "${#sfx}" -eq 10 ] || continue
    case "$sfx" in *[!$alnum]*) continue ;; esac
    [ "$base" != "$own" ] || continue
    [ -f "$d/rpc" ] || continue
    [ ! -L "$d" ] && [ -d "$d" ] && [ -O "$d" ] || continue
    # The listing must NAME rpc and a nonce file: a directory that cannot be
    # read lists nothing, and must not pass for one holding nothing foreign.
    ents=(); saw=""
    for e in "$d"/* "$d"/.[!.]* "$d"/..?*; do
      en="${e##*/}"
      case "$names" in
        *" $en "*)
          case "$en" in *[!$word]*) continue 2 ;; esac ;;
        *) if [ -e "$e" ] || [ -L "$e" ]; then continue 2; fi
           continue ;;  # an unmatched pattern, not an entry
      esac
      [ -f "$e" ] && [ ! -L "$e" ] || continue 2
      case "$en" in rpc|vhdr|vdoorhdr) saw="$saw $en " ;; esac
      ents+=( "$e" )
    done
    case "$saw" in *" rpc "*) ;; *) continue ;; esac
    case "$saw" in *" vhdr "*|*" vdoorhdr "*) ;; *) continue ;; esac
    if [ -z "$ref" ]; then
      now="${EPOCHSECONDS:-}"
      case "$now" in ''|*[!0-9]*) return 0 ;; esac
      printf -v stamp '%(%Y%m%d%H%M.%S)T' "$(( now - age ))" || return 0
      ref="$TMPD/reapref"
      { printf '' > "$TMPD/reapnow"; } || return 0
      command touch -t "$stamp" "$ref" || return 0
      [ -f "$ref" ] && [ "$ref" -ot "$TMPD/reapnow" ] || return 0
    fi
    for e in "${ents[@]}"; do
      [ "$e" -nt "$ref" ] && continue 2
    done
    for e in "${ents[@]}"; do
      case "${e##*/}" in *hdr) nonces+=( "$e" ) ;; esac
    done
    reap+=( "$d" )
  done
  [ "${#reap[@]}" -gt 0 ] || return 0
  command rm -rf -- "${nonces[@]}" "${reap[@]}"
  return 0
}

# Named loudly: every probe stages its auth header here, so a silent failure
# would surface later as AUTH_HEADER_STAGING_FAILED with an empty path — the
# symptom without the cause.
TMPD="$(mktemp -d)" || { echo "$DOOR_SCRIPT_NAME: ERROR: mktemp -d failed — cannot stage probe headers (LOCAL fault, not a coord verdict)." >&2; exit 127; }
# The cleanup ignores TERM/INT/HUP: a signal during the `rm` (a fork, ~1 s on a
# starved box) after a COMPLETED verb would otherwise run cr_interrupted with
# the last phase and print a false "not printed in full", exit 143.
trap 'trap "" TERM INT HUP; rm -rf "$TMPD"' EXIT
# AFTER the trap, so a signal during the reap still removes this run's $TMPD.
# stderr only: see cr_reap_stale_staging for why stdout stays where it is.
cr_reap_stale_staging 2>/dev/null || :

FAILS=()
DOORS_PROBED=0
LIVE_FILE=""
LIVE_URL=""
SEEN=""
# A suffix probe_door appends to its LIVE log line. Set around the nonce door's
# pre-tenant-check probe so that line reads as a transport probe, not a verdict.
PROBE_DOOR_TAG=""

# The verdict probe_door actually won with. `live_exit` prints it, so a
# qualified live verdict cannot reach the reader spelled as a bare LIVE.
LIVE_VERDICT="LIVE"

# is_live_verdict <verdict> — 0 iff this verdict means "this door works".
#
# THIS PREDICATE IS THE POINT OF THE WHOLE PHASE. There are now THREE live-class
# verdicts, and every one of them used to be a string that is not the literal
# "LIVE". A `[ "$verdict" = "LIVE" ]` anywhere in the caller silently drops two
# of the three on the floor and walks on to report DEAD over a door that just
# answered — the exact false-DEAD class this script exists to prevent, produced
# by the change that was meant to sharpen it. Every comparison in probe_door goes
# through here; none of them spells the literal any more.
#
#   LIVE                        the end-to-end tools/call answered isError:false
#   LIVE_APP_ERROR              …answered isError:true. The TOOL complained; the
#                               transport is proven. Still live.
#   PROXY_LIVE_E2E_UNVERIFIED   tools/list answered and the e2e probe did not run
#                               (disabled). Live as far as it was measured, and
#                               it says so instead of overstating.
#
# PROXY_LIVE_UPSTREAM_DEAD is deliberately NOT here despite the name: the proxy
# is live and no call can be carried over it, so it is a failure with an honest
# cause, not a door to hand the caller.
is_live_verdict() {
  case "$1" in
    LIVE|LIVE_APP_ERROR*|PROXY_LIVE_E2E_UNVERIFIED*) return 0 ;;
  esac
  return 1
}

# endpoint_hostport <url> — the host:port the URL resolves to, for the two
# per-ENDPOINT joins below. Deliberately coarser than seen_endpoint()'s (url,
# auth) signature: both properties below are about the PROCESS listening on that
# port, which every credential and every path under it shares.
endpoint_hostport() {
  local u="${1#*://}"
  printf '%s' "${u%%/*}"
}

# ----- the correlated-refresh short-circuit -----------------------------------
# Every canonical door on this fleet now points at the SAME runner port, so a
# device-JWT refresh makes ALL of them answer CREDENTIAL_REFRESHING together —
# each paying two probes and a 3s sleep for a fact the first one already
# established. Once one door has settled on CREDENTIAL_REFRESHING (settled = it
# still said so AFTER its own bounded retry), sibling doors on the same
# host:port share that upstream and are reported SKIPPED_SHARED_UPSTREAM_REFRESHING
# rather than re-probed.
#
# WHY "SETTLED" AND NOT "ONCE": a door that says CREDENTIAL_REFRESHING and then
# something else on the retry is not a withholding proxy, it is a WEDGE (below),
# and a wedge must not be collapsed into one skipped verdict — its evidence IS
# the mixed set. Only a door that answered 503 twice marks its upstream.
#
# It is a SKIP, not a verdict about the sibling, and it is named as one: nothing
# here observed that door, and the DEAD block prints it as unprobed.
REFRESHING_UPSTREAMS=""
NO_UPSTREAM_SKIP="${COORD_REVIVE_NO_UPSTREAM_SKIP:-}"
mark_upstream_refreshing() {
  local hp; hp="$(endpoint_hostport "$1")"
  [ -n "$hp" ] || return 0
  case "$REFRESHING_UPSTREAMS" in *"|$hp|"*) return 0 ;; esac
  REFRESHING_UPSTREAMS="${REFRESHING_UPSTREAMS}|$hp|"
}
upstream_is_refreshing() {
  [ -z "$NO_UPSTREAM_SKIP" ] || return 1
  local hp; hp="$(endpoint_hostport "$1")"
  [ -n "$hp" ] || return 1
  case "$REFRESHING_UPSTREAMS" in *"|$hp|"*) return 0 ;; esac
  return 1
}

# ----- the wedge detector -----------------------------------------------------
# SKILL.md has documented RUNNER_WEDGED since PR #259 and this script emitted the
# string NOWHERE — a table row promising a verdict the tool cannot produce, which
# is worse than no row: it sends a reader looking for output that will never
# arrive. This is that verdict, computed from probes the sweep already pays for.
#
# THE SHAPE: ONE endpoint answering on BOTH planes inside ONE sweep.
#   transport plane  TIMEOUT / CONNECT_REFUSED / UNREACHABLE — no HTTP status
#                    came back at all.
#   HTTP plane       a status line DID come back: 401-class, LIVE-class, 503,
#                    HTTP_200_NOT_MCP, TIMEOUT_UPSTREAM, any HTTP_<code>.
# No key fault and no config fault can produce both: a stale key 401s every time,
# a dead port refuses every time. Mixing them means the process is INTERMITTENTLY
# ACCEPTING — the runner is up and its HTTP surface is starved.
#
# Why it matters more than a nicer message: the default reading of the 401 in
# that set is "stale proxy key", whose remedy is a re-provision, which EVICTS a
# live peer's key. So on a wedge the ordinary advice actively worsens the
# incident. On RUNNER_WEDGED the re-provision advice is suppressed.
#
# TIMEOUT_UPSTREAM is read BEFORE TIMEOUT so it lands on the HTTP plane where it
# belongs: it is the proxy ANSWERING 504, not the proxy failing to answer. Get
# that order wrong and every stalled coord hop starts corroborating a wedge that
# is not happening.
WEDGE_TRANSPORT=""
WEDGE_HTTP=""
WEDGED_ENDPOINTS=""
verdict_plane() {
  case "$1" in
    TIMEOUT_UPSTREAM*)                                  echo http ;;
    TIMEOUT*|CONNECT_REFUSED*|UNREACHABLE*)             echo transport ;;
    LIVE|LIVE_APP_ERROR*|PROXY_LIVE_*|CREDENTIAL_REFRESHING*|HTTP_*) echo http ;;
    *UNAUTHORIZED*)                                     echo http ;;
    # A runner-credential refusal is an HTTP-plane ANSWER (the proxy replied
    # 401 out of its own state machine), exactly as a nonce 401 is. Leaving it
    # to the `none` arm would hide one half of a wedge from record_plane.
    RUNNER_CREDENTIAL_*)                                echo http ;;
    # The door ANSWERED; only this box failed to store it.
    CARRIED_ANSWER_UNREAD*)                             echo http ;;
    *)                                                  echo none ;;
  esac
}
# record_plane <url> <verdict> — accumulate one probe's plane against its
# endpoint and note the endpoint the moment it has answered on both.
# is_loopback_endpoint <host:port> — 0 for an endpoint served by a process on
# THIS box. The wedge verdict is a statement about THE RUNNER, which serves the
# coord-mcp proxy on its own loopback port; L3/L4 probe the PUBLIC coord host
# under several different credentials, and a 401 from one bearer beside a
# timeout from another there is ordinary internet, not a starved runner. Naming
# that RUNNER_WEDGED would be a confidently wrong verdict about a machine
# nobody measured — the one thing this script exists not to do.
#
# STATED LIMIT: a runner reached over a non-loopback address is therefore never
# reported wedged. That is the safe direction (a missed wedge costs a diagnosis;
# a fabricated one costs a live peer's key), and on this fleet the proxy is
# always loopback.
is_loopback_endpoint() {
  case "${1%%:*}" in
    127.*|localhost|"[::1]"|::1) return 0 ;;
  esac
  return 1
}
record_plane() {
  local hp plane
  hp="$(endpoint_hostport "$1")"
  [ -n "$hp" ] || return 0
  is_loopback_endpoint "$hp" || return 0
  plane="$(verdict_plane "$2")"
  case "$plane" in
    transport) case "$WEDGE_TRANSPORT" in *"|$hp|"*) ;; *) WEDGE_TRANSPORT="${WEDGE_TRANSPORT}|$hp|" ;; esac ;;
    http)      case "$WEDGE_HTTP" in      *"|$hp|"*) ;; *) WEDGE_HTTP="${WEDGE_HTTP}|$hp|" ;; esac ;;
    *)         return 0 ;;
  esac
  case "$WEDGE_TRANSPORT" in *"|$hp|"*) ;; *) return 0 ;; esac
  case "$WEDGE_HTTP" in      *"|$hp|"*) ;; *) return 0 ;; esac
  case " $WEDGED_ENDPOINTS " in *" $hp "*) return 0 ;; esac
  WEDGED_ENDPOINTS="$WEDGED_ENDPOINTS $hp"
}

# ----- the RUNNER-CREDENTIAL fact, carried to the Next: line -------------------
# classify() runs inside a command substitution, so anything it learns dies with
# that subshell — the same reason record_plane() is called by the PARENT beside
# it rather than from inside. This records the one fact the closing advice has
# to branch on: a door answered 401 because THIS RUNNER's coord credential is
# dead, not because the nonce it was handed is.
#
# It is deliberately about a POSTURE and not an endpoint. Every loopback door on
# this box is served by the same runner process, so one runner-credential answer
# settles it for all of them; a second door repeating it adds nothing.
RUNNER_CREDENTIAL_POSTURE=""
note_runner_credential() {
  case "$1" in
    RUNNER_CREDENTIAL_*) ;;
    *) return 0 ;;
  esac
  [ -z "$RUNNER_CREDENTIAL_POSTURE" ] || return 0
  # "RUNNER_CREDENTIAL_EXPIRED (…)" -> "expired". The verdict word is the
  # authority here, not the body: classify() has already read the body and
  # settled the posture, including the UNSTATED arm.
  RUNNER_CREDENTIAL_POSTURE="$(printf '%s' "${1%% *}" | sed 's/^RUNNER_CREDENTIAL_//' | tr '[:upper:]' '[:lower:]')"
}

# runner_credential_known_dead — 0 when THIS sweep has already measured that the
# runner cannot present a coord credential: a loopback door SETTLED on
# CREDENTIAL_REFRESHING (503 twice, see mark_upstream_refreshing) or answered
# RUNNER_CREDENTIAL_<POSTURE> (note_runner_credential). Both are recorded in this
# PARENT shell by probe_door, never inside classify()'s subshell. The answer
# names which fact, for the one line that uses it.
#
# Its one consumer is the L5 gate. In this state every runner-served rung (L1,
# L2, L4 sources 3 and 4) is carrying the same dead credential, and they spend
# the sweep budget before L5 is reached - so the one runner-independent door was
# reported SKIPPED_BUDGET_EXCEEDED in exactly the state it exists for. Measured
# 2026-10-07 on one fleet device (32 h stranded; coord findings e70fd8cf and
# 4d5a024f, dossier runner-coord-credential-stranded): a default-budget run
# never reached L5, a 600 s run reached it LIVE.
#
# A TIMEOUT is deliberately NOT in the predicate. A hang says nothing about the
# credential, and a slow, saturated box is exactly what the budget bounds.
runner_credential_known_dead() {
  if [ -n "$RUNNER_CREDENTIAL_POSTURE" ]; then
    printf 'a loopback door answered RUNNER_CREDENTIAL_%s' \
      "$(printf '%s' "$RUNNER_CREDENTIAL_POSTURE" | tr '[:lower:]' '[:upper:]')"
    return 0
  fi
  # LOOPBACK entries only. mark_upstream_refreshing records any door that
  # settled on a 503, and classify() reads a bare 503 as CREDENTIAL_REFRESHING
  # on every rung - so coord itself answering 503 at L3/L4 would otherwise be
  # blamed on the runner's credential.
  local hp loop=""
  for hp in $(printf '%s' "$REFRESHING_UPSTREAMS" | tr '|' ' '); do
    is_loopback_endpoint "$hp" && loop="${loop:+$loop, }$hp"
  done
  if [ -n "$loop" ]; then
    printf 'a loopback door settled on CREDENTIAL_REFRESHING (%s)' "$loop"
    return 0
  fi
  return 1
}

# ----- the sweep's time bound -------------------------------------------------
# $SECONDS is NOT monotonic. bash derives it from the wall clock, so a clock step
# moves it: measured 2026-10-21 on bash 5.2.37, an LD_PRELOAD shim stepping
# CLOCK_REALTIME back 2 s during `sleep 3` made $((SECONDS - T0)) read 1 (3
# without the shim). A backward step during probe_door's 3 s retry sleep then
# leaves real time spent and the budget unspent; a forward step skips doors that
# had time left (plan 2026-10-21-ccfg-door-sweep-l5-exempt-mutant-control-reds-
# unrelated-prs). So the budget reads /proc/uptime, the kernel's boot-relative
# clock that no wall-clock step moves (Linux, measured; WSL2 is the same kernel; MSYS2/Git Bash
# emulates the file and is expected, NOT measured, to be step-free), and falls back to $SECONDS only where that file is
# unreadable (macOS) - there a clock step still moves the budget. The read is
# the `read` builtin, so the bound still costs no subprocess.
# $COORD_REVIVE_UPTIME_FILE overrides the path FOR TESTS ONLY: the door-sweep
# selftest points it at a frozen file to prove the budget follows it.
# The budget is sampled BETWEEN doors, never inside a request: killing a probe
# mid-flight would leave a door with no verdict at all, which is the
# undifferentiated silence this script replaces.
PROBE_UPTIME_FILE="${COORD_REVIVE_UPTIME_FILE:-/proc/uptime}"
# uptime_cs — 0 and UPTIME_CS = the monotonic clock in centiseconds; 1 when the
# file is unreadable or not the `<seconds>.<fraction> ...` shape.
uptime_cs() {
  UPTIME_CS=""
  local up="" rest int frac
  { read -r up rest < "$PROBE_UPTIME_FILE"; } 2>/dev/null || [ -n "$up" ] || return 1
  int="${up%%.*}"
  case "$up" in *.*) frac="${up#*.}" ;; *) frac="" ;; esac
  case "$int" in ""|*[!0-9]*) return 1 ;; esac
  case "$frac" in *[!0-9]*) return 1 ;; esac
  frac="${frac}00"
  UPTIME_CS=$((10#$int * 100 + 10#${frac:0:2}))
}
# budget_mark_t0 — start the sweep budget on BOTH clocks.
budget_mark_t0() {
  PROBE_BUDGET_T0=$SECONDS
  if uptime_cs; then PROBE_MONO_T0=$UPTIME_CS; else PROBE_MONO_T0=""; fi
}
# budget_elapsed — sets BUDGET_ELAPSED_WALL (whole seconds by $SECONDS),
# BUDGET_ELAPSED_MONO (`<s>.<cs>s` by /proc/uptime, or UNAVAILABLE) and
# BUDGET_ELAPSED_CS, the centiseconds the budget is judged on: the monotonic
# reading when both of its samples were readable, else $SECONDS.
budget_elapsed() {
  BUDGET_ELAPSED_WALL=$((SECONDS - PROBE_BUDGET_T0))
  if [ -n "$PROBE_MONO_T0" ] && uptime_cs; then
    BUDGET_ELAPSED_CS=$((UPTIME_CS - PROBE_MONO_T0))
    local cs=$((BUDGET_ELAPSED_CS % 100))
    [ "$cs" -lt 10 ] && cs="0$cs"
    BUDGET_ELAPSED_MONO="$((BUDGET_ELAPSED_CS / 100)).${cs}s"
  else
    BUDGET_ELAPSED_CS=$((BUDGET_ELAPSED_WALL * 100))
    BUDGET_ELAPSED_MONO="UNAVAILABLE"
  fi
}
budget_mark_t0
BUDGET_TRIPPED=""
DOORS_SKIPPED=0
budget_left() {
  budget_elapsed
  [ "$BUDGET_ELAPSED_CS" -lt $((PROBE_TOTAL_BUDGET * 100)) ]
}
# budget_skip <label> <name> — 0 (and records the skip) when the budget is gone.
budget_skip() {
  budget_left && return 1
  record_budget_skip "$1" "$2"
}
# record_budget_skip <label> <name> — record a skip the caller already decided
# on (the L5 gate decides once, so its witness line and its skip cannot disagree).
record_budget_skip() {
  BUDGET_TRIPPED=1
  DOORS_SKIPPED=$((DOORS_SKIPPED + 1))
  local v="SKIPPED_BUDGET_EXCEEDED (the ${PROBE_TOTAL_BUDGET}s sweep budget was spent before this door was reached, so it was NOT probed. UNKNOWN, never dead - raise \$COORD_REVIVE_TOTAL_BUDGET to reach it)"
  echo "$1: $2 -> $v" >&2
  FAILS+=("$1 $2: $v")
  return 0
}

# seen_door <path> — 0 if this door was already probed (canonical-path dedup,
# so a symlinked/re-spelled path can't burn extra probes); records it otherwise.
#
# Under Git Bash `realpath` does not settle ONE spelling for a file:
#   * a path that crosses no link comes back in the spelling it was handed --
#     L1's $OWN is built from $PWD (`/d/x`, `/tmp/x`), while L2's glob is built
#     from $ROOT, which is drive-spelled both when `git rev-parse
#     --path-format=absolute --git-common-dir` finds it (`D:/x/.git`) and when
#     $QONTINUI_ROOT sets it (`C:\Users\...\x`);
#   * a path that crosses a link (a junction) comes back as the TARGET in POSIX
#     spelling (`/tmp/.../real/...`) even when it was handed `C:/...`.
# Left alone, one file realpaths to two strings and L2 re-reads a door already
# seen. So a `/`-leading answer is re-spelled with `cygpath -m`; a drive-spelled
# answer costs no fork, and where cygpath is absent nothing changes.
#
# `-m` (C:/x), NOT `-u`: `-u` maps through the MSYS mount table, and with /tmp
# mounted over the user Temp, `C:/Program Files/Git/tmp/x` and
# `C:/Users/<u>/AppData/Local/Temp/x` BOTH print `/tmp/x` -- two different files
# would dedup into one and the second door would never be read. `-m` keeps the
# drive path. Paths that differ only in case are deliberately not folded.
# Pinned by door-sweep-timeout-selftest.py property 10 (a junction fixture, with
# a copy of this script that lacks the re-spell line as its mutant).
seen_door() {
  local rp
  rp="$(realpath "$1" 2>/dev/null || printf '%s' "$1")"
  case "$rp" in /*) if command -v cygpath >/dev/null 2>&1; then rp="$(cygpath -m "$rp" 2>/dev/null || printf '%s' "$rp")"; fi ;; esac
  case "$SEEN" in *"|$rp|"*) return 0 ;; esac
  SEEN="${SEEN}|$rp|"
  return 1
}

# seen_endpoint <url> <header-name> <header-value> — 0 if this DOOR was already
# probed, 1 (and counted) if it is new.
#
# seen_door() above dedups by canonical PATH. That is the right guard for the
# SAME file reached twice through the glob, and it is the wrong guard for N
# DISTINCT files that all name ONE door: every session's workdir gets its own
# .mcp.json, so a workspace with 22 checkouts can hand this sweep 22 readable
# files carrying the SAME url+nonce. Path-dedup passes all 22, we pay 22 probe
# budgets against one endpoint, and the DEAD line then reports "22 probeable
# doors" — which reads as 22 independent pieces of evidence when it is one door
# probed 22 times. That inflated count is what makes a single flaky probe look
# corroborated.
#
# The signature is (url, header-name, header-value) reduced through cksum, so
# the accumulator never carries key material even though the inputs do. cksum
# is POSIX and present wherever this script already assumes sh + curl. A hash
# COLLISION would merge two doors (under-probe by one) and is vastly less likely
# than the miscount it prevents; an UNUSABLE signature is handled separately
# below and must never skip — see the fail-open guard.
DISTINCT_DOORS=0
SEEN_ENDPOINTS=""
seen_endpoint() {
  local sig
  sig="$(printf '%s\n%s\n%s' "$1" "$2" "$3" | cksum 2>/dev/null | awk '{print $1}')"
  # FAIL OPEN, never closed. If cksum is missing, errors, or (on a padding
  # implementation) yields a non-numeric field, $sig is empty — and an empty
  # signature makes the accumulator "||", after which the pattern *"||"* matches
  # for EVERY later call and every genuinely distinct door is skipped. The script
  # runs under `set -u` only, so nothing else would catch it, and the failure
  # prints "same door as an earlier candidate" for doors that are not the same
  # one and then VERDICT: DEAD — the false-DEAD this file exists to prevent.
  # Under-probing is NOT the safe direction here (that reasoning holds only for a
  # hash COLLISION, ~5e-8 at this N); an unusable signature must probe, not skip.
  case "$sig" in ''|*[!0-9]*) DISTINCT_DOORS=$((DISTINCT_DOORS + 1)); return 1 ;; esac
  case "$SEEN_ENDPOINTS" in *"|$sig|"*) return 0 ;; esac
  SEEN_ENDPOINTS="${SEEN_ENDPOINTS}|$sig|"
  DISTINCT_DOORS=$((DISTINCT_DOORS + 1))
  return 1
}

# curl_path <file> — the spelling of $file that CURL can open. Git Bash's
# mktemp hands out a POSIX path (/tmp/…) that a native curl.exe cannot open
# when MSYS pathconv is off (MSYS_NO_PATHCONV=1 sessions); hand it the Windows
# spelling instead. Same treatment, same reason, as the auth header in
# scripts/coord-acting-bearer.sh.
curl_path() {
  if command -v cygpath >/dev/null 2>&1; then cygpath -w "$1"; else printf '%s' "$1"; fi
}

# probe_door <label> <name> <url> <header-name> <header-value> [unauth-wording]
# NOTE for future callers: the retry case below prefix-matches CREDENTIAL_REFRESHING*
# and TIMEOUT*, and [unauth-wording] is CALLER-SUPPLIED and reaches classify() as a
# verdict. A caller whose wording begins with either prefix would silently acquire a
# retry. Keep unauth wordings starting with their own distinct token.
#
# THAT HAZARD IS NOW WORSE, so the rule is stricter: is_live_verdict() matches
# LIVE (exact), LIVE_APP_ERROR* and PROXY_LIVE_E2E_UNVERIFIED*. An unauth wording
# beginning with any of those would make a 401 read as a WORKING DOOR — a false
# LIVE, which is the one failure worse than the false DEADs the rest of this file
# guards against. Every existing wording starts with its own *_UNAUTHORIZED
# token; keep it that way.
# Max 2 attempts; attempt 2 ONLY on the retry-safe verdicts CREDENTIAL_REFRESHING
# and TIMEOUT. Returns 0 on any LIVE-CLASS verdict (is_live_verdict), NOT on the
# literal string "LIVE" — there are three of them now and comparing to the
# literal drops two on the floor.
#
# TWO STAGES since plan 2026-08-06-coord-mcp-post-remediation-plan Phase 1:
#   1. tools/list  proves the PROXY (local hop, nonce, JSON-RPC framing).
#   2. tools/call coord_query_identity {}  proves COORD is behind it. Runs only
#      when stage 1 said LIVE, self-bounded at 2 attempts (the second only on
#      PROXY_LIVE_UPSTREAM_DEAD / TIMEOUT / CREDENTIAL_REFRESHING), and it
#      SUPPRESSES the outer retry once it has run, so a door costs at most 3
#      requests: 2 tools/list, or 1 tools/list + 2 tools/call.
# Skipping stage 2 ($COORD_REVIVE_E2E=0) yields PROXY_LIVE_E2E_UNVERIFIED, never
# a bare LIVE.
#
# WHY TIMEOUT RETRIES (2026-09-02). A curl exit 28 is the one probe outcome that
# says nothing about the door: it says this box did not get an answer inside
# $PROBE_TIMEOUT. The fleet already diagnosed exactly this for the L4 mint and
# fixed it THERE ONLY — MINT_TIMEOUT went 15s -> 60s on 2026-08-31 because
# /health on this same runner samples 296ms..10120ms and a 15s budget was "enough
# to turn a slow-but-healthy runner into VERDICT: DEAD". The probe budget that
# gates the whole L1/L2 sweep was left at 15s with NO retry — the shorter budget
# on the more frequent call. Measured consequence (finding 4e8bcd86): a session
# swept its candidates, hit a loaded box, concluded "NO LIVE LOOPBACK DOOR",
# published that in a merged PR body, and the door answered HTTP 200 on the very
# next attempt.
#
# WORST-CASE WALL-CLOCK, stated as the 2026-07-27 retry plan requires. Per
# TIMING-OUT door: 2 * $PROBE_TIMEOUT + 3s sleep = 33s at the 15s default (was
# 15s). Only a door that times out TWICE pays it; every other verdict still
# costs one attempt. The sweep's TOTAL budget nonetheless falls, because the
# (url, auth) dedup in seen_endpoint() collapses N files naming one door to ONE
# probe — the case that produced the 22-candidate sweeps this bound is measured
# against. Bounded exactly as CREDENTIAL_REFRESHING is: one extra attempt, one
# sleep 3, no loops.
# ----- The transport-rung vocabulary (plan
# 2026-09-20-first-rung-coord-reachability-is-unmeasured-then-unfixed) --------
# Every value below is a member of qontinui-runner
# `src-tauri/src/session/coord_transport_rung.rs` `TRANSPORT_RUNGS`; check #89
# (the config repo's transport-declaration lint) pins that. A door this script
# probes is either the loopback proxy (L1/L2, and L4's in-process nonce mint)
# or coord's remote MCP door (L3/L4 bearers against ${COORD_URL}/mcp) - so the
# rung is a property of the URL, not of which label reached it.
probe_rung_for_url() {
  if is_loopback_endpoint "$(endpoint_hostport "$1")"; then printf 'loopback_proxy'; else printf 'remote_mcp'; fi
}

# REFUSED_RUNGS: the rungs this run PROBED and was refused by, in order, each
# once - the `x-qontinui-transport-attempted` value live_exit declares. A
# SKIPPED door is not in it: nothing asked it, so nothing refused.
REFUSED_RUNGS=""
note_refused_rung() {
  case ",$REFUSED_RUNGS," in
    *",$1,"*) ;;
    *) REFUSED_RUNGS="${REFUSED_RUNGS:+$REFUSED_RUNGS,}$1" ;;
  esac
}

# declared_rung_for_transport <live_exit transport> -> the TRANSPORT_RUNGS value
# a caller declares when it re-issues over that LIVE door, or nothing for the
# web host (it is not a coord door and carries no coord call to declare).
declared_rung_for_transport() {
  case "$1" in
    loopback-proxy|loopback-proxy-minted|loopback-stdio-credential) printf 'loopback_proxy' ;;
    https-acting-bearer|https-device-jwt*) printf 'remote_mcp' ;;
    https-bootstrap-agent-jwt) printf 'bootstrap_credential' ;;
  esac
}

# The auth header travels via a private tmp file (curl -H @file), never argv —
# keys must not be visible in the machine-wide process list.
probe_door() {
  local label="$1" name="$2" url="$3" hname="$4" hvalue="$5" unauth="${6:-}"
  local attempt code ce verdict curlerr hdrpath bodypath e2e_ran e2e_attempt skipv
  local hdrfile="$TMPD/hdr" bodyfile="$TMPD/body" errfile="$TMPD/err"
  # TWO between-door checks, both BEFORE any request. Each is a SKIP with a named
  # reason, never a verdict about the door: nothing here observed it.
  if budget_skip "$label" "$name"; then return 1; fi
  if upstream_is_refreshing "$url"; then
    DOORS_SKIPPED=$((DOORS_SKIPPED + 1))
    skipv="SKIPPED_SHARED_UPSTREAM_REFRESHING (a sibling door on $(endpoint_hostport "$url") already settled on CREDENTIAL_REFRESHING after its own retry, and this door shares that upstream process - re-probing it would spend another $((2 * PROBE_TIMEOUT + 3))s to learn the same fact. NOT a verdict about this door: it was not probed. Set \$COORD_REVIVE_NO_UPSTREAM_SKIP=1 to probe every sibling anyway)"
    echo "$label: $name -> $skipv" >&2
    FAILS+=("$label $name: $skipv")
    return 1
  fi
  # Register the endpoint for the DISTINCT count regardless of rung. L1/L2 have
  # already called this (so it returns 0 and does not double count); L3/L4 have
  # not, and without it $DISTINCT_DOORS would count only the loopback rungs while
  # $DOORS_PROBED counted every rung — two different populations printed side by
  # side in the DEAD line, which produced "1 probe(s) across 0 distinct door(s)".
  seen_endpoint "$url" "$hname" "$hvalue" || :
  door_url_note "$label" "$name" "$url"
  # Braces so 2>/dev/null is in effect for the redirection failure itself —
  # `printf > file 2>/dev/null` applies redirections left to right, so the
  # shell's "cannot create" reaches the console before the suppression does.
  # The probe DECLARES itself as a probe (plan
  # 2026-09-20-first-rung-coord-reachability-is-unmeasured-then-unfixed,
  # Phase 2): reporter-step `probe`, which coord's fold excludes once that
  # plan's Phase 3 coord half lands (its `reporter_step IS DISTINCT FROM
  # 'probe'` filter). That filter is applied at READ time, so from the moment
  # it is deployed it excludes every probe row, including rows written before
  # it; until then a probe row can class a session degraded, which is why the
  # change that added this line is merge-ordered after it. A probe is
  # not a coord read, and counting a diagnostic sweep's refused rungs as
  # degraded READS would inflate the metric for every session that merely
  # diagnosed. The transport is the rung the door IS, not the one it answered.
  {
    printf '%s: %s\n' "$hname" "$hvalue"
    printf 'x-qontinui-transport: %s\n' "$(probe_rung_for_url "$url")"
    printf 'x-qontinui-reporter: coord-revive\n'
    printf 'x-qontinui-reporter-step: probe\n'
  } 2>/dev/null > "$hdrfile"
  # An EMPTY header file is the dangerous failure: curl would send the request
  # with no credential, coord would answer 401, and classify() would call that
  # a stale/evicted proxy key — a confidently wrong verdict about a door that
  # is fine. Catch the local fault here instead, and never probe unauthenticated.
  if [ ! -s "$hdrfile" ]; then
    verdict="AUTH_HEADER_STAGING_FAILED (could not write the header file under $TMPD - LOCAL fault, says nothing about coord)"
    echo "$label: $name -> $verdict" >&2
    FAILS+=("$label $name: $verdict")
    return 1
  fi
  hdrpath="$(curl_path "$hdrfile")"
  # The BODY file needs the same spelling for the same reason. `-o` is opened by
  # the native curl.exe, not by bash, so under an inherited MSYS_NO_PATHCONV=1
  # the POSIX "$TMPD/body" is passed through unconverted and Windows resolves it
  # against the drive root. Two outcomes, both bad: if that directory does not
  # exist curl dies with exit 23 ("client returned ERROR on write") having
  # written nothing; if it DOES (mktemp -d under /tmp -> D:\tmp, which exists on
  # this fleet) curl exits 0, reports the right http_code, and writes the body to
  # a file bash never reads — silent. Either way the file bash reads is EMPTY, so
  # classify() sees no body for a real HTTP 200 and returns HTTP_200_NOT_MCP
  # ("treat as dead") — a confidently wrong DEAD verdict about a LIVE door,
  # which is the worst output this script can produce (SKILL.md sells the DEAD
  # line as honest blocked-evidence). curl_path existed here already and was
  # applied to the header only; PR #171 fixed the identical omission in
  # pr-status.sh after a live A/B surfaced it.
  bodypath="$(curl_path "$bodyfile")"
  e2e_ran=""
  for attempt in 1 2; do
    DOORS_PROBED=$((DOORS_PROBED + 1))   # ATTEMPTS, not doors — the DEAD line says "probe(s)"
    : > "$bodyfile"
    : > "$errfile"
    # -S keeps curl's own diagnosis (e.g. "Failed to open/read local data")
    # available instead of discarded: it lands in $errfile, off the console for
    # expected failures, and is folded into every non-LIVE verdict below.
    code=$(curl -sS -o "$bodypath" -w '%{http_code}' \
      --connect-timeout "$PROBE_CONNECT_TIMEOUT" -m "$PROBE_TIMEOUT" \
      -X POST "$url" -H "Content-Type: application/json" \
      -H "@$hdrpath" -d "$RPC_LIST" 2>"$errfile")
    ce=$?
    verdict="$(classify "$ce" "$code" "$(cat "$bodyfile" 2>/dev/null)" "$PROBE_CONNECT_TIMEOUT" "$PROBE_TIMEOUT" "$(cat "$errfile" 2>/dev/null)" ${unauth:+"$unauth"})"
    record_plane "$url" "$verdict"
    note_runner_credential "$verdict"

    # ----- STAGE 2: the END-TO-END probe ---------------------------------------
    # A bare LIVE here means only that the PROXY framed a tools/list. Spend one
    # more cheap read to find out whether coord is behind it, and downgrade the
    # verdict to PROXY_LIVE_E2E_UNVERIFIED when that read is not run — an
    # unqualified LIVE this script has not earned is the same overstatement the
    # PARTIAL machinery exists to prevent, one layer down.
    if [ "$verdict" = "LIVE" ]; then
      verdict="PROXY_LIVE_E2E_UNVERIFIED (the proxy framed a tools/list over this door, and the end-to-end tools/call was NOT run (\$COORD_REVIVE_E2E=0). The local hop, the nonce and the framing are proven; whether coord answers behind them is UNMEASURED)"
      if [ "$PROBE_E2E" != "0" ]; then
        e2e_ran=1
        # Self-bounded exactly as the outer loop is: 2 attempts, one 3s sleep, no
        # loops. Because it bounds itself, the OUTER retry is suppressed once this
        # stage has run — otherwise a stalled coord hop would buy a second full
        # tools/list that answers a question already answered.
        for e2e_attempt in 1 2; do
          DOORS_PROBED=$((DOORS_PROBED + 1))
          : > "$bodyfile"
          : > "$errfile"
          code=$(curl -sS -o "$bodypath" -w '%{http_code}' \
            --connect-timeout "$PROBE_CONNECT_TIMEOUT" -m "$PROBE_TIMEOUT" \
            -X POST "$url" -H "Content-Type: application/json" \
            -H "@$hdrpath" -d "$RPC_E2E" 2>"$errfile")
          ce=$?
          verdict="$(classify "$ce" "$code" "$(cat "$bodyfile" 2>/dev/null)" "$PROBE_CONNECT_TIMEOUT" "$PROBE_TIMEOUT" "$(cat "$errfile" 2>/dev/null)" ${unauth:+"$unauth"})"
          record_plane "$url" "$verdict"
          note_runner_credential "$verdict"
          if [ "$e2e_attempt" = "1" ]; then
            case "$verdict" in
              PROXY_LIVE_UPSTREAM_DEAD*|TIMEOUT*|CREDENTIAL_REFRESHING*)
                echo "$label: $name -> $verdict [e2e attempt 1/2, re-probing once]" >&2
                sleep 3; continue ;;
            esac
          fi
          break
        done
      fi
    fi

    # UNREACHABLE and the TLS/DNS exits are exactly where a bare exit number is
    # not yet a cause, and the invariant above says every path must name one.
    if ! is_live_verdict "$verdict"; then
      curlerr=$(tr -d '\r' < "$errfile" 2>/dev/null | tr '\n' ' ' | sed -E 's/[[:space:]]+/ /g; s/^ //; s/ $//')
      [ -n "$curlerr" ] && verdict="$verdict [curl: $curlerr]"
    fi
    # EVERY live-class verdict wins the door. A literal `= "LIVE"` here would
    # drop LIVE_APP_ERROR and PROXY_LIVE_E2E_UNVERIFIED and walk on to report
    # DEAD over a door that answered — read is_live_verdict's header.
    if is_live_verdict "$verdict"; then
      rm -f "$hdrfile"
      echo "$label: $name -> $verdict ($url)${PROBE_DOOR_TAG:+ $PROBE_DOOR_TAG}" >&2
      LIVE_FILE="$name"
      LIVE_URL="$url"
      LIVE_VERDICT="$verdict"
      # The header pair the LIVE door answered to, kept for the floor claim's
      # control read (Phase 2). Never printed; staged into a private file there
      # exactly as it was here.
      LIVE_HNAME="$hname"
      LIVE_HVALUE="$hvalue"
      return 0
    fi
    echo "$label: $name -> $verdict [probe $attempt/2]" >&2
    if [ -z "$e2e_ran" ]; then
      case "$verdict" in
        CREDENTIAL_REFRESHING*|TIMEOUT*) if [ "$attempt" = "1" ]; then sleep 3; continue; fi ;;
      esac
    fi
    break
  done
  rm -f "$hdrfile"
  # SETTLED, i.e. after this door's own retry — see mark_upstream_refreshing.
  case "$verdict" in
    CREDENTIAL_REFRESHING*) mark_upstream_refreshing "$url" ;;
  esac
  note_refused_rung "$(probe_rung_for_url "$url")"
  FAILS+=("$label $name: $verdict")
  return 1
}

# read_cfg <file> -> sets CFG_URL/CFG_KEY; 1 unless proxy-shaped coord-mcp entry
# Feed jq via STDIN — bash opens the file, so no path ever crosses to the NATIVE
# jq. Passing "$1" as an ARGUMENT fails under an inherited MSYS_NO_PATHCONV=1:
# the POSIX spelling reaches jq.exe unconverted, jq exits 2 "Could not open
# file", both vars come back EMPTY, and every candidate is then rejected as "no
# proxy-shaped coord-mcp entry". L1 and L2 probe ZERO doors and the cascade
# prints VERDICT: DEAD with a live door sitting there — the same false DEAD the
# --show-toplevel bug caused (check #6), reached by a different route. PR #171
# fixed this exact idiom in pr-status.sh's sweep.
#
# BOTH arms take the config on STDIN. The reason is the MSYS_NO_PATHCONV note
# above — a POSIX path passed as an ARGUMENT reaches a NATIVE jq.exe/python.exe
# unconverted and the open fails, emptying both vars for every candidate. It is
# NOT about keeping the key off argv: the key is this function's OUTPUT and
# leaves on stdout either way. Do not "simplify" back to a path argument.
#
# The python arm reads the file ONCE and prints url and key on two lines: this
# runs when the operator is already blocked, and L2 sweeps every sibling repo
# (~14 here), so one interpreter start per candidate instead of two halves the
# wait.
# BOTH header shapes are accepted, and the NAME the key was found under is
# returned in $CFG_KEY_HEADER so probe_door replays the config verbatim.
# Plan 2026-08-20-coord-mcp-reconnect-dcr-and-restart-orphaning Phase 2 moves the
# proxy nonce out of the custom `X-Coord-Mcp-Proxy-Key` header and into
# `Authorization: Bearer <nonce>` — because a custom header makes the MCP client
# attach an OAuth auth provider, so a stale-key 401 ESCALATES into discovery and
# then Dynamic Client Registration, which the runner 404s. The server keeps
# accepting the legacy header, so BOTH shapes exist on disk simultaneously and
# forever: configs are rewritten only on session spawn, never periodically.
# Reading only the legacy name would empty $CFG_KEY on exactly the configs the
# fix produces, and every candidate would then be rejected as "no proxy-shaped
# coord-mcp entry" — VERDICT: DEAD over a live door, the same false DEAD the
# MSYS_NO_PATHCONV bug caused, reached by a third route.
#
# `Authorization` WINS when both are present, mirroring the runner's own
# precedence in `coord_mcp_proxy_handler`, so the script probes with whatever the
# server would actually honour. The value is kept VERBATIM (the `Bearer ` prefix
# included) precisely so the replay is byte-identical to what the client sends.
# unstamped-floor-ok: the false-DEAD incidents above are history, not a live floor 2026-09-11
#
# ONE PARSE PER FILE (plan 2026-10-19-hook-spawn-rate-and-orphaned-processes,
# Phase 3). This function used to spend THREE jq runs on the proxy fields (url,
# key, then a `jq -e` for which header the key came from) and read_stdio_cfg a
# FOURTH on the same file, plus two `printf | sed | tr` pipelines per arm to
# split lines -- ~20 processes per .mcp.json on the jq arm, and `call` walks one
# per directory level. A watcher calling `coord-revive.sh call` every 45 s was
# a third of all process creation on the operator box (2026-10-19). parse_mcp_cfg now
# reads every field once; read_stdio_cfg takes the stdio half from the same
# parse when it is asked about the same file right after (find_own_cfg's
# order), and parses for itself otherwise.
#
# parse_mcp_cfg <file> -> sets _MC_URL, _MC_KEY, _MC_HDR, _MC_CRED, _MC_SHIM and
# _MC_FILE=<file>. Each field keeps the value rules its own read had: the jq arm
# evaluates the SAME expressions as the four separate runs did, each under its
# own `try`, so a malformed entry that broke one of those runs empties that
# field only; the python arm keeps the python reads' rules. _MC_HDR is the jq
# arm's `1`/`0` ("Authorization is non-empty"), or the python arm's header
# NAME, exactly what each arm decided before. A non-string value prints as JSON
# and a newline inside a value folds to a space, so no value can shift the
# line layout (such a value was never a usable url or nonce). Output ends in a
# literal `end` line; without it every field is EMPTY, which is what a failed
# reader produced before. Config on STDIN for the reason spelled out above.
parse_mcp_cfg() {
  local _out _l
  _MC_URL=""; _MC_KEY=""; _MC_HDR=""; _MC_CRED=""; _MC_SHIM=""; _MC_FILE="$1"
  if [ "$JSON_READER" = jq ]; then
    _out=$(jq -r '
      def one: if type == "string" then (split("\n") | join(" ")) else tojson end;
      (try (.mcpServers["coord-mcp"].url // "") catch "" | one),
      (try ((.mcpServers["coord-mcp"].headers // {}) as $h
            | if (($h.Authorization // "") | tostring) != "" then $h.Authorization
              else ($h["X-Coord-Mcp-Proxy-Key"] // "") end) catch "" | one),
      (try (if ((.mcpServers["coord-mcp"].headers.Authorization // "") | tostring) != ""
            then "1" else "0" end) catch "0"),
      ((try [ (.mcpServers // {}) as $s
        | if ($s | type) != "object" then empty else
          ($s["coord-mcp"] // null) as $c
          | if ($c | type) != "object" or (($c.command // "") | tostring) == ""
               or (($c.args // null) | type) != "array" then empty
            else ($c.args | map(tostring)) as $a
              | ([range(0; ($a | length) - 1) | select($a[.] == "--credential") | $a[. + 1]][0] // ""),
                ([$a[] | select(test("coord-mcp-shim\\.py$"))][0] // "")
            end
          end ] catch []) as $st
       | ($st[0] // "" | one), ($st[1] // "" | one)),
      "end"' < "$1" 2>/dev/null)
  else
    _out=$("$JSON_READER" -c 'import json,sys
try: d=json.load(sys.stdin)
except Exception: d=None
o=["","","","",""]
try:
    c=((d.get("mcpServers",{}) or {}).get("coord-mcp",{}) or {})
    h=(c.get("headers",{}) or {})
    authz=h.get("Authorization","") or ""
    legacy=h.get("X-Coord-Mcp-Proxy-Key","") or ""
    o[0]=c.get("url","") or ""
    o[1]=authz or legacy
    o[2]="Authorization" if authz else "X-Coord-Mcp-Proxy-Key"
except Exception: pass
try:
    s=d.get("mcpServers") if isinstance(d,dict) else None
    c=s.get("coord-mcp") if isinstance(s,dict) else None
    if isinstance(c,dict) and c.get("command") and isinstance(c.get("args"),list):
        a=[str(x) for x in c["args"]]
        o[3]=next((a[i+1] for i in range(len(a)-1) if a[i]=="--credential"),"")
        o[4]=next((x for x in a if x.endswith("coord-mcp-shim.py")),"")
except Exception: pass
for v in o: print(str(v).replace("\n"," "))
print("end")' < "$1" 2>/dev/null)
  fi
  # Split with parameter expansion: no `sed`/`tr` processes. The CR strip is
  # NOT redundant -- a NATIVE Windows jq/python writes CRLF, `$(...)` strips
  # only the trailing one, and a CR surviving into a url makes curl exit 3 with
  # http_code 000, which classify reports as UNREACHABLE: a false DEAD over a
  # live door, invisible on Linux. Every line is stripped here, once -- in a
  # plain assignment: inside an array `+=( … )` bash leaves a `$'\r'` in the
  # `${_l%…}` pattern unexpanded (measured, Git Bash 5.2), and the CR survives.
  local -a _f=()
  while [ -n "$_out" ]; do
    case "$_out" in
      *$'\n'*) _l="${_out%%$'\n'*}"; _out="${_out#*$'\n'}" ;;
      *)       _l="$_out"; _out="" ;;
    esac
    _l="${_l%$'\r'}"
    _f+=("$_l")
  done
  [ "${#_f[@]}" -ge 6 ] && [ "${_f[5]}" = end ] || return 0
  _MC_URL="${_f[0]}"; _MC_KEY="${_f[1]}"; _MC_HDR="${_f[2]}"
  _MC_CRED="${_f[3]}"; _MC_SHIM="${_f[4]}"
  return 0
}

read_cfg() {
  CFG_UNREADABLE=""
  parse_mcp_cfg "$1"
  CFG_URL="$_MC_URL"; CFG_KEY="$_MC_KEY"
  CFG_KEY_HEADER="X-Coord-Mcp-Proxy-Key"
  if [ "$JSON_READER" = jq ]; then
    [ -n "$CFG_KEY" ] && [ "$_MC_HDR" = 1 ] && CFG_KEY_HEADER="Authorization"
  else
    [ -n "$_MC_HDR" ] && CFG_KEY_HEADER="$_MC_HDR"
  fi
  case "$CFG_URL" in *"/coord-mcp"*) ;; *) return 1 ;; esac
  [ -n "$CFG_KEY" ] || return 1
  # Expand `${NAME:-default}` from THIS process's environment (see the
  # mcp-env-ref.sh sourcing above), so a runner env-ref config and its literal
  # twin carry the same key into probe_door AND into seen_endpoint's (url, key)
  # dedup. An unset no-default reference is refused with its typed reason in
  # $CFG_ENVREF_ERR - cfg_shape reports it - and nothing is sent.
  # The URL gate lives in the helper (mcp_expand_env_ref_for_url): only the
  # HOSTING runner's door (127.0.0.1 on $QONTINUI_RUNNER_API_PORT) reads the
  # environment; any other URL - off-box, or a walked-up / sibling file naming
  # another loopback door (finding e4c596d6) - resolves on the reference's
  # DEFAULT arm, so this session's nonce reaches no door but its own runner.
  CFG_ENVREF_ERR=""
  # The scratch file the expansion reports into must be writable BEFORE it is
  # named in a redirection: a redirection bash cannot open skips the command and
  # returns 1, which used to read as "no door here" and walk on to a FURTHER
  # .mcp.json - a different config, or NO_PROXY_CONFIG on a box that has a door
  # (coord finding ff263b4b, which records the 4-free-inode measurement).
  # CFG_UNREADABLE tells
  # find_own_cfg to stop instead.
  if ! { : > "$TMPD/envref.err"; } 2>/dev/null; then
    CFG_UNREADABLE="its coord-mcp entry could not be read: no scratch file could be written under $TMPD (a LOCAL resource fault - a full TMPDIR or no free inode)"
    return 1
  fi
  if ! mcp_expand_env_ref_for_url CFG_KEY "$CFG_URL" "$CFG_KEY" 2>"$TMPD/envref.err"; then
    CFG_ENVREF_ERR="$(head -n 1 "$TMPD/envref.err" 2>/dev/null)"
    CFG_ENVREF_FILE="$1"
    return 1
  fi
  [ -n "$CFG_KEY" ] || return 1
}

# cfg_shape <file> -> a precise one-line reason this file is not a probeable door.
#
# "missing/unreadable/other shape" collapsed three very different states into one
# message, and the STDIO one is not a defect at all: a session configured as
# {"mcpServers":{"coord":{"command":...}}} reaches coord through a CHILD PROCESS,
# so it exposes no loopback URL for this cascade to probe and never will. Calling
# that "other shape" sends the reader hunting a config bug that does not exist —
# and it hides the thing that actually matters, that such a session's NATIVE
# coord_* tools may be perfectly healthy while every door here is dead (see the
# SCOPE lines on the DEAD verdict).
#
# It also could not tell "no coord-mcp entry" from "entry present, key empty" —
# and the second is the stale/evicted nonce, the single most common condition
# this whole tool exists to name.
#
# Both readers emit a TOKEN and the wording lives in ONE place below, so the jq
# and python paths cannot drift apart the way two copies of a message always
# eventually do. The `type == "object"` guards are load-bearing, not defensive
# noise: on a half-written .mcp.json a non-object server value makes jq's
# `select(.command)` throw a RUNTIME error, and `jq -e` surfaces that as just
# another non-zero exit — so without the guard one malformed entry poisons the
# whole comprehension and a genuinely STDIO-shaped entry sitting after it is
# never seen.
cfg_shape_token() {
  if [ "$JSON_READER" = jq ]; then
    jq -r '
      def srv: (.mcpServers // {});
      if (srv | type) != "object" then "none"
      elif ([srv[] | select(type == "object") | select(has("command"))] | length) > 0 then "stdio"
      else
        (srv["coord-mcp"] // {}) as $c
        | (if ($c | type) == "object" then ($c.url // "") else "" end) as $u
        | if (($u | tostring) | contains("/coord-mcp")) then
            (($c.headers // {}) as $h
             | if (($h | type) == "object")
                  and (((($h["X-Coord-Mcp-Proxy-Key"] // "") | tostring) != "")
                       or ((($h.Authorization // "") | tostring) != ""))
               then "complete" else "stalekey" end)
          else "none" end
      end' < "$1" 2>/dev/null || echo badjson
  else
    "$JSON_READER" -c 'import json,sys
try: d=json.load(sys.stdin)
except Exception: print("badjson"); sys.exit(0)
srv=d.get("mcpServers")
if not isinstance(srv,dict): print("none"); sys.exit(0)
if any(isinstance(v,dict) and v.get("command") for v in srv.values()): print("stdio"); sys.exit(0)
c=srv.get("coord-mcp"); c=c if isinstance(c,dict) else {}
if "/coord-mcp" in (c.get("url") or ""):
    h=c.get("headers"); h=h if isinstance(h,dict) else {}
    print("complete" if ((h.get("X-Coord-Mcp-Proxy-Key") or "") or (h.get("Authorization") or "")) else "stalekey")
else:
    print("none")' < "$1" 2>/dev/null | tr -d '\r' || echo badjson
  fi
}

cfg_shape() {
  # read_cfg refused this file's key as an unexpandable env reference: that is
  # the precise reason, and the shape probe below would call it "complete".
  if [ -n "${CFG_ENVREF_ERR:-}" ] && [ "${CFG_ENVREF_FILE:-}" = "$1" ]; then
    echo "$CFG_ENVREF_ERR"
    return 0
  fi
  local tok
  [ -r "$1" ] || { echo "missing or unreadable"; return; }
  tok="$(cfg_shape_token "$1")"
  case "$tok" in
    stdio)
      echo "STDIO-shaped coord entry (command/args) - reaches coord via a child process, exposing no loopback URL this cascade can probe. NOT a defect, and says nothing about your native coord_* tools." ;;
    stalekey)
      echo "proxy-shaped coord-mcp entry IS present and its URL is fine, but it carries NEITHER an X-Coord-Mcp-Proxy-Key header NOR an Authorization header (stale/evicted key?)" ;;
    complete)
      # Unreachable from the cascade (cfg_shape only runs once read_cfg has
      # already rejected the file), but a diagnostic must never assert a cause it
      # has not tested — that is the habit this function exists to break.
      echo "proxy-shaped coord-mcp entry looks complete (URL + key both present) - if it was still rejected, read the per-door probe verdicts above for the real cause" ;;
    badjson)
      echo "not valid JSON" ;;
    *)
      echo "no proxy-shaped coord-mcp entry (needs .mcpServers[\"coord-mcp\"].url plus either an X-Coord-Mcp-Proxy-Key or an Authorization header)" ;;
  esac
}

# ----- The AXIS TABLE: what this run asked, and what it did not -------------
# A verdict is only as wide as the axes it was computed from. Ten recorded
# occurrences (dossier coord-transport-cascades-are-rooted-on-the-local-runner)
# probed ONE host-and-prefix, received a credential-shaped status, and
# generalised it to the capability -- honestly, by walking this cascade to its
# end. So the terminal VERDICT: token is now emitted FROM this table, never
# beside it. Every rung is a row over host x prefix x credential, and each row is
#   LIVE           -- the door this run stopped at
#   PROBED         -- asked, and answered something other than LIVE (the verdict
#                     tokens recorded for it follow in brackets, one per
#                     sub-source, so #785's four RUNNER_EVAL_* sub-verdicts read
#                     as L4 sub-rows)
#   SKIPPED        -- a skip was RECORDED (the sweep budget, an env opt-out)
#   UNPROBED       -- never reached, because a LIVE door above it short-circuited
#   NOT APPLICABLE -- a transport this script cannot reach at all (the session's
#                     own native coord_* tools)
# and DEAD is printable ONLY when every probeable row is PROBED. The rows are
# DERIVED from FAILS[] and the LIVE state rather than set by hand at each site,
# so a rung that gains a sub-source is in the table with no edit here.
# Plan 2026-09-06-coord-reachability-verdicts-omit-the-host-axis, Phase 2.
AXES_UNPROBED=""     # comma-separated keys of the rows that were SKIPPED or UNPROBED
LIVE_RUNG=""         # set by live_exit from its transport, before the table prints
axis_row_status_to() {
  # <var> <rung> -> sets <var> to LIVE | PROBED | SKIPPED | UNPROBED, from the
  # recorded outcomes. BUILTINS ONLY (printf -v, no echo through a `$( )`):
  # cr_interrupted calls it from a signal handler, where a fork would delay the
  # very line the handler exists to print.
  local __var="$1" rung="$2" f n=0 skipped=0
  if [ "${LIVE_RUNG:-}" = "$rung" ]; then printf -v "$__var" '%s' LIVE; return 0; fi
  for f in ${FAILS[@]+"${FAILS[@]}"}; do
    case "$f" in "$rung "*)
      n=$((n + 1))
      case "$f" in *": SKIPPED_"*) skipped=$((skipped + 1)) ;; esac ;;
    esac
  done
  if [ "$n" -eq 0 ]; then printf -v "$__var" '%s' UNPROBED
  elif [ "$skipped" -eq "$n" ]; then printf -v "$__var" '%s' SKIPPED
  else printf -v "$__var" '%s' PROBED; fi
}
axis_row_status() {
  # <rung> -> LIVE | PROBED | SKIPPED | UNPROBED on stdout (axis_row_status_to's
  # one derivation, for the callers that read it through a `$( )`).
  local __st
  axis_row_status_to __st "$1"
  echo "$__st"
}
axis_row_tokens() {
  # <rung> -> the verdict TOKENS recorded for it (the first word after the
  # door name), one per sub-source, deduplicated -- e.g. the L4 row reads
  # "env=ENV_UNSET file=DEVICE_JWT_UNAUTHORIZED ui-bridge-mint=RUNNER_EVAL_CSP_BLOCKED".
  local rung="$1" f name tok out=""
  for f in ${FAILS[@]+"${FAILS[@]}"}; do
    case "$f" in "$rung "*)
      name="${f#"$rung "}"; name="${name%%:*}"
      tok="${f#*: }"; tok="${tok%% *}"
      case "$name" in
        'device-jwt@$COORD_DEVICE_JWT') name="env" ;;
        device-jwt@*coord-device-jwt)   name="file" ;;
        nonce-mint*)                    name="nonce-mint" ;;
        mint@*|device-jwt@*source=*)    name="ui-bridge-mint" ;;
        web-host@*)                     name="web-host" ;;
        sibling-sweep@*)                name="sibling-sweep" ;;
      esac
      case " $out " in *" $name=$tok "*) ;; *) out="${out:+$out }$name=$tok" ;; esac ;;
    esac
  done
  printf '%s' "$out"
}
axes_block() {
  # Printed under EVERY terminal line -- LIVE, UNKNOWN, BUDGET_EXCEEDED and DEAD
  # alike -- because a LIVE that stopped at L1 has said nothing about the web
  # host either, and this table is what says so. Sets $AXES_UNPROBED; the
  # caller prints the `axes:` roster line beside its own verdict.
  local rung host prefix cred key st toks unprobed=""
  echo "AXES (host x prefix x credential -- what this run asked, and what it did not):"
  while IFS='|' read -r rung host prefix cred key; do
    st="$(axis_row_status "$rung")"
    toks="$(axis_row_tokens "$rung")"
    printf '  %-3s %-22s %-32s %-30s %s%s\n' "$rung" "$host" "$prefix" "$cred" "$st" "${toks:+  [$toks]}"
    case "$st" in SKIPPED|UNPROBED) unprobed="${unprobed:+$unprobed,}$key" ;; esac
  done <<'AXES'
L1|127.0.0.1 (loopback)|/coord-mcp|proxy-nonce (own .mcp.json/--credential)|L1-proxy-nonce
L2|127.0.0.1 (loopback)|/coord-mcp|proxy-nonce (sibling .mcp.json)|L2-proxy-nonce
L3|coord.qontinui.io|/mcp|acting-bearer ($COORD_AGENT_JWT)|L3-acting-bearer
L4|coord.qontinui.io|/mcp|device-jwt (env, file, mints)|L4-device-jwt
L5|coord.qontinui.io|/agents/credential + /coord/agent-|bootstrap-agent-jwt (anonymous mint)|L5-bootstrap-agent-jwt
L6|api.qontinui.io|/api/v1|user-device-jwt (env, file)|L6-user-device-jwt
AXES
  printf '  %-3s %-22s %-32s %-30s %s\n' "--" "(this session)" "native coord_* MCP tools" "session .mcp.json" "NOT APPLICABLE - a separate transport this script cannot probe; ask it yourself with one cheap coord_gate_inspect"
  AXES_UNPROBED="${unprobed:+$unprobed,}native-coord-mcp-tools"
}

# live_exit <transport> [partial-block]
#
# The optional second argument is a pre-formatted block of `PARTIAL: ` lines
# naming what this door CANNOT do. When present the verdict line gains a
# trailing ` PARTIAL` token and the block is printed under it. L1/L2/L3 pass no
# second argument, so their output is byte-identical to before.
#
# INVARIANT (the reach half of the named-cause rule on classify()): a qualified
# LIVE must name its limit. `LIVE … PARTIAL` with no reason would be the mask
# this script exists to replace, wearing a success label.
live_exit() {
  local transport="$1" partial="${2:-}" v="${LIVE_VERDICT:-LIVE}"
  case "$transport" in
    loopback-proxy) if [ "$LIVE_FILE" = "$OWN" ]; then LIVE_RUNG=L1; else LIVE_RUNG=L2; fi ;;
    loopback-stdio-credential) LIVE_RUNG=L1 ;;
    https-acting-bearer) LIVE_RUNG=L3 ;;
    https-device-jwt*|loopback-proxy-minted) LIVE_RUNG=L4 ;;
    https-bootstrap-agent-jwt) LIVE_RUNG=L5 ;;
    https-web-device-jwt) LIVE_RUNG=L6 ;;
  esac
  # The verdict NAME leads, because there are three live-class ones and only one
  # of them is a bare LIVE. Printing "LIVE" over a PROXY_LIVE_E2E_UNVERIFIED
  # would be the same overstatement PARTIAL exists to prevent, one layer down.
  # $v carries classify()'s parenthetical, so the line stays self-explaining.
  CR_PHASE=verdict_pending
  if [ -n "$partial" ]; then
    echo "VERDICT: $v door=$LIVE_FILE url=$LIVE_URL transport=$transport PARTIAL"
    cr_phase verdict
    echo "$partial"
  else
    echo "VERDICT: $v door=$LIVE_FILE url=$LIVE_URL transport=$transport"
    cr_phase verdict
  fi
  # The DECLARATION a verified re-issue over this door carries (plan
  # 2026-09-20-first-rung-coord-reachability-is-unmeasured-then-unfixed,
  # Phase 2): the rung by the door the VERDICT resolved, and the rungs this run
  # was refused by, in order. Header-shaped so a hand recipe (/gate, /policy,
  # /unattended) copies the transport and attempted values onto its `-H` flags,
  # substituting ITS OWN reporter for `coord-revive`. A bearer from L3/L4
  # spent on the hand-written ${COORD_URL}/coord/... REST routes instead of
  # /mcp declares `http_agent_door` - the door actually used decides. Not
  # printed under --floor-claim, whose stdout is one pasteable evidence block.
  V_DECLARED="$(declared_rung_for_transport "$transport")"
  if [ -n "$V_DECLARED" ] && [ "$FLOOR_CLAIM" != "1" ]; then
    echo "DECLARE: x-qontinui-transport: $V_DECLARED${REFUSED_RUNGS:+ | x-qontinui-transport-attempted: $REFUSED_RUNGS} | x-qontinui-reporter: coord-revive"
  fi
  # The tenant a runner-mint or bootstrap door established, when the rung set
  # one (plan 2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential):
  # on a multi-tenant device a LIVE that does not say whose credential it carries
  # invites exactly the wrong-tenant write this line exists to prevent.
  [ -n "${LIVE_TENANT_NOTE:-}" ] && echo "TENANT: $LIVE_TENANT_NOTE"
  [ -n "${LIVE_TENANT_DIFFERS:-}" ] && echo "$LIVE_TENANT_DIFFERS"
  # The stamped claim, ALWAYS - a LIVE door is a measurement too, and a pasted
  # LIVE block that carries its probe time is what lets a later reader tell it
  # from a stale one. Under --floor-claim the prose NOTEs below are suppressed
  # so the block pastes on its own, and the control read runs first.
  floor_control_read
  floor_claim_block LIVE
  if [ "$FLOOR_CLAIM" = "1" ]; then
    # The table and the roster ride on the pasted LIVE block too (check #58):
    # a door that answered at L1 has said nothing about L3-L6.
    axes_block
    echo "axes: hosts=127.0.0.1,coord.qontinui.io,api.qontinui.io prefixes=/coord-mcp,/mcp,/agents/credential,/coord/agent-,/api/v1 credentials=proxy-nonce,acting-bearer,device-jwt,bootstrap-agent-jwt,user-device-jwt unprobed=$AXES_UNPROBED"
    wedge_block
    approval_verdict_block
    exit 0
  fi
  # Unconditional, by design. This script cannot observe the session's native
  # coord_* MCP tools (the SCOPE note at the end of this file says so), so it
  # cannot tell an agent whether those tools are alive - only what a LIVE door
  # does and does not prove. The line is true either way: a door answering here
  # never restores a client-side tool list. Plan
  # 2026-09-02-coord-access-dies-by-eviction-not-expiry Phase S1.
  echo "NOTE: a LIVE door here does NOT restore this session's native coord_* MCP tools - the MCP client read .mcp.json once at connect and never re-reads it, so if those tools are answering 401 or \"Command failed with no output\" they stay dead for the life of this session. That is the expected post-eviction steady state, not a fault to diagnose."
  echo "NOTE: the remaining path is this door, by hand - coord-revive.sh call <tool> '<json>' (and coord-revive.sh tools) run any allowed coord MCP tool over the same nonce - or a NEW session, which pairs a fresh key with a fresh client. Never restart the runner for it."
  case "$v" in
    LIVE_APP_ERROR*)
      echo "NOTE: the end-to-end probe reached coord and the TOOL answered isError:true. The DOOR is proven - re-issue over it. The tool's own complaint is about the CALL (arguments, authority, or that tool's state), not about the transport, and it is not evidence your lost write failed." ;;
    PROXY_LIVE_E2E_UNVERIFIED*)
      echo "NOTE: only the PROXY was measured (tools/list). Whether coord answers behind it was NOT tested on this run, so re-issue your call and read the ANSWER rather than treating this verdict as end-to-end proof. Unset \$COORD_REVIVE_E2E to run the end-to-end probe." ;;
  esac
  # door= names a STDIO .mcp.json on this transport, which holds NO nonce: a
  # reader following the hand recipe ("that file's nonce") would find none and
  # might reach for a sibling's. Name where it actually lives.
  if [ "$transport" = "loopback-stdio-credential" ]; then
    echo "NOTE: door= is a STDIO coord-mcp-shim entry - it carries no nonce. The key lives in its --credential file ($CFG_CRED_PATH), re-read on every request; coord-revive.sh call/tools read it for you. Do not borrow a sibling .mcp.json's nonce for a hand call."
  fi
  if [ "$transport" = "https-web-device-jwt" ]; then
    echo "NOTE: this LIVE is the WEB host (api.qontinui.io, the qontinui-web backend), NOT a coord door: it carries /api/v1 (plan-library, memory) and cannot re-issue a coord MCP tool call or reach /coord/*. Every coord.qontinui.io row below reads as recorded - a lost COORD write is still presumed LOST until verified by read over a coord door or your native coord_* tools."
  else
    echo "Re-issue the lost call over this door, then VERIFY BY READ (a \"no output\" write is presumed LOST - findings 2026-07-26 section 3)."
  fi
  # ── The closeout-spool drain (plan
  # 2026-08-28-closeout-has-no-durable-store-when-the-runner-is-offline, R2.3)
  #
  # Only the two rungs that yield a BEARER. L1/L2 are the loopback proxy, and a
  # live proxy means a live RUNNER, whose own drain owns that file — draining it
  # from here would be a second writer where the first one is healthy. L3's
  # acting bearer and L6's web host reach neither /coord/work-units nor
  # /coord/agent-findings, so neither can carry these rows.
  #
  # The bearer is resolved BY TRANSPORT rather than carried in a variable set at
  # each probe: a variable set before a probe that then FAILED would still be
  # holding a dead token when a later rung wins, and handing the drainer the
  # wrong credential would produce a 401 it would report as a refusal of the
  # rows. The names below are the ones the winning rung actually populated.
  if [ "${COORD_REVIVE_NO_DRAIN:-}" != "1" ]; then
    local drain_bearer=""
    case "$transport" in
      https-device-jwt-env)      drain_bearer="${ENVJWT:-}" ;;
      https-device-jwt-file)     drain_bearer="${FILEJWT:-}" ;;
      https-device-jwt)          drain_bearer="${MJWT:-}" ;;
      https-bootstrap-agent-jwt) drain_bearer="${BOOT_TOKEN:-}" ;;
    esac
    if [ -n "$drain_bearer" ]; then
      local drainer="" drain_hdr="$TMPD/drainhdr" drain_rc=""
      # Found through the ONE fleet-script resolver, exactly like the L3/L4/L5
      # helpers. A fixed `$(dirname "$0")/../../../scripts` resolves only where
      # this `.claude/` IS the config repo's (directly, or via the
      # <workspace-root>/.claude symlink, which bash's `cd` rescues by falling
      # back to the physical path). From every checkout carrying its OWN real
      # `.claude/` copy -- a runner-provisioned worktree of any other repo, and
      # the runner-bundled skill -- it names `<that repo>/scripts/`, where the
      # drainer never is, so the drain never ran. The resolver's walk reaches a
      # config checkout from there -- which still has to be new enough to ship
      # the drainer (a shared primary checkout routinely lags main). An absent
      # drainer is a statement about THE CHECKOUTS IN REACH, and says what it
      # searched.
      __resolve_fleet_script "drain-closeout-spool.sh"; drainer="$__RFS_PATH"
      { printf 'Authorization: Bearer %s\n' "$drain_bearer" > "$drain_hdr"; } 2>/dev/null
      if [ ! -s "$drain_hdr" ]; then
        echo "DRAIN: header staging failed under $TMPD - the spool was NOT drained. LOCAL fault; it says nothing about coord or about whether rows are pending."
      elif [ -z "$drainer" ]; then
        echo "DRAIN: not attempted - scripts/drain-closeout-spool.sh not found ($(__fleet_script_searched "drain-closeout-spool.sh")). NOT a statement that the spool is empty; run it by hand from a qontinui-claude-config checkout."
      else
        echo "DRAIN: replaying unacked closeout rows over this door (push-only; nothing is written to any outbox or cursor). \$COORD_REVIVE_NO_DRAIN=1 opts out."
        # `bash <path>`, never `"$path"`: the resolver admits a readable file
        # without the exec bit (routinely dropped on Windows/MSYS checkouts).
        # An interruption from here until the drainer returns says so: its
        # rows' delivery is UNKNOWN, and the VERDICT above stands.
        cr_phase drain
        bash "$drainer" --header-file "$drain_hdr" 2>&1 | sed 's/^/  /'
        # The pipe to sed spends the drainer's status, and the indented table
        # does not carry it. Its precedence matters when reading it: 4 wins
        # over 5, so a run with BOTH a refused and an undelivered row exits 4 --
        # which is why the 4 line below still points at the table.
        drain_rc="${PIPESTATUS[0]}"
        cr_phase verdict
        case "$drain_rc" in
          0) echo "DRAIN: exit 0 - every eligible row accepted, or none pending." ;;
          3) echo "DRAIN: exit 3 - no readable spool on THIS box, or no python to parse one; read the drainer's own line above. Absence or a LOCAL fault - not delivery, and not a coord verdict." ;;
          4) echo "DRAIN: exit 4 - at least one row REFUSED by coord (4xx) or UNSENDABLE (no buildable URL), neither retried; other rows in this run may still be UNDELIVERED and retryable - read the table above." ;;
          5) echo "DRAIN: exit 5 - at least one row UNDELIVERED (transport or 5xx) and none refused; retryable, re-run coord-revive or the drainer." ;;
          *) echo "DRAIN: exit $drain_rc - unexpected drainer status; treat every row as UNKNOWN." ;;
        esac
      fi
      rm -f "$drain_hdr"
    fi
  fi
  # The table rides on LIVE too: a door that answered at L1 has said nothing
  # about L3-L6, and the rows below it read UNPROBED, which is the truth.
  axes_block
  echo "axes: hosts=127.0.0.1,coord.qontinui.io,api.qontinui.io prefixes=/coord-mcp,/mcp,/agents/credential,/coord/agent-,/api/v1 credentials=proxy-nonce,acting-bearer,device-jwt,bootstrap-agent-jwt,user-device-jwt unprobed=$AXES_UNPROBED"
  # The approval half rides ON the LIVE verdict, not only on DEAD. A door
  # answering says nothing about whether the session's native coord_* tools were
  # ever allowed to load, and LIVE is exactly where that distinction gets lost:
  # an agent reads "LIVE", is told to re-issue over this door, and still has no
  # coord tools. PR #370 named this shape as the reason it left the gap open.
  # stdout, deliberately -- a pasted LIVE verdict must carry it, the same reason
  # the DEAD block repeats the breadcrumb.
  wedge_block
  approval_verdict_block
  exit 0
}

# wedge_block -- print VERDICT: RUNNER_WEDGED when one endpoint answered on both
# planes inside this sweep. Emitted on the LIVE path too: another door carrying
# the call does not un-wedge the wedged one, and an agent about to "fix" that
# port's key needs to see this before it re-provisions and evicts a live peer.
#
# It never changes the primary verdict and never suppresses a door -- it is a
# SECOND verdict about a PORT, printed beside the first, which is about a DOOR.
wedge_block() {
  [ -n "$WEDGED_ENDPOINTS" ] || return 0
  local hp
  for hp in $WEDGED_ENDPOINTS; do
    echo "VERDICT: RUNNER_WEDGED endpoint=$hp"
  done
  echo "  One endpoint answered on BOTH planes inside this single sweep - a transport-level verdict (TIMEOUT / CONNECT_REFUSED / UNREACHABLE, i.e. no HTTP status came back at all) interleaved with an HTTP-level one (a 401-class answer, a LIVE-class answer, 503, TIMEOUT_UPSTREAM, or any HTTP_<code>). NO key fault and NO config fault can produce that set: a stale key 401s every time, a dead port refuses every time. The process is INTERMITTENTLY ACCEPTING - the runner is up and its HTTP surface is starved."
  echo "  DO NOT RE-PROVISION OR ROTATE THE PROXY KEY. The key is fine, and a re-provision EVICTS a live peer's binding - during a wedge the ordinary 401 advice makes the incident worse. The re-provision advice is deliberately suppressed on this run."
  echo "  DO NOT restart or kill the runner (served policy production-and-cost runner-lifecycle); a restart destroys in-flight sessions and this evidence with them. Probe /livez on that port to tell one stuck handler from a starved runtime (a 404 there means the build predates the endpoint - inconclusive, not healthy). Treat every in-flight coord write as LOST and verify by read: the coord-mcp proxy is served BY the runner, so a wedge takes it down for every session on the box at once. Observed wedges have resolved on their own - waiting is a legitimate move."
}

# approval_verdict_block -- re-emit the approval summary on STDOUT beside a
# verdict. Defined before live_exit's first caller and guarded on the summary
# actually having been computed, because live_exit is reachable from a probe
# that runs before the approval block on any future re-ordering; printing
# nothing is the honest behaviour there, and a bare "APPROVAL:" prefix with an
# empty body would be a named-but-empty cause.
approval_verdict_block() {
  [ -n "${APPROVAL_VERDICT:-}" ] || return 0
  echo "APPROVAL: $APPROVAL_VERDICT"
  echo "  (the approval half is INDEPENDENT of every door above: .mcp.json declares the server, a settings key approves it, and Claude Code will not load a project-scoped server it has not approved. Full per-layer readings are on stderr above. This never changed the verdict.)"
}

# The runner-mint door's PARTIAL block. Every clause here was MEASURED over a
# live L4 door on 2026-08-13; do not soften it into a hypothetical.
#
# Terminology matters and is the whole reason the caveat lands. A source read on
# 2026-09-17 (plan 2026-09-10-spawn-tenant-never-reaches-the-session-coord-
# credential): both names read AuthManager's legacy `access_token` slot, and every
# writer of that slot (pair::persist_pairing, pair::reconcile, the device-JWT
# refresher's Cognito-pair / self-refresh / machine-key paths) stores a
# COORD-MINTED DEVICE JWT - the device's DEFAULT binding - while the operator's
# Cognito tokens live in separate OAuth slots. This block used to say "the
# runner's COGNITO ACCESS TOKEN", as the runner's own doc comment still does on
# every build without the runner P2/P3 change. What was
# MEASURED on 2026-08-13 stands: the token is a device principal in ONE tenant,
# not a fleet service identity, so the fleet's canonical_repos authority rows
# are absent when that tenant is not the one holding them. The door is real;
# the IDENTITY is narrower.
PARTIAL_RUNNER_MINT="PARTIAL: this door authenticates as a DEVICE principal in ONE tenant (the one tenantId named, else the device's default binding), NOT as a fleet service identity. get_access_token_for_websocket and get_coord_device_token read the SAME access_token slot under two names, so preferring the ungated spelling removes a tier refusal and does NOT upgrade the token's authority - probe the door, never infer from the name.
PARTIAL: so TENANT-SCOPED AUTHORITY reads come back VACUOUS over it. Measured 2026-08-13: coord_query_merge_economics answered \"qontinui-<repo> is not in your tenant's coord authority (canonical_repos tenant/global rows union tenant_repos) - no economics computed\" for ALL SIX fleet repos.
PARTIAL: PATH-KEYED reads work normally over the same door - coord_pr_status, and POST /pr-merge/prs/<owner>/<repo>/<n>/reevaluate returned refreshed_from_github: true.
PARTIAL: a vacuous or empty authority answer over THIS door is UNKNOWN, NEVER ZERO. An agent that reads \"no economics computed\" as \"no merge activity\" draws exactly the wrong conclusion (same rule as served policy verification-and-evidence silent-empty-is-unknown). Re-ask over a door with fleet authority, or say UNKNOWN."

# The STATIC-source PARTIAL block. Deliberately weaker than the one above and it
# SAYS SO: a token in $COORD_DEVICE_JWT or ~/.qontinui/coord-device-jwt may be a
# genuine coord-issued device JWT with fleet authority, or a copy of the same
# operator-tenant Cognito token — this script cannot tell from the bearer alone,
# and asserting either would be a cause it has not tested.
PARTIAL_STATIC_JWT="PARTIAL: this is a STATIC bearer of unverified identity - it may be a coord-issued device JWT with fleet authority, or an operator-tenant token like the runner mint's. This script cannot tell which from the bearer alone and does not guess.
PARTIAL: so before trusting any TENANT-SCOPED AUTHORITY read over it (coord_query_merge_economics and friends), check the answer itself. A \"not in your tenant's coord authority\" or empty reply is UNKNOWN, NEVER ZERO - never read it as \"no merge activity\".
PARTIAL: PATH-KEYED reads (coord_pr_status, /pr-merge/.../reevaluate) are unaffected."

# L5's PARTIAL block. Different subject from the two above: theirs is about
# REACH (what the door can read), this one is about PROVENANCE and BLAST RADIUS.
# The bootstrap token is an AGENT principal minted against a device UUID, not a
# device principal, and this script asserts nothing beyond what its control read
# actually measured.
PARTIAL_BOOTSTRAP="PARTIAL: the url= above is the MINT, not a door to re-issue a write over. This rung yields a BEARER; spend it on the device-authed hand-written \${COORD_HTTP_URL}/coord/... REST routes, which /gate's write-forwarder REST rung spells out. \${COORD_HTTP_URL}/mcp DOES accept it, as principal_kind=agent (measured 2026-09-26 and 2026-10-02: HTTP 200, isError:false); which tools that principal may call is tools/list's answer over the same bearer. This script does not probe /mcp with it.
PARTIAL: this bearer is sub_type=agent with a DEVICE subject (sub=device:<uuid>) and NO agent_id claim - measured 2026-09-04 - so it is scoped by whatever coord grants such a principal in this tenant, which is not the same set the L1/L2 proxy or an L4 device JWT carries. coord's own agent-refresh helper will not refresh it for that reason (agent-only route); re-mint instead.
PARTIAL: VERIFIED here: the control read GET \${COORD_HTTP_URL}/coord/agent-findings?limit=1 answered 200. Measured 2026-09-04 the same bearer also read \${COORD_HTTP_URL}/coord/agent-prompt-documents and one policy document at 200, so tenant resolution DID work on those routes - but that is those routes' evidence, not a general guarantee: a 403 cannot-resolve-tenant elsewhere is THAT route's verdict, not a refutation of the credential.
PARTIAL: it is SHORT-LIVED - ~4h (14400s, measured). It is NOT over-broad: measured 2026-09-04 every scope in the minted token was empty or false (git_push [], merge_propose false, build_submit false, strategy_admin false, introspect false, no NATS subjects), which is NARROWER than the sibling allocate route's token (that one carries git_push scoped to the reserved branch plus agent NATS subjects; neither mints merge_propose). Use it for the read or write you came for and DISCARD it: never persist it, never print it, never put it on any process's argv.
PARTIAL: the anonymity of the SIBLING /agents/allocate route is UNKNOWN - neither gated nor cleared. It was escalated as coord gate ece99898-30c6-4f8c-be8e-1de5f09abebc, which reads WITHDRAWN (re-verify with coord_gate_inspect before citing it anywhere); its successor 3c9b18ca-3300-4dbe-a2f4-1d6db5e5a6d5 is withdrawn too ('DECIDED, not escalated: do NOT clamp', read 2026-09-11) and names allocate's anonymity as the residual for the narrower MintCaller route (plan 2026-08-31-coord-mcp-credential-selection-by-binding-provenance decision (3)). UNKNOWN is not permission: nothing here licenses that route, and this credential is never preferred anywhere a device JWT resolves."

# ----- runner-origin bookkeeping (feeds L4) -----------------------------------
# Every proxy-shaped .mcp.json names a RUNNER: the proxy is served BY the runner
# on its own HTTP API, so `http://127.0.0.1:9877/coord-mcp` tells us a runner
# answers at `http://127.0.0.1:9877`. Collecting origins here means L4 finds a
# runner that has moved off the default port without any configuration — the
# same reason L2 sweeps siblings rather than assuming one port.
RUNNER_ORIGINS=""
note_origin() {
  case "$1" in http://*|https://*) ;; *) return 0 ;; esac
  local o="${1%/coord-mcp*}"
  case " $RUNNER_ORIGINS " in *" $o "*) return 0 ;; esac
  RUNNER_ORIGINS="$RUNNER_ORIGINS $o"
}

# read_minted_jwt: stdin = the UI-Bridge evaluate response, stdout = the token.
# Same dual-reader discipline as read_cfg, and the same CR strip: a NATIVE
# Windows jq/python emits CRLF, and a CR surviving into an Authorization header
# makes curl exit 3 with http_code 000, which classify() reports as UNREACHABLE
# — a false DEAD over a live door, invisible on Linux.
# `.data.value` is the LIVE shape and is read FIRST; `.data.result.value` is kept
# only as a fallback. The runner unwraps the frontend's `result` envelope before
# it reaches HTTP (qontinui-runner `ui_bridge/page.rs` ->
# `Ok(resp.result.unwrap_or(...))`), so a healthy runner answers
# {"success":true,"data":{"value":"<jwt>","type":"scalar"}} with NO `result` key.
# Reading `result` alone returned "" from a runner that was holding a valid
# token, which classify() then reported as a DEAD door — the false-DEAD this
# function's own CR-strip comment above exists to prevent, reached by a
# different route.
# The INVOKE door answers the runner's ApiResponse envelope with `data` as the
# command's bare return value - {"success":true,"data":"<jwt>"} - so a string
# `data` is read too. One function, three envelopes, ONE reader:
# envelope_first_present with the tuple live-first, boxed second, bare-string
# last, and the non-empty-string predicate that stops the always-present `data`
# OBJECT from winning. An unreadable body is exit 3 with an `UNKNOWN:` line on
# stderr and NOTHING on stdout -- the caller's `[ -z "$MJWT" ]` then goes to
# read_eval_error for the cause, exactly as before, but the reader itself can
# no longer print "" as if it were a value. Same tuple as install-claude-settings.sh
# `cmd_mintedjwt`; lint-jwt-cascade-parity.py D1/D3 pin both.
read_minted_jwt() {
  envelope_first_present "runner-mint" "data.value,data.result.value,data" -
}

# read_eval_error: stdin = the UI-Bridge evaluate response, stdout = the ERROR
# string it carried, or empty. This is the missing half of read_minted_jwt:
# that function returns "" for "no token", "no answer" and "wrong route" alike,
# so `[ -z "$MJWT" ]` at the call site cannot tell a signed-out runner from a
# broken one — an empty string reads as a VALUE. (Same class as
# reference_missing_schema_object_swallow_arm_hides_wrong_column_forever.)
#
# It reads ONLY error-carrying fields and NEVER either token path
# (`.data.value` or `.data.result.value`), so no token can escape through this
# path even if the runner ever put one in an error string.
read_eval_error() {
  if [ "$JSON_READER" = jq ]; then
    jq -r '[.error?, (.data? | objects | .error?), (.data? | objects | .result? | objects | .error?), .message?]
           | map(select(type == "string" and . != "")) | (.[0] // "")' 2>/dev/null  # envelope-ok: the ERROR-path reader; "" here means "no error string", never a value, and the token paths are read_minted_jwt's
  else
    "$JSON_READER" -c 'import json,sys
try: d=json.load(sys.stdin)
except Exception: print(); sys.exit(0)
def g(o,*ks):
    for k in ks:
        if not isinstance(o,dict): return ""
        o=o.get(k)
    return o if isinstance(o,str) else ""
for v in (g(d,"error"), g(d,"data","error"), g(d,"data","result","error"), g(d,"message")):
    if v:
        print(v); sys.exit(0)
print()' 2>/dev/null
  fi
}

# one_line <max> — collapse a captured string to a single trimmed line, capped.
# Used on curl's stderr and on evaluate error strings so a multi-line payload
# cannot break the one-verdict-per-line contract the log format depends on.
#
# The trim must apply in BOTH modes. `read_eval_error` prints a bare newline
# when there is no error, and `tr '\n' ' '` turns that into a single SPACE that
# `$(...)` does NOT strip — so a caller that skips the trim sees a non-empty
# string, takes the "there WAS an error" branch, and prints an empty error to
# show. That regression was live for exactly one edit here; the emptiness test
# and the display string must come from the SAME trimmed value.
one_line() {
  local out
  out="$(tr -d '\r' | tr '\n' ' ' | sed -E 's/[[:space:]]+/ /g; s/^ //; s/ $//')"
  if [ -n "${1:-}" ]; then printf '%s' "$out" | head -c "$1"; else printf '%s' "$out"; fi
}

# jwt_shaped <token> — 0 iff the token is 3 dot-separated base64url parts.
# Factored out of L4's inline check so the static sources and the runner mint
# share ONE shape test; two copies of a credential check drift.
#
# The CHARACTER-SET half is not pedantry. A dot count alone accepts
# `{"token":"a.b.c"}` — a plausible thing to find in ~/.qontinui/coord-device-jwt
# if a mint script ever wrote the whole response — which would then be SENT, draw
# a 401, and be reported as DEVICE_JWT_UNAUTHORIZED: a coord verdict for a purely
# local malformation, the exact thing this check exists to prevent.
jwt_shaped() {
  case "$1" in
    "" | *[!A-Za-z0-9._-]* ) return 1 ;;
  esac
  [ "$(printf '%s' "$1" | tr -cd '.' | wc -c | tr -d '[:space:]')" = "2" ]
}

# ----- The execute door: `call <tool> '<json-args>'` and `tools` ------------
# Diagnosis exists; execution did not - in bash. This script reported which
# door is LIVE and stopped there, so a session that had diagnosed correctly
# still had no way to ACT without hand-rolling a JSON-RPC client (which the
# 2026-09-02 session did). These two verbs are that client, once, as a port of
# lib/coord-credential.psm1's Invoke-CoordProxyTool: one JSON-RPC shape in each
# language, no third. Plan
# 2026-09-02-steering-layers-unreadable-without-a-credential, Phase 1c.
#
# THE DOOR IS THE CALLER'S OWN NONCE, and the verbs NEVER MINT. They read the
# nearest proxy-shaped .mcp.json walking UP from $PWD (a linked worktree's
# config sits one or two levels above it), both header shapes accepted, and
# replay it verbatim. They never call /coord-mcp/provision-session: minting
# there re-provisions the ONE-SLOT workdir key and EVICTS the live peer's
# binding - the exact failure class Phase 1a of that plan exists to end. The
# cascade's own mint (L4 source 3) is bounded to run only after L1 and L2 have
# PROBED this workdir's key and found it dead; a verb that runs on every call
# has no such bound, so it has no mint at all. A 401 here is therefore final
# for THIS verb and names its recovery instead.
#
# The nonce never touches argv or stdout: it is staged into a private header
# file (curl -H @file), the same discipline as probe_door. The RESULT is
# printed on stdout for the caller to pipe; everything else goes to stderr.
CALL_TIMEOUT="${COORD_REVIVE_CALL_TIMEOUT:-60}"

verb_usage() {
  cat >&2 <<'EOF'
usage: coord-revive.sh                          run the transport cascade (default)
       coord-revive.sh --floor-claim            the same cascade; stdout is ONE pasteable block
                                                headed by a FLOOR-CLAIM: line that carries the
                                                probe time, the runner build, the box's load and
                                                a per-door table - the only sanctioned form of
                                                "coord was unavailable". Exit 5 = UNKNOWN: the
                                                sample was taken under this box's own load.
       coord-revive.sh [--tenant-ok <uuid>] tools
                                                list the tools the nearest .mcp.json's nonce may call
       coord-revive.sh [--tenant-ok <uuid>] call <tool> ['<json-object>' | -]
                                                EXECUTE one coord MCP tool over that nonce - whatever
                                                it is allowed, reads AND writes; verify a write by read.
                                                ('-' reads the object from stdin, past the argv cap.)
                                                Each prints `TENANT: acting ...; expected ...` first;
                                                a WRITE (any tool not in lib/coord-read-only-tools.txt)
                                                whose door acts in a tenant other than the session's
                                                expected one, or in an unknown one on a multi-bound
                                                device, is REFUSED unsent: exit 8 TENANT_MISMATCH /
                                                TENANT_UNKNOWN (a NAMED $QONTINUI_TENANT_ID refuses
                                                reads too; one that is not a uuid is exit 8
                                                TENANT_INVALID, refused before any door is
                                                resolved). --tenant-ok <the acting uuid> (or
                                                COORD_REVIVE_CALL_TENANT_OK) acknowledges that one tenant
       coord-revive.sh observe <steering_cache|file_mirror> <reporter>
                                                RECORD that a read was served from a local mirror rung:
                                                one tools/list over that nonce declaring the mirror rung,
                                                or - when no door carries it - one line appended to
                                                ~/.qontinui/logs/coord-rung-unreported.jsonl. Exit 0
                                                reported, 2 counted locally, 4 bad arguments.
A TERM / INT / HUP before the verdict prints ONE `-> INTERRUPTED (SIG..., phase=...)`
line instead of nothing, and exits 143 / 130 / 129; an outer `timeout N` must exceed
COORD_REVIVE_CALL_TIMEOUT (default 60 s: ONE deadline for the session census, the
tenant pre-flight and the request together) plus door resolution.
All three verbs read the nearest .mcp.json above $PWD - which from another session's
worktree is THAT session's - and never mint a nonce. The OK line's source= says
own-mcp-json only when it is this session's own (else nearest-mcp-json-above-pwd). Its
coord-mcp entry may be PROXY-shaped (loopback url + nonce header) or a STDIO
coord-mcp-shim.py entry (command/args naming --credential <file>): the shim's own
--print-door mode reads that credential file, re-read on every call.
EOF
}

# find_own_cfg -> sets CFG_URL / CFG_KEY / CFG_KEY_HEADER / OWN_CFG_PATH from the
# first proxy-shaped .mcp.json on the walk up from $PWD -- OR, for a STDIO
# coord-mcp-shim entry, sets OWN_CFG_KIND=stdio plus CFG_CRED_PATH /
# CFG_ENTRY_SHIM (read_stdio_cfg) and leaves the url and headers to
# stdio_door, which asks the shim. 1 (with the shapes of every rejected
# candidate in $CFG_TRIED) when neither.
#
# The NEAREST entry wins, whichever shape. But a stdio entry does not end the
# walk: it keeps going for a proxy-shaped one above it and records that as
# PX_URL / PX_KEY / PX_KEY_HEADER / PX_PATH. The verb falls back to that proxy
# door - the one it used before stdio entries were understood at all, so a
# layout that worked before this change keeps working - in exactly two cases:
#   1. the stdio door cannot be OPENED (stdio_door fails: credential file gone
#      or refused, no shim with --print-door, no python, header staging), so
#      nothing was sent; or
#   2. the stdio request was provably NOT CARRIED: HTTP 401 (the forwarder
#      refuses before dispatch - a stale credential on a rebound slot) or a
#      curl connect-class failure (exit 6 resolve / 7 connect: no connection,
#      so no handler). Retried ONCE over the proxy, said on stderr, and the
#      proxy's outcome is the one reported.
# Never on anything else - a JSON-RPC answer or error, any other HTTP status,
# a timeout (exit 28 cannot tell connect from read) - since the call may have
# reached a handler and a retry could double a write.
# not_started <what> -> prints NOT_STARTED_LOCAL_RESOURCE and exits 7. For a
# request that never left this box because the verb could not stage its own
# files (plan 2026-11-08-coord-revive-call-misreports-carried-requests-and-copies-body-text-into-its-verdict,
# Phase 1). Distinct from NO_PROXY_CONFIG (there IS a door) and from every
# classify() verdict (none of them can be reached without a request).
not_started() {
  echo "coord-revive: $VERB -> NOT_STARTED_LOCAL_RESOURCE ($1 - a LOCAL resource fault, typically a full TMPDIR or no free inode; NOTHING was sent, so re-issuing once the box has room is safe)" >&2
  exit 7
}

find_own_cfg() {
  local d="$PWD" f p
  OWN_CFG_PATH=""; OWN_CFG_KIND=""; CFG_TRIED=""; CFG_UNREADABLE_PATH=""; CFG_UNREADABLE=""
  PX_URL=""; PX_KEY=""; PX_KEY_HEADER=""; PX_PATH=""
  while [ -n "$d" ]; do
    f="$d/.mcp.json"
    # A PRESENT config this run cannot read STOPS the walk (exit 2): reading
    # past it would answer for a different file. When a nearer stdio entry was
    # already found, it stays the door and only the proxy-fallback search ends.
    if [ -e "$f" ] && [ ! -r "$f" ]; then
      CFG_UNREADABLE="the file is present but not readable by this process"
    fi
    if [ -z "$CFG_UNREADABLE" ] && [ -r "$f" ]; then
      if read_cfg "$f"; then
        if [ "$OWN_CFG_KIND" = stdio ]; then
          PX_URL="$CFG_URL"; PX_KEY="$CFG_KEY"; PX_KEY_HEADER="$CFG_KEY_HEADER"; PX_PATH="$f"
          return 0
        fi
        OWN_CFG_PATH="$f"; OWN_CFG_KIND=proxy; CFG_CRED_PATH=""; CFG_ENTRY_SHIM=""; return 0
      fi
      # A CFG_UNREADABLE read_cfg (a proxy entry whose key could not be read)
      # is no stdio entry either; the check after this block stops the walk.
      if [ -z "$OWN_CFG_KIND" ] && read_stdio_cfg "$f"; then
        OWN_CFG_PATH="$f"; OWN_CFG_KIND=stdio
      elif [ -z "$OWN_CFG_KIND" ]; then
        CFG_TRIED="$CFG_TRIED
  $f: $(cfg_shape "$f")"
      fi
    fi
    if [ -n "$CFG_UNREADABLE" ]; then
      [ -n "$OWN_CFG_KIND" ] && { CFG_UNREADABLE=""; return 0; }
      CFG_UNREADABLE_PATH="$f"
      return 2
    fi
    p="$(dirname "$d")"
    [ "$p" = "$d" ] && break
    d="$p"
  done
  [ -n "$OWN_CFG_KIND" ]
}

# read_stdio_cfg <file> -> 0 and sets CFG_CRED_PATH (the `--credential` value)
# and CFG_ENTRY_SHIM (the args entry ending in coord-mcp-shim.py) when the
# file's `coord-mcp` entry is a STDIO shim entry - both present; 1 otherwise.
# CFG_ENTRY_SHIM is a SHAPE test only and is never executed (see stdio_door).
#
# Plan `2026-10-01-coord-revive-call-cannot-ride-a-stdio-shim-mcp-json`. The
# runner provisions `{"command": <python>, "args": [<...>/coord-mcp-shim.py,
# "--credential", <file>]}`, which carries no url and no nonce: both live in
# the credential FILE, which the shim re-reads per request. This function reads
# only the PATH out of .mcp.json. It never parses the credential itself --
# stdio_door asks the shim to, so there is one credential grammar, not three.
# Config on STDIN for the MSYS_NO_PATHCONV reason read_cfg spells out.
#
# The two fields come from parse_mcp_cfg (see read_cfg). find_own_cfg asks
# read_cfg about a file and then, when it is not proxy-shaped, asks this about
# the SAME file: that second question is answered from the first parse, with
# no reader run at all. The memo is consumed here, so it can never answer for
# a later, possibly rewritten, copy of the file; asked cold, this parses.
read_stdio_cfg() {
  CFG_CRED_PATH=""; CFG_ENTRY_SHIM=""
  [ "${_MC_FILE:-}" = "$1" ] || parse_mcp_cfg "$1"
  _MC_FILE=""
  CFG_CRED_PATH="$_MC_CRED"; CFG_ENTRY_SHIM="$_MC_SHIM"
  if [ -n "$CFG_CRED_PATH" ] && [ -n "$CFG_ENTRY_SHIM" ]; then return 0; fi
  # Rejected: leave NOTHING behind. The proxy path's failure messages read
  # CFG_CRED_PATH to name where the nonce came from, so a half-parsed nearer
  # entry would otherwise name a credential file that was never used.
  CFG_CRED_PATH=""; CFG_ENTRY_SHIM=""
  return 1
}

# door_python -> sets DOOR_PY to an interpreter that can run the shim, or "".
# The JSON reader when it is already a python (smoke-tested at startup);
# otherwise the same output-checked probe the reader selection uses, for the
# same reason -- a resolving-but-broken python (a Windows App Execution Alias
# stub) must not read as "the credential is unusable".
#
# PYTHON 3 IS REQUIRED and probed for: the JSON reader prefers `python`, which on
# some boxes is still Python 2 - fine for reading JSON, fatal for the shim
# (`from urllib.parse import` fails), and that death would otherwise surface as
# a verdict about the CREDENTIAL. So the reader is re-probed here rather than
# trusted, and a python 2 is skipped for the next candidate. The probe PRINTS
# its verdict rather than asserting it: PYTHONOPTIMIZE strips `assert`, so an
# assert-based probe passes any interpreter under -O.
door_python() {
  local c
  DOOR_PY=""
  for c in "$JSON_READER" python3 python; do
    [ "$c" = jq ] && continue
    if command -v "$c" >/dev/null 2>&1 \
       && [ "$("$c" -c 'import json,sys;print(1 if sys.version_info>=(3,6) else 0)' </dev/null 2>/dev/null | tr -d '\r\n')" = "1" ]; then
      DOOR_PY="$c"; return 0
    fi
  done
  return 1
}

# stdio_door <header-out> -> 0 with CFG_URL set and the credential's headers
# written to <header-out>; 1 with the typed reason already on stderr.
#
# The parser is coord-mcp-shim.py's own `--print-door` mode, so the url
# normalisation, the loopback / provision-session refusal and the header
# allowlist are EXACTLY rung 1's (`load_credential`), and a nonce rotated since
# the session started is picked up: the credential file is read afresh by every
# call. The headers land in <header-out> (0600, inside the private $TMPD) for
# `curl -H @file`; the nonce never touches argv or stdout.
#
# WHICH shim: ONLY the one this script resolves for itself (the fleet
# config checkout's scripts/, or the skill's `_scripts/` render) -- NEVER
# the path the .mcp.json entry names. That entry comes from whatever directory
# the walk up from $PWD reached; executing a file it names would run code from
# an arbitrary cloned repo without the approval Claude Code shows before it
# starts a project MCP server. A resolved shim that predates --print-door is
# reported, never guessed around. The skill's `_scripts/` render carries the
# shim too (check #64's roster), resolved last - a device with no checkout
# reaches it once the runner bundle carries the render.
stdio_door() {
  local out="$1" shim rc tried=""
  if ! door_python; then
    echo "coord-revive: $VERB -> STDIO_DOOR_NO_PYTHON (the .mcp.json at $OWN_CFG_PATH is a stdio coord-mcp-shim entry; reading its credential needs the shim, and no working Python >= 3.6 was found - LOCAL fault, not a coord verdict)" >&2
    return 1
  fi
  __resolve_fleet_script "coord-mcp-shim.py"
  for shim in "$__RFS_PATH"; do
    [ -n "$shim" ] && [ -f "$shim" ] && [ -r "$shim" ] || continue
    if ! grep -q -- '--print-door' "$shim" 2>/dev/null; then
      tried="$tried $shim(no --print-door)"
      continue
    fi
    rm -f "$out"
    # A redirection bash cannot open would read as a shim that failed to RUN;
    # with no room under $TMPD nothing can be sent at all. RETURN 7, never
    # exit: `observe` shares this function and must count the observation
    # locally (exit 2) rather than leave on an exit it does not document.
    if ! { : > "$TMPD/vdoorurl" && : > "$TMPD/vdoorerr"; } 2>/dev/null; then
      echo "coord-revive: $VERB -> NOT_STARTED_LOCAL_RESOURCE (could not create the shim's output files under $TMPD - a LOCAL resource fault, typically a full TMPDIR or no free inode; NOTHING was sent)" >&2
      return 7
    fi
    "$DOOR_PY" "$(curl_path "$shim")" --credential "$(curl_path "$CFG_CRED_PATH")" --print-door "$(curl_path "$out")" \
      > "$TMPD/vdoorurl" 2> "$TMPD/vdoorerr" < /dev/null
    rc=$?
    # The shim's DOCUMENTED exits only: 3 = it refused the credential, 2 =
    # usage (which includes a --credential path that is not a readable file),
    # 4 = it ran but could not create/write its OUTPUT file
    # (AUTH_HEADER_STAGING_FAILED: a disk-full or locked $TMPD is neither a
    # credential verdict nor a shim that failed to run). Anything else - a
    # traceback (1), a killed interpreter - means the shim did not RUN, and
    # must not be reported as a verdict on a credential that may be perfectly
    # good.
    case "$rc" in
      0) ;;
      3)
        rm -f "$out"
        echo "coord-revive: $VERB -> STDIO_CREDENTIAL_UNUSABLE (the shim refused the credential named by $OWN_CFG_PATH, exit 3: $(one_line 300 < "$TMPD/vdoorerr")). Nothing was sent - a LOCAL fact about the credential file, not a coord verdict." >&2
        return 1 ;;
      2)
        rm -f "$out"
        echo "coord-revive: $VERB -> STDIO_CREDENTIAL_UNUSABLE (the shim rejected its arguments, exit 2 - most often the --credential path $CFG_CRED_PATH named by $OWN_CFG_PATH is not a readable file: $(one_line 300 < "$TMPD/vdoorerr")). Nothing was sent - a LOCAL fact, not a coord verdict." >&2
        return 1 ;;
      4)
        # The shim RAN and judged nothing wrong with the credential; it could
        # not create or write the header file under $TMPD (disk full, a locked
        # or vanished temp dir). Same verdict as the empty-file check below.
        rm -f "$out"
        echo "coord-revive: $VERB -> AUTH_HEADER_STAGING_FAILED (the shim could not write its header file under $TMPD, exit 4: $(one_line 300 < "$TMPD/vdoorerr")). A LOCAL write fault - says nothing about the credential named by $OWN_CFG_PATH or about coord; nothing was sent." >&2
        return 1 ;;
      *)
        rm -f "$out"
        echo "coord-revive: $VERB -> STDIO_SHIM_FAILED (the shim $shim failed to RUN under $DOOR_PY, exit $rc: $(one_line 300 < "$TMPD/vdoorerr")). This says nothing about the credential named by $OWN_CFG_PATH, which was never judged; nothing was sent - a LOCAL fault, not a coord verdict." >&2
        return 1 ;;
    esac
    CFG_URL="$(sed -n '1p' "$TMPD/vdoorurl" | tr -d '\r')"
    # Belt and braces over the shim's own refusal: the url this verb will POST
    # the nonce to must be the loopback runner, whatever the shim printed. The
    # port is DIGITS ONLY: a `*` there would accept
    # `http://127.0.0.1:1@evil.example/coord-mcp`, whose host is evil.example.
    case "$CFG_URL" in
      *@*|*provision-session*) CFG_URL_OK=0 ;;
      *) if printf '%s' "$CFG_URL" | grep -Eq '^http://(127\.0\.0\.1|\[::1\]):[0-9]+/coord-mcp(/[^[:space:]]*)?$'; then CFG_URL_OK=1; else CFG_URL_OK=0; fi ;;
    esac
    case "$CFG_URL_OK" in
      1) ;;
      *)
        rm -f "$out"
        echo "coord-revive: $VERB -> STDIO_CREDENTIAL_UNUSABLE (the shim printed a door this verb refuses - non-loopback, not a digits-port 127.0.0.1/[::1] http url, or provision-session: '$CFG_URL' for $OWN_CFG_PATH - refused, nothing sent)" >&2
        return 1 ;;
    esac
    if [ ! -s "$out" ]; then
      echo "coord-revive: $VERB -> AUTH_HEADER_STAGING_FAILED (the shim wrote no header file under $TMPD - LOCAL fault, says nothing about coord)" >&2
      return 1
    fi
    CFG_DOOR_SHIM="$shim"
    return 0
  done
  echo "coord-revive: $VERB -> STDIO_SHIM_PARSER_ABSENT (the .mcp.json at $OWN_CFG_PATH is a stdio coord-mcp-shim entry, and no coord-mcp-shim.py carrying --print-door was found:${tried:- none resolved}). Update the fleet config checkout this script resolves its helpers from; nothing was sent." >&2
  return 1
}

# caller_session_id -> this session's own coord agent_session_id on stdout, or
# NOTHING (and a non-zero exit) when it cannot be established.
#
# Plan `2026-09-09-non-runner-sessions-are-unattributable-to-coord` Phase 3. The
# value is `$CLAUDE_CODE_SESSION_ID` and that is NOT an approximation: coord's
# `session_on_device` reads `coord.agent_sessions`, whose `id` column coord's own
# `create_session` upserts FROM the harness session id, and the runner's
# `anchor_as_caller_session` (qontinui-runner `src-tauri/src/mcp_api.rs:2262-2282`)
# puts exactly this value on the header for the same reason -- naming the
# per-boot `coord.sessions.id` instead is the id-space error that runner comment
# records as "why the Phase-0 chain could not work even fully armed".
#
# STRICT UUID or nothing, mirroring the runner's `parse_attribution_session`
# (`policy_context.rs:288-295`): a non-UUID is dropped rather than forwarded, so
# a shell that exports something else can never make coord count a `malformed`
# on this door's behalf. Never fabricated and never substituted from another
# source -- coord validates the id fail-closed against the caller's own device
# before trusting it, so a wrong value is not a security problem, it is a silent
# mis-attribution, which is worse to debug.
caller_session_id() {
  # VALIDATE-THEN-FALL-THROUGH, not first-non-empty-then-validate. A stale
  # `QONTINUI_AGENT_SESSION_ID` left in a shell profile would otherwise mask a
  # perfectly good `CLAUDE_CODE_SESSION_ID` and silently disable attribution for
  # every call from that session -- the exact outcome this plan exists to end,
  # and indistinguishable in the output from "no id was available". Trying each
  # candidate in order and taking the first that VALIDATES keeps a deliberate
  # override working (a valid agent id still wins) while making a junk one
  # harmless. Pinned by scripts/caller-session-header-test.sh.
  local _c
  for _c in "${QONTINUI_AGENT_SESSION_ID:-}" "${CLAUDE_CODE_SESSION_ID:-}"; do
    # Enumerated hex class, NOT the ranges [0-9a-fA-F]. Shell bracket RANGES are
    # collation-dependent under LC_COLLATE unless `globasciiranges` is on (bash
    # >= 5.0 defaults it on, bash 4.x does not), and a glibc UTF-8 collation can
    # place accented characters inside `a-f`. An enumeration is ASCII by
    # construction on every shell and costs nothing.
    case "$_c" in
      [0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF]-[0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF]-[0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF]-[0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF]-[0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF][0123456789abcdefABCDEF])
        printf '%s' "$_c"; return 0 ;;
    esac
  done
  return 1
}

# build_rpc <method> <tool> <args-json> -> the JSON-RPC payload on stdout, or
# exit 1 with the reason on stderr. The args are parsed by the JSON reader, so
# a malformed object is refused HERE with its parse error, and an array or a
# scalar is refused as not-an-object - the forwarder would otherwise answer a
# JSON-RPC error that reads like coord's verdict on a local typo. The reader
# does the escaping; nothing here string-splices the caller's JSON.
build_rpc() {
  if [ "$JSON_READER" = jq ]; then
    if [ "$1" = "tools/list" ]; then
      jq -cn '{jsonrpc:"2.0",id:1,method:"tools/list",params:{}}'
    else
      # The arguments go in on STDIN (`input`), never on jq's argv: a native
      # jq.exe inherits Windows' 32767-character command line, and a
      # whole-body prompt-document replace (~41 KB) died there. Exactly ONE
      # JSON value is accepted: `input` alone would take the first of several
      # (or of a value followed by junk) and send it truncated, where
      # `--argjson` refused. jq would also send a NaN literal as null and an
      # Infinity one as DBL_MAX, and a non-UTF-8 byte as U+FFFD; the python arm
      # refuses all three, so this arm refuses them too. The arms are NOT
      # identical on every input: a leading BOM is skipped here and refused
      # there; Git Bash's grep 3.0 lets an encoded surrogate or a code point
      # above U+10FFFF through (glibc grep 3.11 refused both, measured under
      # WSL 2026-12-01); empty arguments are refused here and read as {} there,
      # but never reach either from the call verb, which substitutes {} first.
      # `grep -axv '.*'` in a UTF-8 locale matches a line holding an invalid
      # sequence (`.` matches only whole characters); grep ships everywhere
      # this script runs, where iconv does not (absent from Git Bash). The
      # check first proves itself on a known-bad byte: without a C.UTF-8
      # locale grep falls back to bytes and would pass everything. When the
      # probe fails the check is skipped with a note on stderr, which the call
      # verb discards when the build succeeds -- so on such a box an invalid
      # byte still goes out as U+FFFD; the python arm is unaffected.
      printf '\377' | LC_ALL=C.UTF-8 grep -qaxv '.*' 2>/dev/null
      local utf8_probe=$?
      if [ "$utf8_probe" -eq 0 ]; then
        printf '%s' "$3" | LC_ALL=C.UTF-8 grep -qaxv '.*' 2>/dev/null
        case $? in
          0) echo "arguments are not UTF-8" >&2; return 1 ;;
          1) ;;
          *) echo "arguments could not be checked for UTF-8 (grep failed)" >&2; return 1 ;;
        esac
      else
        case $utf8_probe in
          1) echo "coord-revive: UTF-8 check skipped on this box (no C.UTF-8 locale); jq will send any invalid byte as U+FFFD" >&2 ;;
          *) echo "coord-revive: UTF-8 check skipped on this box (grep rc=$utf8_probe); jq will send any invalid byte as U+FFFD" >&2 ;;
        esac
      fi
      printf '%s' "$3" | jq -cn --arg n "$2" '[inputs] as $all | if ($all|length) != 1 then error("arguments must be ONE JSON object, got \($all|length) values")
         else $all[0] as $a | if ($a|type) != "object" then error("arguments must be a JSON object ({...}), not \($a|type)")
         elif ([$a | .. | numbers | select(isnan or isinfinite)] | length) > 0 then error("arguments carry a non-finite number (NaN/Infinity), which is not JSON")
         else {jsonrpc:"2.0",id:1,method:"tools/call",params:{name:$n,arguments:$a}} end end'
    fi
  else
    # Arguments on STDIN, as on the jq arm, rather than in an environment
    # variable whose size limit is platform-defined. The build is captured
    # first so build_rpc returns PYTHON's status: piped straight into `tr`, a
    # refused non-object returned tr's 0 with an empty payload, which the call
    # verb then staged and sent instead of answering BAD_ARGUMENTS.
    local rpc_out
    rpc_out="$(printf '%s' "$3" | RPC_METHOD="$1" RPC_TOOL="$2" "$JSON_READER" -c 'import json,os,sys
m=os.environ["RPC_METHOD"]
if m=="tools/list":
    print(json.dumps({"jsonrpc":"2.0","id":1,"method":m,"params":{}})); sys.exit(0)
try: raw=sys.stdin.buffer.read().decode("utf-8")
except UnicodeDecodeError as e:
    sys.stderr.write("arguments are not UTF-8: %s\n" % e); sys.exit(1)
try: a=json.loads(raw or "{}")
except Exception as e:
    sys.stderr.write("arguments are not valid JSON: %s\n" % e); sys.exit(1)
if not isinstance(a,dict):
    sys.stderr.write("arguments must be a JSON object ({...}), not %s\n" % type(a).__name__); sys.exit(1)
try: out=json.dumps({"jsonrpc":"2.0","id":1,"method":m,"params":{"name":os.environ["RPC_TOOL"],"arguments":a}}, allow_nan=False)
except ValueError as e:
    sys.stderr.write("arguments carry a non-finite number (NaN, Infinity or an overflow such as 1e1000), which is not JSON: %s\n" % e); sys.exit(1)
print(out)')" || return 1
    printf '%s\n' "$rpc_out" | tr -d '\r'
  fi
}

# rpc_print_result: stdin = the JSON-RPC body. Prints `.result` on stdout and
# returns 0; prints `.error` on stderr and returns 3; returns 1 for neither.
# Both keys are read through envelope_require: `error` first (its presence IS
# the answer), then `result`, whose absence the helper reports as a typed
# UNKNOWN on stderr -- mapped to 1 here so the caller's HTTP_200_NOT_MCP arm
# still fires. A `result` holding null is PRESENT and printed as `null`.
rpc_print_result() {
  local body err rc
  body="$(cat)"
  if err="$(printf '%s' "$body" | envelope_require "coord-mcp tools/call" error - 2>/dev/null)" \
     && [ -n "$err" ] && [ "$err" != "null" ]; then
    printf '%s\n' "$err" >&2
    return 3
  fi
  printf '%s' "$body" | envelope_require "coord-mcp tools/call" result -
  rc=$?
  case "$rc" in
    0) return 0 ;;
    *) return 1 ;;
  esac
}

# ----- observe: a mirror rung reports itself (plan
# 2026-09-20-first-rung-coord-reachability-is-unmeasured-then-unfixed, Phase 2)
#
# A read served by the steering cache or a file mirror reaches NO server, so no
# observer can count it - and a session that fell all the way to a mirror is
# exactly the degraded session the first-rung metric exists to count. So the
# mirror rung posts ONE observation: a side-effect-free `tools/list` over the
# session's own proxy nonce (the runner writes a transport-rung row for every
# proxied call, tools/list included), DECLARING the mirror rung and the reporter
# that read it, with reporter-step `mirror`.
#
# Only when a door is LIVE - this verb walks no cascade and mints nothing, the
# same bound as call/tools. When the call is not carried, the observation is
# COUNTED rather than lost: one JSON line appended to
# ~/.qontinui/logs/coord-rung-unreported.jsonl ($QONTINUI_RUNG_UNREPORTED_LOG
# overrides). Surfacing that count through the runner's /health.transportRung
# `unreportedLocal` is the same plan's Phase 4 and not shipped yet; until then,
# and on any box with no runner, it stays a local file, and exit 2 says so. The two arguments are checked against
# closed lists BEFORE anything is sent or written, so neither a typo nor caller
# text can reach the header file or the log.
if [ "${1:-}" = "observe" ]; then
  shift
  VERB=observe; O_RUNG="${1:-}"; O_REPORTER="${2:-}"
  [ $# -eq 2 ] || { echo "coord-revive: observe takes exactly <rung> <reporter>" >&2; verb_usage; exit 4; }
  case "$O_RUNG" in
    steering_cache|file_mirror) ;;
    *) echo "coord-revive: observe -> BAD_ARGUMENTS (rung '$O_RUNG' is not a mirror rung: steering_cache | file_mirror)" >&2; exit 4 ;;
  esac
  case "$O_REPORTER" in
    coord|coord-revive|coord-skill|gate|mcp-client|policy|runner-proxy|unattended) ;;
    *) echo "coord-revive: observe -> BAD_ARGUMENTS (reporter '$O_REPORTER' is outside the closed reporter vocabulary)" >&2; exit 4 ;;
  esac
  O_HOME="${HOME:-${USERPROFILE:-}}"
  O_LOG="${QONTINUI_RUNG_UNREPORTED_LOG:-$O_HOME/.qontinui/logs/coord-rung-unreported.jsonl}"
  # Only now -- after the closed-list checks above -- may an interruption
  # append to the log (cr_interrupted counts it only when O_LOG is set).
  cr_phase door_resolution
  # o_unreported <reason-token>: the reason is one of this block's own literal
  # tokens, never caller or server text, so the line needs no escaping.
  o_unreported() {
    if mkdir -p "$(dirname "$O_LOG")" 2>/dev/null \
       && printf '{"ts":"%s","transport":"%s","reporter":"%s","reporter_step":"mirror","reason":"%s"}\n' \
            "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$O_RUNG" "$O_REPORTER" "$1" >> "$O_LOG" 2>/dev/null; then
      echo "coord-revive: observe -> UNREPORTED_LOCAL ($1): the $O_RUNG read was COUNTED in $O_LOG, not sent - this session's own proxy did not carry the observation (observe walks no cascade)" >&2
    else
      echo "coord-revive: observe -> LOST ($1, and $O_LOG could not be appended) - the $O_RUNG read is neither reported nor counted" >&2
    fi
    exit 2
  }
  find_own_cfg; O_FOC=$?
  [ "$O_FOC" -eq 2 ] && o_unreported "config_unreadable"
  [ "$O_FOC" -eq 0 ] || o_unreported "no_proxy_config"
  # A STDIO shim entry carries no url and no nonce: the shim names the door and
  # stages the credential's headers, exactly as the call/tools verbs do. A
  # proxy entry above it is the fallback; neither is counted locally.
  # At most TWO passes, exactly as call/tools: the second only when a stdio post
  # was provably not carried (0:401, curl 6/7) and a proxy entry sits above it.
  # An observation is a write, so nothing that may have reached a handler is
  # retried.
  O_POST_ATTEMPT=0
  while :; do
  O_POST_ATTEMPT=$((O_POST_ATTEMPT + 1))
  : > "$TMPD/odoorhdr"
  if [ "$OWN_CFG_KIND" = stdio ]; then
    stdio_door "$TMPD/odoorhdr"; O_SD=$?
    if [ "$O_SD" -eq 7 ]; then
      o_unreported "local_resource"
    elif [ "$O_SD" -ne 0 ]; then
      if [ -n "$PX_PATH" ]; then
        CFG_URL="$PX_URL"; CFG_KEY="$PX_KEY"; CFG_KEY_HEADER="$PX_KEY_HEADER"
        OWN_CFG_PATH="$PX_PATH"; OWN_CFG_KIND=proxy; CFG_CRED_PATH=""
      else
        o_unreported "stdio_door_unavailable"
      fi
    fi
  fi
  {
    if [ "$OWN_CFG_KIND" = stdio ]; then
      cat "$TMPD/odoorhdr"
    else
      printf '%s: %s\n' "$CFG_KEY_HEADER" "$CFG_KEY"
    fi
    if O_CALLER_SESSION="$(caller_session_id)"; then
      printf 'X-Coord-Caller-Session: %s\n' "$O_CALLER_SESSION"
    fi
    printf 'x-qontinui-transport: %s\n' "$O_RUNG"
    printf 'x-qontinui-reporter: %s\n' "$O_REPORTER"
    printf 'x-qontinui-reporter-step: mirror\n'
  } 2>/dev/null > "$TMPD/ohdr"
  [ -s "$TMPD/ohdr" ] || o_unreported "header_staging_failed"
  : > "$TMPD/obody"; : > "$TMPD/ocode"
  # Backgrounded and waited on, exactly as the call/tools POST below and for the
  # same reason: a trap is deferred while a FOREGROUND child runs, and a TERM to
  # this pid alone never reaches a background curl -- cr_interrupted forwards it.
  CR_RPC_BUDGET="$PROBE_TIMEOUT"; OCODE=""; OCE=""
  cr_phase rpc
  # `command curl`: bypasses any `curl` function inherited through the
  # environment, so $! is always the curl process the handler forwards TERM to.
  command curl -sS -o "$(curl_path "$TMPD/obody")" -w '%{http_code}' \
    --connect-timeout "$PROBE_CONNECT_TIMEOUT" -m "$PROBE_TIMEOUT" \
    -X POST "$CFG_URL" -H "Content-Type: application/json" \
    -H "@$(curl_path "$TMPD/ohdr")" -d "$RPC_LIST" 2>/dev/null > "$TMPD/ocode" {CR_ERR_FD}>&- &
  CR_CHILD=$!
  wait "$CR_CHILD"
  OCE=$?
  CR_CHILD=""
  { read -r OCODE < "$TMPD/ocode"; } 2>/dev/null
  # AFTER the capture: cr_phase resets `$?`.
  cr_phase reading_result
  rm -f "$TMPD/ohdr" "$TMPD/odoorhdr"
  [ -n "$OCODE" ] || OCODE="000"
  if [ "$OCE" = "0" ] && [ "$OCODE" = "200" ] && rpc_has_result < "$TMPD/obody"; then
    echo "coord-revive: observe -> REPORTED ($O_RUNG by $O_REPORTER, over $CFG_URL from $OWN_CFG_PATH; nothing minted)" >&2
    exit 0
  fi
  if [ "$O_POST_ATTEMPT" -eq 1 ] && [ "$OWN_CFG_KIND" = stdio ] && [ -n "$PX_PATH" ]; then
    case "$OCE:$OCODE" in
      0:401|6:*|7:*) # observe: same not-carried list as call/tools
        echo "coord-revive: observe -> the stdio door $CFG_URL did NOT carry the observation (curl exit $OCE, HTTP $OCODE: refused before dispatch or never connected) - retrying ONCE over the proxy-shaped entry in $PX_PATH" >&2
        CFG_URL="$PX_URL"; CFG_KEY="$PX_KEY"; CFG_KEY_HEADER="$PX_KEY_HEADER"
        OWN_CFG_PATH="$PX_PATH"; OWN_CFG_KIND=proxy; CFG_CRED_PATH=""
        cr_phase door_resolution
        continue ;;
    esac
  fi
  break
  done
  o_unreported "door_http_${OCODE:-000}_curl_${OCE}"
fi

# --floor-claim: a MODE of the cascade, not a verb (plan
# 2026-09-03-capability-floor-claims-carry-their-probe, D1). The cascade runs
# unchanged; only what stdout carries at the end differs (floor_claim_block).
FLOOR_CLAIM=0
if [ "${1:-}" = "--floor-claim" ]; then
  FLOOR_CLAIM=1
  shift
  [ $# -eq 0 ] || { echo "coord-revive: --floor-claim runs the cascade and takes no verb or argument" >&2; verb_usage; exit 4; }
fi

# --tenant-ok <uuid> (or COORD_REVIVE_CALL_TENANT_OK): acknowledge the ONE
# tenant this call acts in, so the tenant guard sends it although it is not the
# session's expected tenant. It must EQUAL the acting tenant read on the call;
# a non-uuid is BAD_ARGUMENTS here, a different uuid a refusal there. Plan
# 2026-11-23-coord-revive-call-acts-in-an-unchecked-tenant, D3.
CT_TENANT_OK="${COORD_REVIVE_CALL_TENANT_OK:-}"; CT_TENANT_OK_SRC="COORD_REVIVE_CALL_TENANT_OK"
if [ "${1:-}" = "--tenant-ok" ]; then
  CT_TENANT_OK="${2:-}"; CT_TENANT_OK_SRC="--tenant-ok"
  shift; [ $# -gt 0 ] && shift
  case "${1:-}" in
    call|tools) ;;
    *) echo "coord-revive: --tenant-ok <uuid> must be followed by the call or tools verb" >&2; verb_usage; exit 4 ;;
  esac
fi
case "${1:-}" in call|tools) ;; *) CT_TENANT_OK="" ;; esac
# Read through the named tenant's rule (_ct_trim: surrounding ASCII whitespace
# only), as the PowerShell twin reads -TenantOk (ConvertTo-CoordTenantName). A
# value that is not a uuid after it is still BAD_ARGUMENTS, and so is one that
# was only whitespace: it was given, so it is never read as no acknowledgement.
# The value shown is masked per BYTE (LC_ALL=C), as TENANT_INVALID's is, so one
# non-ASCII character can show as several '?'; PowerShell masks per UTF-16
# unit. Only the verdicts are pinned across the twins, not the shown text.
CT_TENANT_OK_RAW="$CT_TENANT_OK"
[ -z "$CT_TENANT_OK_RAW" ] || CT_TENANT_OK="$(_ct_trim "$CT_TENANT_OK_RAW")"
if [ -n "$CT_TENANT_OK_RAW" ] && ! is_uuid "$CT_TENANT_OK"; then
  echo "coord-revive: ${1:-call} -> BAD_ARGUMENTS ($CT_TENANT_OK_SRC '$(printf '%s' "$CT_TENANT_OK_RAW" | LC_ALL=C tr -c ' -~' '?' | one_line 80)' is not a tenant uuid). Local, before any request was sent." >&2
  exit 4
fi

if [ $# -gt 0 ]; then
  case "$1" in
    call|tools) ;;
    -h|--help|help) verb_usage; exit 0 ;;
    *) echo "coord-revive: unknown argument '$1'" >&2; verb_usage; exit 4 ;;
  esac
  VERB="$1"; shift
  cr_phase door_resolution
  V_TOOL=""; V_ARGS="{}"
  if [ "$VERB" = "call" ]; then
    V_TOOL="${1:-}"
    [ -n "$V_TOOL" ] || { echo "coord-revive: call needs a tool name" >&2; verb_usage; exit 4; }
    [ $# -le 2 ] || { echo "coord-revive: call takes ONE JSON argument - quote the object as a single argument" >&2; verb_usage; exit 4; }
    V_ARGS="${2:-}"
    # `-` reads the object from this script's own stdin, so a body past the
    # native command-line cap (32767 chars on Windows) need not ride argv
    # (parity with coord-owner-call.sh --call <tool> -, #3443).
    if [ "$V_ARGS" = "-" ]; then V_ARGS="$(cat)"; fi
    [ -n "$V_ARGS" ] || V_ARGS='{}'
    V_METHOD="tools/call"
  else
    [ $# -eq 0 ] || { echo "coord-revive: tools takes no arguments" >&2; verb_usage; exit 4; }
    V_METHOD="tools/list"
  fi

  # The request is built in memory first and only then staged, so a staging
  # file this box cannot write (a full TMPDIR, no free inode) reads as
  # NOT_STARTED_LOCAL_RESOURCE rather than as BAD_ARGUMENTS about valid JSON
  # (plan 2026-11-08-coord-revive-call-misreports-carried-requests-and-copies-body-text-into-its-verdict,
  # Phase 1). A command substitution is a pipe, not a file, so the build itself
  # needs no disk.
  if ! V_RPC="$(build_rpc "$V_METHOD" "$V_TOOL" "$V_ARGS" 2>/dev/null)"; then
    echo "coord-revive: $VERB -> BAD_ARGUMENTS ($(build_rpc "$V_METHOD" "$V_TOOL" "$V_ARGS" 2>&1 >/dev/null | one_line 300)). Local, before any request was sent." >&2
    exit 4
  fi
  # Compared byte for byte: a disk that fills mid-write leaves a non-empty,
  # truncated file, and sending that would read as a coord refusal.
  if ! { printf '%s\n' "$V_RPC" > "$TMPD/rpc"; } 2>/dev/null \
     || ! printf '%s\n' "$V_RPC" | cmp -s - "$TMPD/rpc"; then
    not_started "could not stage the request body under $TMPD"
  fi

  # A non-uuid $QONTINUI_TENANT_ID is refused HERE, before any config file
  # or credential is read -- where the PowerShell twin refuses it (plan
  # 2026-11-23-coord-revive-call-acts-in-an-unchecked-tenant, D3).
  V_TOOL_LABEL="${V_TOOL:-}"; [ "$VERB" = tools ] && V_TOOL_LABEL="tools/list"
  call_tenant_refuse_invalid_name "$VERB" "$V_TOOL_LABEL" || exit 8
  find_own_cfg; V_FOC=$?
  if [ "$V_FOC" -eq 2 ]; then
    echo "coord-revive: $VERB -> CONFIG_UNREADABLE ($CFG_UNREADABLE_PATH: $CFG_UNREADABLE). The walk up from $PWD STOPPED there rather than reading a further .mcp.json, which would describe a different config. NOTHING was sent - a LOCAL fault, not a coord verdict." >&2
    exit 7
  fi
  if [ "$V_FOC" -ne 0 ]; then
    echo "coord-revive: $VERB -> NO_PROXY_CONFIG (no proxy-shaped coord-mcp .mcp.json with a key, and no stdio coord-mcp-shim entry naming --credential, on the walk up from $PWD).${CFG_TRIED}" >&2
    echo "  This session has no provisioned nonce to ride - a LOCAL fact, not a coord verdict. This verb does not mint one (that would evict a live peer's workdir slot): use a session the runner provisioned, /gate for a gate write, or the PowerShell coord-read.ps1 read verbs." >&2
    exit 1
  fi
  # What the walk from $PWD found, before any fallback rewrites it: the OK
  # line's source= label compares it with the walk from the session's own
  # workdir (cfg_ownership_label, D5).
  # shellcheck disable=SC2034  # read by cfg_ownership_label in the module
  CT_WALK_PAIR="$OWN_CFG_PATH|$PX_PATH"

  # A STDIO shim entry: the shim stages the credential's headers into a private
  # file and names the door; the block below appends the caller session to it.
  V_DOOR_HDRS=""
  if [ "$OWN_CFG_KIND" = stdio ]; then
    stdio_door "$TMPD/vdoorhdr"; V_SD=$?
    # 7: this box could not stage the shim's files, so no fallback can stage
    # its own either; the typed line is already on stderr.
    [ "$V_SD" -eq 7 ] && exit 7
    if [ "$V_SD" -eq 0 ]; then
      V_DOOR_HDRS="$TMPD/vdoorhdr"
      CFG_KEY_HEADER="the shim's allowlisted credential headers"
    elif [ -n "$PX_PATH" ]; then
      # The stdio verdict is already on stderr; ride the proxy entry above it,
      # exactly as this verb did before it understood stdio entries.
      echo "coord-revive: $VERB -> falling back to the proxy-shaped entry in $PX_PATH (above the stdio entry in $OWN_CFG_PATH)" >&2
      CFG_URL="$PX_URL"; CFG_KEY="$PX_KEY"; CFG_KEY_HEADER="$PX_KEY_HEADER"
      OWN_CFG_PATH="$PX_PATH"; OWN_CFG_KIND=proxy; CFG_CRED_PATH=""
    else
      exit 1
    fi
  fi

  # At most TWO passes: the second only when a stdio request was provably not
  # carried and a proxy entry sits above it (see find_own_cfg). The body below
  # is deliberately NOT re-indented under the loop: scripts/
  # caller-session-header-test.sh locates the staging group by its two-space
  # `{` / `} ... > "$TMPD/vhdr"` lines.
  # v_take_preflight_verdict: the verdict below becomes the identity
  # PRE-FLIGHT's (DAT_* from door_acting_tenant) - for a write whose pre-flight
  # was not carried (gate 11), and for a read whose not-carried pre-flight ran
  # out the one deadline. The bound named is the one that capped that request:
  # the call's own COORD_REVIVE_CALL_TIMEOUT when what was left of it was below
  # the probe budget, else the probe budget.
  v_take_preflight_verdict() {
    V_PREFLIGHT=1
    VCE="$DAT_CE"; VCODE="${DAT_CODE:-000}"
    VBODY="$(cat "$DAT_BODY" 2>/dev/null)"
    VCURLERR="$(one_line 200 < "$DAT_ERR" 2>/dev/null)"
    V_BUDGET="$DAT_BUDGET"
    if awk -v b="$DAT_BUDGET" -v p="${PROBE_TIMEOUT:-15}" 'BEGIN { exit !(p ~ /^[0-9]+(\.[0-9]+)?$/ && b + 0 < p + 0) }'; then
      V_BUDGET="$CALL_TIMEOUT"
    fi
  }
  V_POST_ATTEMPT=0; V_PREFLIGHT=""; V_BUDGET="$CALL_TIMEOUT"
  # What a budget that runs out now leaves true of the call; the stdio retry
  # below changes it, because a request has left this box by then.
  V_UNSENT="the call was NOT sent"
  # ONE deadline for the census, the identity pre-flight(s) and the call POST
  # (lib/coord-revive-call-tenant.sh ct_deadline_start): COORD_REVIVE_CALL_TIMEOUT
  # bounds the verb's requests together, not each one.
  ct_deadline_start "$CALL_TIMEOUT"
  while :; do
  V_POST_ATTEMPT=$((V_POST_ATTEMPT + 1))

  # The nonce and, when this session can prove one, its own caller-session id.
  # Both go in the SAME file because the nonce must never reach argv (served
  # policy `security-and-autonomy` credential hygiene) and `curl -H @file` reads
  # every line of it as a separate header. The session id is not a credential,
  # but splitting it onto a second `-H` would buy nothing and lose the single
  # staging failure mode below.
  {
    if [ -n "${V_DOOR_HDRS:-}" ]; then
      cat "$V_DOOR_HDRS"
    else
      printf '%s: %s\n' "$CFG_KEY_HEADER" "$CFG_KEY"
    fi
    if V_CALLER_SESSION="$(caller_session_id)"; then
      printf 'X-Coord-Caller-Session: %s\n' "$V_CALLER_SESSION"
    fi
    # The transport-rung DECLARATION (plan
    # 2026-09-20-first-rung-coord-reachability-is-unmeasured-then-unfixed,
    # Phase 2). ALWAYS `loopback_proxy`: these verbs ride only the session's own
    # .mcp.json, either a proxy-shaped entry (find_own_cfg -> read_cfg) or a
    # stdio shim entry (stdio_door, which refuses any door the shim's
    # `--print-door` names that is not a loopback `/coord-mcp` url). They
    # never walk L3-L5, so the rung is fixed by
    # construction rather than by the cascade's verdict.
    # Literals, not variables: the runner folds any value outside its closed
    # vocabulary to `unknown`, and check #89 pins these two spellings.
    printf 'x-qontinui-transport: loopback_proxy\n'
    printf 'x-qontinui-reporter: coord-revive\n'
  # `2>/dev/null` BEFORE `>` deliberately: bash applies redirections left to
  # right, so with the file redirect first a failure to OPEN it is printed on
  # the original stderr before the suppression takes effect -- a raw shell line
  # ahead of the typed AUTH_HEADER_STAGING_FAILED diagnostic below, in a script
  # whose whole design is typed diagnostics. This ordering preserves what the
  # previous `{ printf ... > file; } 2>/dev/null` nesting gave for free.
  } 2>/dev/null > "$TMPD/vhdr"
  if [ ! -s "$TMPD/vhdr" ]; then
    # Exit 7, the NOT_STARTED class: nothing left this box (the verdict word is
    # kept, since callers grep it).
    echo "coord-revive: $VERB -> AUTH_HEADER_STAGING_FAILED (could not write the header file under $TMPD - LOCAL fault, says nothing about coord; NOTHING was sent)" >&2
    exit 7
  fi
  # THE TENANT GUARD, once per POST attempt over the header file this attempt
  # sends (plan 2026-11-23-coord-revive-call-acts-in-an-unchecked-tenant, D3/D4;
  # lib/coord-revive-call-tenant.sh). 8 = refused, nothing sent
  # (TENANT_MISMATCH / TENANT_UNKNOWN; TENANT_INVALID is refused earlier, before
  # find_own_cfg, and never reaches this gate); 10 = the identity pre-flight over a
  # stdio door was itself not carried, so move to the proxy entry above it
  # exactly as for a not-carried POST below; 11 = the pre-flight of a WRITE,
  # or of any call under a NAMED tenant, was not carried to an answer (no
  # stdio->proxy move left), so nothing was sent and the DOOR's own verdict is
  # rendered below from the pre-flight's outcome -- never a TENANT_* one.
  call_tenant_gate "$V_POST_ATTEMPT"; V_CTG=$?
  case "$V_CTG" in
    0) ;;
    11)
      rm -f "$TMPD/vhdr" "$TMPD/vdoorhdr"
      v_take_preflight_verdict
      break ;;
    12)
      rm -f "$TMPD/vhdr" "$TMPD/vdoorhdr"
      echo "coord-revive: $VERB -> NOT_STARTED_LOCAL_RESOURCE (the tenant pre-flight failed on THIS box: $CT_LOCAL_REASON - a LOCAL fault that says nothing about coord or the door $CFG_URL; NOTHING was sent, so re-issuing once the box is fixed is safe)" >&2
      exit 7 ;;
    13)
      rm -f "$TMPD/vhdr" "$TMPD/vdoorhdr"
      echo "coord-revive: $VERB -> CALL_BUDGET_EXHAUSTED (the COORD_REVIVE_CALL_TIMEOUT budget of ${CALL_TIMEOUT}s was spent before the identity pre-flight over $CFG_URL could run, so $V_UNSENT - re-issue with a larger budget)" >&2
      exit 1 ;;
    10)
      CFG_URL="$PX_URL"; CFG_KEY="$PX_KEY"; CFG_KEY_HEADER="$PX_KEY_HEADER"
      OWN_CFG_PATH="$PX_PATH"; OWN_CFG_KIND=proxy; CFG_CRED_PATH=""; V_DOOR_HDRS=""
      rm -f "$TMPD/vhdr" "$TMPD/vdoorhdr"
      cr_phase door_resolution
      continue ;;
    *) rm -f "$TMPD/vhdr" "$TMPD/vdoorhdr"; exit 8 ;;
  esac
  # Each file curl's redirections name must exist BEFORE curl runs: a
  # redirection bash cannot open stops the command before it starts, and that
  # used to surface as `UNREACHABLE (curl exit 1 ...)` - true, but it lost the
  # fact that no request left this box (measured at 6-8 free inodes by session
  # 86b12955, evidence/r12-inode-curl-starts.log, cited in the plan above).
  { : > "$TMPD/vbody" && : > "$TMPD/verr" && : > "$TMPD/vcode"; } 2>/dev/null \
    || not_started "could not create the response, status or error file under $TMPD"
  # TIMING SEAM (plan 2026-10-21-account-migration-strands-subagent-transcripts-
  # and-forks-live-sessions, Phase 6a): when the caller names a file, append one
  # `rpc_send_ms <epoch ms>` line per POST attempt, stamped just before the POST,
  # so the caller can split door resolution from the RPC itself. Taken from
  # bash's own $EPOCHREALTIME (no fork); a bash without it writes nothing, which
  # the caller reads as unmeasured, never as zero. Best effort, never fatal.
  # The file also receives cr_phase's `phase <name> <ms>` lines, so its lines
  # are TOKEN-keyed: a reader selects `rpc_send_ms` by its token, never by its
  # position (plan 2026-10-23-coord-revive-prints-nothing-when-interrupted-
  # before-its-verdict).
  if [ -n "${COORD_REVIVE_TIMING_FILE:-}" ]; then
    __vt="${EPOCHREALTIME:-}"; __vt="${__vt/[.,]/}"
    case "$__vt" in
      ''|*[!0-9]*) ;;
      *) { printf 'rpc_send_ms %s\n' "${__vt%???}" >> "$COORD_REVIVE_TIMING_FILE"; } 2>/dev/null ;;
    esac
  fi
  # The POST runs in the BACKGROUND and is waited on, so a TERM to this pid is
  # handled within a bounded time (bash defers a trap until a FOREGROUND child
  # exits -- up to -m $CALL_TIMEOUT), and cr_interrupted forwards that TERM to
  # $CR_CHILD so the request cannot outlive the INTERRUPTED line. The http code
  # goes through a file read with the builtin `read`: the same fork count as the
  # `$( )` this replaced.
  VCODE=""; VCE=""
  # What is left of the one deadline. Spent (under 0.1 s) -> refused unsent,
  # never `-m 0`, which curl reads as NO limit.
  V_BUDGET="$(ct_remaining)"; [ -n "$V_BUDGET" ] || V_BUDGET="$CALL_TIMEOUT"
  if [ "$V_BUDGET" = 0 ] && [ "${DAT_CARRIED:-}" = no ]; then
    # The identity pre-flight WAS sent and the door did not carry it to an
    # answer before the one deadline (an UNNAMED read proceeds past a
    # not-carried pre-flight; a write, or a call under a named tenant, never
    # gets here). What spent the budget is the
    # DOOR, so the verdict is the door's own (a TIMEOUT, exit 1) - "a
    # not-carried pre-flight gets the door's own verdict" - and the call was
    # NOT sent. CALL_BUDGET_EXHAUSTED is for a budget that ran out without the
    # door failing: before anything was sent, or while it answered late.
    rm -f "$TMPD/vhdr" "$TMPD/vdoorhdr"
    v_take_preflight_verdict
    break
  fi
  if [ "$V_BUDGET" = 0 ]; then
    rm -f "$TMPD/vhdr" "$TMPD/vdoorhdr"
    echo "coord-revive: $VERB -> CALL_BUDGET_EXHAUSTED (the COORD_REVIVE_CALL_TIMEOUT budget of ${CALL_TIMEOUT}s was spent before the call over $CFG_URL could start, so $V_UNSENT - re-issue with a larger budget)" >&2
    exit 1
  fi
  CR_RPC_BUDGET="$V_BUDGET"
  cr_phase rpc
  # `command curl`: see the observe POST above.
  command curl -sS -o "$(curl_path "$TMPD/vbody")" -w '%{http_code}' \
    --connect-timeout "$PROBE_CONNECT_TIMEOUT" -m "$V_BUDGET" \
    -X POST "$CFG_URL" -H "Content-Type: application/json" \
    -H "@$(curl_path "$TMPD/vhdr")" --data-binary "@$(curl_path "$TMPD/rpc")" 2>"$TMPD/verr" > "$TMPD/vcode" {CR_ERR_FD}>&- &
  CR_CHILD=$!
  wait "$CR_CHILD"
  VCE=$?
  CR_CHILD=""
  { read -r VCODE < "$TMPD/vcode"; } 2>/dev/null
  # AFTER the `$?` capture: cr_phase resets `$?`, and a failed curl read as 0
  # would fall into the 0:* arms below.
  cr_phase reading_result
  rm -f "$TMPD/vhdr" "$TMPD/vdoorhdr"
  VBODY="$(cat "$TMPD/vbody" 2>/dev/null)"
  VCURLERR="$(one_line 200 < "$TMPD/verr")"
  [ -n "$VCODE" ] || VCODE="000"
  if [ "$V_POST_ATTEMPT" -eq 1 ] && [ "$OWN_CFG_KIND" = stdio ] && [ -n "$PX_PATH" ]; then
    # Write-safe: only an outcome that provably reached NO handler is retried.
    case "$VCE:$VCODE" in
      0:401|6:*|7:*)
        echo "coord-revive: $VERB -> the stdio door $CFG_URL (credential $CFG_CRED_PATH) did NOT carry the call (curl exit $VCE, HTTP $VCODE: refused before dispatch or never connected) - retrying ONCE over the proxy-shaped entry in $PX_PATH; its outcome is the one reported below" >&2
        V_UNSENT="the call was NOT carried: the stdio door did not carry it (curl exit $VCE, HTTP $VCODE) and the retry was not sent"
        CFG_URL="$PX_URL"; CFG_KEY="$PX_KEY"; CFG_KEY_HEADER="$PX_KEY_HEADER"
        OWN_CFG_PATH="$PX_PATH"; OWN_CFG_KIND=proxy; CFG_CRED_PATH=""; V_DOOR_HDRS=""
        cr_phase door_resolution
        continue ;;
    esac
  fi
  break
  done
  # V_PREFLIGHT: the verdict below is the identity PRE-FLIGHT's, not the call's
  # (call_tenant_gate returned 11): the call itself was never sent, so every
  # "may have been carried" / "presumed LOST" tail is replaced by a not-sent
  # one, and the exit is the door's (1), or 7 when this box lost the answer.
  V_TAIL_CARRIED="the call MAY have been carried - read the state it would have written before re-issuing it"
  V_TAIL_LOST="the call was NOT carried - a write here is presumed LOST, re-issue and verify by read"
  V_RC_CARRIED=6
  if [ -n "$V_PREFLIGHT" ]; then
    V_PRE_WHAT="the write"; [ "${CT_CLASS:-write}" = write ] || V_PRE_WHAT="the call"
    V_TAIL_CARRIED="the identity PRE-FLIGHT was sent and its answer lost on this box, so $V_PRE_WHAT was NOT sent - re-issuing it is safe once the box has room"
    V_TAIL_LOST="the identity PRE-FLIGHT was not carried, so $V_PRE_WHAT was NOT sent - re-issue it once this door answers"
    V_RC_CARRIED=7
    case "$VCE:$VCODE" in
      0:200)
        echo "coord-revive: $VERB -> HTTP_200_NOT_MCP (the identity pre-flight over $CFG_URL answered 200 without a JSON-RPC object - treat the door as dead: $(printf '%s' "$VBODY" | one_line 200); $V_PRE_WHAT was NOT sent)" >&2
        exit 1 ;;
    esac
  fi
  case "$VCE:$VCODE" in
    0:200)
      # A JSON-RPC surface answers 200 for in-band errors too; the reader
      # decides which it was and prints to the matching stream.
      printf '%s' "$VBODY" | rpc_print_result
      VRC=$?
      case "$VRC" in
        0)
          # The envelope advisory (Phase 2 of plan
          # 2026-09-03-capability-floor-claims-carry-their-probe): a result that
          # parsed to ZERO rows under a known list key is UNKNOWN(envelope), not
          # an empty corpus, until a control read against a known-present record
          # confirms the key. stderr only - stdout stays the raw result so
          # scripted callers are unchanged. `-1` (no known key at all) says
          # nothing either way and prints nothing.
          if [ "$(printf '%s' "$VBODY" | rpc_result_rows)" = "0" ]; then
            echo "coord-revive: $VERB -> 0 rows under known list keys (hits/records/results/items/findings/documents/work_units/gates/tools/alerts) - UNKNOWN(envelope) until confirmed against a known-present record; do not read this as an empty corpus" >&2
          fi
          call_tenant_after "$TMPD/vbody"
          if [ "$OWN_CFG_KIND" = stdio ]; then
            echo "coord-revive: $VERB -> OK over $CFG_URL (credential $CFG_CRED_PATH named by the stdio shim entry in $OWN_CFG_PATH, read by $CFG_DOOR_SHIM --print-door; $(cfg_ownership_label stdio), nothing minted)" >&2; exit 0
          fi
          echo "coord-revive: $VERB -> OK over $CFG_URL (nonce from $OWN_CFG_PATH, header $CFG_KEY_HEADER; $(cfg_ownership_label proxy), nothing minted)" >&2; exit 0 ;;
        3) echo "coord-revive: $VERB -> RPC_ERROR (the tool answered with a JSON-RPC error - printed above; that is ITS answer, the door carried the call)" >&2; exit 3 ;;
        *) echo "coord-revive: $VERB -> HTTP_200_NOT_MCP (200 without a JSON-RPC result or error - treat the door as dead: $(printf '%s' "$VBODY" | one_line 200))" >&2; exit 1 ;;
      esac ;;
    23:*)
      # The answer was received and could not be stored, whatever status line
      # came with it: never read a body this box does not hold. classify()
      # names it; the exit is the CARRIED class, never the not-carried one.
      VV="$(classify "$VCE" "$VCODE" "$VBODY" "$PROBE_CONNECT_TIMEOUT" "$V_BUDGET" "$VCURLERR")"
      [ -n "$VCURLERR" ] && VV="$VV [curl: $VCURLERR]"
      echo "coord-revive: $VERB -> $VV (door $CFG_URL from ${CFG_CRED_PATH:-$OWN_CFG_PATH}; $V_TAIL_CARRIED)" >&2
      exit "$V_RC_CARRIED" ;;
    *:401)
      # TWO different 401s arrive here and they have OPPOSITE recoveries, so the
      # body decides before the wording does. `runner_credential_*` is the
      # runner refusing the call out of its own dead coord credential while the
      # nonce is fine (plan 2026-09-12-runner-loads-with-an-expired-coord-credential-and-tells-nobody,
      # DD4); everything else is the nonce.
      case "$VBODY" in
        *runner_credential_*)
          VRC_POSTURE="$(runner_credential_field "$VBODY" code)"
          [ -n "$VRC_POSTURE" ] || VRC_POSTURE="$(runner_credential_code_textual "$VBODY")"
          VRC_POSTURE="${VRC_POSTURE#runner_credential_}"
          [ -n "$VRC_POSTURE" ] || VRC_POSTURE="unstated"
          case "$VRC_POSTURE" in *[!a-z_]*) VRC_POSTURE="invalid" ;; esac
          VRC_SINCE="$(runner_credential_field "$VBODY" since)"
          VRC_REMEDY="$(runner_credential_field "$VBODY" remedy)"
          echo "coord-revive: $VERB -> RUNNER_CREDENTIAL_$(printf '%s' "$VRC_POSTURE" | tr '[:lower:]' '[:upper:]') (the forwarder at $CFG_URL answered 401 ITSELF; HTTP 401 with code=runner_credential_$VRC_POSTURE since ${VRC_SINCE:-unstated}). The nonce in ${CFG_CRED_PATH:-$OWN_CFG_PATH} is FINE and the TRANSPORT is healthy - what is dead is THIS RUNNER's own coord credential." >&2
          echo "  Next: the nonce is fine; the runner's credential is $VRC_POSTURE; the L4/L5 doors will work and a re-provision will NOT. Run 'bash coord-revive.sh' (no verb) and re-issue over the bearer rung it names - L4 (\$COORD_DEVICE_JWT, ~/.qontinui/coord-device-jwt, the runner mint) and L5 (the bootstrap credential) carry their OWN credentials and do not go through this forwarder. A new session will not help either: every session on this box shares the runner that is refusing. Do NOT rotate the key, do NOT re-provision (it mints a fresh nonce for a credential that stays dead and evicts whatever holds this workdir's slot), and do NOT restart the runner (served policy production-and-cost runner-lifecycle). remedy=${VRC_REMEDY:-unstated}" >&2
          exit 1 ;;
      esac
      echo "coord-revive: $VERB -> COORD_MCP_PROXY_UNAUTHORIZED (the forwarder at $CFG_URL rejected the nonce in ${CFG_CRED_PATH:-$OWN_CFG_PATH}; HTTP 401). The BINDING was superseded or never registered - the TRANSPORT is healthy." >&2
      if [ "$OWN_CFG_KIND" = stdio ]; then
        echo "  Recovery for THIS caller: the credential file was re-read just now, so the key on disk is itself stale - run 'bash coord-revive.sh' (no verb) for the full cascade, which finds a sibling key or a bearer. The NATIVE MCP client here is the stdio shim, which re-reads the same file per request: it recovers by itself if the runner rewrites the file, and is dead with it otherwise. NEVER restart the runner over this, and this verb never mints (a /coord-mcp/provision-session mint evicts the live peer holding this workdir's slot)." >&2
        exit 1
      fi
      echo "  Recovery for THIS caller: the file was re-read just now, so the key on disk is itself stale - run 'bash coord-revive.sh' (no verb) for the full cascade, which finds a sibling key or a bearer. Recovery for the NATIVE MCP client: it cannot re-read .mcp.json, so start a NEW SESSION. NEVER restart the runner over this, and this verb never mints (a /coord-mcp/provision-session mint evicts the live peer holding this workdir's slot)." >&2
      exit 1 ;;
    *)
      VV="$(classify "$VCE" "$VCODE" "$VBODY" "$PROBE_CONNECT_TIMEOUT" "$V_BUDGET" "$VCURLERR")"
      [ -n "$VCURLERR" ] && VV="$VV [curl: $VCURLERR]"
      case "$VV" in
        CARRIED_ANSWER_UNREAD*)
          echo "coord-revive: $VERB -> $VV (door $CFG_URL from ${CFG_CRED_PATH:-$OWN_CFG_PATH}; $V_TAIL_CARRIED)" >&2
          exit "$V_RC_CARRIED" ;;
      esac
      echo "coord-revive: $VERB -> $VV (door $CFG_URL from ${CFG_CRED_PATH:-$OWN_CFG_PATH}; $V_TAIL_LOST)" >&2
      exit 1 ;;
  esac
fi

# ----- Spawn-time breadcrumb: the runner's OWN reason, when it left one --------
# `.coord-mcp-status` is a breadcrumb the RUNNER's coord-mcp provisioning
# drops into the workdir it is provisioning (for an agent session,
# that agent's PRIMARY worktree) when that provisioning went DEGRADED —
# `qontinui-runner/src-tauri/src/coord_mcp.rs`, `write_degraded_breadcrumb`.
# This script only READS it; /gate and /policy instruct an agent to read it, and
# the runner's own `qontinui-pr` CLI POINTS at it in its no-credential error
# without opening it; none of them writes it.
#
# It is read here because six of its fourteen reasons say THAT provisioning pass
# wrote no `.mcp.json` (no device JWT in the runner's access_token slot; a
# bearer whose `sub_type` is neither device nor agent; a workdir the
# non-clobber guard refused (a foreign `.mcp.json`, an unparseable one, or no
# file at all at a secondary runner's umbrella root); an unresolvable bound API
# port, device or agent path; an agent JWT with no `sub`). In those cases L1
# finding nothing in your own cwd is not a second mystery — it is the documented
# consequence of a fault the runner already diagnosed. Without this line the
# cascade reports the SYMPTOM while the CAUSE sits one directory read away.
#
# The other eight are the PROBE's typed verdicts — TIMEOUT (the 12s budget
# expired; NOT known dead, the runner may merely be saturated),
# CONNECT_REFUSED, UNAUTHORIZED (401), CREDENTIAL_REFRESHING (503), some other
# HTTP status, HTTP_200_NOT_MCP, an unclassified TRANSPORT error, and the
# runner-credential verdict (the .mcp.json and its nonce are FINE; the RUNNER's
# own coord credential is the half at fault, so a new session will not
# help) — and they
# mean the opposite: a `.mcp.json` WAS written. The first seven say the probe
# got no usable answer at spawn; the eighth says the RUNNER's own credential is
# dark, and its provision-time writer runs before any probe at all.
# The first seven reuse the same vocabulary this script's own per-door table
# uses, on purpose, and so does the eighth: classify() has a runner_credential_*
# arm, read BEFORE the nonce arm, and prints RUNNER_CREDENTIAL_<POSTURE>. Same
# word in the breadcrumb and at the live door, so one grep spans both — and the
# same recovery from either, which is L4/L5 rather than a re-provision.
# Fourteen reasons across SIXTEEN call sites (the writer's own two
# files): two reasons are each written from two of them. A breadcrumb whose
# parenthetical still GUESSES a three-way cause — a dead port, or a stale nonce
# 401, or coord being down — came from a runner build predating those verdicts.
# It established none of them; read it as "no 2xx within 3s" and nothing more.
# (The disjunction is described here rather than quoted: a verbatim copy is the
# thing a runner test now asserts is unreconstructible, and it should not be
# re-seeded from a reader either.)
#
# Count the reasons from the source, never from this comment: the set moves in
# both directions. Re-derive it with scripts/breadcrumb-reason-drift.py; since
# 2026-09-06 that script runs in CI (.github/workflows/doc-transcription-parity.yml)
# against runner main, so a stale count here reddens a PR.
#
# NOT "the session never had a .mcp.json": `coord_mcp_safe_to_write` passes a
# workdir whose file is absent OR holds solely our own coord-mcp config, and the
# refusal arms return either side of that check (three of the eight never reach
# it) and none of them DELETES — so a RE-provision of a workdir that
# already carried one leaves the stale file in place. L1 probing a stale port or
# an evicted nonce is fully consistent with a "NOT written" breadcrumb.
#
# It NEVER changes the verdict. Three limits, all stated in the output rather
# than left to the reader:
#   - PRESENCE is spawn-time, and this reader SAYS HOW OLD. The runner clears it
#     (`clear_degraded_breadcrumb`) on a successful probe, but whether anything
#     re-evaluates it BETWEEN provisioning passes is a property of the runner
#     build, so a session that recovered on its own can keep a stale file. A
#     stamped breadcrumb carries `written_at` on line 2; past the TTL below it
#     is reported STALE — not as a fault, not as health, and never as a reason
#     to skip a probe. An UNSTAMPED (legacy) one has UNKNOWN age and gets the
#     same treatment, which is the common case while older builds are still on
#     the fleet. (A re-provision of the same workdir — a second terminal, a
#     looping agent — can clear or rewrite it on any build; a boot reconcile or
#     a periodic sweep on a newer build can clear or re-date one, but neither
#     ever CREATES one.)
#   - ABSENCE is UNKNOWN, never health. A healthy provision writes nothing, and
#     so does a hand-typed session, a workdir the runner never provisioned, and
#     a build predating the breadcrumb. One further silence is DELIBERATE and is
#     an absence over a LIVE door: when the non-clobber guard refuses a workdir
#     that already DECLARES a coord-mcp (an agent-JWT config held by the
#     no-downgrade guard, or a secondary runner declining the primary's
#     shared-root config) the runner writes nothing, because a permanent
#     never-cleared UNREACHABLE line in a session that works is worse than none.
#     Declared is only a `/mcpServers/coord-mcp` key test, never proof the door
#     answers, so a dead entry buys the same silence.
#     A non-device/agent `sub_type` is NOT in this list — that arm breadcrumbs
#     unconditionally; this comment claimed otherwise until 2026-08-28.
#     Reporting an absent breadcrumb as "coord-mcp was fine at spawn" would be
#     exactly the silent-empty-is-unknown error this script exists to stop
#     making.
#   - SCOPE is the cwd, deliberately. L2 sweeps siblings for `.mcp.json` because
#     ANY live door serves you; a breadcrumb is the opposite — it describes ONE
#     workdir's provisioning, so a sibling's copy is another session's evidence
#     and quoting it here would be the inference this script refuses to make.
#     But the runner writes into the workdir IT provisioned, which on a linked
#     worktree may be the primary checkout rather than your cwd (measured: the
#     worktree copy was gone 29h later while the checkout's survived — plan
#     2026-08-20-worktree-spawn-autonomy-and-trust-preconditions, finding 18),
#     so the absent case says where else to look instead of implying nothing
#     exists anywhere.

# ----- Freshness: the file is a SNAPSHOT, so this reader must say WHEN --------
# A stamping runner appends a SECOND line — one JSON object carrying
# `written_at`, `workdir`, `port`, `verdict`, `build_id` and `schema`. Reading it
# is what lets a three-second-old verdict be told from a three-week-old one.
#
# THE SPLIT MUST HAPPEN BEFORE `one_line`, NOT AFTER. `one_line` maps every
# newline to a space, so piping the whole file through it CONCATENATES line 2
# onto line 1 — raw JSON glued to the end of the `BREADCRUMB:` line, and again
# inside the DEAD verdict block that is written to be pasted as evidence. The
# 4KB read cap and the 400-char flatten of line 1 are unchanged; only the order
# is. (This is why this script had to change BEFORE the stamping runner reached
# a box, not after.)
CRUMB_TTL_SECS=1800   # 30 min. Past it the breadcrumb EXPLAINS; it never CONCLUDES.

# read_crumb_meta: stdin = line 2. stdout = EXACTLY four lines — written_at,
# verdict, workdir, schema — or NOTHING when the line is not a JSON object.
# Emitting nothing rather than four empties is what lets the caller tell
# "unstamped or unparseable" from "stamped with a field missing"; an empty
# string that reads as a VALUE is the failure class read_eval_error exists for.
read_crumb_meta() {
  if [ "$JSON_READER" = jq ]; then
    jq -r 'if type == "object"
           then [(.written_at // ""), (.verdict // ""), (.workdir // ""), (.schema // "")]
                | map(if type == "string" then . else tostring end) | .[]
           else empty end' 2>/dev/null
  else
    "$JSON_READER" -c 'import json,sys
try: d=json.load(sys.stdin)
except Exception: sys.exit(0)
if not isinstance(d, dict): sys.exit(0)
for k in ("written_at","verdict","workdir","schema"):
    v=d.get(k)
    if v is None: v=""
    if not isinstance(v,str): v=json.dumps(v)
    print(v.replace("\r"," ").replace("\n"," "))' 2>/dev/null
  fi
}

# crumb_age_secs <iso8601-utc> — whole seconds since that stamp, empty if it
# cannot be read. Deliberately NOT `date -d`: a BSD/macOS date rejects `-d` and
# would silently print nothing, which would read as "no stamp" over a perfectly
# good one. The reader this script already proved working does the arithmetic.
crumb_age_secs() {
  [ -n "${1:-}" ] || return 0
  if [ "$JSON_READER" = jq ]; then
    jq -rn --arg t "$1" 'try ((now | floor) - ($t | fromdateiso8601)) catch empty' 2>/dev/null
  else
    "$JSON_READER" -c 'import sys,time,calendar
s=sys.argv[1].strip()
for f in ("%Y-%m-%dT%H:%M:%SZ","%Y-%m-%dT%H:%M:%S"):
    try:
        print(int(time.time()) - calendar.timegm(time.strptime(s,f))); break
    except ValueError:
        continue' "$1" 2>/dev/null
  fi
}

# fmt_age <seconds> -> 45s / 4m / 2h13m / 3d4h. Coarse on purpose: the decision
# is fresh-vs-stale, and a precise age would invite reading it as precision
# about coord, which this file never had.
fmt_age() {
  local s=$1
  if   [ "$s" -lt 60 ];    then printf '%ds' "$s"
  elif [ "$s" -lt 3600 ];  then printf '%dm' "$((s / 60))"
  elif [ "$s" -lt 86400 ]; then printf '%dh%dm' "$((s / 3600))" "$(((s % 3600) / 60))"
  else printf '%dd%dh' "$((s / 86400))" "$(((s % 86400) / 3600))"
  fi
}

CRUMB_FILE="$PWD/.coord-mcp-status"
CRUMB=""            # line 1 — the statement every reader quotes
CRUMB_META=""       # line 2 — the JSON stamp, when the writing build made one
CRUMB_QUAL="age UNKNOWN"
CRUMB_NOTE=""
CRUMB_WRITTEN_AT=""
CRUMB_VERDICT=""
CRUMB_WORKDIR=""
CRUMB_SCHEMA=""
# Capped at READ time: the breadcrumb is two short lines, so a stray large file
# here costs a 4KB read rather than a full slurp into a shell variable.
if [ -r "$CRUMB_FILE" ]; then
  CRUMB_RAW="$(head -c 4096 < "$CRUMB_FILE" 2>/dev/null)"
  CRUMB="$(printf '%s\n' "$CRUMB_RAW" | sed -n '1p' | one_line 400)"
  CRUMB_META="$(printf '%s\n' "$CRUMB_RAW" | sed -n '2p' | one_line 2048)"
fi
if [ -n "$CRUMB" ]; then
  CRUMB_AGE=""
  if [ -n "$CRUMB_META" ]; then
    CRUMB_FIELDS="$(printf '%s' "$CRUMB_META" | read_crumb_meta)"
    if [ -n "$CRUMB_FIELDS" ]; then
      CRUMB_WRITTEN_AT="$(printf '%s\n' "$CRUMB_FIELDS" | sed -n '1p')"
      CRUMB_VERDICT="$(printf '%s\n' "$CRUMB_FIELDS" | sed -n '2p')"
      CRUMB_WORKDIR="$(printf '%s\n' "$CRUMB_FIELDS" | sed -n '3p')"
      CRUMB_SCHEMA="$(printf '%s\n' "$CRUMB_FIELDS" | sed -n '4p')"
      CRUMB_AGE="$(crumb_age_secs "$CRUMB_WRITTEN_AT")"
      # Non-numeric OR NEGATIVE is UNKNOWN, not zero: a stamp in the future is a
      # clock disagreement, and "0s old" would be the freshest possible reading
      # of the least trustworthy possible file.
      case "$CRUMB_AGE" in ''|*[!0-9]*) CRUMB_AGE="" ;; esac
    fi
  fi
  if [ -z "$CRUMB_AGE" ]; then
    if [ -z "$CRUMB_META" ]; then
      CRUMB_NOTE=" [LEGACY: line 1 only, no stamp - written by a runner build predating the stamped breadcrumb, so its age is UNKNOWN. Treated exactly like an expired one: STALE, NOT evidence of the current state. The probes below decide.]"
    else
      CRUMB_NOTE=" [UNSTAMPED AGE: line 2 is present but carries no readable written_at (unparseable, or a clock ahead of this one), so its age is UNKNOWN. STALE - NOT evidence of the current state. The probes below decide.]"
    fi
  elif [ "$CRUMB_AGE" -gt "$CRUMB_TTL_SECS" ]; then
    CRUMB_QUAL="age $(fmt_age "$CRUMB_AGE")"
    CRUMB_NOTE=" [STALE: older than the ${CRUMB_TTL_SECS}s TTL, so it is NOT evidence of the current state - it explains, it does not conclude. The probes below decide.]"
  else
    CRUMB_QUAL="age $(fmt_age "$CRUMB_AGE")"
    CRUMB_NOTE=" [within the ${CRUMB_TTL_SECS}s TTL - still SPAWN-TIME evidence about ONE provisioning pass, never a probe of coord now.]"
  fi
  [ -n "$CRUMB_VERDICT" ] && CRUMB_QUAL="$CRUMB_QUAL, verdict $CRUMB_VERDICT"
  [ -n "$CRUMB_WORKDIR" ] && CRUMB_QUAL="$CRUMB_QUAL, workdir $CRUMB_WORKDIR"
  if [ -n "$CRUMB_WORKDIR" ] && [ "$CRUMB_WORKDIR" != "$PWD" ]; then
    CRUMB_NOTE="$CRUMB_NOTE [WORKDIR MISMATCH: it describes $CRUMB_WORKDIR, not this cwd ($PWD). The runner writes into the workdir IT provisioned, which from a linked worktree is often the primary checkout - so this is another directory's evidence.]"
  fi
  if [ -n "$CRUMB_SCHEMA" ] && [ "$CRUMB_SCHEMA" != "1" ]; then
    CRUMB_NOTE="$CRUMB_NOTE [SCHEMA $CRUMB_SCHEMA: this reader knows schema 1, so anything beyond written_at/verdict/workdir may be misread - open the file yourself.]"
  fi
  echo "BREADCRUMB ($CRUMB_QUAL): $CRUMB_FILE (runner, spawn-time): $CRUMB$CRUMB_NOTE" >&2
else
  echo "BREADCRUMB: none in this cwd ($CRUMB_FILE: absent, unreadable or empty) - UNKNOWN, not health. A healthy provision writes nothing, and so does a workdir the runner never provisioned. The runner writes into the workdir IT provisioned, which on a linked worktree may be the primary checkout rather than here." >&2
fi

# ----- The APPROVAL half: DECLARED is not the same as ALLOWED TO LOAD ----------
# The whole cascade below probes ONE half of the wiring. `.mcp.json` DECLARES the
# coord-mcp server; a settings key APPROVES it, and Claude Code will not load a
# project-scoped server it has not approved. The two halves fail INDEPENDENTLY
# and only the declaration half leaves a `.coord-mcp-status` breadcrumb, so an
# absent `coord_*` tool has at least two causes and everything above this block
# can distinguish exactly one of them.
#
# That is not a hypothetical: PR #370 restored the approval key after PR #256
# deleted it, and closed with the gap this block fills -- "/coord-revive cannot
# name this failure mode. Its L1 door re-reads .mcp.json, which comes back
# healthy in exactly this case, so the cascade would report a LIVE transport
# while tools stay masked." A recovery tool that reports LIVE at the exact moment
# an agent has no coord tools is the mask this script exists to replace, wearing
# a success label -- the same defect class as the false DEADs the cascade already
# guards against, with the sign flipped.
#
# WHAT THIS BLOCK IS NOT. It reports what it READ; it does not reproduce Claude
# Code's resolution and never claims to. Three documented facts make a
# file-reading reporter unable to decide approval on its own, and all three are
# printed rather than silently assumed:
#
#   1. A repository's OWN approvals are gated on WORKSPACE TRUST. An approval in
#      the project's `.claude/settings.json` does not count in a folder you have
#      not trusted: interactively "Claude Code asks you before connecting them.
#      The repository's own approvals don't count". Approvals from `~/.claude.json`
#      and from managed settings still apply there.
#   2. Trust is keyed on the GIT REPOSITORY ROOT, and in a linked worktree on the
#      MAIN CHECKOUT's root -- which is why the key below is resolved from
#      `--git-common-dir` rather than from $PWD. It is stored as
#      `projects["<root>"].hasTrustDialogAccepted` in `~/.claude.json`, the key
#      the docs name for trusting a folder by hand.
#   3. In a `claude -p` run or an SDK session the trust dialog never appears and
#      project servers are "connected without asking, approved or not". So a
#      HELD_UNTRUSTED reading is NOT a prediction that your tools are masked --
#      it is a statement about one input, in a session type this script cannot
#      observe from inside a shell.
#
# The one asymmetry worth acting on: `disabledMcpjsonServers` "still rejects the
# server, even in an untrusted folder", in any settings file and every permission
# mode. It is the only reading here that is decisive on its own, which is why it
# outranks every other token in the summary.
#
# IT NEVER CHANGES THE VERDICT, for the same reason the breadcrumb does not: the
# doors below are a DIFFERENT transport from the session's native coord_* tools,
# and the approval half governs only the latter. A LIVE door plus a withheld
# approval is a perfectly coherent pair -- and it is precisely the pair no line
# in this script could previously print.
#
# $HOME_DIR is hoisted here from L4 (source 2 re-uses it); $USERPROFILE is the
# documented fallback rather than an improvisation -- see the note there.
# $OWN is hoisted for the same reason: this block and L1 read the same file, and
# a second variable naming one path is how two readers of "the config" drift.
HOME_DIR="${HOME:-${USERPROFILE:-}}"
OWN="$PWD/.mcp.json"

# WHERE CLAUDE CODE ACTUALLY KEEPS THESE TWO FILES.
#
# $CLAUDE_CONFIG_DIR relocates BOTH of them, and reading the home-derived paths
# on a machine that sets it is not a near miss -- it is a different file with a
# different answer. Measured on the operator box 2026-08-30, where
# CLAUDE_CONFIG_DIR=C:\claude\.claude-tiohorst:
#
#   ~/.claude.json                    mtime 2026-07-17,  7 projects, 1 trusted,
#                                     NO entry for the config repo
#   $CLAUDE_CONFIG_DIR/.claude.json   mtime 2026-08-30, 12 projects, 8 trusted,
#                                     config repo hasTrustDialogAccepted: true
#
# Reading the first reports `noentry` -> APPROVAL_TRUST_UNKNOWN for a folder
# whose trust IS recorded -- the silent always-UNKNOWN this file calls the worst
# shape a diagnostic can take, on the very machine the block was written for.
# This class has burned this fleet before and is recorded in
# `.claude/commands/cleanup-steward.md`: a flag written to ~/.claude/settings.json
# while $CLAUDE_CONFIG_DIR pointed elsewhere, so the file Claude Code loads never
# carried it.
#
# THE TWO SHAPES DIFFER, so this is a per-file resolution and not one prefix
# swap. Unset: settings at `~/.claude/settings.json`, store at `~/.claude.json`
# -- a directory apart. Set: BOTH sit directly in $CLAUDE_CONFIG_DIR (verified
# on the operator box, both files present).
#
# Backslashes normalised -- the variable arrives as `C:\claude\...` on Windows
# while every other path here is forward-slash. Same handling as
# `scripts/lib/claude-registry-name.sh`.
#
# Empty means UNRESOLVED, not "use the default": with neither $CLAUDE_CONFIG_DIR
# nor a home directory there is no path to read, and the layer says so rather
# than reporting an absence it never looked for.
if [ -n "${CLAUDE_CONFIG_DIR:-}" ]; then
  CC_DIR="${CLAUDE_CONFIG_DIR//\\//}"
  CC_SETTINGS="$CC_DIR/settings.json"
  CC_STORE="$CC_DIR/.claude.json"
elif [ -n "$HOME_DIR" ]; then
  CC_SETTINGS="$HOME_DIR/.claude/settings.json"
  CC_STORE="$HOME_DIR/.claude.json"
else
  CC_SETTINGS=""
  CC_STORE=""
fi

# approval_keys -- reads ONE settings-shaped JSON doc on STDIN and prints three
# space-separated tokens: <enabled> <all> <disabled>.
#
#   enabled/disabled : named | unnamed | absent | badtype
#   all              : true | false | absent | badtype
#   whole line       : badjson, when the document does not parse
#
# STDIN, not a path argument, for the reason spelled out on read_cfg: under an
# inherited MSYS_NO_PATHCONV a POSIX path reaches a NATIVE jq.exe/python.exe
# unconverted, the open fails, and every field comes back EMPTY -- which here
# would print "no approval found anywhere" for a machine that is correctly
# approved. Same wording-in-one-place discipline as cfg_shape_token: both readers
# emit TOKENS and the prose lives below, so the two arms cannot drift.
#
# The `type` guards are load-bearing, not defensive noise: `enabledMcpjsonServers`
# set to a string rather than an array is a real hand-edit mistake, and reporting
# it as `absent` would name a cause that is WRONG rather than merely missing.
approval_keys() {
  if [ "$JSON_READER" = jq ]; then
    jq -r '
      def arr(k): (.[k]) as $v
        | if $v == null then "absent"
          elif ($v | type) != "array" then "badtype"
          elif ($v | index("coord-mcp")) != null then "named"
          else "unnamed" end;
      def flag: (.enableAllProjectMcpServers) as $v
        | if $v == null then "absent"
          elif ($v | type) != "boolean" then "badtype"
          elif $v then "true" else "false" end;
      if type != "object" then "badjson"
      else arr("enabledMcpjsonServers") + " " + flag + " " + arr("disabledMcpjsonServers") end
      ' 2>/dev/null || echo badjson
  else
    "$JSON_READER" -c 'import json,sys
try: d=json.load(sys.stdin)
except Exception: print("badjson"); sys.exit(0)
if not isinstance(d,dict): print("badjson"); sys.exit(0)
def arr(k):
    v=d.get(k)
    if v is None: return "absent"
    if not isinstance(v,list): return "badtype"
    return "named" if "coord-mcp" in v else "unnamed"
f=d.get("enableAllProjectMcpServers")
flag="absent" if f is None else ("badtype" if not isinstance(f,bool) else ("true" if f else "false"))
print(arr("enabledMcpjsonServers"),flag,arr("disabledMcpjsonServers"))' 2>/dev/null || echo badjson
  fi
}

# claude_json_project -- the same three tokens plus a trust token, read out of
# the `projects` map of `~/.claude.json` for ONE key.
#
# The key travels in the ENVIRONMENT, never on argv -- which keeps a filesystem
# layout off the process list, the habit `.claude/**` is linted for.
#
# That is NOT because the environment is a safe channel for a path. This comment
# claimed until 2026-08-30 that "an env value is not path-converted", and the
# claim is false: MSYS rewrites a POSIX-LOOKING value on its way into a native
# child through EITHER channel. Measured under Git Bash with jq 1.8.2, and again
# with the python fallback, which saw the identical rewrite. The caller is what
# makes this channel safe -- it names the variable in `MSYS2_ENV_CONV_EXCL`
# before spawning the reader. Read that block before changing how the key
# arrives; dropping the exclusion reintroduces a permanent, silent `noentry`.
#
#   trust : accepted | declined | noentry | nomap
#
# `noentry` and `declined` are kept APART on purpose. "No entry at all" is a
# folder Claude Code has never been started in; "false" is one it has, and where
# trust was not granted. Collapsing them would report a never-visited path as a
# refusal.
claude_json_project() {
  if [ "$JSON_READER" = jq ]; then
    jq -r '
      def arr($o; k): ($o[k]) as $v
        | if $v == null then "absent"
          elif ($v | type) != "array" then "badtype"
          elif ($v | index("coord-mcp")) != null then "named"
          else "unnamed" end;
      (env.COORD_REVIVE_TRUST_KEY // "") as $k
      | if type != "object" or ((.projects // null) | type) != "object" then "nomap absent absent absent"
        elif (.projects | has($k)) | not then "noentry absent absent absent"
        else (.projects[$k]) as $p
          | (if ($p | type) != "object" then "nomap"
             elif ($p.hasTrustDialogAccepted // false) == true then "accepted"
             else "declined" end)
            + " " + arr($p; "enabledMcpjsonServers")
            + " " + (($p.enableAllProjectMcpServers) as $f
                     | if $f == null then "absent"
                       elif ($f | type) != "boolean" then "badtype"
                       elif $f then "true" else "false" end)
            + " " + arr($p; "disabledMcpjsonServers")
        end' 2>/dev/null || echo "badjson absent absent absent"
  else
    "$JSON_READER" -c 'import json,os,sys
try: d=json.load(sys.stdin)
except Exception: print("badjson absent absent absent"); sys.exit(0)
k=os.environ.get("COORD_REVIVE_TRUST_KEY","")
pr=d.get("projects") if isinstance(d,dict) else None
if not isinstance(pr,dict): print("nomap absent absent absent"); sys.exit(0)
if k not in pr: print("noentry absent absent absent"); sys.exit(0)
p=pr[k]
if not isinstance(p,dict): print("nomap absent absent absent"); sys.exit(0)
def arr(key):
    v=p.get(key)
    if v is None: return "absent"
    if not isinstance(v,list): return "badtype"
    return "named" if "coord-mcp" in v else "unnamed"
f=p.get("enableAllProjectMcpServers")
flag="absent" if f is None else ("badtype" if not isinstance(f,bool) else ("true" if f else "false"))
print(("accepted" if p.get("hasTrustDialogAccepted") is True else "declined"),arr("enabledMcpjsonServers"),flag,arr("disabledMcpjsonServers"))' 2>/dev/null || echo "badjson absent absent absent"
  fi
}

# resolve_main_checkout -- the folder workspace trust is KEYED on.
#
# NOT $PWD and NOT --show-toplevel. The documented rule is the git repository
# root, and "in a worktree, it uses the MAIN checkout's root". `--git-common-dir`
# points at the main repo's .git from a linked worktree and from the canonical
# checkout alike, so ONE dirname yields the main checkout in both -- the same
# anchor resolve_root() uses, stopped one level earlier. Reading the worktree's
# own path instead would look up a `projects` key that has never existed and
# report `noentry` for a repository whose trust was granted years ago.
#
# $PWD ONLY -- and this is a DELIBERATE divergence from resolve_root(), which
# falls back to $HERE. The two are answering different questions. resolve_root
# hunts for the fleet's workspace root, and any anchor that finds it is as good
# as another. Trust is a property of the folder the SESSION is in: outside a
# repository the documented key is "the directory you started from". $HERE is
# where this skill file happens to live -- always inside qontinui-claude-config
# -- so accepting it as a fallback would report THAT repository's trust for a
# session running somewhere else entirely, which is a named-but-WRONG cause and
# strictly worse than the honest $PWD the caller falls back to.
# It is right for a normal checkout (`<repo>/.git` -> `<repo>`), from a
# subdirectory of one, and for a linked worktree (the common dir is the MAIN
# repo's `.git` wherever you stand). It is NOT right under `--separate-git-dir`
# or in a bare repo, where the git dir is not `<checkout>/.git` and the dirname
# lands on an unrelated parent. Neither shape exists on this fleet; a wrong key
# there reports `noentry`, which the output already states as UNKNOWN rather
# than as a refusal, so the failure mode is a shrug and not a false verdict.
resolve_main_checkout() {
  local gc out
  gc="$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" || { printf ''; return; }
  case "$gc" in ""|"."|"..") printf ''; return ;; esac
  out="$(dirname "$gc")"
  # Guarded AFTER the dirname as well as before it. `--path-format=absolute` is
  # honoured by every git this fleet runs, but a git that accepted the flag and
  # returned a bare `.git` would leave `dirname` = `.`, which is NON-EMPTY -- so
  # the caller's `-n` test passes, TRUST_KEY becomes "." and every lookup
  # silently reports `noentry` for a machine whose trust is recorded. The
  # pre-dirname guard was inherited from resolve_root() and does not cover this.
  case "$out" in ""|"."|"..") printf ''; return ;; esac
  printf '%s' "$out"
}

# read_one <file> — bash opens it, so no path crosses to a native reader.
#
# A leading UTF-8 BOM is stripped, because the two readers DISAGREE about one.
# Measured 2026-08-30: `/c/Users/<windows-user>/.claude/settings.json` starts EF BB BF
# (PowerShell writes it that way); jq 1.8.2 parses it fine, `python -c
# json.load` fails with "Expecting value: line 1 column 1". Without this the
# same file reads as real settings on a jq box and as `does not parse as JSON`
# on a python one -- a platform-dependent answer from a tool whose whole point
# is a typed, reproducible cause.
#
# The BOM bytes are built with printf rather than written literally, so this
# file stays pure ASCII for the lint that checks exactly that.
approval_read() {
  [ -r "$1" ] || return 1
  local content bom
  content="$(cat < "$1" 2>/dev/null)" || return 1
  bom="$(printf '\357\273\277')"
  printf '%s' "${content#"$bom"}"
}

APPROVAL_LINES=""
approval_note() { APPROVAL_LINES="${APPROVAL_LINES}APPROVAL: $1
"; }

# The declaration half, restated here in the approval block's own terms. This is
# only a `/mcpServers/coord-mcp` KEY test -- the same test the runner's
# non-clobber guard makes, and never proof the door answers. L1 above is what
# says whether it answers; the point here is that with NO declaration there is
# nothing for a settings key to approve, so a missing approval is not the story.
APPROVAL_DECLARED="unreadable"
if [ -r "$OWN" ]; then
  if [ "$JSON_READER" = jq ]; then
    APPROVAL_DECLARED="$(jq -r 'if (type == "object") and (((.mcpServers // null) | type) == "object") and (.mcpServers | has("coord-mcp")) then "yes" else "no" end' < "$OWN" 2>/dev/null || echo badjson)"
  else
    APPROVAL_DECLARED="$("$JSON_READER" -c 'import json,sys
try: d=json.load(sys.stdin)
except Exception: print("badjson"); sys.exit(0)
s=d.get("mcpServers") if isinstance(d,dict) else None
print("yes" if isinstance(s,dict) and "coord-mcp" in s else "no")' < "$OWN" 2>/dev/null || echo badjson)"
  fi
  [ -n "$APPROVAL_DECLARED" ] || APPROVAL_DECLARED="badjson"
fi
case "$APPROVAL_DECLARED" in
  yes)        approval_note "declaration $OWN: coord-mcp DECLARED (a /mcpServers/coord-mcp key test only - L1 above is what says whether it ANSWERS)" ;;
  no)         approval_note "declaration $OWN: no coord-mcp entry - there is nothing here for a settings key to approve, so the missing half is the DECLARATION (see the breadcrumb above), not the approval" ;;
  badjson)    approval_note "declaration $OWN: does not parse as JSON - the declaration half is UNKNOWN from here" ;;
  *)          approval_note "declaration $OWN: absent or unreadable - UNKNOWN, and the same absence the breadcrumb above describes" ;;
esac

# The trust anchor, and the settings layers, in the documented precedence order:
# managed settings, then `--settings`, then project-local, then shared project,
# then user. Managed settings and `--settings` are deliberately NOT guessed at --
# their locations are platform- and invocation-specific, and inventing a path to
# report "absent" for would be a named-but-wrong cause.
TRUST_KEY="$(resolve_main_checkout)"
[ -n "$TRUST_KEY" ] || TRUST_KEY="$PWD"
APPROVAL_ENABLED_IN=""   # layers naming coord-mcp in an approving key
APPROVAL_UNGATED=""      # ...of those, the ones workspace trust does NOT gate
APPROVAL_DISABLED_IN=""  # layers naming it in disabledMcpjsonServers

approval_layer() {  # <label> <path> <trust-gated: yes|no>
  local label="$1" path="$2" gated="$3" toks e a dis
  if [ ! -r "$path" ]; then
    approval_note "$label $path: absent or unreadable - a statement of ABSENCE, not of a withheld approval"
    return
  fi
  toks="$(approval_read "$path" | approval_keys | one_line 200)"
  # `read`, not `set --`: this runs at script scope via its caller and clobbering
  # the positional parameters is a side effect a diagnostic must not have.
  read -r e a dis <<<"$toks"
  [ -n "$e" ] || e="badjson"; [ -n "$a" ] || a="absent"; [ -n "$dis" ] || dis="absent"
  if [ "$e" = "badjson" ]; then
    # No claim about what Claude Code would make of the same file. This line used
    # to add "and Claude Code would not read an approval out of it either",
    # which nothing here tested -- and a BOM'd settings file, the most likely way
    # to reach this arm on Windows, is one Claude Code plainly does load. UNKNOWN
    # is the honest stopping point; asserting the consequence is a named-but-wrong
    # cause.
    approval_note "$label $path: does not parse as JSON for this reader - UNKNOWN"
    return
  fi
  approval_note "$label $path: enabledMcpjsonServers=$e enableAllProjectMcpServers=$a disabledMcpjsonServers=$dis"
  if [ "$e" = "named" ] || [ "$a" = "true" ]; then
    APPROVAL_ENABLED_IN="$APPROVAL_ENABLED_IN $label"
    [ "$gated" = "yes" ] || APPROVAL_UNGATED="$APPROVAL_UNGATED $label"
  fi
  [ "$dis" = "named" ] && APPROVAL_DISABLED_IN="$APPROVAL_DISABLED_IN $label"
  return 0
}

# Project-supplied layers are read at $PWD -- the SAME anchor as the `.mcp.json`
# above, and deliberately NOT the trust key.
#
# Those are two different questions and conflating them was this block's first
# bug (caught in pre-PR review). Project settings are read from the PROJECT
# directory; only TRUST is keyed on the repository root and, in a worktree, on
# the main checkout. Reading the approval at the main checkout while reading the
# declaration at $PWD meant a session in `agent-worktrees/<uuid>` whose own
# `.claude/settings.local.json` approves coord-mcp would be told
# NO_APPROVAL_FOUND -- a false negative on a correctly approved session, and on
# this fleet the DEFAULT path rather than an edge, since sessions run under
# QONTINUI_AGENT_WORKTREE_MODE=1. `settings.local.json` is per-machine and
# gitignored, so it is also the file most likely to differ between the two.
approval_layer "project-local" "$PWD/.claude/settings.local.json" yes
approval_layer "project-shared" "$PWD/.claude/settings.json" yes
if [ -n "$CC_SETTINGS" ]; then
  # UNGATED, and this one is quoted rather than reasoned to: the approvals that
  # "still apply in an untrusted folder" are `~/.claude/settings.json`, managed
  # settings, and settings passed with `--settings`. This is that first entry --
  # at whichever path $CLAUDE_CONFIG_DIR puts it.
  approval_layer "user" "$CC_SETTINGS" no
else
  approval_note "user settings: neither \$CLAUDE_CONFIG_DIR nor \$HOME/\$USERPROFILE is set, so this layer has no path to read - a LOCAL environment fault (HOME_UNRESOLVED), not an absent approval"
fi

# The user store (`.claude.json`) is where the INTERACTIVE approval actually
# lands, and it is one of the sources that keeps applying in an untrusted folder
# -- so it is read even though it is not a settings file. It also carries the
# trust bit itself. $CC_STORE, not a home-derived path: see the resolution block
# above for the measurement that made that distinction load-bearing.
APPROVAL_TRUST="unknown"
if [ -n "$CC_STORE" ] && [ -r "$CC_STORE" ]; then
  # EXPORTED, not an assignment-prefix. `VAR=x cmd1 | cmd2` sets VAR for cmd1
  # ONLY, and the reader is cmd2 -- the key would arrive empty, no `projects`
  # entry would ever match, and every machine would report `noentry` (UNKNOWN)
  # for a folder whose trust is recorded. A silent always-UNKNOWN is the worst
  # shape a diagnostic can take: it looks like an answer.
  #
  # ...and EXCLUDED from MSYS's env path conversion, which is the half this
  # comment used to get WRONG. `claude_json_project`'s header claimed an env
  # value "is not path-converted" and that argv was the only hazard. Measured on
  # the operator box 2026-08-30, jq 1.8.2 under Git Bash: with the shell holding
  # `/tmp/tmp.ABC/c5/proj`, native jq read `env.X` as
  # `C:/Users/<windows-user>/AppData/Local/Temp/tmp.ABC/c5/proj`. MSYS rewrites
  # POSIX-LOOKING VALUES on the way into a native child whether they ride on argv
  # or in the environment -- the python fallback reader saw the identical
  # rewrite, so this is the MSYS runtime, not a jq behaviour.
  #
  # The rewritten key then matches no `projects` entry and the block reports
  # `noentry` forever: exactly the silent always-UNKNOWN the paragraph above
  # calls the worst shape a diagnostic can take, arrived at by a different route.
  #
  # NOT live on this fleet, and the reason is worth stating so nobody "simplifies"
  # this away: TRUST_KEY normally comes from `--git-common-dir`, which already
  # yields a native `D:/...` spelling that MSYS passes through untouched
  # (measured in the same run). The bug bites where the key is POSIX-spelled --
  # a session started outside a repo under an MSYS mount, and the self-test's own
  # `mktemp -d` sandbox, which is what caught it.
  #
  # Scoped to a COMMAND SUBSTITUTION subshell so both variables die with it.
  # MSYS2_ENV_CONV_EXCL is read by the MSYS runtime for every native child, and
  # the L1-L4 doors below spawn native curl -- widening their environment as a
  # side effect of a settings read is not a trade this block gets to make.
  # Appended rather than assigned, so an outer value keeps its entries.
  CJ_TOKS="$(
    export COORD_REVIVE_TRUST_KEY="$TRUST_KEY"
    case ";${MSYS2_ENV_CONV_EXCL-};" in
      *";COORD_REVIVE_TRUST_KEY;"*) ;;
      *) export MSYS2_ENV_CONV_EXCL="${MSYS2_ENV_CONV_EXCL:+$MSYS2_ENV_CONV_EXCL;}COORD_REVIVE_TRUST_KEY" ;;
    esac
    approval_read "$CC_STORE" | claude_json_project | one_line 200
  )"
  # EMPTY means the reader produced nothing, and that is NOT the same as "not
  # read". jq exits 0 printing NOTHING on empty input, so its `|| echo badjson`
  # fallback cannot fire -- a zero-byte ~/.claude.json would report
  # "was not read" on CI (jq) and "badjson" on Windows (python), for the same
  # file. Normalising here keeps the two readers on one vocabulary; the guard
  # belongs at the call site because only the caller knows the file WAS opened.
  [ -n "$CJ_TOKS" ] || CJ_TOKS="badjson absent absent absent"
  read -r APPROVAL_TRUST CJ_E CJ_A CJ_D <<<"$CJ_TOKS"
  [ -n "$APPROVAL_TRUST" ] || APPROVAL_TRUST="badjson"
  [ -n "$CJ_E" ] || CJ_E="absent"; [ -n "$CJ_A" ] || CJ_A="absent"; [ -n "$CJ_D" ] || CJ_D="absent"
  # The RESOLVED path, not the literal `~/.claude.json` this line used to print.
  # Every other layer names the file it opened; this one did not, so the single
  # line that would let a reader notice the wrong store was read was the one line
  # that hid it -- which is how the $CLAUDE_CONFIG_DIR bug above survived being
  # looked at.
  approval_note "user-store $CC_STORE projects[$TRUST_KEY]: enabledMcpjsonServers=$CJ_E enableAllProjectMcpServers=$CJ_A disabledMcpjsonServers=$CJ_D"
  # Counted as an APPROVAL, but NOT as an ungated one. `~/.claude.json` is where
  # the interactive approval lands and it is plainly a user-level store, so it is
  # tempting to file it beside the user settings file above -- but the documented
  # list of what still applies in an untrusted folder names
  # `~/.claude/settings.json`, managed settings and `--settings`, and not this.
  # Asserting ungated here would be extending a citation rather than reading one,
  # which is the one thing the summary must not do. Left gated, an approval found
  # only here reports TRUST_UNKNOWN instead of a confident APPROVED_UNGATED --
  # the conservative direction, and it says which fact it is missing.
  if [ "$CJ_E" = "named" ] || [ "$CJ_A" = "true" ]; then
    APPROVAL_ENABLED_IN="$APPROVAL_ENABLED_IN user-store"
  fi
  [ "$CJ_D" = "named" ] && APPROVAL_DISABLED_IN="$APPROVAL_DISABLED_IN user-store"
else
  approval_note "user-store ${CC_STORE:-<unresolved: neither \$CLAUDE_CONFIG_DIR nor \$HOME/\$USERPROFILE is set>}: absent or unreadable - the trust bit and any stored approval are UNKNOWN from here"
fi
case "$APPROVAL_TRUST" in
  accepted) approval_note "trust $TRUST_KEY: ACCEPTED (hasTrustDialogAccepted true) - repository-supplied approvals count in this folder" ;;
  declined) approval_note "trust $TRUST_KEY: NOT accepted (hasTrustDialogAccepted is not true - either explicitly false, or absent from an entry that does exist; this reading does not separate those) - a repository's OWN approvals do not count here, though the user store and managed settings still do" ;;
  noentry)  approval_note "trust $TRUST_KEY: no projects entry at all - UNKNOWN, and NOT the same as a refusal: this is a folder Claude Code has no record of being started in. Trust is keyed on the git repository root, and on the MAIN checkout's root from a worktree, which is the key resolved here" ;;
  nomap|badjson) approval_note "trust $TRUST_KEY: the user store has no readable projects map - UNKNOWN" ;;
  *)        approval_note "trust $TRUST_KEY: UNKNOWN (~/.claude.json was not read)" ;;
esac

# Trim the leading space the accumulators carry, so a summary reads
# "(project-shared)" rather than "( project-shared)".
APPROVAL_ENABLED_IN="${APPROVAL_ENABLED_IN# }"
APPROVAL_UNGATED="${APPROVAL_UNGATED# }"
APPROVAL_DISABLED_IN="${APPROVAL_DISABLED_IN# }"

# The summary.
#
# THE DECLARATION IS TESTED FIRST, ahead of the rejection. Those are not
# competing claims about one question -- NOT_APPLICABLE is a statement about the
# declaration and REJECTED about the approval -- and putting the rejection first
# printed "Remove the entry; no door below can work around it" for a server that
# is not declared here at all, suppressing the line that points at the half
# actually missing. Within the approval question the rejection still outranks
# everything, because it is the one reading that is decisive on its own.
#
# `$APPROVAL_DECLARED` has FOUR values, not two. Testing it for exactly "no"
# let `badjson` and the `unreadable` initialiser fall through to the final else,
# whose text asserts "coord-mcp is declared" -- flatly contradicting the
# declaration line printed moments earlier on stderr, and reachable by simply
# running this from a directory with no `.mcp.json`, which is what the knowledge
# base tells people to do in the sibling repos. A missing declaration and an
# unreadable one are different answers and get different tokens.
if [ "$APPROVAL_DECLARED" = "no" ]; then
  APPROVAL_VERDICT="NOT_APPLICABLE - no coord-mcp is declared in this cwd, so there is no project-scoped server here to approve. The missing half is the DECLARATION; read the breadcrumb line above, not this block."
elif [ "$APPROVAL_DECLARED" != "yes" ]; then
  APPROVAL_VERDICT="DECLARATION_UNKNOWN - this cwd's .mcp.json was absent, unreadable or unparseable ($APPROVAL_DECLARED), so whether there is anything here to approve is UNKNOWN and the approval half cannot be summarised. That is a statement about THIS directory only; the layer readings above still stand on their own."
elif [ -n "$APPROVAL_DISABLED_IN" ]; then
  APPROVAL_VERDICT="REJECTED - coord-mcp is named in disabledMcpjsonServers ($APPROVAL_DISABLED_IN). That rejects the server in EVERY permission mode and in an untrusted folder too, so it outranks every approval above. Remove the entry; no door below can work around it."
elif [ -n "$APPROVAL_UNGATED" ]; then
  APPROVAL_VERDICT="APPROVED_UNGATED - an approval sits in a layer workspace trust does not gate ($APPROVAL_UNGATED), so it applies whether or not this folder is trusted."
elif [ -n "$APPROVAL_ENABLED_IN" ] && [ "$APPROVAL_TRUST" = accepted ]; then
  APPROVAL_VERDICT="APPROVED_TRUST_GATED - the only approval found is trust-gated ($APPROVAL_ENABLED_IN) and this folder IS trusted, so it counts. It would stop counting in a folder that is not."
elif [ -n "$APPROVAL_ENABLED_IN" ] && [ "$APPROVAL_TRUST" = declined ]; then
  # "has an entry whose bit is not true", NOT "the bit is present and not
  # accepted". The reader's `declined` arm is `hasTrustDialogAccepted is not
  # true`, which covers an explicit false AND a key absent from an entry that
  # exists; it never tested presence. Claiming presence here would assert a fact
  # no reading produced -- the same overstatement the noentry/declined split two
  # hundred lines up exists to avoid, one field further in.
  APPROVAL_VERDICT="APPROVAL_HELD_UNTRUSTED - the only approval found is trust-gated ($APPROVAL_ENABLED_IN) and this folder HAS a projects entry whose hasTrustDialogAccepted is not true (explicitly false, or absent from that entry - this does not separate them). Interactively a repository's own approvals do not count until the folder is trusted. This is NOT a prediction that your tools are masked: a claude -p or SDK session connects project servers without asking, approved or not."
elif [ -n "$APPROVAL_ENABLED_IN" ]; then
  # `noentry`, `nomap`, `badjson`, `unknown` -- every state that is not a
  # recorded refusal. This block keeps `noentry` and `declined` apart two
  # hundred lines up, on the grounds that a never-visited folder is not a
  # refusal; collapsing them back together HERE, in the one token an agent
  # greps for, would undo exactly that care.
  APPROVAL_VERDICT="APPROVAL_TRUST_UNKNOWN - the only approval found is trust-gated ($APPROVAL_ENABLED_IN) and this folder's trust could not be established (trust=$APPROVAL_TRUST). That is UNKNOWN, NOT a refusal: nothing here observed a withheld trust. Read the trust line above for which of absent-entry, absent-map and unparseable it was."
else
  APPROVAL_VERDICT="NO_APPROVAL_FOUND - coord-mcp is declared but no readable layer names it in enabledMcpjsonServers and none sets enableAllProjectMcpServers. UNKNOWN rather than proof: managed settings and a --settings file are real approval sources this script does not guess at a path for."
fi
approval_note "$APPROVAL_VERDICT"
approval_note "These are UNIONED readings across the layers, NOT a resolved effective value: an approval in ANY readable layer counts, so a higher-precedence enableAllProjectMcpServers=false is printed above and then not subtracted. Only disabledMcpjsonServers is treated as decisive, and only because it is documented as rejecting the server from any settings file. Where the layers disagree, read the per-layer lines rather than the summary token."
approval_note "This block READ files; it does not reproduce Claude Code's own resolution and never changes the verdict below. The doors below are a DIFFERENT transport from your native coord_* tools - a LIVE door beside a withheld approval is a coherent pair, and it is the pair no line here could print before."
printf '%s' "$APPROVAL_LINES" >&2

# ----- The capability-floor claim: the probe carries its own stamp ------------
# Plan 2026-09-03-capability-floor-claims-carry-their-probe (dossier
# stale-capability-floor). A session probes a transport, correctly observes it
# down, and asserts that floor in a durable artifact minutes-to-hours later
# without re-probing; or it samples at the moment of its OWN peak build load and
# publishes the worst possible reading as an environmental fact (occurrence 9:
# /health timed out at 20s behind the session's cargo builds, "the coord write
# doors are dead" went to the operator in writing, and 30 minutes later every
# one of them answered in 26ms). Nothing in the sentence the session writes
# carries a probe, a time, or a load context, so nothing downstream can tell a
# fresh measurement from a stale one or a real floor from a self-generated one.
#
# So the session stops authoring the sentence. THIS SCRIPT emits it, stamped:
#
#   FLOOR-CLAIM: verdict=<LIVE|FLOOR|UNKNOWN> probed_at=<ISO8601Z> runner_build=<buildId|UNKNOWN — unrecorded> load=<1m>/<nproc> build_procs=<n> health_ms=<n|timeout|UNKNOWN> doors=<n> live=<n>[ reason=…][ envelope=UNKNOWN(key not confirmed)]
#     <one line per door: <rung> <host+prefix or name> -> <verdict token>>
#
# and check #60 (scripts/lint-capability-floor-stamp.py) refuses the unstamped
# form in every durable text it reaches. Printed UNCONDITIONALLY on both exits,
# so the lint's "the emitter's line" binding is reachable from every existing
# run; --floor-claim only suppresses the surrounding prose.
#
# THE LOAD GATE ANSWERS UNKNOWN, NEVER FLOOR (D2). `verdict=FLOOR` is emitted
# only when every door is dead AND the box is not under heavy local load. "Own
# load" is the BOX's load, not attributed to a session: every session on a box
# here runs as one user, so same-user rustc/cargo/cc1/ld processes, the 1-minute
# load average over nproc, and a /health slower than the slow-threshold are the
# honest proxies. A load or process count that could not be READ is UNKNOWN and
# also blocks FLOOR (served policy verification-and-evidence
# silent-empty-is-unknown). A peer's build blocks this session's FLOOR too -
# that is the correct direction of error, and the line says so.
#
# Exit codes: 0 LIVE, 1 DEAD/FLOOR (unchanged), 5 UNKNOWN sampled under own
# load (verified unused before this: the script exited 0, 1, 3, 4, 127 only). No
# consumer maps the cascade's exit status (measured 2026-09-11: every scripted
# caller invokes the `call`/`tools` verbs, whose codes are untouched).
COORD_REVIVE_LOAD_RATIO="${COORD_REVIVE_LOAD_RATIO:-1.0}"
COORD_REVIVE_BUILD_PROCS="${COORD_REVIVE_BUILD_PROCS:-0}"
COORD_REVIVE_HEALTH_SLOW_MS="${COORD_REVIVE_HEALTH_SLOW_MS:-5000}"
# A non-numeric override is refused loudly and replaced by the default rather
# than silently read as 0 by awk / as noise by `[ -gt ]` -- either of which
# would flip the gate one way for every run without saying so.
case "$COORD_REVIVE_LOAD_RATIO" in ''|*[!0-9.]*|.|*.*.*) echo "coord-revive: \$COORD_REVIVE_LOAD_RATIO='$COORD_REVIVE_LOAD_RATIO' is not a number - using 1.0" >&2; COORD_REVIVE_LOAD_RATIO="1.0" ;; esac
case "$COORD_REVIVE_BUILD_PROCS" in ''|*[!0-9]*) echo "coord-revive: \$COORD_REVIVE_BUILD_PROCS='$COORD_REVIVE_BUILD_PROCS' is not an integer - using 0" >&2; COORD_REVIVE_BUILD_PROCS="0" ;; esac
case "$COORD_REVIVE_HEALTH_SLOW_MS" in ''|*[!0-9]*) echo "coord-revive: \$COORD_REVIVE_HEALTH_SLOW_MS='$COORD_REVIVE_HEALTH_SLOW_MS' is not an integer - using 5000" >&2; COORD_REVIVE_HEALTH_SLOW_MS="5000" ;; esac
# The claim line's own grammar, EXPORTED so floor-claim-test.sh parses a real
# run back with it. Its one Python spelling is `FLOOR_CLAIM_LINE_RE` in the
# config repo's detector_reach package, which check #60 and the
# capability-negative classifier both import. POSIX ERE.
# Keep the em dash / hyphen alternation: `UNKNOWN — unrecorded` is the honest
# arm #44 already accepts, and the ASCII spelling must parse on a cp1252 box.
FLOOR_CLAIM_LINE_RE='^FLOOR-CLAIM: verdict=(LIVE|FLOOR|UNKNOWN) probed_at=[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z runner_build=(UNKNOWN (—|-) unrecorded|[A-Za-z0-9._-]+) load=([0-9]+(\.[0-9]+)?|UNKNOWN)/([0-9]+|UNKNOWN) build_procs=([0-9]+|UNKNOWN) health_ms=([0-9]+|timeout|UNKNOWN) doors=[0-9]+ live=[0-9]+( reason=[^ ].*)?( envelope=UNKNOWN\(key not confirmed\))?$'
# Filled at L4 from the SAME /health read the headless arm keys on
# (coord-provision-nonce.sh frontend-state, which prints buildId= and healthMs=
# beside frontendReady=). Until then, and when that read never ran, the honest
# arm: the literal `UNKNOWN — unrecorded`, never an id invented after the fact.
RUNNER_BUILD_ID="UNKNOWN — unrecorded"
HEALTH_MS="UNKNOWN"
# The envelope verdict of the Phase 2 control read; empty until it runs.
FLOOR_ENVELOPE=""
# <label> <name> <url> -> remembered so the door table can print the host and
# prefix a door was probed at, not only the file that named it (dossier
# coord-transport-cascades-are-rooted-on-the-local-runner, direction 7: never a
# single DEAD/LIVE over one axis).
DOOR_URL_MAP=""
door_url_note() {
  DOOR_URL_MAP="$DOOR_URL_MAP
$1 $2	$3"
}
# floor_capture -- probed_at, the 1-minute load, nproc and the same-user build
# process count, read ONCE before L1 so every door in this run shares one
# sample. Each read that fails renders UNKNOWN: pgrep exiting other than 0/1
# is a failed read, not zero processes.
floor_capture() {
  PROBED_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ 2>/dev/null)"
  [ -n "$PROBED_AT" ] || PROBED_AT="UNKNOWN"
  LOAD1="UNKNOWN"
  local lf="${COORD_REVIVE_LOADAVG_FILE:-/proc/loadavg}" up
  if [ -r "$lf" ]; then
    LOAD1="$(cut -d' ' -f1 < "$lf" 2>/dev/null)"
  elif command -v uptime >/dev/null 2>&1; then
    # Portable fallback: `load average: 0.52, 0.58, 0.59` (GNU) or
    # `load averages: 1.23 1.10 1.00` (BSD/macOS). First figure only.
    up="$(uptime 2>/dev/null)"
    LOAD1="$(printf '%s' "$up" | sed -n 's/.*load average[s]*: *\([0-9][0-9.]*\).*/\1/p' | head -n 1)"
  fi
  case "$LOAD1" in
    ''|*[!0-9.]*|.|*.*.*) LOAD1="UNKNOWN" ;;
  esac
  NPROC="$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null)"
  case "$NPROC" in ''|*[!0-9]*|0) NPROC="UNKNOWN" ;; esac
  BUILD_PROCS="UNKNOWN"
  local who rc
  if command -v pgrep >/dev/null 2>&1; then
    who="${USER:-$(id -un 2>/dev/null)}"
    pgrep -u "$who" -x 'rustc|cargo|cc1|cc1plus|ld|lld' > "$TMPD/build-procs" 2>/dev/null
    rc=$?
    # 0 = matches, 1 = none. Anything else is pgrep failing, which is UNKNOWN.
    case "$rc" in
      # `grep -c` prints its 0 AND exits 1 on an empty file, so an `|| echo 0`
      # here would splice a second line into the count. Read the count, then
      # default only an EMPTY read.
      0|1) BUILD_PROCS="$(grep -c . "$TMPD/build-procs" 2>/dev/null)"; [ -n "$BUILD_PROCS" ] || BUILD_PROCS=0 ;;
    esac
  elif command -v tasklist >/dev/null 2>&1; then
    # Git Bash ships no pgrep. Without this arm every all-dead run on a Windows
    # box -- the fleet's majority -- would render build_procs=UNKNOWN and so
    # never FLOOR, while Phase 4 makes FLOOR the only sanctioned "unavailable".
    # tasklist is box-wide rather than same-user, which is the load the gate
    # actually asks about ("own load" is the BOX's load, see the header).
    # MSYS would rewrite `/FO` into `C:/Program Files/Git/FO` (the hazard
    # behind the `cmd //c` idiom); both variables pin the arguments verbatim
    # and are no-ops everywhere else. A failure here is NAMED on stderr rather
    # than swallowed -- an unexplained UNKNOWN is the state this arm exists to end.
    if MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*' tasklist /FO CSV /NH > "$TMPD/build-procs" 2>/dev/null; then
      BUILD_PROCS="$(tr -d '\r' < "$TMPD/build-procs" | grep -c -i -E '^"(rustc|cargo|cc1|cc1plus|ld|lld|rust-lld|link)\.exe"' 2>/dev/null)"
      [ -n "$BUILD_PROCS" ] || BUILD_PROCS=0
    else
      echo "coord-revive: build_procs=UNKNOWN (tasklist failed on this box; no pgrep either) - FLOOR is withheld on that alone" >&2
    fi
  fi
}
# floor_gate_reason -> prints the reason FLOOR must not be emitted, or nothing.
floor_gate_reason() {
  local r=""
  if [ "$LOAD1" = "UNKNOWN" ] || [ "$NPROC" = "UNKNOWN" ]; then
    r="load-unreadable"
  elif awk -v l="$LOAD1" -v n="$NPROC" -v r="$COORD_REVIVE_LOAD_RATIO" 'BEGIN { exit !((l / n) > r) }'; then
    r="sampled-under-own-load"
  fi
  if [ "$BUILD_PROCS" = "UNKNOWN" ]; then
    r="${r:-build-procs-unreadable}"
  elif [ "$BUILD_PROCS" -gt "$COORD_REVIVE_BUILD_PROCS" ] 2>/dev/null; then
    r="sampled-under-own-load"
  fi
  case "$HEALTH_MS" in
    timeout) r="sampled-under-own-load" ;;
    ''|*[!0-9]*) ;;
    *) [ "$HEALTH_MS" -gt "$COORD_REVIVE_HEALTH_SLOW_MS" ] 2>/dev/null && r="sampled-under-own-load" ;;
  esac
  [ -n "$r" ] && printf '%s' "$r"
  return 0
}
# floor_door_rows -- one line per door, from the same FAILS[] the DEAD block
# prints, plus the LIVE door when there is one. The verdict is reduced to its
# TOKEN (the first word) so a row is one line; the parentheticals stay in the
# DEAD list above it.
floor_door_rows() {
  local f key tok url
  # Guarded: on the LIVE path FAILS is empty, and a bare "${FAILS[@]}" is an
  # unbound-variable abort under set -u on bash < 4.4 (the axis_row_* idiom).
  for f in ${FAILS[@]+"${FAILS[@]}"}; do
    key="${f%%: *}"
    tok="${f#*: }"; tok="${tok%% *}"
    url="$(printf '%s\n' "$DOOR_URL_MAP" | awk -F'\t' -v k="$key" '$1 == k { print $2; exit }')"
    echo "  $key -> $tok${url:+ ($url)}"
  done
  if [ -n "$LIVE_URL" ]; then
    if [ -n "$FLOOR_ENVELOPE" ]; then
      echo "  LIVE $LIVE_FILE -> LIVE-BUT-EMPTY ($LIVE_URL; $FLOOR_ENVELOPE)"
    else
      echo "  LIVE $LIVE_FILE -> ${LIVE_VERDICT%% *} ($LIVE_URL)"
    fi
  fi
}
# floor_control_read -- Phase 2's envelope arm, run under --floor-claim once a
# door is LIVE. `tools/list` must return >= 1 tool, and -- the door being the
# full MCP surface -- `coord_memory_search {"query":"DOSSIER","limit":1}` must
# return >= 1 row under `hits`. A 2xx control read with zero rows under every
# known key sets FLOOR_ENVELOPE, which renders `live=0
# envelope=UNKNOWN(key not confirmed)` on the claim line and LIVE-BUT-EMPTY in
# the door table: the claim never reports a capability as "present but empty"
# from an unconfirmed key. A control read the door REFUSES (a JSON-RPC error,
# a non-2xx) is neither confirmation nor an envelope verdict; it is named on
# stderr and the line stays as the probe left it. The header pair is the one
# the LIVE door answered to, staged into a private file exactly as probe_door
# stages it; the L5 bootstrap route is REST, carries no MCP header pair, and is
# skipped by construction.
floor_control_read() {
  [ "$FLOOR_CLAIM" = "1" ] || return 0
  [ -n "${LIVE_HNAME:-}" ] && [ -n "${LIVE_URL:-}" ] || return 0
  local hdr="$TMPD/ctl-hdr" body="$TMPD/ctl-body" errf="$TMPD/ctl-err" code ce rows what payload
  { printf '%s: %s\n' "$LIVE_HNAME" "$LIVE_HVALUE" > "$hdr"; } 2>/dev/null
  [ -s "$hdr" ] || { echo "control-read: SKIPPED (could not stage the header file - LOCAL fault)" >&2; return 0; }
  for what in tools/list coord_memory_search; do
    if [ "$what" = "tools/list" ]; then
      payload="$RPC_LIST"
    else
      payload='{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"coord_memory_search","arguments":{"query":"DOSSIER","limit":1}}}'
    fi
    : > "$body"; : > "$errf"
    code=$(curl -sS -o "$(curl_path "$body")" -w '%{http_code}' \
      --connect-timeout "$PROBE_CONNECT_TIMEOUT" -m "$PROBE_TIMEOUT" \
      -X POST "$LIVE_URL" -H "Content-Type: application/json" \
      -H "x-qontinui-transport: $(probe_rung_for_url "$LIVE_URL")" -H 'x-qontinui-reporter: coord-revive' \
      -H 'x-qontinui-reporter-step: probe' \
      -H "@$(curl_path "$hdr")" -d "$payload" 2>"$errf")
    ce=$?
    if [ "$ce" != "0" ] || [ "$code" != "200" ]; then
      echo "control-read: $what -> NOT CONFIRMED (curl exit $ce, HTTP ${code:-000}) - the control read did not answer; the claim line is left as the probe measured it" >&2
      break
    fi
    if ! rpc_has_result < "$body"; then
      echo "control-read: $what -> REFUSED ($(rpc_error_code < "$body" | tr -d '\r')${code:+ HTTP $code}) - a JSON-RPC error is the tool's answer, not an envelope verdict" >&2
      break
    fi
    rows="$(rpc_result_rows < "$body")"
    case "$rows" in
      ''|*[!0-9-]*) rows=-1 ;;
    esac
    if [ "$rows" -ge 1 ] 2>/dev/null; then
      echo "control-read: $what -> $rows row(s) under a known list key (confirmed)" >&2
      continue
    fi
    FLOOR_ENVELOPE="$what answered 2xx with $rows row(s) under every known list key (hits/records/results/items/findings/documents/work_units/gates/tools/alerts)"
    echo "control-read: $what -> UNKNOWN(envelope): $FLOOR_ENVELOPE - the key is unconfirmed, so this is NOT 'present but empty'" >&2
    break
  done
  rm -f "$hdr"
}
# floor_claim_block <LIVE|DEAD|BUDGET|UNPROBED> -- prints the block on stdout and sets FLOOR_EXIT (0 LIVE, 1 FLOOR/DEAD/BUDGET/UNPROBED, 5
# UNKNOWN-under-load). UNPROBED is #888's third terminal verdict: no door
# answered among the axes asked and at least one axis was not asked, which is
# UNKNOWN by construction and never a FLOOR, however idle the box.
floor_claim_block() {
  local mode="$1" verdict live=0 reason="" tail="" doors="${DISTINCT_DOORS:-0}"
  # No second argument: the transport is already on the VERDICT line above.
  case "$mode" in
    LIVE)
      verdict="LIVE"; live=1; FLOOR_EXIT=0
      if [ -n "$FLOOR_ENVELOPE" ]; then
        # A 2xx that parsed to zero rows under every known key is not a
        # capability "present but empty" - the key is unconfirmed (D3).
        live=0; tail=" envelope=UNKNOWN(key not confirmed)"
      fi ;;
    BUDGET)
      verdict="UNKNOWN"; FLOOR_EXIT=1
      reason="budget-exceeded (${DOORS_SKIPPED:-0} door(s) never probed) - raise \$COORD_REVIVE_TOTAL_BUDGET and re-run; do NOT write \"unavailable\" from this sample" ;;
    UNPROBED)
      verdict="UNKNOWN"; FLOOR_EXIT=1
      reason="axis-unprobed (unprobed=${AXES_UNPROBED:-?}) - probe the unprobed axis and re-run; do NOT write \"unavailable\" from this sample" ;;
    *)
      reason="$(floor_gate_reason)"
      if [ -z "$reason" ]; then
        verdict="FLOOR"; FLOOR_EXIT=1
      else
        verdict="UNKNOWN"; FLOOR_EXIT=5
        reason="$reason (load=$LOAD1/$NPROC, build_procs=$BUILD_PROCS, health_ms=$HEALTH_MS) - re-run after the builds finish; do NOT write \"unavailable\" from this sample"
      fi ;;
  esac
  local claim_line="FLOOR-CLAIM: verdict=$verdict probed_at=$PROBED_AT runner_build=$RUNNER_BUILD_ID load=$LOAD1/$NPROC build_procs=$BUILD_PROCS health_ms=$HEALTH_MS doors=$doors live=$live${reason:+ reason=$reason}$tail"
  echo "$claim_line"
  capneg_emit "$claim_line"
  floor_door_rows
}
# capneg_emit <line> -- ledger the FLOOR-CLAIM line this run PRINTED, so the
# capability-negative publication gate can tell a line this tool emitted on this
# box from one an author typed (plan
# 2026-09-30-a-capability-negative-is-checked-where-it-is-published, D2). An
# INTERNAL of this producer: the writer takes a mandatory --producer from a
# closed set, and the capability-negative self-test asserts by git grep that
# only the three producers invoke it. Silent, and it never touches
# FLOOR_EXIT or this script's exit code. A copy that cannot resolve the writer
# (an older runner bundle with no _scripts/lib/capability-evidence.sh) ledgers
# nothing, so the gate runs its own probe instead -- degraded, never wrong.
capneg_emit() {
  __resolve_fleet_script "lib/capability-evidence.sh"
  [ -n "$__RFS_PATH" ] || return 0
  bash "$__RFS_PATH" --producer coord-revive -- "$1" >/dev/null 2>&1 || :
  return 0
}
floor_capture

# ----- L1: re-read OWN cwd's .mcp.json ----------------------------------------
# THE SWEEP BUDGET STARTS HERE, not at process start. Everything above this line
# is local file reads (the approval layers, the breadcrumb) that no probe budget
# should be charged for: a slow filesystem must not spend the allowance that
# exists to bound NETWORK doors, or the run would report doors skipped for a
# reason that has nothing to do with them.
budget_mark_t0
# From here an interruption is `probing`: probes are being sent, and an L4/L5
# mint may be issued. CR_RUNG names the rung in flight, because FAILS[] gains an
# entry only after a probe RETURNS.
cr_phase probing
CR_RUNG=L1
# $OWN is set in the approval block above -- one variable, one path, two readers.
if [ -r "$OWN" ] && read_cfg "$OWN"; then
  seen_door "$OWN"
  seen_endpoint "$CFG_URL" "$CFG_KEY_HEADER" "$CFG_KEY" || :
  note_origin "$CFG_URL"
  probe_door "L1" "$OWN" "$CFG_URL" "$CFG_KEY_HEADER" "$CFG_KEY" && live_exit "loopback-proxy"
elif [ -r "$OWN" ] && read_stdio_cfg "$OWN"; then
  # A STDIO coord-mcp-shim entry - the shape the runner provisions. It names no
  # url and no nonce; both live in its --credential file. Open it exactly as the
  # `call` verb does (stdio_door: the shim's own --print-door parser, never the
  # shim path the entry names), then probe the door it yields like any other.
  # Until this arm existed L1 reported every runner-provisioned session's own
  # door as un-probeable and the cascade walked on to a SIBLING's nonce at L2,
  # while `call` rode this session's own credential - two answers to "which
  # door is mine" from one script. Plan
  # `2026-10-01-coord-revive-call-cannot-ride-a-stdio-shim-mcp-json` follow-up.
  #
  # probe_door replays ONE header pair, so the key is lifted out of the staged
  # header file with the precedence read_cfg applies (Authorization wins, the
  # legacy X-Coord-Mcp-Proxy-Key otherwise). The value stays in a variable,
  # never argv - read_cfg holds a nonce the same way. KNOWN LIMIT: any other
  # header the shim allowlists (X-Coord-Mcp-Principal, for an agent-principal
  # credential) is NOT replayed here, while `call` sends the whole file - so for
  # such a credential L1 measures the device principal, not the session's.
  VERB="L1" OWN_CFG_PATH="$OWN"
  if stdio_door "$TMPD/l1stdiohdr" 2> "$TMPD/l1stdiowhy"; then
    L1_HNAME="Authorization"
    L1_HVALUE="$(sed -n 's/^[Aa]uthorization:[[:space:]]*//p' "$TMPD/l1stdiohdr" | head -1 | tr -d '\r')"
    if [ -z "$L1_HVALUE" ]; then
      L1_HNAME="X-Coord-Mcp-Proxy-Key"
      L1_HVALUE="$(sed -n 's/^[Xx]-[Cc]oord-[Mm]cp-[Pp]roxy-[Kk]ey:[[:space:]]*//p' "$TMPD/l1stdiohdr" | head -1 | tr -d '\r')"
    fi
    rm -f "$TMPD/l1stdiohdr"
    if [ -n "$L1_HVALUE" ]; then
      seen_door "$OWN"
      seen_endpoint "$CFG_URL" "$L1_HNAME" "$L1_HVALUE" || :
      note_origin "$CFG_URL"
      PROBE_DOOR_TAG="[stdio-shim credential $CFG_CRED_PATH]"
      probe_door "L1" "$OWN" "$CFG_URL" "$L1_HNAME" "$L1_HVALUE" && live_exit "loopback-stdio-credential"
      PROBE_DOOR_TAG=""
    else
      L1WHY="STDIO_CREDENTIAL_UNUSABLE (the credential $CFG_CRED_PATH named by this stdio shim entry carries neither an Authorization nor an X-Coord-Mcp-Proxy-Key header - nothing was sent)"
      echo "L1: $OWN -> $L1WHY" >&2
      FAILS+=("L1 $OWN: $L1WHY")
    fi
    L1_HVALUE=""
  else
    # stdio_door's typed verdict (STDIO_SHIM_PARSER_ABSENT, STDIO_DOOR_NO_PYTHON,
    # STDIO_SHIM_FAILED, STDIO_CREDENTIAL_UNUSABLE, AUTH_HEADER_STAGING_FAILED)
    # LEADS the recorded reason, so the AXES row and the DEAD block's stdout
    # list carry it rather than a generic "credential could not be opened" -
    # three of those causes say nothing about the credential at all.
    L1WHY="$(sed -n 's/^coord-revive: L1 -> //p' "$TMPD/l1stdiowhy" | head -1)"
    cat "$TMPD/l1stdiowhy" >&2
    [ -n "$L1WHY" ] || L1WHY="STDIO_DOOR_UNOPENED (stdio_door gave no typed reason)"
    L1WHY="$L1WHY [stdio coord-mcp-shim entry; says nothing about your native coord_* tools]"
    FAILS+=("L1 $OWN: $L1WHY")
  fi
  rm -f "$TMPD/l1stdiowhy"
  VERB=""
else
  L1WHY="$(cfg_shape "$OWN")"
  echo "L1: $OWN -> $L1WHY" >&2
  FAILS+=("L1 $OWN: $L1WHY")
fi

# ----- L2: sibling-key sweep (workspace root + every child repo) --------------
CR_RUNG=L2
# Workspace root = the directory containing the repo checkouts. $QONTINUI_ROOT
# overrides; otherwise the parent of the MAIN checkout, derived from
# `--git-common-dir`. Same resolution as the /gate Step-2 sweep.
#
# NOT `--show-toplevel`: in a LINKED GIT WORKTREE that returns the worktree's
# own path, so its parent is the worktree container (`.claude/worktrees`,
# `agent-worktrees/<uuid>`, `qontinui-worktrees/<uuid>`) — a directory that
# holds no repo `.mcp.json` at all. The sweep then probes ZERO doors and the
# cascade reports a FALSE DEAD while a live door sits at the real workspace
# root. That is the worst failure this script can produce (SKILL.md sells the
# DEAD line as honest blocked-evidence), and it was the DEFAULT path on this
# fleet: sessions run under QONTINUI_AGENT_WORKTREE_MODE=1. `--git-common-dir`
# points at the MAIN repo's .git from a worktree and from the canonical
# checkout alike, so dirname-twice yields the workspace root in both.
resolve_root() {
  local gc anchor
  if [ -n "${QONTINUI_ROOT:-}" ]; then printf '%s' "$QONTINUI_ROOT"; return; fi
  # Anchor on $PWD first (the caller's real repo), then on this script's own
  # location, so a run from a non-repo cwd still finds the config repo's
  # workspace instead of silently sweeping an unrelated directory.
  # `--path-format=absolute` (git >= 2.31) rather than absolutising a relative
  # `.git` with `cd "$gc" && pwd`: when that cd fails the substitution is EMPTY
  # and dirname-twice collapses to `.`, i.e. a plausible-looking wrong root
  # instead of a detectable failure. One less way for this cascade to sweep the
  # wrong directory and print a false DEAD.
  for anchor in "$PWD" "$HERE"; do
    gc="$(cd "$anchor" 2>/dev/null && git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" || continue
    case "$gc" in ""|"."|"..") continue ;; esac
    # The MAIN checkout is the workspace root itself when it holds
    # the config checkout (a workspace root that is its own git repo);
    # otherwise the root is its parent (plan
    # 2026-11-02-gate-and-policy-loopback-sweeps-skip-a-stdio-shim-door, Phase 2).
    # The test is the checkout's own .git, never the bare directory: a repo
    # can TRACK a docs-only directory of that name, and a -d test resolved
    # ROOT to that repo itself.
    gc="$(dirname "$gc")"
    if [ -e "$gc/qontinui-claude-config/.git" ]; then printf '%s' "$gc"; else printf '%s' "$(dirname "$gc")"; fi
    return
  done
  printf ''
}
ROOT="$(resolve_root)"
if [ -z "$ROOT" ] || [ "$ROOT" = "." ]; then
  echo "L2: not inside a git checkout — assuming \$PWD is the workspace root (set \$QONTINUI_ROOT to override)" >&2
  ROOT="$PWD"
fi
# The sweep RECORDS its own outcome even when it probes nothing. Every exit from
# the loop below is a `continue` (unreadable, the door L1 already probed, an
# unparseable file, a sibling naming a door already probed), so a sweep that
# ends with no probe used to leave no trace in FAILS[] -- and the AXES table,
# which derives each row from FAILS[], then read L2 as UNPROBED and withheld
# DEAD for an axis that had nothing left to probe. On this fleet that is the
# ORDINARY shape: dozens of checkouts share one door, so L2 usually dedups
# everything against L1. NO_CANDIDATE is a PROBED outcome: the sweep ran and
# established that no second door exists under $ROOT.
L2_PROBES=0; L2_SEEN=0
for f in "$ROOT/.mcp.json" "$ROOT"/*/.mcp.json; do
  [ -r "$f" ] || continue
  L2_SEEN=$((L2_SEEN + 1))
  seen_door "$f" && continue # canonical-path dedup: L1 (or an earlier glob hit) already probed it
  if ! read_cfg "$f"; then
    # Only an unexpandable env reference is worth a line: every other miss is a
    # file that simply is not a proxy-shaped door, which the sweep skips quietly.
    [ -n "${CFG_ENVREF_ERR:-}" ] && [ "${CFG_ENVREF_FILE:-}" = "$f" ] \
      && echo "L2: $f -> $CFG_ENVREF_ERR" >&2
    continue
  fi
  # (url, auth) dedup — a DIFFERENT file naming a door already probed is not a
  # second door. Must follow read_cfg (it sets CFG_*) and precede probe_door.
  if seen_endpoint "$CFG_URL" "$CFG_KEY_HEADER" "$CFG_KEY"; then
    echo "L2: $f -> same door as an earlier candidate ($CFG_URL) - not re-probed" >&2
    continue
  fi
  note_origin "$CFG_URL"
  L2_PROBES=$((L2_PROBES + 1))
  probe_door "L2" "$f" "$CFG_URL" "$CFG_KEY_HEADER" "$CFG_KEY" && live_exit "loopback-proxy"
done
if [ "$L2_PROBES" -eq 0 ]; then
  echo "L2: sibling-sweep@$ROOT -> NO_CANDIDATE ($L2_SEEN readable .mcp.json file(s) seen; every one was unparseable, or named the door L1 already probed. The sweep RAN and found no second loopback door - an established outcome, not an unprobed axis)" >&2
  FAILS+=("L2 sibling-sweep@$ROOT: NO_CANDIDATE ($L2_SEEN readable .mcp.json file(s) seen under \$ROOT; every one was unparseable or named the door L1 already probed - the sweep ran and established that no second loopback door exists here)")
fi

# ----- The SESSION'S TENANT, resolved once for L4's two mints and L5's bootstrap -
# Plan 2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential, P3 and
# P2/P5a. A device bound to more than one tenant can no longer be asked for "a"
# credential: L4 source 3's nonce mint pins the nonce to the tenant it is sent
# (and, on a runner predating P2, silently to the machine's tenant instead - so
# it is VERIFIED below), the runner's get_coord_device_token refuses a tenant-less call on a
# multi-slot runner, and coord's /agents/credential in `live` mode refuses a
# multi-bound device that names none (422 tenant_ambiguous). So both rungs send
# the tenant THIS session acts for, resolved in this order:
#
#   1. $QONTINUI_TENANT_ID, when it is a uuid (a malformed value is NOT sent - it
#      would draw a typed 400 about the variable, not about the door);
#   2. the runner's own session census, GET <runner>/control/sessions/info: the
#      entry whose identity.terminalId is $QONTINUI_TERMINAL_ID, read
#      tenancy.row.tenantId (the tenant the spawn stamped), else
#      tenancy.credential.tenantId when tenancy.credential.status is "resolved"
#      (the tenant this session's coord-mcp key actually selects);
#   3. otherwise NONE - and every reason is kept (SESSION_TENANT_NOTE) so a
#      refusal downstream can say why no tenant was sent. A runner build that
#      predates the tenancy block is "tenancy_block_absent", never a tenant.
#
# WHICH runner's census: ONLY the one that spawned this session
# ($RUNNER_DEFAULT_ORIGIN). Resolved ONCE and NEVER overwritten: a later door
# answering from another runner (a sibling .mcp.json's) does not re-read its
# census, because that runner does not list this terminal - re-reading there
# once turned a known tenant into "none", skipped every tenant check, and
# reported another tenant's credential LIVE.
#
# DECIDED, NOT OVERLOOKED: no fallback to the census row's pre-P0
# `identity.tenantId`. On a runner build predating the tenancy block that field
# is the coord row stamp, which on a tenant-less spawn is the device default the
# REGISTRY chose - not a tenant this session named. Sending it would turn an
# older runner's working default-slot answer into a WRONG_TENANT refusal and buy
# nothing, so `tenancy_block_absent` stays "no tenant sent".
#
# Omitting it is what a single-tenant device and an older runner or coord need,
# so absence degrades to today's call rather than failing. Resolved LAZILY: the
# census costs one loopback GET, paid only by a run that reaches L4's mint.
SESSION_TENANT=""; SESSION_TENANT_SRC=""; SESSION_TENANT_NOTE=""; SESSION_TENANT_DONE=""
# is_uuid and the census GET + terminal-row select (census_terminal_row) live in
# lib/coord-revive-call-tenant.sh, shared with the call verbs' tenant guard; the
# census is read ONCE per run whichever of them asks first.
resolve_session_tenant() {
  [ -n "$SESSION_TENANT_DONE" ] && return 0
  SESSION_TENANT_DONE=1
  if [ -n "${QONTINUI_TENANT_ID:-}" ]; then
    if is_uuid "$QONTINUI_TENANT_ID"; then
      SESSION_TENANT="$QONTINUI_TENANT_ID"; SESSION_TENANT_SRC="\$QONTINUI_TENANT_ID"
      return 0
    fi
    SESSION_TENANT_NOTE="\$QONTINUI_TENANT_ID is set but is not a uuid (not sent); "
  fi
  census_terminal_row
  if [ "$CENSUS_STATE" != row ]; then
    SESSION_TENANT_NOTE="${SESSION_TENANT_NOTE}${CENSUS_REASON}"
    return 0
  fi
  # A missing key is a NAMED reason, never an empty tenant.
  local t src
  if [ "$CENSUS_TENANCY" != object ]; then
    SESSION_TENANT_NOTE="${SESSION_TENANT_NOTE}session census: tenancy_block_absent"; return 0
  elif [ -n "$CENSUS_ROW_TENANT" ]; then
    t="$CENSUS_ROW_TENANT"; src=row
  elif [ "$CENSUS_CRED_STATUS" = resolved ] && [ -n "$CENSUS_CRED_TENANT" ]; then
    t="$CENSUS_CRED_TENANT"; src=credential
  else
    SESSION_TENANT_NOTE="${SESSION_TENANT_NOTE}session census: tenant_unstated:credential=${CENSUS_CRED_STATUS:-absent}/${CENSUS_CRED_REASON:-none}"
    return 0
  fi
  if is_uuid "$t"; then
    SESSION_TENANT="$t"; SESSION_TENANT_SRC="runner session census (tenancy.$src.tenantId)"
  else
    SESSION_TENANT_NOTE="${SESSION_TENANT_NOTE}the session census named a tenant that is not a uuid (not sent)"
  fi
}
# describe_sent_tenant <sent> -> what a mint actually SENT: the tenant and where
# it came from, or that none was sent and why.
describe_sent_tenant() {
  if [ -n "${1:-}" ]; then
    printf 'sent tenant %s (from %s)' "$1" "$SESSION_TENANT_SRC"
  elif [ -n "$SESSION_TENANT" ]; then
    printf 'sent no tenant (this door did not carry one; the session tenant %s from %s is what the answer is checked against)' "$SESSION_TENANT" "$SESSION_TENANT_SRC"
  else
    printf 'sent no tenant (%s)' "${SESSION_TENANT_NOTE:-no source named one}"
  fi
}
# describe_session_tenant -> one phrase for a log line: which tenant was sent and
# from where, or why none was.
describe_session_tenant() {
  if [ -n "$SESSION_TENANT" ]; then
    printf 'tenant %s from %s' "$SESSION_TENANT" "$SESSION_TENANT_SRC"
  else
    printf 'no tenant sent (%s)' "${SESSION_TENANT_NOTE:-no source named one}"
  fi
}
# jwt_tenant_claim <token> -> the token's tenant_id claim on stdout, or nothing.
# Reads the PAYLOAD only (base64url, not encrypted) and prints only the claim -
# never the token.
jwt_tenant_claim() {
  local seg pad
  seg="$(printf '%s' "$1" | cut -d. -f2 | tr '_-' '/+')"
  pad=$(( (4 - ${#seg} % 4) % 4 ))
  [ "$pad" -gt 0 ] && seg="$seg$(printf '%*s' "$pad" '' | tr ' ' '=')"
  if [ "$JSON_READER" = jq ]; then
    printf '%s' "$seg" | base64 -d 2>/dev/null | jq -r '(.tenant_id // "") | tostring' 2>/dev/null  # envelope-ok: a JWT claim, not a fleet response envelope
  else
    printf '%s' "$seg" | base64 -d 2>/dev/null | "$JSON_READER" -c 'import json,sys
try: v=json.load(sys.stdin).get("tenant_id")
except Exception: v=None
print(v if isinstance(v,str) else "")' 2>/dev/null
  fi
}

# jwt_exp_claim <token> -> the token's numeric `exp` claim (whole seconds) on
# stdout, or nothing. Same payload-only decode as jwt_tenant_claim above; the
# token itself is never printed.
jwt_exp_claim() {
  local seg pad
  seg="$(printf '%s' "$1" | cut -d. -f2 | tr '_-' '/+')"
  pad=$(( (4 - ${#seg} % 4) % 4 ))
  [ "$pad" -gt 0 ] && seg="$seg$(printf '%*s' "$pad" '' | tr ' ' '=')"
  if [ "$JSON_READER" = jq ]; then
    printf '%s' "$seg" | base64 -d 2>/dev/null | jq -r 'if (.exp | type) == "number" then (.exp | floor | tostring) else "" end' 2>/dev/null  # envelope-ok: a JWT claim, not a fleet response envelope
  else
    printf '%s' "$seg" | base64 -d 2>/dev/null | "$JSON_READER" -c 'import json,sys
try: v=json.load(sys.stdin).get("exp")
except Exception: v=None
print(int(v) if isinstance(v,(int,float)) and not isinstance(v,bool) else "")' 2>/dev/null
  fi
}

# ----- WHOSE door: the acting tenant, named by slug and id ---------------------
# Plan 2026-10-05-fleet-scripts-act-for-an-unnamed-tenant-on-a-multi-bound-device,
# Phase 3. A LIVE bearer door on a device bound to several tenants acts in ONE
# of them, and a bare uuid does not tell an operator which. bearer_identity asks
# coord itself (coord_query_identity over the very bearer the door would use,
# read-only) for the acting tenant AND the slugs of every binding, so the expected
# tenant can be named too. When that read fails the token's own claim is used and
# the slug says UNKNOWN -- never guessed.
BID_TENANT=""; BID_SLUG=""; BID_SLUGS=""; BID_REASON=""
bearer_identity() { # <bearer>
  local hdr="$TMPD/bid-hdr" body="$TMPD/bid-body" code ce payload
  BID_TENANT=""; BID_SLUG=""; BID_SLUGS=""; BID_REASON=""
  { printf 'Authorization: Bearer %s\n' "$1" > "$hdr"; } 2>/dev/null
  if [ ! -s "$hdr" ]; then BID_REASON="header staging failed under $TMPD (LOCAL)"; return 0; fi
  payload="$(build_rpc tools/call coord_query_identity '{}')"
  : > "$body"
  code=$(curl -sS -o "$(curl_path "$body")" -w '%{http_code}' --connect-timeout "$PROBE_CONNECT_TIMEOUT" -m "$PROBE_TIMEOUT" \
    -X POST "${COORD_URL}/mcp" -H "Content-Type: application/json" -H "Accept: application/json, text/event-stream" \
    -H "@$(curl_path "$hdr")" -d "$payload" 2>/dev/null)
  ce=$?
  rm -f "$hdr"
  if [ "$ce" != "0" ] || [ "$code" != "200" ]; then
    BID_REASON="coord_query_identity over this bearer answered curl exit $ce / HTTP ${code:-none}"; return 0
  fi
  # The one identity-answer parser (lib/coord-revive-call-tenant.sh), shared
  # with the call verbs' pre-flight and nonce_acting_tenant.
  identity_parse "$body"
  # shellcheck disable=SC2034  # BID_SLUG / BID_SLUGS are read by slug_of in the module
  BID_TENANT="$IDP_TENANT" BID_SLUG="$IDP_SLUG" BID_SLUGS="$IDP_PAIRS" BID_REASON="$IDP_REASON"
}
# slug_of / tenant_label / tenant_label_or live in lib/coord-revive-call-tenant.sh.
# tenant_lines <bearer> <what-was-sent> -> LIVE_TENANT_NOTE (the TENANT: line) and
# LIVE_TENANT_DIFFERS (a `TENANT DIFFERS from expected <slug> (<id>)` line, or
# empty), for live_exit to print. The EXPECTED tenant is this session's
# (resolve_session_tenant: $QONTINUI_TENANT_ID, else the runner's session census).
LIVE_TENANT_DIFFERS=""
tenant_lines() { # <bearer> <what-was-sent> [claim-only]
  local tok="$1" sent="$2" acting basis claim exp_note
  # claim-only: a door whose bearer is not spent on a coord identity read --
  # L3's acting bearer (an agent JWT) and L6's web-host token (another host
  # entirely). The acting tenant is the token's own claim; slugs stay as the
  # last identity read left them (UNKNOWN when none was made).
  if [ "${3:-}" = claim-only ]; then
    BID_TENANT=""; BID_REASON="not read for this door (claim only)"
  else
    bearer_identity "$tok"
  fi
  claim="$(jwt_tenant_claim "$tok" | tr -d '\r\n')"
  if [ -n "$BID_TENANT" ]; then
    acting="$BID_TENANT"; basis="coord_query_identity over this bearer"
  elif [ -n "$claim" ] && [ "${3:-}" = claim-only ]; then
    acting="$claim"; basis="the token's tenant_id claim"
  elif [ -n "$claim" ]; then
    acting="$claim"; basis="the token's tenant_id claim; the identity read failed: $BID_REASON"
  else
    acting=""; basis="neither coord_query_identity ($BID_REASON) nor the token's claim named one"
  fi
  resolve_session_tenant
  if [ -n "$SESSION_TENANT" ]; then
    exp_note="expected $(tenant_label "$SESSION_TENANT") from $SESSION_TENANT_SRC"
  else
    exp_note="no expected tenant (${SESSION_TENANT_NOTE:-no source named one})"
  fi
  LIVE_TENANT_NOTE="acting tenant $(tenant_label_or "$acting" UNKNOWN) ($basis); $exp_note; $sent"
  LIVE_TENANT_DIFFERS=""
  if [ -n "$SESSION_TENANT" ] && [ -n "$acting" ] \
     && [ "$(printf '%s' "$acting" | tr 'A-F' 'a-f')" != "$(printf '%s' "$SESSION_TENANT" | tr 'A-F' 'a-f')" ]; then
    LIVE_TENANT_DIFFERS="TENANT DIFFERS from expected $(tenant_label "$SESSION_TENANT"): this door acts as $(tenant_label "$acting"), so every tenant-scoped read or write over it answers about THAT tenant. Re-run with \$COORD_DEVICE_JWT unset (or a token for the expected tenant) before trusting a tenant-scoped answer"
  fi
}

# ----- L3: acting-bearer fallback (direct coord MCP over HTTPS) ---------------
CR_RUNG=L3
# Resolved by __resolve_fleet_script above, NOT by the fixed three-levels-up
# path this comment used to teach -- that rung refuses from inside an ordinary
# repo checkout, which is where this skill runs. The helper's stderr flows
# through (it names the credential source, never the token) and its exit code is
# mapped to a typed cause.
__resolve_fleet_script "coord-acting-bearer.sh"; AB="$__RFS_PATH"
if [ -z "$AB" ]; then
  echo "L3: acting-bearer -> HELPER_NOT_FOUND (coord-acting-bearer.sh: $(__fleet_script_searched "coord-acting-bearer.sh")). LOCAL fault - it says NOTHING about whether the acting-bearer door would have answered" >&2
  FAILS+=("L3 acting-bearer: HELPER_NOT_FOUND (coord-acting-bearer.sh not found from HERE=$HERE - a LOCAL path fault, not a credential verdict)")
else
  OUT="$(bash "$AB")"
  RC=$?
  TOKEN="$(printf '%s' "$OUT" | tr -d '\r\n')"
  if [ "$RC" = "0" ] && [ -n "$TOKEN" ]; then
    probe_door "L3" "acting-bearer" "${COORD_URL}/mcp" "Authorization" "Bearer $TOKEN" \
      "BEARER_UNAUTHORIZED (acting-bearer rejected - mint again or check device binding)" \
      && { tenant_lines "$TOKEN" "the acting bearer is sent no tenant; it acts for whichever its own claim names" claim-only
           live_exit "https-acting-bearer"; }
  else
    case "$RC" in
      2)   L3V="NO_TOKEN (\$COORD_AGENT_JWT unset/empty - it is the helper's only credential source)" ;;
      3)   L3V="MINT_FAILED (coord rejected or never answered the acting-user mint - device unknown / no bound user / coord down)" ;;
      4)   L3V="PRESENTER_NOT_ADMITTED (coord refused to exchange \$COORD_AGENT_JWT - only a paired device JWT or an allocated-authenticated agent token may act for the operator; L5 mints an independent bootstrap credential)" ;;
      127) L3V="HELPER_DEPS_MISSING (coord-acting-bearer.sh: curl missing, or no working JSON reader)" ;;
      *)   L3V="HELPER_FAILED (coord-acting-bearer.sh exit $RC)" ;;
    esac
    echo "L3: acting-bearer -> $L3V" >&2
    FAILS+=("L3 acting-bearer: $L3V")
  fi
fi

# ----- L4: device-JWT bearer, three sources in the documented order -----------
CR_RUNG=L4
# Sources 1 and 2 are STATIC; source 3 mints from a live runner. Independent of
# BOTH failure modes above: none of them cares that every proxy key rotated
# (L1/L2), and none needs $COORD_AGENT_JWT (L3).
#
# l4_fail <name> <verdict> — one place that logs and records an L4 cause, so a
# new arm cannot forget half of it (the DEAD block prints FAILS; a verdict that
# only reached stderr is invisible there).
l4_fail() {
  echo "L4: $1 -> $2" >&2
  FAILS+=("L4 $1: $2")
}

# ----- L4 source 1: $COORD_DEVICE_JWT ------------------------------------------
# A stale STATIC token is EXPECTED (they live ~4h and nothing refreshes an env
# var), so its 401 is recorded and the cascade CONTINUES. Exiting here would
# turn a stale credential into a false DEAD.
if [ -n "${COORD_DEVICE_JWT:-}" ]; then
  ENVJWT="$(printf '%s' "$COORD_DEVICE_JWT" | tr -d '[:space:]')"
  if jwt_shaped "$ENVJWT"; then
    probe_door "L4" "device-jwt@\$COORD_DEVICE_JWT" "${COORD_URL}/mcp" "Authorization" "Bearer $ENVJWT" \
      "DEVICE_JWT_UNAUTHORIZED (coord rejected the STATIC \$COORD_DEVICE_JWT - device JWTs live ~4h so a stale env var is the normal cause; NOT terminal, falling through to the next source)" \
      && { tenant_lines "$ENVJWT" "a STATIC source is sent no tenant; it acts for whichever its own claim names"
           live_exit "https-device-jwt-env" "$PARTIAL_STATIC_JWT"; }
  else
    l4_fail "device-jwt@\$COORD_DEVICE_JWT" "DEVICE_JWT_ENV_MALFORMED (\$COORD_DEVICE_JWT is set but is not JWT-shaped - a JWT is 3 dot-separated base64url parts. NOT sent: an unshaped bearer would draw a 401 this script would then report against coord)"
  fi
else
  l4_fail "device-jwt@\$COORD_DEVICE_JWT" "ENV_UNSET (\$COORD_DEVICE_JWT is unset or empty - source 1 of the fleet's three-source device-JWT cascade)"
fi

# ----- L4 source 2: ~/.qontinui/coord-device-jwt -------------------------------
# bash opens the file (no path crosses to a native binary), so no MSYS spelling
# issue here. Whitespace is stripped whole: a JWT contains none, and a trailing
# CR from a Windows-written file becomes an Authorization header curl cannot
# send (exit 3 / http_code 000 -> UNREACHABLE, i.e. a false DEAD).
#
# $USERPROFILE is the documented fallback rather than an improvisation:
# scripts/render-memory-cache.ps1 resolves this same "source 2" from
# $env:USERPROFILE, and the two implementations of one documented cascade must
# not disagree about WHERE source 2 lives. They coincide under Git Bash; they
# need not under every shell. An unresolvable home is named as such rather than
# reported as a missing file — the guard knows the real cause, so discarding it
# would be a named-but-WRONG cause, which the named-cause invariant does not buy.
# $HOME_DIR itself is resolved once, in the approval block above (this same
# idiom); source 2 only names the file under it.
STATIC_JWT_FILE="$HOME_DIR/.qontinui/coord-device-jwt"
if [ -z "$HOME_DIR" ]; then
  l4_fail "device-jwt@~/.qontinui/coord-device-jwt" "HOME_UNRESOLVED (neither \$HOME nor \$USERPROFILE is set, so source 2 of the device-JWT cascade has no path to read - a LOCAL environment fault, and it says nothing about whether the credential exists)"
elif [ -r "$STATIC_JWT_FILE" ]; then
  FILEJWT="$(tr -d '[:space:]' < "$STATIC_JWT_FILE" 2>/dev/null)"
  if jwt_shaped "$FILEJWT"; then
    probe_door "L4" "device-jwt@$STATIC_JWT_FILE" "${COORD_URL}/mcp" "Authorization" "Bearer $FILEJWT" \
      "DEVICE_JWT_UNAUTHORIZED (coord rejected the STATIC file token - device JWTs live ~4h so a stale file is the normal cause; NOT terminal, falling through to the runner mint)" \
      && { tenant_lines "$FILEJWT" "a STATIC source is sent no tenant; it acts for whichever its own claim names"
           live_exit "https-device-jwt-file" "$PARTIAL_STATIC_JWT"; }
  else
    l4_fail "device-jwt@$STATIC_JWT_FILE" "DEVICE_JWT_FILE_MALFORMED (the file is readable but its contents are not JWT-shaped - a JWT is 3 dot-separated base64url parts (a whole JSON response left in the file fails here too, by design). NOT sent)"
  fi
else
  l4_fail "device-jwt@$STATIC_JWT_FILE" "FILE_ABSENT (no readable ~/.qontinui/coord-device-jwt - source 2 of the fleet's three-source device-JWT cascade)"
fi

# nonce_acting_tenant <proxy-url> <nonce> -> sets NACT to the tenant coord names
# for a request carried over that nonce, or leaves it empty with NACT_REASON set
# when it cannot be read. Globals, not stdout: a $(...) call would run it in a
# subshell and lose the reason. One JSON-RPC tools/call of coord_query_identity (read-only),
# the nonce staged in a private header file exactly as probe_door stages it.
NACT=""; NACT_REASON=""
nonce_acting_tenant() {
  local hdr="$TMPD/nact-src"
  NACT=""; NACT_REASON=""
  # The nonce and the rung declaration staged in a private file; the module's
  # door_acting_tenant sends a copy of it plus `x-qontinui-reporter-step: probe`.
  { printf 'X-Coord-Mcp-Proxy-Key: %s\n' "$2" > "$hdr"
    printf 'x-qontinui-transport: loopback_proxy\n' >> "$hdr"
    printf 'x-qontinui-reporter: coord-revive\n' >> "$hdr"; } 2>/dev/null
  if [ ! -s "$hdr" ]; then rm -f "$hdr"; NACT_REASON="header staging failed under $TMPD (LOCAL)"; return 0; fi
  door_acting_tenant "$1" "$hdr"
  rm -f "$hdr"
  NACT="$DAT_TENANT"
  [ -n "$DAT_TENANT" ] || NACT_REASON="${DAT_REASON/over this door/over the nonce}"
}

# ----- L4 source 3: the runner's IN-PROCESS nonce mint --------------------------
# Preferred AHEAD of the UI-Bridge mint below, because it is the only one of the
# two that can answer on a headless runner: POST /coord-mcp/provision-session
# runs entirely inside the runner process, with no /ui-bridge/* hop. The whole
# /ui-bridge/* family is a FRONTEND PROXY — it bounces the request through the
# WebView to reach the Rust process that holds the credential — so with no
# WebView it cannot answer, and re-wording the mint as an `invoke` does not help
# (measured: 504 after a full 30.0s).
#
# The mint is bounded by the header's MINTING note: it is reachable only after
# L1 and L2 have each probed a door and found it dead, it mints for $PWD, and
# $COORD_REVIVE_NO_MINT=1 turns it off. The helper is shared with /gate rather
# than inlined here — the six credential doors were byte-similar and all six
# broke identically, which is exactly why this one lives in scripts/.
#
# The SPAWNING runner's origin ($RUNNER_DEFAULT_ORIGIN) goes FIRST, then the
# origins the configs already read name (so a runner on a non-default port is
# still found without configuration). The helper uses the first origin that
# answers, so a sibling runner is reached only when the spawning one cannot mint.
#
# The documented default (127.0.0.1:9876) is passed EXPLICITLY rather than left
# to the helper: `--origin` suppresses the helper's own default, so naming the
# discovered origins without it would silently drop the fallback that finds a
# runner no .mcp.json pointed at.
#
# $QONTINUI_RUNNER_URL genuinely OVERRIDES that default here, exactly as it does
# in the UI-Bridge loop below and for the same reason. Until 2026-09-11 this
# line appended the literal default unconditionally and the comment above it
# claimed the variable "still wins inside the helper" - it did win the FIRST
# slot there, and the default was still probed after it. So the in-process
# mint (and the /health frontend-state read that rides on this same list, which
# now stamps the floor claim's runner_build= and health_ms=) reached the REAL
# runner on 9876 from every suite that had pinned the variable to a dead port
# to be hermetic - the 2026-08-29 defect, one loop over. Found by
# floor-claim-test.sh, whose runner_build= assertion read a live build id from
# a sandbox whose only runner was a stub.
MINT_ORIGIN_ARGS=""
for o in $RUNNER_DEFAULT_ORIGIN $RUNNER_ORIGINS; do
  case " $MINT_ORIGIN_ARGS " in *" $o "*) continue ;; esac
  MINT_ORIGIN_ARGS="$MINT_ORIGIN_ARGS --origin $o"
done

__resolve_fleet_script "coord-provision-nonce.sh"; CPN="$__RFS_PATH"

if [ -n "${COORD_REVIVE_NO_MINT:-}" ]; then
  l4_fail "nonce-mint" "SKIPPED_BY_ENV (\$COORD_REVIVE_NO_MINT is set, so the in-process mint was not attempted. That is a CHOICE, not a fault, and it says nothing about whether the mint would have worked)"
elif [ -z "$CPN" ]; then
  l4_fail "nonce-mint" "HELPER_NOT_FOUND (coord-provision-nonce.sh: $(__fleet_script_searched "coord-provision-nonce.sh")). LOCAL fault - it says nothing about the runner"
else
  # The session's tenant rides on the mint (plan
  # 2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential P2): the
  # runner pins the nonce to it. `--tenant` is passed only to a helper whose
  # `--capabilities` line lists `tenant` - an older copy has no such line (it
  # exits 4 on the unknown flag) and would also exit 4 on `--tenant`, reading as
  # MINT_UNKNOWN - and an unsent tenant still gets VERIFIED below.
  resolve_session_tenant
  NTENANT_ARGS=""
  NTENANT_NOTE=""
  NSENT=""
  if [ -n "$SESSION_TENANT" ]; then
    if bash "$CPN" --capabilities 2>/dev/null | grep -Eq '^capabilities=(.*,)?tenant(,|$)'; then
      NTENANT_ARGS="--tenant $SESSION_TENANT"
      NSENT="$SESSION_TENANT"
    else
      NTENANT_NOTE=" (the resolved coord-provision-nonce.sh predates --tenant, so the tenant was NOT sent)"
    fi
  fi
  # The helper prints `url=` / `nonce=` on STDOUT and its named diagnosis on
  # STDERR, which flows straight through to this script's probe log. The nonce
  # never reaches argv: it is read into a variable and handed to probe_door,
  # which stages it into a private header file.
  NOUT="$(bash "$CPN" mint --cwd "$PWD" $NTENANT_ARGS $MINT_ORIGIN_ARGS)"
  NRC=$?
  NURL="$(printf '%s\n' "$NOUT" | sed -n 's/^url=//p' | head -n 1 | tr -d '\r')"
  NKEY="$(printf '%s\n' "$NOUT" | sed -n 's/^nonce=//p' | head -n 1 | tr -d '\r')"
  if [ "$NRC" = "0" ] && [ -n "$NURL" ] && [ -n "$NKEY" ]; then
    # $NURL VERBATIM: the nonce is paired to the runner's own bound port, and a
    # scanned or assumed port 401s.
    # The probe answers only "does this transport work"; the tenant check below
    # decides LIVE. The tag keeps a probe LIVE followed by WRONG_TENANT readable.
    PROBE_DOOR_TAG="[transport probe - tenant check follows]"
    if probe_door "L4" "nonce-mint@$NURL" "$NURL" "X-Coord-Mcp-Proxy-Key" "$NKEY" \
      "PROXY_UNAUTHORIZED (the runner minted this nonce and then refused it - the registry was rotated or the slot re-provisioned between the two calls; re-run)"; then
      PROBE_DOOR_TAG=""
      # The session tenant was resolved ONCE, before the mint; nothing here re-reads it.
      nonce_acting_tenant "$NURL" "$NKEY"
      if [ -z "$SESSION_TENANT" ]; then
        # No tenant was asked for, so nothing can be WRONG - but the LIVE still
        # states which tenant the door acts as, or that it could not be read.
        if [ -n "$NACT" ]; then
          LIVE_TENANT_NOTE="acting tenant $NACT (coord_query_identity over the minted nonce); $(describe_sent_tenant "$NSENT")"
        else
          LIVE_TENANT_NOTE="acting tenant UNKNOWN (${NACT_REASON:-no reason}); $(describe_sent_tenant "$NSENT")"
        fi
        live_exit "loopback-proxy-minted"
      else
        # A runner predating P2 ignores `tenant` and pins the nonce to the
        # MACHINE's tenant, answering 200 all the same - a door that would probe
        # LIVE for the wrong tenant. So the nonce's ACTING tenant is read back
        # from coord itself (coord_query_identity's top-level tenant_id is the
        # tenant whose credential the proxy forwarded) before it is called LIVE.
        # Unreadable is UNVERIFIED-TENANT, never LIVE.
        if [ -z "$NACT" ]; then
          l4_fail "nonce-mint@$NURL" "NONCE_MINT_UNVERIFIED_TENANT (the nonce answered, but its acting tenant could not be read back - ${NACT_REASON:-no reason}. $(describe_sent_tenant "$NSENT")$NTENANT_NOTE. A runner predating the provision-session tenant field mints for the machine's tenant and says nothing, so this door is NOT reported LIVE)"
        elif [ "$(printf '%s' "$NACT" | tr 'A-F' 'a-f')" = "$(printf '%s' "$SESSION_TENANT" | tr 'A-F' 'a-f')" ]; then
          LIVE_TENANT_NOTE="acting tenant $NACT, verified by coord_query_identity over the minted nonce; $(describe_sent_tenant "$NSENT")"
          live_exit "loopback-proxy-minted"
        else
          l4_fail "nonce-mint@$NURL" "NONCE_MINT_WRONG_TENANT ($(describe_sent_tenant "$NSENT")$NTENANT_NOTE to $NURL, and coord_query_identity over it names tenant $NACT - this runner build predates the provision-session tenant field (qontinui-runner 43b2b39e7, plan 2026-09-17-findings-carry-a-triage-stamp-and-the-steward-reads-since-last-run Phase 5) and minted for the machine's tenant. NOT used: it would write in the wrong tenant. Use a runner build carrying it; never restart a running runner over it)"
        fi
      fi
    fi
    PROBE_DOOR_TAG=""
  else
    case "$NRC" in
      2)   NV="NO_HANDSHAKE_KEY (no origin had a readable handshake secret - the coord-provision-nonce line above names why, per origin: no runner breadcrumb under ~/.qontinui/runner/ for that port, a record naming no key file, or a key file that is absent or unreadable. The runner writes both at startup, so this usually means that runner's build predates them, it has exited, or it runs as another user. LOCAL fault - NOT 'no credential')" ;;
      3)   NV="MINT_REFUSED (the runner answered with a TYPED refusal - see the coord-provision-nonce line above for which: the opt-in marker ~/.qontinui/allow-session-coord-identity is absent, or the handshake was missing/wrong. Each has a different fix, which is why they are three codes and not one)" ;;
      6)   NREF="$(printf '%s\n' "$NOUT" | sed -n 's/^refusal=//p' | head -n 1 | tr -d '\r')"
           case "$NREF" in
             *_TENANT_NOT_PAIRED) NV="NONCE_MINT_TENANT_NOT_PAIRED (403 $NREF: this runner holds no coord credential for $(describe_session_tenant), so it minted nothing rather than a credential for another tenant. Pair this device for that tenant (qontinui_profile device pair --tenant-id <uuid>), or name the tenant this session actually acts for)" ;;
             *_TENANT_WORKDIR_DECLARES_OTHER) NV="NONCE_MINT_TENANT_WORKDIR_DECLARES_OTHER (403 $NREF: the .mcp.json in this directory already declares a coord-mcp that does not resolve to $(describe_session_tenant), so the runner minted nothing. A WORKDIR fault, not a pairing one: run from a directory whose .mcp.json is not for another tenant, or name the tenant that .mcp.json declares)" ;;
             *_CREDENTIAL_STORE_UNREADABLE) NV="NONCE_MINT_TENANT_UNKNOWN (503 $NREF: the runner could not read its credential store, so whether it holds a credential for $(describe_session_tenant) is UNKNOWN - nothing minted. NOT 'unpaired'; re-run, and read the runner log for the store error)" ;;
             *) NV="NONCE_MINT_TENANT_REFUSED (${NREF:-no code}: the runner refused to mint for $(describe_session_tenant) - see the coord-provision-nonce line above)" ;;
           esac ;;
      5)   NV="MINT_ROUTE_ABSENT (the runner answered 404 - this build predates the in-process mint. Do NOT restart a running runner over this: served policy production-and-cost runner-lifecycle. The next runner start picks it up)" ;;
      127) NV="HELPER_DEPS_MISSING (coord-provision-nonce.sh: curl missing, or no working JSON reader)" ;;
      *)   NV="MINT_UNKNOWN (no runner answered, or the answer was unrecognised - see the coord-provision-nonce line above. UNKNOWN, not a refusal and not an absent credential)" ;;
    esac
    l4_fail "nonce-mint" "$NV"
  fi
fi

# ----- L4 source 4: the runner's bearer mint - invoke first, eval fallback -----
# TWO doors per origin. The IN-PROCESS invoke door
# (POST /ui-bridge/invoke/get_access_token_for_websocket, body {}) answers on
# a headless runner because it never touches the WebView; it is tried FIRST,
# always. The WebView eval mint is KEPT rather than deleted - it is correct on
# a runner build that predates the invoke entry and has a WebView - but it is
# reached ONLY through that build's own answer: HTTP 400 "not in UI Bridge
# allowlist" (or 404 for the route). Every other invoke answer is a verdict in
# its own right (signed out, tier too low, refused) and the eval door, which
# fronts the SAME Rust fn through a WebView hop, adds nothing to it. Plan
# 2026-09-02-steering-layers-unreadable-without-a-credential, Phase 1f.
#
# Origins come from the configs already read, so a runner on a non-default port
# is found without configuration; $QONTINUI_RUNNER_URL overrides, and 9876 is
# the documented default (spelled as the IPv4 loopback deliberately).
#
# $QONTINUI_RUNNER_URL genuinely OVERRIDES the default, which is what SKILL.md
# has always claimed and what this line did NOT do until 2026-08-29: the literal
# `http://127.0.0.1:9876` sat outside the expansion, so setting the variable
# PREPENDED an origin and the default was still probed afterwards. Pointing this
# script at a dead port therefore did not stop it reaching the real runner --
# it minted a live Cognito access token there and sent it to production coord,
# on every run. Found by pre-PR review of the approval half, whose self-test
# relied on the documented override to stay hermetic and silently did not: 13
# real mints per suite run, invisible on a CI box with nothing on 9876. The
# default now applies only when the variable is unset, so an override is one.
MINT_BODY='{"expression":"window.__TAURI__ ? window.__TAURI__.core.invoke(\"get_access_token_for_websocket\") : invoke(\"get_access_token_for_websocket\")","await_promise":true}'

# THE HEADLESS ARM, and what it keys on.
#
# A WebView timeout used to land in the same bucket as "the runner is signed
# out", so a headless box was told to sign in a runner that was already holding
# a valid token. The fix keys on /health.frontendReady — a fact the runner
# STATES — and deliberately NOT on the timeout string: a desktop runner that is
# merely slow to boot its WebView produces the same timeout, and keying on the
# text would leave that ambiguity exactly where it was. A probe that FAILED
# leaves this `unknown`, and `unknown` never suppresses the mint.
FE_ORIGIN=""; FE_READY="unknown"; FE_STATE="unknown"
if [ -n "$CPN" ]; then
  FEOUT="$(bash "$CPN" frontend-state $MINT_ORIGIN_ARGS 2>/dev/null)"
  FERC=$?
  # healthMs= is read on BOTH exits: the helper prints `healthMs=timeout` on
  # its no-answer path when an origin timed out, and that is a LOAD signal the
  # floor claim must carry (a refused connect prints nothing and stays UNKNOWN).
  FE_MS="$(printf '%s\n' "$FEOUT" | sed -n 's/^healthMs=//p' | head -n 1 | tr -d '\r')"
  case "$FE_MS" in
    timeout|[0-9]*) HEALTH_MS="$FE_MS" ;;
  esac
  if [ "$FERC" = "0" ]; then
    FE_ORIGIN="$(printf '%s\n' "$FEOUT" | sed -n 's/^origin=//p' | head -n 1 | tr -d '\r')"
    FE_READY="$(printf '%s\n' "$FEOUT" | sed -n 's/^frontendReady=//p' | head -n 1 | tr -d '\r')"
    FE_STATE="$(printf '%s\n' "$FEOUT" | sed -n 's/^frontendState=//p' | head -n 1 | tr -d '\r')"
    # The runner's own buildId from the SAME body: the floor claim's
    # `runner_build=` binding. `unknown` from the helper (no string field on
    # this build) keeps the `UNKNOWN — unrecorded` arm rather than a default.
    FE_BUILD="$(printf '%s\n' "$FEOUT" | sed -n 's/^buildId=//p' | head -n 1 | tr -d '\r')"
    case "$FE_BUILD" in
      ""|unknown) ;;
      *) RUNNER_BUILD_ID="$FE_BUILD" ;;
    esac
  fi
fi

L4_SEEN=""
for origin in $RUNNER_DEFAULT_ORIGIN $RUNNER_ORIGINS; do
  case " $L4_SEEN " in *" $origin "*) continue ;; esac
  L4_SEEN="$L4_SEEN $origin"
  # The mint is the single most expensive step in the cascade ($MINT_TIMEOUT is
  # 60s on its own), so the sweep budget is sampled before it as well as before
  # every probe. Skipped, never guessed at.
  if budget_skip "L4" "mint@$origin"; then continue; fi
  MEVAL_URL="$origin/ui-bridge/control/page/evaluate"
  MINT_SOURCE="runner-invoke"
  # TWO command names on the invoke door, tried in this order, because they are
  # two spellings of ONE credential slot with different gates in front of them
  # (`coord-gates-and-access.md`: "one slot, two names, both shipped"):
  #
  #   get_coord_device_token          - no require_tier_2(), unpaired is a plain
  #                                     Ok(None), and its allowlist entry is
  #                                     Dispatch::InProcess, so it answers on a
  #                                     HEADLESS runner as well as a windowed
  #                                     one. Added to UI_BRIDGE_COMMANDS by plan
  #                                     2026-08-30-every-runner-credential-door-\
  #                                     goes-through-one-csp-forbidden-eval.
  #   get_access_token_for_websocket  - the historical name. Calls
  #                                     require_tier_2() as its FIRST statement,
  #                                     so a healthy Tier-0/1 runner refuses it
  #                                     while holding a perfectly good token.
  #                                     Kept, and tried second, for a runner
  #                                     build that carries the older entry.
  #
  # Order matters for exactly one reason: the tier gate. Trying the gated name
  # first turns a Tier-1 runner's live credential into RUNNER_TIER_TOO_LOW.
  #
  # This is NOT a claim that either name yields fleet authority - they read the
  # same slot, so the swap removes a tier refusal and nothing more. The token is
  # probed against coord below before this rung is called LIVE, which is also
  # what covers `get_coord_device_token` not checking `exp`: an expired token
  # comes back DEVICE_JWT_UNAUTHORIZED rather than being handed on as a
  # credential. Probe the door; do not infer from the name.
  MINT_INVOKE_COMMANDS="get_coord_device_token get_access_token_for_websocket"
  # Resolved once, from the spawning runner's census; never re-read per origin.
  resolve_session_tenant
  # THE ONE ANSWER THAT OPENS THE FALLBACK: this build serves neither name.
  MFALLBACK=""
  for MCMD in $MINT_INVOKE_COMMANDS; do
    MINVOKE_URL="$origin/ui-bridge/invoke/$MCMD"
    MINT_URL="$MINVOKE_URL"
    # THE ENVELOPE: the runner's InvokeRequestBody has ONE field, `args`
    # (serde default {}), and silently DROPS every top-level key -- so
    # {"tenantId":…} at the top level is a tenant-less call (a second 409
    # tenant_required on a multi-slot runner, the default slot on a one-slot
    # one). The tenant goes INSIDE args. Measured 2026-10-05 against runner
    # b8fdb9cc2; tenant-arg-test.sh's stub models that contract. A runner
    # carrying that plan's Phase 7 REFUSES a top-level tenantId/tenant_id with
    # 400 get_coord_device_token:tenant_misplaced instead of dropping it -
    # still not a token, so this script's outcome for that shape is the same.
    # Only get_coord_device_token takes the tenant. get_access_token_for_websocket
    # refuses ANY non-empty args with a 400, so it always gets `{}` - and it is
    # only ever reached on a build that does not serve the first name at all,
    # which is also a build with no P3 refusal to route around.
    MINVOKE_BODY='{}'
    MSENT=""
    if [ "$MCMD" = get_coord_device_token ] && [ -n "$SESSION_TENANT" ]; then
      MINVOKE_BODY="{\"args\":{\"tenantId\":\"$SESSION_TENANT\"}}"
      MSENT="$SESSION_TENANT"
    fi
    # `-w '\n%{http_code}'` appends the status to STDOUT rather than using `-o`/
    # `-D` with a temp path: a POSIX temp path handed to the native curl.exe is
    # the check-#9 MSYS trap, and the status is the only extra fact needed. curl's
    # own stderr is kept (not /dev/null'd as it used to be) so every L4 verdict
    # can carry its one-line explanation like every other verdict here.
    : > "$TMPD/merr"
    # -m "$MINT_TIMEOUT", NOT "$PROBE_TIMEOUT": a mint, not a probe. The two
    # budgets were one number until 2026-08-31, and 15s on the eval call is what
    # produced a DEAD verdict over a healthy credential; the in-process door is
    # cheaper but shares the budget rather than inventing a fourth.
    MRAW="$(curl -sS -w '\n%{http_code}' --connect-timeout "$PROBE_CONNECT_TIMEOUT" -m "$MINT_TIMEOUT" \
      -X POST "$MINVOKE_URL" \
      -H "Content-Type: application/json" -d "$MINVOKE_BODY" 2>"$TMPD/merr")"
    MCE=$?
    MCURLERR="$(one_line 200 < "$TMPD/merr")"
    MCODE="$(printf '%s' "$MRAW" | tail -n 1 | tr -d '[:space:]')"
    MRESP="$(printf '%s\n' "$MRAW" | sed '$d')"

    MFALLBACK=""
    if [ "$MCE" = "0" ]; then
      case "$MCODE" in
        404) MFALLBACK="HTTP 404 - the invoke route is absent on this build" ;;
        400) case "$(printf '%s' "$MRESP" | read_eval_error)" in
               *"not in UI Bridge allowlist"*) MFALLBACK="HTTP 400 - $MCMD is not on this build's invoke allowlist" ;;
             esac ;;
      esac
    fi
    # Anything that is NOT "this build does not serve that name" is this
    # command's own answer - a token, a refusal, a transport fault - and the
    # arms below classify it. Stop here rather than asking the next name a
    # question this one already answered.
    [ -z "$MFALLBACK" ] && break
    echo "L4: mint@$origin source=runner-invoke cmd=$MCMD -> INVOKE_MINT_ROUTE_ABSENT ($MFALLBACK. A runner start does NOT pick up an allowlist entry its BINARY does not carry, so this is a build fact, not a configuration one - never restart a running runner over it)" >&2
  done
  MINT_SOURCE="runner-invoke:$MCMD"
  if [ -n "$MFALLBACK" ]; then
    echo "L4: mint@$origin source=runner-invoke -> INVOKE_MINT_ROUTE_ABSENT (this build serves NONE of: $MINT_INVOKE_COMMANDS. Falling back to the WebView eval mint)" >&2
    MINT_SOURCE="runner-eval"
    MINT_URL="$MEVAL_URL"
    # The distinct arm, scoped to the eval FALLBACK only - the invoke door
    # above was already tried on this headless box. Not attempted, because it
    # provably cannot answer — and named as a DEAD TRANSPORT so nobody reads it
    # as a missing credential. Only fires for the origin the /health probe
    # actually answered from, and only on an explicit `false`; `unknown` falls
    # through to the mint below.
    if [ -n "$FE_ORIGIN" ] && [ "$origin" = "$FE_ORIGIN" ] && [ "$FE_READY" = "false" ]; then
      l4_fail "mint@$origin source=runner-eval" "RUNNER_HEADLESS (this build has no in-process mint, and /health reports frontendReady=false, frontendState=$FE_STATE, so POST $MEVAL_URL cannot answer either: every /ui-bridge/control/* route is a FRONTEND PROXY that bounces the request through the WebView. This is a DEAD TRANSPORT on this build, NOT a signed-out runner - a live device credential can be sitting in the runner store the whole time. The in-process door for this box is L4 source 3 above; read its verdict, not this one)"
      continue
    fi
    : > "$TMPD/merr"
    MRAW="$(curl -sS -w '\n%{http_code}' --connect-timeout "$PROBE_CONNECT_TIMEOUT" -m "$MINT_TIMEOUT" \
      -X POST "$MEVAL_URL" \
      -H "Content-Type: application/json" -d "$MINT_BODY" 2>"$TMPD/merr")"
    MCE=$?
    MCURLERR="$(one_line 200 < "$TMPD/merr")"
    MCODE="$(printf '%s' "$MRAW" | tail -n 1 | tr -d '[:space:]')"
    MRESP="$(printf '%s\n' "$MRAW" | sed '$d')"
  fi
  MSUFFIX=""
  [ -n "$MCURLERR" ] && MSUFFIX=" [curl: $MCURLERR]"

  # Every mint verdict goes through here so curl's own one-line explanation is
  # attached UNIFORMLY. Appending $MSUFFIX per-arm let an arm silently drop it,
  # and a partial transfer produces BOTH a parseable error string and curl
  # stderr — precisely the case where losing the stderr costs the most. The
  # door name carries which of the two mints answered.
  mint_fail() { l4_fail "mint@$origin source=$MINT_SOURCE" "$1$MSUFFIX"; }

  # curl's exit code, before anything else: a REFUSED connection and a HUNG one
  # are different faults, and classify() already draws that line for L1/L2/L3.
  # Collapsing them here would tell a saturated runner's operator that it is
  # down — and on this fleet "restart it" is exactly the wrong move (served
  # policy production-and-cost runner-lifecycle; /health has been sampled from
  # 296ms to 10120ms on a loaded box, against this mint's own $MINT_TIMEOUT (60s),
  # which was 15s until 2026-08-31 - the shortest in the fleet for this call,
  # and enough to turn a slow-but-healthy runner into VERDICT: DEAD).
  case "$MCE" in
    7)
      mint_fail "NO_RUNNER (nothing is listening at $origin - runner down, moved to another port, or never started)"
      continue ;;
    28)
      mint_fail "RUNNER_TIMEOUT (the port answered but produced no response within ${MINT_TIMEOUT}s). Often SATURATION rather than a dead runner - do NOT restart it on this alone; re-run, or use another door"
      continue ;;
  esac

  # No answer at all (or a transfer that never produced a status) is the runner
  # not being there. Distinct from every "it answered" arm below.
  if [ -z "$MRAW" ] || [ -z "$MCODE" ] || [ "$MCODE" = "000" ]; then
    mint_fail "NO_RUNNER (UI Bridge did not answer - runner down, wedged, or on another port)"
    continue
  fi

  # It ANSWERED. Everything below distinguishes HOW it answered, because a
  # single "sign the runner in" for all of it is wrong advice in most of these
  # arms — see the header note on the three-way conflation.
  MJWT="$(printf '%s' "$MRESP" | read_minted_jwt | tr -d '\r\n')"
  # Shape-check BEFORE trusting it. A signed-out runner can answer with a
  # non-token value; sending that as a bearer draws a 401 that classify() would
  # report as coord rejecting a token — a confident verdict about the remote for
  # a fault that is entirely local. Same reason probe_door refuses to probe with
  # an empty header file. The token itself is NEVER echoed, here or anywhere.
  if [ -n "$MJWT" ] && jwt_shaped "$MJWT"; then
    # A build predating P3 IGNORES tenantId and answers the default slot. That
    # token is live and would probe LIVE - for the wrong tenant, the silent
    # wrong-tenant write this whole change exists to stop. So when a tenant was
    # asked for, the answer's own claim must name it; a token with no readable
    # claim is not assumed to.
    # EVERY command that answered is checked when the session tenant is known -
    # the websocket name never carries a tenant, so its token is the default
    # slot's, which is exactly what must not pass for another tenant.
    if [ -n "$SESSION_TENANT" ]; then
      MCLAIM="$(jwt_tenant_claim "$MJWT" | tr -d '\r\n' | tr 'A-F' 'a-f')"
      if [ "$MCLAIM" != "$(printf '%s' "$SESSION_TENANT" | tr 'A-F' 'a-f')" ]; then
        case "$MCMD" in
          get_access_token_for_websocket)
            MWHY="get_access_token_for_websocket never takes a tenant: it returned this runner's DEFAULT slot, which belongs to another tenant" ;;
          *)
            MWHY="this runner build predates the tenantId argument (plan 2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential P3) and answered its default slot instead" ;;
        esac
        mint_fail "RUNNER_MINT_WRONG_TENANT ($(describe_sent_tenant "$MSENT") to $MINT_URL and the token that came back claims tenant ${MCLAIM:-<no readable tenant_id claim>}. $MWHY. NOT sent: it would authenticate this session in the wrong tenant. Use L5, or a runner build carrying P3)"
        continue
      fi
    fi
    # A runner build that predates the DEVICE_TOKEN_EXPIRED answer (plan
    # 2026-10-09-runner-credential-expires-when-coord-is-down-across-its-only-
    # refresh-window, Phase 1) hands back an EXPIRED device JWT as a success.
    # Decode-check it rather than sending it: coord would 401 it, and that 401
    # reads as coord rejecting the token when the fault is the runner's own
    # credential. Judged AFTER the tenant check above (a wrong-tenant token is
    # WRONG_TENANT whatever its exp - the same order coord-tenant-credential.sh
    # uses), with the runner's own 30 s post-expiry grace (EXPIRY_LEEWAY_SECS:
    # expired iff exp <= now - 30, qontinui-runner auth.rs jwt_is_expired), so
    # the label means what a new runner would answer. An exp-less or
    # unreadable token (a Cognito/opaque shape) is not judged here.
    MEXP="$(jwt_exp_claim "$MJWT" | tr -d '\r\n')"
    if [ -n "$MEXP" ] && [ "$MEXP" -le "$(( $(date +%s) - 30 ))" ] 2>/dev/null; then
      mint_fail "RUNNER_MINT_EXPIRED (HTTP $MCODE from $MINT_URL: the runner's coord credential has expired - sign in to the runner. This runner build predates the typed DEVICE_TOKEN_EXPIRED answer and returned the expired token (exp=$MEXP) as a success; NOT sent. NOT 'pair this device', and the mint is not retried - falling through to the next rung)"
      continue
    fi
    MTOKEN_CLAIM="$(jwt_tenant_claim "$MJWT" | tr -d '\r\n')"
    probe_door "L4" "device-jwt@$origin source=$MINT_SOURCE" "${COORD_URL}/mcp" "Authorization" "Bearer $MJWT" \
      "DEVICE_JWT_UNAUTHORIZED (coord rejected the runner-minted token - expired, or bound to another tenant)" \
      && { tenant_lines "$MJWT" "$(describe_sent_tenant "$MSENT")"
           live_exit "https-device-jwt" "$PARTIAL_RUNNER_MINT
PARTIAL: tenant established: the minted token's tenant_id claim is $(tenant_label_or "$MTOKEN_CLAIM" "<absent - UNKNOWN>"); $(describe_sent_tenant "$MSENT")"; }
    continue
  fi

  # No usable token. The response's own error string is the only thing that can
  # NAME the cause, so read it — and read it BEFORE looking at the status code.
  # Measured 2026-08-13: this runner returns HTTP 400 for a rejected invoke, so
  # the tier errors arrive on a NON-2xx and a status-first structure would route
  # every one of them into the generic arm and never reach these patterns.
  # Match on the FULL string and truncate only for DISPLAY. Truncating first
  # couples classification to a byte budget: a runner that ever prefixed the
  # tier message with a stack trace would push "Tier 0/1" past the cut and land
  # in the generic arm, silently. (The measured prefix is 21 chars today.)
  MERRFULL="$(printf '%s' "$MRESP" | read_eval_error | one_line)"
  MERR="$(printf '%s' "$MERRFULL" | one_line 200)"
  MHTTP=""
  case "$MCODE" in 2??) ;; *) MHTTP="HTTP $MCODE from $MINT_URL: " ;; esac
  case "$MERRFULL" in
    # The runner's typed "my own device credential has expired" answer: HTTP 401,
    # success:false, an error string carrying the stable prefix
    # DEVICE_TOKEN_EXPIRED: (qontinui-runner commands/auth.rs, plan
    # 2026-10-09-runner-credential-expires-when-coord-is-down-across-its-only-
    # refresh-window). Matched FIRST and as a substring, because the invoke
    # proxy wraps the command's error in its own prefix. It is the tenant arm
    # too: an expired-but-paired runner used to answer a named tenant with
    # `null`, which read as RUNNER_MINT_TENANT_NOT_PAIRED. A terminal
    # fall-through: the same credential sits behind both command names, so the
    # mint is not retried and the cascade moves to the next rung (L5).
    *"DEVICE_TOKEN_EXPIRED:"*)
      mint_fail "RUNNER_MINT_EXPIRED (${MHTTP}the runner's coord credential has expired - sign in to the runner. It is still paired: this is NOT 'pair this device'. The mint is not retried - falling through to the next rung. Runner said: \"$MERR\")" ;;
    # Both tier strings come from qontinui-runner
    # src-tauri/src/commands/auth.rs (require_tier_2 / require_tier_2_for),
    # which get_access_token_for_websocket_impl calls as its FIRST statement,
    # BEFORE any keychain read — so a healthy Tier-1 runner reaches here without
    # its keychain ever being consulted. Matched on a stable ASCII substring
    # (the real messages contain an em dash and an arrow); a future runner
    # reword lands in the generic arm below, never back on RUNNER_SIGNED_OUT.
    *"Tier 0/1"*)
      mint_fail "RUNNER_TIER_TOO_LOW (${MHTTP}this runner is Tier 0/1 (Local / LocalProvider), where the Qontinui account commands do not exist at all. It is NOT signed out - signing in will not help; change the runner's tier in Settings, or use another door)" ;;
    *"Runner tier could not be determined"*)
      mint_fail "RUNNER_TIER_UNKNOWN (${MHTTP}the runner could not resolve its own tier - a corrupt or unreadable settings.json; its account state is unchanged. Repair settings.json. A sign-in CTA here is precisely the mistake the runner's own NO-DOWNGRADE (C4) comment records)" ;;
    # P3's refusal, surfaced VERBATIM as a typed mint failure. It is NOT a
    # signed-out runner: the runner holds credentials for several tenants and
    # would not guess which one this session acts for. The heal is naming the
    # tenant, so the note says why none was sent.
    *"get_coord_device_token:tenant_required"*)
      mint_fail "RUNNER_MINT_TENANT_REQUIRED (${MHTTP}the runner holds coord credentials for more than one tenant and refuses to guess whose token to hand back - NOT a sign-in problem. $(describe_session_tenant). Set \$QONTINUI_TENANT_ID to the tenant this session acts for, or run inside a runner terminal whose census names it. Runner said: \"$MERR\")" ;;
    *"get_coord_device_token:tenant_invalid"*)
      mint_fail "RUNNER_MINT_TENANT_INVALID (${MHTTP}the runner rejected the tenant this script sent ($(describe_session_tenant)) as malformed - a LOCAL input fault, not a sign-in problem. Runner said: \"$MERR\")" ;;
    *"Not authenticated"*)
      mint_fail "RUNNER_SIGNED_OUT (${MHTTP}the runner answered and says it holds no tokens: \"$MERR\"). Sign the runner in" ;;
    # The WebView eval door refused to evaluate ANY string. Matched on the CSP
    # error's stable substring rather than on the full sentence: the directive
    # text moves (it grew three sha256- hashes between 2026-08-30 and
    # 2026-09-01) and the "Refused to evaluate a string as JavaScript" /
    # "unsafe-eval" pair is what every engine emits.
    #
    # This is a BROKEN DOOR, not a missing credential and not a transient. The
    # bundled app ships `script-src 'self'` with no 'unsafe-eval'
    # (qontinui-runner src-tauri/tauri.conf.json), the frontend evaluator runs
    # the expression with `new Function`
    # (src/hooks/ui-bridge-events/utils.ts), and CSP forbids exactly that - so
    # the refusal is independent of the expression, of the command name, and of
    # sign-in state. Measured 2026-09-01 on build 58414a05: even `1+1` was
    # refused. Retrying, re-signing-in or changing the command cannot open it;
    # the Rust-side window.eval fallback in page.rs cannot be reached either,
    # because the refusal arrives over a HEALTHY IPC round-trip as
    # Ok({success:false}) and that fallback fires only on an IPC transport
    # error. Plan
    # 2026-08-30-every-runner-credential-door-goes-through-one-csp-forbidden-eval.
    *"unsafe-eval"*|*"Refused to evaluate a string as JavaScript"*)
      mint_fail "RUNNER_EVAL_CSP_BLOCKED (${MHTTP}the runner's WebView Content-Security-Policy forbids evaluating a string as JavaScript, so POST $MEVAL_URL can NEVER mint on this build - for ANY expression, windowed or headless, signed in or not. This is a BROKEN DOOR, not a missing credential and NOT transient: do not retry it, do not read it as a sign-in problem, and do NOT restart the runner over it (served policy production-and-cost runner-lifecycle). The eval-free replacement is the invoke door tried above (POST $origin/ui-bridge/invoke/get_coord_device_token); a build whose allowlist lacks it cannot serve this rung at all - use L4 source 3 (the in-process nonce mint), the static device-JWT sources, or L5. Door said: \"$MERR\"" ;;
    # A caller-side input problem with a documented remedy, NOT a door fault.
    # The frontend applies a static blocklist (PAGE_EVALUATE_STRUCTURAL_PATTERNS)
    # BEFORE evaluating, so `new Function(`, `eval(` and friends are rejected
    # ahead of CSP. The runner already returns a `hint` for it; surfacing that
    # here keeps it out of the RUNNER_EVAL_FAILED catch-all, which reads as a
    # broken runner. It also names the trap the migration has to avoid: an
    # expression that wraps its own eval to route around a CSP block is
    # rejected for an unrelated reason and reports the wrong cause.
    *"Expression rejected: contains prohibited pattern"*)
      mint_fail "RUNNER_EVAL_STATIC_GUARD (${MHTTP}the runner's frontend static blocklist rejected the expression BEFORE evaluating it - this is about what was SENT, not about the runner's health or sign-in state. Send a plain expression, never one that wraps its own eval()/new Function(). Door said: \"$MERR\"" ;;
    ?*)
      mint_fail "RUNNER_EVAL_FAILED (${MHTTP}the $MINT_SOURCE mint returned no token, and said: \"$MERR\"). Read the quoted error - this is NOT necessarily a sign-in problem" ;;
    *)
      # No token AND no error string. Do not assert a cause not tested: a 4xx is
      # consistent with a route that moved, a 5xx is the route being PRESENT and
      # failing server-side, and sending a reader hunting a renamed route on a
      # 500 is the habit cfg_shape()'s comment says this script exists to break.
      if [ -n "$MJWT" ]; then
        mint_fail "RUNNER_SIGNED_OUT (the UI Bridge returned a value, but it is not a JWT-shaped token - a JWT is 3 dot-separated base64url parts. NOT sent). Sign the runner in"
      else
        case "$MCODE" in
          # A 2xx with no token and no error is NOT a shape change when the
          # command that answered was get_coord_device_token: `Ok(None)` is its
          # documented, deliberate answer for "this runner is unpaired", chosen
          # over an error precisely because it is a credential PROBE. Reading it
          # as "the UI-Bridge response shape has changed" would send the reader
          # hunting a renamed route for a runner that answered correctly.
          2??) case "$MINT_SOURCE" in
                 *get_coord_device_token) if [ -n "$SESSION_TENANT" ]; then
                     mint_fail "RUNNER_MINT_TENANT_NOT_PAIRED (${MHTTP}get_coord_device_token was asked for $(describe_session_tenant) and answered null: this runner holds no usable coord credential for THAT tenant. It is NOT signed out - it may hold other tenants' credentials. Pair this device for that tenant (qontinui_profile device pair --tenant-id <uuid>), or name the tenant this session actually acts for)"
                   else mint_fail "RUNNER_SIGNED_OUT (${MHTTP}get_coord_device_token answered normally with null, which is its documented 'this device is unpaired' result - the runner is healthy, the credential slot is empty. Pair or sign this runner in; nothing here is broken)"; fi ;;
                 *) mint_fail "RUNNER_EVAL_FAILED (HTTP $MCODE but the body carried neither a .data.value / .data.result.value nor an error string - the UI-Bridge response shape has changed)" ;;
               esac ;;
          4??) mint_fail "RUNNER_EVAL_FAILED (HTTP $MCODE from $MINT_URL with no error string in the body - the route is absent/renamed, or something else answers on this port. NOT a sign-in problem)" ;;
          5??) mint_fail "RUNNER_EVAL_FAILED (HTTP $MCODE from $MINT_URL with no error string in the body - the route is PRESENT and failed server-side. Says nothing about the route existing or about your sign-in state)" ;;
          *)   mint_fail "RUNNER_EVAL_FAILED (HTTP $MCODE but the body carried neither a .data.value / .data.result.value nor an error string - the UI-Bridge response shape has changed)" ;;
        esac
      fi ;;
  esac
done

# ----- L5: the BOOTSTRAP credential — the first rung that needs no runner ------
CR_RUNG=L5
# L1/L2 ARE the runner (it serves the loopback proxy). L4 sources 3 and 4 are
# credentials the runner mints. L3 needs $COORD_AGENT_JWT, unset on this fleet.
# So one wedged runner takes every rung above at once, and the two static
# device-JWT sources that survive it hold a ~4h token — expired more often than
# not. Measured 2026-08-28: an /unattended closeout walked all of it (MCP tools
# absent, proxy HTTP 000 on 5 candidates, 401 on the device JWT, mint timed out
# at 60s/0 bytes) and had to report its own work DROPPED. Plan
# 2026-08-28-closeout-has-no-durable-store-when-the-runner-is-offline.
#
# L5's only input is a FILE ON DISK: a device_id, POSTed anonymously to coord's
# dedicated credential route. Anonymous is not a re-opened hole — it is the
# device-pairing carve-out shape (post_pair_start / post_pair_complete /
# post_pair_cli in routes_phase3.rs, registered ungated at
# /coord/devices/pair-start|pair-complete|pair-cli) sanctioned by the SHIPPED plan
# 2026-08-14-runner-unauthenticated-coord-writers: a credential-minting route is
# anonymous BECAUSE requiring a credential would be circular, and that plan's
# coord_auth_pin.rs guard objects to an unauthenticated WRITE, not to using an
# issued token. Everything after the mint here carries a bearer.
#
# It probes THAT ROUTE AND NOTHING ELSE - and that route IS DEPLOYED. Measured
# against production coord 2026-09-04 from merytshost: the anonymous POST
# answered HTTP 200 with {token, token_exp, token_jti}, the token an EdDSA JWT
# claiming iss=qontinui-coord, sub=device:<device_id>, sub_type=agent, a
# resolved tenant_id, NO agent_id claim, ALL scopes empty/false, ~4h TTL - and
# the control read below answered 200 over it (401 without a bearer). The whole
# cascade was run to exhaustion that day and L5 reported LIVE as the ONLY live
# rung: the static ~/.qontinui/coord-device-jwt was 401, the invoke mint 400
# (not on this build's allowlist) and the WebView eval mint 400 (CSP
# unsafe-eval). Until 2026-09-04 this comment and every doc around it said the
# route was NOT DEPLOYED and that L5 "always ends in BOOTSTRAP_ROUTE_ABSENT" -
# a rung documented as permanently shut is a rung nobody tries, which removed
# the one working door in exactly the state it exists for.
#
# The 404/405 arm below is KEPT: it is what another deployment, or a future
# rollback, would answer, and reading a router artefact as a device refusal is
# still the false verdict this script exists not to draw. It is no longer the
# expected outcome HERE.
#
# It does NOT substitute POST /agents/allocate. Allocate mints the same class of
# token today, and three shipped documents forbid carrying a coord rung on it
# (/gate and /policy both carry it on their generic remote MCP rung, and
# coord-gates-and-access.md restates it). Whether it may ever be used this
# way is UNKNOWN - neither gated nor cleared. It was escalated as coord gate
# ece99898-30c6-4f8c-be8e-1de5f09abebc (operator_approval, security-surface),
# which reads WITHDRAWN - re-verify with coord_gate_inspect before citing it;
# a withdrawn gate reads identically to an open one in prose. Its successor
# 3c9b18ca-3300-4dbe-a2f4-1d6db5e5a6d5 is withdrawn too (read 2026-09-11:
# 'DECIDED, not escalated: do NOT clamp') and names allocate's anonymity as
# the residual for the narrower MintCaller route. UNKNOWN is not permission:
# the honest outcome of an exhausted cascade is the UNKNOWN or DEAD verdict
# the axis table licenses, plus a DURABLY RECORDED BLOCKER - never a token
# from that door.
# THE ONE BUDGET EXEMPTION. A spent budget skips L5 like any other door, EXCEPT
# when this sweep has already measured the runner's own credential dead (see
# runner_credential_known_dead): then every rung the budget was spent on shared
# that dead credential, and L5 is the only door left that does not. It is still
# one bounded attempt - up to THREE requests, each under
# $COORD_REVIVE_PROBE_TIMEOUT: the session-tenant census GET
# (resolve_session_tenant), the mint POST and the control read - so the sweep's
# bound grows by at most three probe timeouts, and only in this state. BUDGET_TRIPPED is left as it is: if L5 fails too, the verdict is
# still BUDGET_EXCEEDED naming the other skipped doors. The env opt-out below
# still wins over the exemption: it is checked first, so an opted-out run never
# prints the exemption line.
# THE GATE WITNESS. The budget is evaluated ONCE here and that one answer both
# decides the gate and is printed, so the line can never disagree with what the
# gate did. It is printed on every run that reaches L5: a selftest (property 13)
# reads `spent=` to know whether the exemption was exercised at all, and a CI red
# carries both clocks, so a wall-clock step (elapsed= and mono= disagreeing) is
# readable from the log rather than guessed at.
if budget_left; then L5_BUDGET_SPENT=no; else L5_BUDGET_SPENT=yes; fi
echo "L5: gate -> budget elapsed=${BUDGET_ELAPSED_WALL}s mono=${BUDGET_ELAPSED_MONO} budget=${PROBE_TOTAL_BUDGET}s spent=$L5_BUDGET_SPENT" >&2
L5_EXEMPT_WHY=""
if [ -z "${COORD_REVIVE_NO_BOOTSTRAP:-}" ] && [ "$L5_BUDGET_SPENT" = yes ] \
  && L5_EXEMPT_WHY="$(runner_credential_known_dead)"; then
  echo "L5: bootstrap-credential -> sweep budget (${PROBE_TOTAL_BUDGET}s) spent, probing anyway: $L5_EXEMPT_WHY, so every rung the budget was spent on carried the same dead runner credential and this runner-independent door is the one left" >&2
fi
if [ -z "$L5_EXEMPT_WHY" ] && [ "$L5_BUDGET_SPENT" = yes ] \
  && record_budget_skip "L5" "bootstrap-credential"; then
  : # already recorded by budget_skip; L5 is not attempted on an exhausted budget
elif [ -n "${COORD_REVIVE_NO_BOOTSTRAP:-}" ]; then
  echo "L5: bootstrap-credential -> SKIPPED_BY_ENV (\$COORD_REVIVE_NO_BOOTSTRAP is set, so the runner-independent credential was not attempted. That is a CHOICE, not a fault, and it says nothing about whether it would have worked)" >&2
  FAILS+=("L5 bootstrap-credential: SKIPPED_BY_ENV (\$COORD_REVIVE_NO_BOOTSTRAP is set)")
else
  # THE COUNTER (plan Phase 4). Reaching L5 means the ordinary doors already
  # failed, so a counter that had to reach coord would be missing in exactly the
  # outage it exists to measure. This is the LOCAL breadcrumb the guard
  # component already ships — scripts/lib/guard-decision-log.sh, whose `tag`
  # field its own header calls "the field you grep and count", rotated at
  # SessionStart by scripts/session-id-stamp.sh. Sourcing is best-effort: a
  # missing library must never cost a recovery its door.
  l5_count() { :; }
  __resolve_fleet_script "lib/guard-decision-log.sh"; __gdl="$__RFS_PATH"
  # shellcheck source=/dev/null
  if [ -n "$__gdl" ] && . "$__gdl" 2>/dev/null && command -v guard_decide >/dev/null 2>&1; then
    l5_count() { guard_decide "$DOOR_SCRIPT_NAME" "$1" "$2"; }
  elif [ -n "$__gdl" ]; then
    # FOUND but unusable. The two-candidate loop this replaced would silently
    # try the other fixed path; one resolved path cannot, so SAY SO instead --
    # a counter that stops counting for a nameable reason is worth more than one
    # that fails over without telling anyone. Never fatal: the breadcrumb is
    # best-effort by construction and must not cost a recovery its door.
    echo "L5: guard-decision-log.sh at $__gdl did not define guard_decide (unreadable, truncated or not the library) - the L5 breadcrumb counter is DISABLED for this run. Local only; it changes no verdict below." >&2
  fi
  unset __gdl
  l5_count warn l5-reached

  # l5_fail <verdict> — log + record, one place, same contract as l4_fail.
  l5_fail() {
    echo "L5: bootstrap-credential -> $1" >&2
    FAILS+=("L5 bootstrap-credential: $1")
  }

  # --- device_id: env first, then the static local file -----------------------
  # $QONTINUI_MACHINE_ID then ~/.qontinui/machine.json "device_id", falling back
  # to the legacy "machine_id" spelling. This is the fleet's established
  # resolution order (/vet-plan, /vet-imp, /preflight, /manual-test-coord all
  # spell it), reused rather than reinvented.
  DEV_ID="${QONTINUI_MACHINE_ID:-}"
  MACHINE_FILE="$HOME_DIR/.qontinui/machine.json"
  MACHINE_READABLE=""
  # The SOURCE NAME, never the value — a device UUID is not a secret but it is
  # the only bar on the mint route, so it stays out of every printed line the
  # same way a key does.
  DEV_ID_SRC="\$QONTINUI_MACHINE_ID"
  [ -n "$DEV_ID" ] || DEV_ID_SRC="$MACHINE_FILE"
  if [ -z "$DEV_ID" ] && [ -n "$HOME_DIR" ] && [ -r "$MACHINE_FILE" ]; then
    MACHINE_READABLE=1
    if [ "$JSON_READER" = jq ]; then
      DEV_ID="$(jq -r '((.device_id // .machine_id) // "") | tostring' < "$MACHINE_FILE" 2>/dev/null | tr -d '[:space:]')"
    else
      DEV_ID="$("$JSON_READER" -c 'import json,sys
try: d=json.load(sys.stdin)
except Exception: print(); sys.exit(0)
v=d.get("device_id") or d.get("machine_id") or ""
print(v if isinstance(v,str) else "")' < "$MACHINE_FILE" 2>/dev/null | tr -d '[:space:]')"
    fi
    [ "$DEV_ID" = "null" ] && DEV_ID=""
  fi

  if [ -z "$DEV_ID" ]; then
    # Two different LOCAL faults with two different fixes. Collapsing them would
    # send a reader to repair a file that is not there, or to pair a machine
    # whose file exists and merely says nothing — the named-cause invariant.
    if [ -n "$MACHINE_READABLE" ]; then
      l5_fail "BOOTSTRAP_MACHINE_FILE_MALFORMED ($MACHINE_FILE is readable but carries neither a \"device_id\" nor the legacy \"machine_id\" (or is not JSON). LOCAL fault - nothing was sent, and it says nothing about coord)"
      l5_count unknown l5-no-device-id
    else
      l5_fail "BOOTSTRAP_NO_DEVICE_ID (\$QONTINUI_MACHINE_ID is unset AND $MACHINE_FILE is absent or unreadable. LOCAL fault - a statement of ABSENCE, not a coord verdict. Nothing was sent: an empty device_id would draw a 4xx this script would then blame on coord)"
      l5_count unknown l5-no-device-id
    fi
  else
    # --- mint: anonymous POST, no Authorization header of any kind ------------
    # The dedicated credential-only route, and the ONLY route this rung probes.
    # NOT /agents/allocate - see the block
    # comment above and SKILL.md's L5 section for why that one is hand-run.
    BOOT_URL="${COORD_URL}/agents/credential"
    # The session's tenant rides along when known (plan
    # 2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential P5a):
    # coord validates it against the device's bindings, and in `live` mode a
    # device bound to several tenants that names none is a 422 tenant_ambiguous
    # rather than a token for the legacy pointer's tenant. A coord predating P5a
    # ignores the field, so sending it is always safe.
    resolve_session_tenant
    BOOT_REQ="{\"device_id\":\"$DEV_ID\"}"
    BOOT_SENT=""
    [ -n "$SESSION_TENANT" ] && BOOT_REQ="{\"device_id\":\"$DEV_ID\",\"tenant_id\":\"$SESSION_TENANT\"}"
    [ -n "$SESSION_TENANT" ] && BOOT_SENT="$SESSION_TENANT"
    BOOT_BODY="$TMPD/bootbody"
    BOOT_ERR="$TMPD/booterr"
    : > "$BOOT_BODY"; : > "$BOOT_ERR"
    # device_id is a UUID from a local file, not key material, so a -d payload is
    # fine here; the TOKEN that comes back never goes near argv.
    BOOT_CODE=$(curl -sS -o "$(curl_path "$BOOT_BODY")" -w '%{http_code}' \
      --connect-timeout "$PROBE_CONNECT_TIMEOUT" -m "$PROBE_TIMEOUT" \
      -X POST "$BOOT_URL" -H "Content-Type: application/json" \
      -d "$BOOT_REQ" 2>"$BOOT_ERR")
    BOOT_CE=$?
    BOOT_CURLERR="$(one_line 200 < "$BOOT_ERR")"
    BOOT_RESP="$(cat "$BOOT_BODY" 2>/dev/null)"
    BOOT_MSG="$(printf '%s' "$BOOT_RESP" | read_eval_error | one_line 200)"

    if [ "$BOOT_CE" != "0" ] || [ -z "$BOOT_CODE" ] || [ "$BOOT_CODE" = "000" ]; then
      l5_fail "BOOTSTRAP_UNREACHABLE (the mint POST to $BOOT_URL never completed - connect refused, DNS, TLS or a timeout (${PROBE_CONNECT_TIMEOUT}s connect / ${PROBE_TIMEOUT}s total). This is the ONE L5 verdict that is about coord or this box's network)${BOOT_CURLERR:+ [curl: $BOOT_CURLERR]}"
      l5_count unknown l5-unreachable
    elif [ "$BOOT_CODE" = "404" ] || [ "$BOOT_CODE" = "405" ]; then
      # 405, not only 404. Measured against production coord 2026-09-02: an
      # unregistered POST anywhere under /agents/ answers 405 with an EMPTY body
      # - `POST /agents/definitely-not-a-route` returns the identical 405
      # (re-confirmed 2026-09-04) - so on this deployment "the route has not
      # landed" is spelled 405. Reading that as a refusal would be a confidently
      # wrong verdict about the DEVICE for a fact about the ROUTER, which is the
      # one thing this script exists not to do. This arm is NOT what
      # /agents/credential answers here any more - it answered 200 on
      # 2026-09-04 - so reaching it is a REGRESSION or a different deployment,
      # not the norm. (`GET /agents/credential` answered 403 tenant_not_resolved
      # on 2026-09-02 and 405 on 2026-09-04; either is a router artefact and not
      # a device verdict - but this rung only ever POSTs.)
      l5_fail "BOOTSTRAP_ROUTE_ABSENT (HTTP $BOOT_CODE from $BOOT_URL - the dedicated credential route is not answering on THIS coord; a 405 can mean exactly that here, since coord answers 405 for ANY unregistered POST under /agents/, verified 2026-09-02 and 2026-09-04). This is NOT the expected outcome: the same anonymous POST answered 200 with a device-subject agent JWT against production coord on 2026-09-04, so this arm now means a REGRESSION, a rollback, or a different deployment - report it as such rather than as a known-absent rung. It still does NOT license substituting POST /agents/allocate: three shipped documents forbid carrying a coord rung on that door, and whether it may ever be used this way is UNKNOWN: the gate that carried it, ece99898-30c6-4f8c-be8e-1de5f09abebc, reads withdrawn (re-verify with coord_gate_inspect) and so does its successor 3c9b18ca-3300-4dbe-a2f4-1d6db5e5a6d5; UNKNOWN is not permission. With this arm hit and no other door, the honest outcome is the verdict the axis table licenses PLUS a durably recorded blocker: write the gate or finding SPEC verbatim so a peer with a working transport can carry it"
      l5_count unknown l5-route-absent
    else
      case "$BOOT_CODE" in
        2??)
          # The token field. `token` is the spelling coord's sibling
          # AllocateResponse uses (agent_worktrees.rs), and MEASURED 2026-09-04
          # it is also what the dedicated route returns - alongside token_exp
          # and token_jti. The alternates stay as defensive reads rather than
          # asserted. Read on STDIN - no path crosses to a native binary.
          if [ "$JSON_READER" = jq ]; then
            BOOT_TOKEN="$(jq -r '((.token // .agent_jwt // .jwt // .access_token) // "") | tostring' < "$BOOT_BODY" 2>/dev/null | tr -d '[:space:]')"
          else
            BOOT_TOKEN="$("$JSON_READER" -c 'import json,sys
try: d=json.load(sys.stdin)
except Exception: print(); sys.exit(0)
for k in ("token","agent_jwt","jwt","access_token"):
    v=d.get(k)
    if isinstance(v,str) and v:
        print(v); sys.exit(0)
print()' < "$BOOT_BODY" 2>/dev/null | tr -d '[:space:]')"
          fi
          [ "$BOOT_TOKEN" = "null" ] && BOOT_TOKEN=""
          BOOT_TENANT_OK=""; BOOT_CLAIM=""
          if ! jwt_shaped "$BOOT_TOKEN"; then
            l5_fail "BOOTSTRAP_NO_TOKEN_IN_RESPONSE (HTTP $BOOT_CODE from $BOOT_URL but the body carried no JWT-shaped token - a JWT is 3 dot-separated base64url parts. The route's response shape changed, or something else answers on this host. NOT sent onward: an unshaped bearer would draw a 401 this script would then report against coord)"
            l5_count unknown l5-token-unverified
          else
            # --- THE TOKEN'S OWN TENANT, before anything is named -------------
            # A coord predating P5a ignores tenant_id and mints for the legacy
            # pointer's tenant. The token's tenant_id claim says which tenant it
            # is; when a tenant was asked for, it must name that one (absent is
            # UNVERIFIED, never assumed).
            BOOT_CLAIM="$(jwt_tenant_claim "$BOOT_TOKEN" | tr -d '\r\n')"
            BOOT_TENANT_OK=1
            if [ -n "$SESSION_TENANT" ]; then
              if [ -z "$BOOT_CLAIM" ]; then
                BOOT_TENANT_OK=""
                l5_fail "BOOTSTRAP_UNVERIFIED_TENANT (HTTP $BOOT_CODE from $BOOT_URL minted a token for $(describe_session_tenant), but the token carries no readable tenant_id claim, so which tenant it acts in is UNKNOWN. NOT used)"
                l5_count unknown l5-token-unverified
              elif [ "$(printf '%s' "$BOOT_CLAIM" | tr 'A-F' 'a-f')" != "$(printf '%s' "$SESSION_TENANT" | tr 'A-F' 'a-f')" ]; then
                BOOT_TENANT_OK=""
                l5_fail "BOOTSTRAP_WRONG_TENANT (asked $BOOT_URL for $(describe_session_tenant) and the minted token claims tenant $BOOT_CLAIM - this coord predates the tenant_id field (plan 2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential P5a) and minted for the device's legacy pointer. NOT used: it would act in the wrong tenant)"
                l5_count unknown l5-wrong-tenant
              fi
            fi
          fi
          if [ -n "${BOOT_TENANT_OK:-}" ] && jwt_shaped "$BOOT_TOKEN"; then
            # --- VERIFY BEFORE DECLARING LIVE ---------------------------------
            # A minted token that does not authenticate is a FALSE GREEN, and a
            # false green is what cost the 2026-08-28 closeout its output. The
            # control read is cheap, read-only, and proves the exact property
            # this rung asserts: GET /coord/agent-findings answers 200 to a good
            # bearer and 401 to none (coord routes.rs, agent_findings_authed,
            # behind require_jwt). Header staged OFF argv, same rule as
            # probe_door - the process list is world-readable on this box.
            CTRL_HDR="$TMPD/boothdr"
            CTRL_BODY="$TMPD/ctrlbody"
            CTRL_ERR="$TMPD/ctrlerr"
            { printf 'Authorization: Bearer %s\n' "$BOOT_TOKEN" > "$CTRL_HDR"; } 2>/dev/null
            if [ ! -s "$CTRL_HDR" ]; then
              l5_fail "AUTH_HEADER_STAGING_FAILED (could not write the bearer header under $TMPD - LOCAL fault, says nothing about coord or about the token, which WAS minted). Re-run; if it repeats, check \$TMPDIR"
              l5_count unknown l5-token-unverified
            else
              : > "$CTRL_BODY"; : > "$CTRL_ERR"
              CTRL_URL="${COORD_URL}/coord/agent-findings?limit=1"
              CTRL_CODE=$(curl -sS -o "$(curl_path "$CTRL_BODY")" -w '%{http_code}' \
                --connect-timeout "$PROBE_CONNECT_TIMEOUT" -m "$PROBE_TIMEOUT" \
                -H 'x-qontinui-transport: bootstrap_credential' -H 'x-qontinui-reporter: coord-revive' \
                -H 'x-qontinui-reporter-step: probe' \
                -H "@$(curl_path "$CTRL_HDR")" "$CTRL_URL" 2>"$CTRL_ERR")
              CTRL_CE=$?
              CTRL_CURLERR="$(one_line 200 < "$CTRL_ERR")"
              rm -f "$CTRL_HDR"
              if [ "$CTRL_CE" = "0" ] && [ "$CTRL_CODE" = "200" ]; then
                echo "L5: bootstrap-credential -> LIVE (minted at $BOOT_URL with $(describe_session_tenant), verified by $CTRL_URL -> 200)" >&2
                l5_count allow l5-live
                tenant_lines "$BOOT_TOKEN" "token tenant_id claim ${BOOT_CLAIM:-<absent - UNKNOWN>}; $(describe_sent_tenant "$BOOT_SENT")"
                LIVE_FILE="bootstrap-credential (device_id from $DEV_ID_SRC)"
                LIVE_URL="$BOOT_URL"
                live_exit "https-bootstrap-agent-jwt" "$PARTIAL_BOOTSTRAP"
              else
                l5_fail "BOOTSTRAP_TOKEN_UNVERIFIED (the mint SUCCEEDED - HTTP $BOOT_CODE from $BOOT_URL returned a JWT-shaped token - and the control read $CTRL_URL answered HTTP ${CTRL_CODE:-<none>} instead of 200. A mint is not an authentication: report BOTH facts, and do NOT call this door LIVE)${CTRL_CURLERR:+ [curl: $CTRL_CURLERR]}"
                l5_count unknown l5-token-unverified
                # A bearer the control read refused is a REFUSED rung: any
                # later LIVE door's DECLARE: line names it as attempted.
                note_refused_rung bootstrap_credential
              fi
            fi
          fi ;;
        422)
          # P5a's typed refusal, split out of the generic device-rejected arm
          # because its heal is different: nothing is wrong with the device_id.
          case "$BOOT_RESP" in
            *tenant_ambiguous*)
              l5_fail "BOOTSTRAP_TENANT_AMBIGUOUS (HTTP 422 tenant_ambiguous from $BOOT_URL - this device is bound to more than one tenant, and coord will not mint for a guessed one. $(describe_session_tenant). Remedy: set \$QONTINUI_TENANT_ID to the tenant this session acts for (or run inside a runner terminal whose session census names it) and re-run; the device_id is fine)${BOOT_MSG:+ coord said: \"$BOOT_MSG\"}"
              l5_count unknown l5-tenant-ambiguous ;;
            *)
              l5_fail "BOOTSTRAP_DEVICE_REJECTED (HTTP 422 from $BOOT_URL - the route answered and refused this request ($(describe_session_tenant)) for a reason other than tenant ambiguity; read coord's message and check the id resolved from $DEV_ID_SRC)${BOOT_MSG:+ coord said: \"$BOOT_MSG\"}${BOOT_CURLERR:+ [curl: $BOOT_CURLERR]}"
              l5_count unknown l5-device-rejected ;;
          esac ;;
        400)
          case "$BOOT_RESP" in
            *tenant_not_bound*)
              # P5a validates a sent tenant_id against the device's bindings.
              l5_fail "BOOTSTRAP_TENANT_NOT_BOUND (HTTP 400 tenant_not_bound from $BOOT_URL - this device is not bound to the tenant sent: $(describe_session_tenant). A STALE \$QONTINUI_TENANT_ID (left over from another session or tenant) is the likely cause; unset it or set the tenant this device is paired for. The device_id itself is fine)${BOOT_MSG:+ coord said: \"$BOOT_MSG\"}"
              l5_count unknown l5-tenant-not-bound ;;
            *)
              l5_fail "BOOTSTRAP_DEVICE_REJECTED (HTTP 400 from $BOOT_URL - the route answered and refused this device_id. Check that the id resolved from $DEV_ID_SRC is the one coord knows)${BOOT_MSG:+ coord said: \"$BOOT_MSG\"}${BOOT_CURLERR:+ [curl: $BOOT_CURLERR]}"
              l5_count unknown l5-device-rejected ;;
          esac ;;
        *)
          # Every other status is the route REFUSING THIS DEVICE - an unknown or
          # unregistered device_id, a malformed UUID, or (on the hand-run
          # allocate fallback) a 409 about a repo. A verdict about the device,
          # not about coord's health, which is why it is not UNREACHABLE.
          l5_fail "BOOTSTRAP_DEVICE_REJECTED (HTTP $BOOT_CODE from $BOOT_URL - the route answered and refused this device_id. Check that the id resolved from $DEV_ID_SRC is the one coord knows)${BOOT_MSG:+ coord said: \"$BOOT_MSG\"}${BOOT_CURLERR:+ [curl: $BOOT_CURLERR]}"
          l5_count unknown l5-device-rejected ;;
      esac
    fi
  fi
fi

# ----- L6: the WEB host -- api.qontinui.io, a different program on a different host
CR_RUNG=L6
# Every rung above probes ONE remote host. The web backend (qontinui-web,
# ${WEB_URL}/api/v1/...) is a different program: plan-library and memory live
# there, and its routes resolve the caller through get_audit_actor_user
# (qontinui-web backend/app/api/deps.py), which answers `401 Device token
# missing user_id claim.` to any bearer without a user_id -- an agent JWT minted
# by /agents/credential or /agents/allocate has none; the pairing-minted
# ~/.qontinui/coord-device-jwt has one. Measured 2026-09-06 from this box:
# anonymous GET /api/v1/plan-library -> 401 (SERVED, refused); with the device
# JWT -> 200; POST /api/v1/memory/query -> 401 anonymous, 422 with the JWT (the
# door is OPEN - 422 is the schema, proof the handler ran); GET on that same
# path -> 405, a METHOD verdict that reads exactly like a credential one. So
# this rung emits TYPED faults on the credential axis and never a host-level
# verdict for a credential fact (plan Design decision 4):
#   WEB_HOST_UNREACHABLE      -- the ONE verdict about the host: connect/DNS/TLS/timeout
#   WEB_HOST_NO_USER_JWT      -- no user_id-bearing credential resolved, or the host
#                                refused the one sent for LACKING the claim. The host
#                                is UP (it answered); the CREDENTIAL axis is what failed
#   WEB_HOST_JWT_UNAUTHORIZED -- the host refused the bearer for another reason (a 401
#                                without the user_id text: expired is the normal one)
#   WEB_HOST_HTTP_<code>      -- served, answered something else (a 403, a 5xx)
# and LIVE (PARTIAL) when the credentialed read answers 200.
#
# The credential comes from the same two STATIC sources as L4 sources 1 and 2,
# in that order ($COORD_DEVICE_JWT, then ~/.qontinui/coord-device-jwt). Neither
# mint is spent here: on the builds measured the runner mint is the OPERATOR's
# Cognito token (PARTIAL_RUNNER_MINT), and the bootstrap credential carries no
# user_id by construction. Each source is SHAPE-tested and sent, and the host's
# 401 is the freshness gate -- exactly the mechanism L4 uses, and for the reason
# the file header gives: no local `exp` decode, because the server's answer is
# the only one that counts. The bearer is staged OFF argv, same rule as every
# other rung. Plan Phase 3; the plan's "gated on exp validity" wording was
# corrected to this at implementation.
PARTIAL_WEB_HOST="PARTIAL: this door is the WEB host (api.qontinui.io - the qontinui-web backend), NOT coord. It carries /api/v1/plan-library and /api/v1/memory; it does NOT carry coord MCP tools, /coord/agent-* routes, gates, claims or work units, so it cannot re-issue a lost COORD write. What it proves: the host axis is live and the credential carries a user_id claim.
PARTIAL: every coord.qontinui.io row in the AXES table below reads as recorded - a LIVE here does not revise them. A lost coord write stays presumed LOST until verified by read over a coord door or the session's native coord_* tools."
if budget_skip "L6" "web-host@$WEB_URL"; then
  : # recorded by budget_skip; the axis table prints this rung as SKIPPED
elif [ -n "${COORD_REVIVE_NO_WEB_HOST:-}" ]; then
  echo "L6: web-host@$WEB_URL -> SKIPPED_BY_ENV (\$COORD_REVIVE_NO_WEB_HOST is set, so the web host was not asked. A CHOICE, not a fault - and an UNPROBED axis, so no DEAD can be printed below)" >&2
  FAILS+=("L6 web-host@$WEB_URL: SKIPPED_BY_ENV (\$COORD_REVIVE_NO_WEB_HOST is set)")
else
  l6_fail() {
    echo "L6: web-host@$WEB_URL -> $1" >&2
    FAILS+=("L6 web-host@$WEB_URL: $1")
  }
  WEB_PROBE_URL="${WEB_URL}/api/v1/plan-library?kind=plan&limit=1"
  WEB_BODY="$TMPD/webbody"; WEB_ERR="$TMPD/weberr"; WEB_HDR="$TMPD/webhdr"
  # --- 1. the HOST, anonymously: is a program answering at all? ---------------
  # Registered for the DISTINCT count, as probe_door does for every other rung:
  # without it the terminal line would count L6's probes in $DOORS_PROBED and
  # not its door in $DISTINCT_DOORS -- the two-populations mismatch the
  # probe_door comment records.
  seen_endpoint "$WEB_PROBE_URL" "" "" || :
  : > "$WEB_BODY"; : > "$WEB_ERR"
  DOORS_PROBED=$((DOORS_PROBED + 1))
  WEB_ANON_CODE=$(curl -sS -o "$(curl_path "$WEB_BODY")" -w '%{http_code}' \
    --connect-timeout "$PROBE_CONNECT_TIMEOUT" -m "$PROBE_TIMEOUT" "$WEB_PROBE_URL" 2>"$WEB_ERR")
  WEB_CE=$?
  WEB_CURLERR="$(one_line 200 < "$WEB_ERR")"
  if [ "$WEB_CE" != "0" ] || [ -z "$WEB_ANON_CODE" ] || [ "$WEB_ANON_CODE" = "000" ]; then
    l6_fail "WEB_HOST_UNREACHABLE (the anonymous GET $WEB_PROBE_URL never completed - connect refused, DNS, TLS or a timeout (${PROBE_CONNECT_TIMEOUT}s connect / ${PROBE_TIMEOUT}s total). This is the ONE L6 verdict about the host itself; nothing was learned about any credential)${WEB_CURLERR:+ [curl: $WEB_CURLERR]}"
  else
    # The host ANSWERED. 401 is the served-and-refused shape and the expected
    # anonymous answer; anything else is still an answer. The credential axis
    # is probed separately below, so the host fact is never folded into it.
    echo "L6: web-host@$WEB_URL -> host ANSWERED (anonymous GET -> HTTP $WEB_ANON_CODE; 401 is the served-and-refused shape). Now the credential axis" >&2
    # --- 2. the CREDENTIAL: a user_id-bearing device JWT, static sources only --
    WEBJWT=""; WEBJWT_SRC=""
    if [ -n "${COORD_DEVICE_JWT:-}" ] && jwt_shaped "$(printf '%s' "$COORD_DEVICE_JWT" | tr -d '[:space:]')"; then
      WEBJWT="$(printf '%s' "$COORD_DEVICE_JWT" | tr -d '[:space:]')"; WEBJWT_SRC='$COORD_DEVICE_JWT'
    elif [ -n "$HOME_DIR" ] && [ -r "$STATIC_JWT_FILE" ] && jwt_shaped "$(tr -d '[:space:]' < "$STATIC_JWT_FILE" 2>/dev/null)"; then
      WEBJWT="$(tr -d '[:space:]' < "$STATIC_JWT_FILE")"; WEBJWT_SRC="$STATIC_JWT_FILE"
    fi
    if [ -z "$WEBJWT" ]; then
      WEB_HOME_NOTE=""; [ -z "$HOME_DIR" ] && WEB_HOME_NOTE=" (HOME_UNRESOLVED: neither \$HOME nor \$USERPROFILE is set, so source 2 had no path to read - the same LOCAL fault L4 names)"
      l6_fail "WEB_HOST_NO_USER_JWT (the host is UP - anonymous GET answered HTTP $WEB_ANON_CODE - and NO user_id-bearing credential resolved: \$COORD_DEVICE_JWT and ~/.qontinui/coord-device-jwt are both unset, unreadable or not JWT-shaped$WEB_HOME_NOTE. A CREDENTIAL fact about this box, never a host verdict; the runner-minted and bootstrap tokens are not spent here because neither carries a user_id claim. Pair this device (a fresh ~/.qontinui/coord-device-jwt) to open this axis)"
    else
      { printf 'Authorization: Bearer %s\n' "$WEBJWT" > "$WEB_HDR"; } 2>/dev/null
      if [ ! -s "$WEB_HDR" ]; then
        l6_fail "AUTH_HEADER_STAGING_FAILED (could not write the bearer header under $TMPD - LOCAL fault, says nothing about the host or the credential)"
      else
        : > "$WEB_BODY"; : > "$WEB_ERR"
        DOORS_PROBED=$((DOORS_PROBED + 1))
        WEB_CODE=$(curl -sS -o "$(curl_path "$WEB_BODY")" -w '%{http_code}' \
          --connect-timeout "$PROBE_CONNECT_TIMEOUT" -m "$PROBE_TIMEOUT" \
          -H "@$(curl_path "$WEB_HDR")" "$WEB_PROBE_URL" 2>"$WEB_ERR")
        WEB_CE=$?
        WEB_CURLERR="$(one_line 200 < "$WEB_ERR")"
        WEB_MSG="$(one_line 160 < "$WEB_BODY")"
        rm -f "$WEB_HDR"
        if [ "$WEB_CE" != "0" ] || [ -z "$WEB_CODE" ] || [ "$WEB_CODE" = "000" ]; then
          l6_fail "WEB_HOST_UNREACHABLE (the host answered the anonymous probe, then the credentialed GET $WEB_PROBE_URL did not complete${WEB_CURLERR:+ [curl: $WEB_CURLERR]} - transient; re-run)"
        else
          case "$WEB_CODE" in
            200)
              echo "L6: web-host@$WEB_URL -> LIVE (GET $WEB_PROBE_URL -> 200 with the device JWT from $WEBJWT_SRC)" >&2
              LIVE_FILE="web-host (device JWT from $WEBJWT_SRC)"
              LIVE_URL="$WEB_PROBE_URL"
              tenant_lines "$WEBJWT" "a STATIC source is sent no tenant; the web host answers for whichever tenant its claim names" claim-only
              live_exit "https-web-device-jwt" "$PARTIAL_WEB_HOST" ;;
            401)
              case "$WEB_MSG" in
                *user_id*) l6_fail "WEB_HOST_NO_USER_JWT (the host is UP and refused the bearer from $WEBJWT_SRC for LACKING a user_id claim: \"$WEB_MSG\". A CREDENTIAL fact - this token is not a pairing-minted device JWT. Never a host verdict)" ;;
                *) l6_fail "WEB_HOST_JWT_UNAUTHORIZED (the host is UP and refused the bearer from $WEBJWT_SRC - HTTP 401${WEB_MSG:+: \"$WEB_MSG\"}. Expired is the normal cause: device JWTs live ~4h, and this is the same shape-test-then-401 freshness gate L4 applies. A CREDENTIAL fact, never a host verdict)" ;;
              esac ;;
            *)
              l6_fail "WEB_HOST_HTTP_${WEB_CODE} (the host is UP and answered HTTP $WEB_CODE to the credentialed GET $WEB_PROBE_URL${WEB_MSG:+: \"$WEB_MSG\"} - served, and neither LIVE nor a credential refusal. Read the code: a 403 is an authorization fact, a 5xx is the host's)" ;;
          esac
        fi
      fi
    fi
  fi
fi

# Every rung has returned: nothing is in flight from here to the verdict.
CR_RUNG=""

# ----- Honest failure: name the exhausted cascade ------------------------------
# BUDGET_EXCEEDED IS NOT DEAD, and the distinction is the whole reason it exists.
# DEAD asserts that every door was probed and none answered; a run that ran out
# of wall clock probed SOME doors and skipped the rest, so calling it DEAD would
# be a confident verdict about doors this process never touched - the same
# false-DEAD class every other guard in this file is written against, reached by
# a stopwatch instead of a bug. The exhausted list still prints underneath either
# way: the skipped doors are IN it, named SKIPPED_*, so nothing is hidden.
# THE TABLE FIRST, then the breadcrumb, then the verdict read off the table.
axes_block
# The runner's own spawn-time reason belongs IN the verdict block, not only in
# the stderr log above it: an agent that pastes this verdict as its
# blocked-evidence would otherwise drop the one line that names WHY there was no
# door to find. Context only - it never changed the verdict, and it is a fact
# about spawn time, not about now (see the reader near L1).
if [ "$FLOOR_CLAIM" = "1" ]; then
  # One pasteable block: the breadcrumb without its prose (the AXES table above
  # and the FLOOR-CLAIM door table below already name every rung and verdict).
  [ -n "$CRUMB" ] && echo "BREADCRUMB ($CRUMB_QUAL): $CRUMB$CRUMB_NOTE"
elif [ -n "$CRUMB" ]; then
  echo "BREADCRUMB ($CRUMB_QUAL): the runner recorded a DEGRADED coord-mcp provision for this workdir: $CRUMB$CRUMB_NOTE"
  echo "  (spawn-time evidence from $CRUMB_FILE. The AGE above is part of the evidence - quote it whenever you paste this block, because an unaged breadcrumb travels furthest and reads as present tense. Whether anything re-evaluated it after provisioning is a property of the runner build, so it can be stale, and it never describes coord's state now. A 'NOT written' reason means THAT pass wrote no .mcp.json; a stale one from an earlier pass can still be sitting there.)"
else
  echo "BREADCRUMB: none in this cwd ($CRUMB_FILE: absent, unreadable or empty). That is UNKNOWN, not evidence of a healthy provision - the runner writes nothing on the healthy path AND nothing at all for a workdir it never provisioned. It also stays SILENT on purpose when it declines to overwrite a workdir that already DECLARES a coord-mcp (a foreign agent-JWT config, or a secondary runner leaving alone a primary shared-root config that declares one) - and declaring is only a /mcpServers/coord-mcp key test, never proof the door answers. So an absent breadcrumb beside an .mcp.json that L1 could not revive is a DIAGNOSED shape, not an unexplained one: a dead declared entry is precisely what buys that silence. This reader looks only in the cwd; the runner writes into the workdir IT provisioned, which on a linked worktree may be the primary checkout."
fi
# DEAD IS STRUCTURALLY UNPRINTABLE WHILE AN AXIS IS UNPROBED. An axis this run
# did not ask - the sweep budget, an env opt-out - leaves that capability
# UNMEASURED, and a DEAD printed over it would be the exact generalisation the
# table exists to stop. The native-tools row is the one standing exclusion
# (SCOPE below) and does not by itself withhold DEAD; every other unprobed row
# does. The `axes:` roster line under the failure list is what a reader (and
# check #58) reads the verdict against.
CR_PHASE=verdict_pending   # stderr-only from here: see cr_interrupted
if [ -n "$BUDGET_TRIPPED" ]; then
  echo "VERDICT: BUDGET_EXCEEDED - the ${PROBE_TOTAL_BUDGET}s sweep budget ran out after $DOORS_PROBED probe(s) across $DISTINCT_DOORS distinct door(s), with $DOORS_SKIPPED door(s) SKIPPED UNPROBED. This is UNKNOWN, NOT dead: no door answered among the ones reached, and the ones below marked SKIPPED_BUDGET_EXCEEDED were never asked (the AXES table above names them; axes: unprobed= carries them). Raise \$COORD_REVIVE_TOTAL_BUDGET (default 60) to finish the sweep, or read the skipped list and probe one by hand:"
  cr_phase verdict; floor_claim_block BUDGET
elif [ "$AXES_UNPROBED" != "native-coord-mcp-tools" ]; then
  echo "VERDICT: UNKNOWN - no door answered among the axes this run asked, and at least one axis was NOT asked: unprobed=$AXES_UNPROBED. Not DEAD: a verdict is only as wide as the axes it was computed from, and this one was computed over fewer than all of them. Probe the unprobed axis (drop the opt-out, or probe it by hand) before writing 'coord is unreachable' anywhere. What WAS asked - $DOORS_PROBED probe(s) across $DISTINCT_DOORS distinct door(s):"
  cr_phase verdict
  # An unprobed axis is not a floor: the claim reads UNKNOWN with the axis named.
  floor_claim_block UNPROBED
else
  echo "VERDICT: DEAD - no OUT-OF-BAND door on ANY probed axis, $DOORS_PROBED probe(s) across $DISTINCT_DOORS distinct door(s): L1 (own $OWN), L2 (sibling sweep under $ROOT), L3 (acting-bearer), L4 (\$COORD_DEVICE_JWT, ~/.qontinui/coord-device-jwt, the in-process nonce mint, then the UI-Bridge mint), L5 (the runner-independent bootstrap credential), L6 (the web host $WEB_URL). Every row in the AXES table above is PROBED; the one axis not asked is your native coord_* tools (SCOPE below):"
  cr_phase verdict
  # The stamped claim, and the ONE verdict about the floor: FLOOR only when
  # the box was not under its own load, else UNKNOWN with the reason and exit 5.
  floor_claim_block DEAD
fi
if [ "$FLOOR_CLAIM" = "1" ]; then
  # The per-door parentheticals, the SCOPE prose and the recovery advice are
  # the default run's; the roster line rides under this terminal line too
  # (check #58), so the pasted block is exactly as wide as its axes, and the
  # one SCOPE sentence the DEAD line points at travels with the block.
  echo "axes: hosts=127.0.0.1,coord.qontinui.io,api.qontinui.io prefixes=/coord-mcp,/mcp,/agents/credential,/coord/agent-,/api/v1 credentials=proxy-nonce,acting-bearer,device-jwt,bootstrap-agent-jwt,user-device-jwt unprobed=$AXES_UNPROBED"
  echo "SCOPE: the verdict above is exactly as wide as the AXES table (unprobed=$AXES_UNPROBED); the one standing exclusion is your native coord_* MCP tools, a separate transport this script cannot probe - issue one cheap native coord read before applying the lost-write doctrine."
  wedge_block
  approval_verdict_block
  exit "$FLOOR_EXIT"
fi
for f in "${FAILS[@]}"; do
  echo "  - $f"
done
# SCOPE is not a footnote. L4 closed the missing-DOOR route to a false DEAD; this
# closes the remaining INFERENCE route to one. Every rung above probes a loopback
# proxy or an HTTPS bearer — none touches the session's own coord_* MCP tools,
# which are a different transport. On a stdio-configured session the entire
# .mcp.json proxy family can be dead while the native tools answer normally,
# because they never went through it. Observed 2026-08-08: VERDICT DEAD and a
# successful coord_gate_inspect in the same minute. Without this line the verdict
# reads as "coord is down", which is exactly what the lost-write doctrine keys
# off — so an agent would presume landed writes lost.
wedge_block
approval_verdict_block
echo "axes: hosts=127.0.0.1,coord.qontinui.io,api.qontinui.io prefixes=/coord-mcp,/mcp,/agents/credential,/coord/agent-,/api/v1 credentials=proxy-nonce,acting-bearer,device-jwt,bootstrap-agent-jwt,user-device-jwt unprobed=$AXES_UNPROBED"
echo "SCOPE: the verdict above is exactly as wide as the AXES table - hosts 127.0.0.1, coord.qontinui.io and api.qontinui.io, the rows marked PROBED, and nothing else (unprobed=$AXES_UNPROBED). The one standing exclusion is your native coord_* MCP tools - a separate transport this script cannot probe, which can be fully LIVE while every door here is dead (observed 2026-08-08: DEAD alongside a successful coord_gate_inspect in the same minute)."
echo "So BEFORE applying the lost-write doctrine, issue one cheap native coord read (coord_gate_inspect on any known gate_id). If it answers, coord is REACHABLE: re-issue over the native tools and verify by read - do not presume the write lost on this verdict alone."
# THE RE-PROVISION ADVICE IS WEDGE-GATED. The ordinary Next line points at the
# provisioning route to explain why re-running it by hand is pointless - but on a
# wedged port the reader's takeaway from a mixed set is "the key is stale, mint a
# new one", and naming the route at all is what they act on. During a wedge a
# re-provision evicts a live peer's binding to fix a key that was never broken,
# so the route is not mentioned on this path at all.
if [ -n "$WEDGED_ENDPOINTS" ]; then
  echo "Next: the RUNNER_WEDGED verdict above governs. Do NOT re-provision, rotate a key, or restart the runner; probe /livez on the wedged endpoint, treat in-flight coord writes as LOST and verify by read, and re-run this cascade in a few minutes - observed wedges have cleared on their own. ('coord doctor' is still safe to run: it is a read-only self-check.)"
elif [ -n "$RUNNER_CREDENTIAL_POSTURE" ]; then
  # READ BEFORE the ordinary advice, and the re-provision route is not named at
  # all on this path - the same suppression a wedge gets, for a related reason.
  # The ordinary line points at /coord-mcp/provision-session to explain why
  # re-running it by hand is pointless; a reader who has just been told their
  # 401 was a credential fault acts on the route rather than on the explanation,
  # and here a re-provision mints a perfectly good new nonce for a credential
  # that is still dead - while evicting whatever holds this workdir's slot.
  echo "Next: the nonce is fine; the runner's credential is $RUNNER_CREDENTIAL_POSTURE; the L4/L5 doors will work and a re-provision will NOT."
  echo "  A door above answered RUNNER_CREDENTIAL_$(printf '%s' "$RUNNER_CREDENTIAL_POSTURE" | tr '[:lower:]' '[:upper:]'): the runner refused the call ITSELF rather than forwarding it, because its own coord device JWT is $RUNNER_CREDENTIAL_POSTURE. That is a statement about THE RUNNER, not about your key and not about coord - coord may be perfectly healthy behind it. Re-issue over the L4 or L5 rung above (\$COORD_DEVICE_JWT, ~/.qontinui/coord-device-jwt, the runner mint, or the bootstrap credential): those carry their OWN credentials and never traverse this forwarder."
  echo "  Do NOT rotate the proxy key, do NOT re-provision, and do NOT start a new session hoping for a fresh nonce - every session on this box shares the one runner that is refusing, so all three cost work and change nothing. Do NOT restart or kill the runner either (served policy production-and-cost runner-lifecycle): the credential heals through the runner's own refresh rungs or a re-pair, not through a restart. Treat any coord write already in flight through this forwarder as LOST and verify it by read. ('coord doctor' is safe: it is a read-only self-check.)"
else
  echo "Next: run 'coord doctor' (runner self-check) to name the failing credential-chain link. L4 source 3 ALREADY attempted /coord-mcp/provision-session for this cwd (bounded: only after L1+L2 proved this workdir's key dead, so there was no live slot here to evict) - re-running it by hand will not find a door this did not, and calling it for ANOTHER workdir would evict that workdir's live key."
fi
# 1 for DEAD/FLOOR, BUDGET_EXCEEDED and UNKNOWN-unprobed (unchanged); 5 when the
# FLOOR-CLAIM line above reads UNKNOWN because the sample was taken under this
# box's own load.
exit "$FLOOR_EXIT"
