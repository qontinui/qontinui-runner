#!/usr/bin/env python3
"""coord-mcp-shim - a stdio MCP server that forwards to the runner's loopback
/coord-mcp door, RE-READING ITS CREDENTIAL ON EVERY REQUEST, and FALLING
THROUGH to the live device-authed door when the loopback hop provably did not
reach coord.

Plan `2026-09-05-coord-mcp-transport-death-must-fall-through-not-be-reported`.
Phase 1 shipped rung 1 (the per-call re-read). Phase 2 adds rung 2: a rung-1
failure is CLASSIFIED (Design decision 2, four clauses in order - `code`, then
`layer`, then a no-body failure (the hop did not complete), then a 200 that is not a
JSON-RPC response) and, when the class proves coord never saw the call, the
SAME frame is re-issued over `POST $COORD_HTTP_URL/mcp` with a device JWT. The
session's tool call then simply SUCCEEDS; no verdict about coord's reachability
is ever formed by the caller, which is the dossier's exit criterion.

THE TWO RUNGS, and why the order is not negotiable
--------------------------------------------------
    rung 1  the runner's loopback `/coord-mcp` door, the nonce re-read per call
            (coord-revive.sh's L1 - the session's OWN config)
    rung 2  `POST ${COORD_HTTP_URL}/mcp`, a device JWT from `$COORD_DEVICE_JWT`
            then `~/.qontinui/coord-device-jwt` (coord-revive.sh's L4 sources
            1 and 2, in that order)

That is an in-order SUBSEQUENCE of `coord-revive.sh`'s cascade, and CI check
#59 (`scripts/lint-coord-mcp-shim-cascade-parity.py`) pins it there: the
shim is a fourth copy of the fleet's door knowledge, and copies drift.

WHY THIS EXISTS
---------------
The runner writes `.mcp.json` with `{"type":"http", "headers":{...}}`. The
Claude Code MCP client SNAPSHOTS those headers at launch and never re-reads the
file, so when the nonce behind them is rotated - or the one-slot workdir binding
is evicted by a peer - every coord tool in that session dies for the rest of its
life, and reconnecting the server cannot pick up a fresh key. The live 401 body
says exactly this.

A `type: "stdio"` child has no snapshotted header. It re-reads its credential
per call by construction, so nonce rotation and one-slot eviction become
survivable with no change to who is trusted and no new principal.

WHAT IT IS NOT
--------------
* It does NOT mint. It never calls `POST /coord-mcp/provision-session` - that
  route re-provisions the ONE-SLOT workdir key and EVICTS the live peer's
  binding (`coord-revive.sh`; plan Design decision 4.1). `refuse_forbidden_url`
  below enforces that mechanically, and `test-coord-mcp-shim.py` asserts it.
  Rung 2 mints nothing either: no runner mint (coord-revive.sh's L4 sources
  3-4 are out of scope), no `/agents/allocate` JWT, no L5 bootstrap token. It
  READS two static sources the session's own user already owns, and that is
  all.
* It takes NO credential on argv. Only a path to a runner-owned file
  (`--credential <abs path>`). A value that is not a readable path is refused
  rather than sent, so a nonce can never land in a process listing.
* It writes NOTHING to the workdir - the shim is a pipe, not a spooler. Its
  ONE write is telemetry: every rung-2 re-issue appends one JSON line to
  `~/.qontinui/logs/coord-mcp-shim.log` (a directory the runner already owns,
  outside every repo; `QONTINUI_COORD_SHIM_LOG` overrides the path), naming the
  credential SOURCE and a length, never a nonce or a token. A serving shim whose
  registry rung is off adds one `registry_rung_off` line there per process,
  naming why and carrying no id (`_note_registry_rung_off`), and one
  `registry_rung_recovered` line if a later read finds a valid row. Every failure is
  reported in-band as a JSON-RPC error and on stderr; nothing is spooled.
* It widens no trust. Rung 1 presents the same nonce the runner already issued
  for this session, merely re-read, and only to the loopback host - loopback is
  not a trust boundary (`security-and-autonomy` credential hygiene; memory
  `loopback-is-not-a-trust-boundary-on-fleet-boxes`). Rung 2 presents a device
  JWT only to `${COORD_HTTP_URL}`'s host over https (an `http` door is accepted
  for a LOOPBACK stub only - the test seam). No principal is promoted, and the
  loopback nonce and the `X-Coord-Mcp-Principal` marker NEVER travel on rung 2.
* It does NOT blind-retry a write. A `coord-upstream` failure means coord
  answered and rejected - re-issuing a write there could double it, so only a
  read-only call is re-issued and a write is returned with the upstream body
  untouched (`is_read_only_request`; unknown = write = not retried).

WHAT EACH RUNG SENDS
--------------------
    rung 1  Content-Type, Accept, the credential file's allowlisted headers
            (`X-Coord-Mcp-Proxy-Key`, `Authorization`, `X-Coord-Mcp-Principal`)
            and, when `caller_session_id()` finds a UUID (first the LIVE
            `sessionId` in Claude Code's registry row for an ancestor of this
            process, which follows an in-process `/resume` and `/clear`; then
            `$QONTINUI_AGENT_SESSION_ID` / `$CLAUDE_CODE_SESSION_ID` /
            `$QONTINUI_PINNED_SESSION_ID`, first VALID one, from the env this
            process STARTED with),
            `X-Coord-Caller-Session` - which lets the runner proxy settle an
            `ambiguous_workdir` caller to this session. Never from the file.
            Then `RUNG1_DECLARATION`, in code and last: `x-qontinui-transport:
            native_mcp`, `x-qontinui-reporter: mcp-client`,
            `x-qontinui-reporter-step: shim-r1`.
    rung 2  Content-Type, Accept, `Authorization: Bearer <device JWT>`, the
            `rung2_declaration` headers (`remote_mcp`, the attempted rung and
            its failure class) and `X-Coord-Caller-Session` when one validates.

SCAFFOLDING REUSED FROM `scripts/coord-mcp-proxy.py`
----------------------------------------------------
The stdio framing and its Windows encoding pitfalls are solved there and are
copied, not re-derived: the `write_line` writer (`:386-398`), the cp1252
encoding guard (`:412-438`), and the `sys.stdin.buffer` read loop (`:467-492`).
NONE of that script's credential path is reused - its `COORD_URL` defaults to
staging and it mints from an AWS Secrets Manager admin secret (`:31`, `:39`,
`:104-136`, `:150-157`). This shim has no AWS, no mint, and no staging.

USAGE
-----
    python coord-mcp-shim.py --credential /abs/path/to/credential.json
    python coord-mcp-shim.py --selftest

The credential file may be a whole `.mcp.json` or a flat object; both header
spellings are accepted. See `load_credential`.
"""

import http.client
import json
import os
import re
import socket
import ssl
import sys
import time
from urllib.error import HTTPError, URLError
from urllib.parse import urlsplit, urlunsplit
from urllib.request import Request, urlopen

# `${NAME}` / `${NAME:-default}` expansion - the one python owner is
# scripts/lib/mcp_env_ref.py (plan
# 2026-09-22-one-coord-mcp-nonce-per-terminal-so-the-terminal-leg-engages).
# Claude Code already expands the `--credential` argument before exec, so the
# live path never needs it; it covers the two edges that do: a no-default
# reference Claude Code passed through LITERALLY (typed instead of "not a
# file"), and a whole `.mcp.json` named as the credential file, whose headers
# the runner now writes as references. APPENDED to sys.path, never prepended,
# so nothing in scripts/lib can shadow a stdlib module. Without the module a
# value that carries a reference is refused, never sent.
sys.path.append(os.path.join(os.path.dirname(os.path.abspath(__file__)), "lib"))
try:
    from mcp_env_ref import EnvRefError, env_ref_present, expand_env_ref, expand_env_ref_for_url
except Exception:  # broad on purpose: no import fault may stop the shim serving, and these stubs refuse every reference
    class EnvRefError(ValueError):
        pass

    def env_ref_present(value):
        if not isinstance(value, str):
            return False
        start = value.find("${")
        return start != -1 and value.find("}", start + 2) != -1

    def expand_env_ref(value, environ=None):
        if env_ref_present(value):
            raise EnvRefError(
                "UNEXPANDED_ENV_REF (helper absent): scripts/lib/mcp_env_ref.py not "
                "found beside the shim - refusing to use a ${...} reference literally"
            )
        return value

    def expand_env_ref_for_url(value, url, environ=None):
        return expand_env_ref(value, environ)

# Claude Code's per-process registry - the one python owner of its read rule is
# scripts/lib/claude_session_registry.py. Without a module that imports, the
# registry rung of `caller_session_id` is simply off and the env candidates decide.
_REGISTRY_IMPORT_FAULT = None
try:
    import claude_session_registry
except Exception as _registry_import_error:  # broad on purpose: no import fault may stop the shim serving
    claude_session_registry = None
    _REGISTRY_IMPORT_FAULT = "%s: %s" % (type(_registry_import_error).__name__, _registry_import_error)

# The boot-gap rule (plan 2026-11-24-runner-upgrades-itself-daily-keeping-
# sessions-alive-with-no-outage-and-automatic-rollback, D2 / Phase 4) - the one
# python owner is scripts/lib/runner_call.py. Without it the bounded loopback
# wait below is off and a booting runner is handled exactly as before.
try:
    import runner_call
except Exception:  # broad on purpose: no import fault may stop the shim serving
    runner_call = None

# The IPv4 loopback, spelled literally. NEVER `localhost`: the runner binds the
# IPv4 loopback only while some resolvers try `::1` first, so `localhost` pays a
# doomed ~2s IPv6 connect before the socket that answers. Lint check #14 pins
# this spelling across the fleet.
DEFAULT_URL = "http://127.0.0.1:9876/coord-mcp"

# Sent on both rungs. The runner's proxy forwards rung 1's agent to coord, and
# Cloudflare refuses urllib's default `Python-urllib/3.x` there (403, `error
# code: 1010`): every rung-1 call then fell to rung 2, whose `tools/list` is not
# filtered by the runner, so sessions were shown tools the runner withholds.
USER_AGENT = "qontinui-fleet/1 (coord-mcp-shim; +https://github.com/qontinui)"

# Hostnames RUNG 1 will address: the local runner and nothing else. The remote
# door is rung 2's, reached with a different credential class (a device JWT,
# never this nonce) and gated by `refuse_forbidden_rung2_url` instead.
#
# The `localhost` spelling is DELIBERATELY absent. `normalize_loopback` always
# runs first in `load_credential`, so a name that reaches this guard unrewritten
# is a bug in that ordering, and refusing it is the safe answer - never paying
# the doomed IPv6 connect lint check #14 exists to prevent.
LOOPBACK_HOSTS = ("127.0.0.1", "::1")

# The two header spellings the runner emits (`coord_mcp_proxy_config_json`).
# Both are forwarded when present: `Authorization`'s presence is what suppresses
# the client's OAuth/DCR escalation on the http door, and keeping the pair
# identical to what the runner wrote means the proxy sees exactly what it would
# have seen without this hop.
KEY_HEADER = "X-Coord-Mcp-Proxy-Key"
AUTH_HEADER = "Authorization"

# The ONE header that distinguishes an AGENT-principal config from a DEVICE one
# (`coord_mcp_config.rs`, inserted by `coord_mcp_agent_proxy_config_json`).
# Under `type: "stdio"` it can only travel in the credential file, so it is
# forwarded VERBATIM on rung 1 when present - and NEVER on rung 2, where it is
# meaningless (the remote door authenticates the bearer, not a proxy principal).
PRINCIPAL_HEADER = "X-Coord-Mcp-Principal"

# This session's own id, forwarded on RUNG 1 so the runner's proxy can
# attribute the call. The proxy derives its caller candidates from the NONCE
# only; on the shared workspace root that yields many admitted sessions
# (`ambiguous_workdir`), and a client-sent `X-Coord-Caller-Session` is exactly
# what its `settle_ambiguity` uses to PICK among them - never to add one. Plan
# `2026-09-30-a-session-on-the-stdio-coord-mcp-shim-is-unattributable-to-coord`.
#
# It is set in `_post` AFTER the credential headers, and `load_credential` never
# copies it out of the credential file: the credential can neither supply nor
# override it. It is derived per request; `caller_session_id` states the order
# and `_post` the limits that remain.
#
# RUNG 2 SENDS IT TOO, through `rung2_declaration` (plan
# 2026-09-20-first-rung-coord-reachability-is-unmeasured-then-unfixed): rung 2
# reaches coord DIRECTLY, where no runner proxy injects it, so without it coord's
# observer writes no row for the call at all (`caller_session="absent"`); coord
# reads and validates it itself there.
CALLER_SESSION_HEADER = "X-Coord-Caller-Session"
# The ENV caller-session candidates, tried after the registry rung and
# VALIDATE-THEN-FALL-THROUGH in this order
# (coord-revive.sh `caller_session_id` does the same over its first two): a stale
# junk value in an earlier variable must not mask a good one behind it. The
# third is the harness id the runner's identity seam exports into the PTY, which
# an MCP stdio child inherits - so a runner-hosted session is attributable
# whether or not `$CLAUDE_CODE_SESSION_ID` reaches this process.
CALLER_SESSION_ENV = ("QONTINUI_AGENT_SESSION_ID", "CLAUDE_CODE_SESSION_ID", "QONTINUI_PINNED_SESSION_ID")
# The UUID shape coord-revive.sh's enumerated-hex glob accepts, and nothing
# else: `fullmatch`, so a trailing newline (a header-injection shape) fails.
_UUID_RE = re.compile(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")

# This process and its ancestors as `claude_session_registry.ancestor_chain`
# returns them. Walked once, by `main()` and only when serving, never at import:
# the pids and their creation stamps do not change, while the id read through
# them does. None leaves the registry rung off, which is every in-process caller.
_ANCESTOR_CHAIN = None

# One line each way per process, at most: a shim serves for a whole session, and
# its request path must not grow a log. A reader takes a pid's LAST line as its
# state, since a row can be missing for one read and valid on the next.
_REGISTRY_RUNG_OFF_NOTED = False
_REGISTRY_RUNG_RECOVERED_NOTED = False


def _record_registry_rung(event, reason, detail, message):
    """The shim log line, then stderr, neither able to reach the serving path. A
    `sys.stderr` of None (fd 2 closed at spawn) would send `print` to stdout, the
    MCP channel. `detail` is exception text, which can name a path holding an id."""
    detail = _UUID_RE.sub("<id>", detail or "")
    try:
        _log_shim_line({
            "ts": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "event": event,
            "reason": reason, "detail": detail[:200], "pid": os.getpid(),
        })
    except Exception:  # noqa: BLE001 - the log must never take the session down
        pass
    try:
        if sys.stderr is not None:
            print("[coord-mcp-shim] %s" % message, file=sys.stderr)
    except Exception:  # noqa: BLE001 - nor may a dead stderr
        pass


def _note_registry_rung_off(reason, detail=None):
    """Say once that this serving shim's registry rung is off, and why.

    Falling through is the right behaviour and looks exactly like working: the
    shim still serves, but the id it asserts, if any, no longer follows an
    in-process `/resume` or `/clear`. So it is written down where a reader of this
    box can find it (`shim_log_path`), and on stderr. `reason` is
    `helper_unimportable`, `chain_walk_failed`, `row_read_failed` or
    `no_valid_row`. Never a session id.
    """
    global _REGISTRY_RUNG_OFF_NOTED
    if _REGISTRY_RUNG_OFF_NOTED:
        return
    _REGISTRY_RUNG_OFF_NOTED = True
    _record_registry_rung(
        "registry_rung_off", reason, detail,
        "registry rung off (%s): the asserted session id will not follow an in-process /resume or /clear" % reason,
    )


def _note_registry_rung_recovered():
    """Say once that a rung reported off has since read a valid row, so that one
    transient miss does not stand in the log as a shim that is off for good."""
    global _REGISTRY_RUNG_RECOVERED_NOTED
    if not _REGISTRY_RUNG_OFF_NOTED or _REGISTRY_RUNG_RECOVERED_NOTED:
        return
    _REGISTRY_RUNG_RECOVERED_NOTED = True
    _record_registry_rung("registry_rung_recovered", "valid_row", None, "registry rung recovered: a valid row was read")


def cache_ancestor_chain():
    """Walk the chain for this process's lifetime. A fault leaves the rung off:
    a shim that cannot read its own ancestry still has its env candidates."""
    global _ANCESTOR_CHAIN
    if claude_session_registry is None:
        _note_registry_rung_off("helper_unimportable", _REGISTRY_IMPORT_FAULT)
        return
    try:
        _ANCESTOR_CHAIN = claude_session_registry.ancestor_chain()
    except Exception as e:  # broad on purpose: no fault here may stop the shim serving
        _ANCESTOR_CHAIN = None
        _note_registry_rung_off("chain_walk_failed", "%s: %s" % (type(e).__name__, e))


def registry_session_id():
    """The harness's LIVE session id from its registry row, or None."""
    if claude_session_registry is None or _ANCESTOR_CHAIN is None:
        return None
    try:
        return claude_session_registry.live_session_id(_ANCESTOR_CHAIN, _UUID_RE.fullmatch)
    except Exception as e:  # broad on purpose: this runs on every request's path
        _note_registry_rung_off("row_read_failed", "%s: %s" % (type(e).__name__, e))
        return None


def caller_session_id():
    """This session's own id for `X-Coord-Caller-Session`, or None.

    The registry rung goes FIRST, ahead of every env candidate: it is the only
    source that follows the session through an in-process `/resume` or `/clear`,
    and no code in coord, the runner or this repo sets
    `$QONTINUI_AGENT_SESSION_ID` (the runner classifies a pinned value as a
    stale-assertion shape). An absent, mismatched or invalid row falls through.

    Then VALIDATE-THEN-FALL-THROUGH over `CALLER_SESSION_ENV`, taking the first
    candidate that is a UUID - never the first NON-EMPTY one, so a stale junk
    value cannot mask a good one behind it. Never fabricated: None means the
    header is omitted and the call is still made.
    """
    session = registry_session_id()
    if session:
        _note_registry_rung_recovered()
        return session
    # The rung was on and read no valid row: the row is missing, or its pid, clock
    # or shape no longer matches. Noted before the env is read, because the worst
    # case is the one where the env holds no valid id either.
    if _ANCESTOR_CHAIN is not None:
        _note_registry_rung_off("no_valid_row")
    for name in CALLER_SESSION_ENV:
        value = os.environ.get(name)
        if value and _UUID_RE.fullmatch(value):
            return value
    return None


# One POST per JSON-RPC frame; the door is bare JSON-RPC with no SSE and no
# session handshake (Phase 0 finding ea780049). A coord tool call can be slow on
# a loaded box, so the budget is sized against the tail rather than the median.
# RUNG 1's budget. Rung 2 has its own pair below, copied from coord-revive.sh.
REQUEST_TIMEOUT = float(os.environ.get("QONTINUI_COORD_SHIM_TIMEOUT", "120"))

# --------------------------------------------------------------------------
# Rung 2 - the live device-authed door
# --------------------------------------------------------------------------

# The remote door, spelled the way coord-revive.sh spells it:
# `COORD_URL="${COORD_HTTP_URL:-https://coord.qontinui.io}"`. Resolved PER CALL
# by `rung2_url()`, never at import - this shim re-resolves everything per call.
RUNG2_DEFAULT_COORD_URL = "https://coord.qontinui.io"
RUNG2_PATH = "/mcp"

# Budgets COPIED from coord-revive.sh, not invented, under the SAME env names so
# an operator who tunes one tunes both: `PROBE_CONNECT_TIMEOUT`
# (`COORD_REVIVE_CONNECT_TIMEOUT`, default 5 - TCP connect only, its one job is
# to stop a black-holed remote host from hanging the call before the transfer
# starts) and `CALL_TIMEOUT` (`COORD_REVIVE_CALL_TIMEOUT`, default 60 - the
# budget the `call` verb spends on one tool execution). These are RUNG-2
# constants, deliberately separate from rung 1's REQUEST_TIMEOUT; check #59
# pins this pair against the script's defaults and never rung 1's.
#
# How the two are enforced with a stdlib that offers one `timeout`:
# `_post_rung2` opens the socket under the CONNECT budget, then re-arms the
# socket with the CALL budget before the request is written. The call budget is
# therefore a PER-SOCKET-OPERATION bound (each send/recv), not a whole-call
# deadline the way curl's `-m` is - stated here rather than papered over. A door
# that trickles bytes slower than one read per 60 s is not a shape this fleet
# has measured; a door that stops answering is, and that trips the bound.
RUNG2_CONNECT_TIMEOUT = float(os.environ.get("COORD_REVIVE_CONNECT_TIMEOUT", "5"))
RUNG2_CALL_TIMEOUT = float(os.environ.get("COORD_REVIVE_CALL_TIMEOUT", "60"))

# The shim's cascade as a TABLE, read textually by check #59
# (`scripts/lint-coord-mcp-shim-cascade-parity.py`) and pinned as an in-order
# SUBSEQUENCE of coord-revive.sh's `probe_door "L<n>"` sequence, with equal
# door URLs. Columns: (shim rung, coord-revive label, source kind, door). The
# door column uses the SCRIPT's spelling on purpose (`$CFG_URL` = the config's
# own loopback url; `${COORD_HTTP_URL}/mcp` = the remote door) so the two files
# can be compared token for token. `rung2_credential_sources()` below reads the
# sources in EXACTLY this order, and the check asserts that too - a table that
# said one order while the code did another would be the drift it exists to
# catch. Never an exact set: the script may append rungs (L5, L6, ...) that the
# shim does not take, and the check must not red on that.
CASCADE = (
    ("rung1", "L1", "loopback-own-config", "$CFG_URL"),
    ("rung2", "L4", "device-jwt-env", "${COORD_HTTP_URL}/mcp"),
    ("rung2", "L4", "device-jwt-file", "${COORD_HTTP_URL}/mcp"),
)

# The two static device-JWT sources, named the way every fleet reader names them.
ENV_JWT_SOURCE = "$COORD_DEVICE_JWT"
FILE_JWT_SOURCE = "~/.qontinui/coord-device-jwt"

# Design decision 2, clause 1: these two `code` values are `runner-nonce` BY
# CODE whether or not an envelope is present. The bare 401 the runner ships for
# an unregistered / absent / expired nonce - the N+4 failure and the common one -
# carries `{success, error, code}` and NO `layer`, so a consumer keying on
# `layer` alone silently misses the 401 that matters most.
RUNNER_NONCE_CODES = ("COORD_MCP_PROXY_UNAUTHORIZED", "COORD_MCP_PROXY_AGENT_GONE")

# The runner's boot-time answer (plan 2026-11-24-runner-upgrades-itself-daily,
# D2): a runner that adopted an inherited listener answers 503 with this code
# until its routes are ready. Nothing was dispatched, so it is `runner-transport`
# BY CODE - the hop did not complete - and re-issuing it is safe for a write.
RUNNER_BOOTING_CODE = "RUNNER_BOOTING"

# The bounded loopback wait's budget, seconds (D2: 90, and never more). It runs
# only when rung 2 has no usable credential - with one, rung 2 already carries
# the call - and only while the runner says it is booting (`_boot_gap`).
# Parsed defensively: this runs at import, and a malformed operator value must
# never stop the shim serving - an unparseable value falls back to 90, a
# negative one to 0 (no wait), and nothing exceeds 90 (runner_call's own rule).
def _boot_wait_budget(raw):
    if runner_call is not None:
        return runner_call.effective_budget(raw if raw is not None else "90")
    try:
        value = float(raw if raw is not None else "90")
    except (TypeError, ValueError):
        return 90.0
    if value != value or value < 0:
        return 0.0
    return min(value, 90.0)


BOOT_WAIT_BUDGET = _boot_wait_budget(os.environ.get("QONTINUI_COORD_SHIM_BOOT_WAIT"))

# Clause 2: the `layer` values `proxy_failure_envelope` emits
# (`ProxyFailureLayer::{RunnerNonce, RunnerTransport, CoordUpstream}`).
LAYER_RUNNER_NONCE = "runner-nonce"
LAYER_RUNNER_TRANSPORT = "runner-transport"
LAYER_COORD_UPSTREAM = "coord-upstream"
LAYERS = (LAYER_RUNNER_NONCE, LAYER_RUNNER_TRANSPORT, LAYER_COORD_UPSTREAM)

# Clause 4: coord-revive.sh's verdict word for a 200 with no JSON-RPC result,
# reused so the two classifiers stay legible against each other.
HTTP_200_NOT_MCP = "HTTP_200_NOT_MCP"

# Two classes of this shim's own: rung 1 could not be attempted because the
# credential file was unusable (nothing was sent, so coord never saw the call),
# and an HTTP error that carries neither a typed code nor a layer (an older
# runner build, or a gateway in front of it). The latter is treated like
# `coord-upstream`: coord MAY have seen it, so only a read is re-issued.
RUNG1_CREDENTIAL_UNUSABLE = "rung1-credential-unusable"
UNCLASSIFIED = "unclassified"

# The runner's proxy refused a tool its allowlist withholds (HTTP 403 whose body
# is a JSON-RPC -32601 carrying this `error.data.code`). It is decided before
# anything is forwarded, so coord never saw the call. It is NOT in
# REISSUE_ALWAYS: `cause: deliberate` is a recorded exclusion, and re-issuing a
# withheld write over rung 2 would step around it. A read is re-issued, as before.
RUNNER_WITHHELD = "runner-withheld"
PROXY_WITHHELD_CODE = "COORD_MCP_PROXY_METHOD_NOT_ALLOWED"
# The runner's closed `cause` vocabulary (`CoordMcpRefusalCause` plus the
# tool-less `method_not_allowed`). Any other value is logged as `unrecognised`.
PROXY_WITHHELD_CAUSES = ("deliberate", "drift", "stale_binary", "unknown", "method_not_allowed")

# The classes whose re-issue is safe by construction: coord never saw the call
# (nonce refused before forwarding; the hop did not complete; nothing was sent)
# or no MCP result was returned, so nothing can have been observed as applied.
REISSUE_ALWAYS = (LAYER_RUNNER_NONCE, LAYER_RUNNER_TRANSPORT, HTTP_200_NOT_MCP, RUNG1_CREDENTIAL_UNUSABLE)

# --------------------------------------------------------------------------
# Transport-rung DECLARATION (plan
# `2026-09-20-first-rung-coord-reachability-is-unmeasured-then-unfixed`,
# Phases 1 and 3)
# --------------------------------------------------------------------------
# The header NAMES are spelled exactly as qontinui-runner
# `src-tauri/src/session/coord_transport_rung.rs` spells them
# (`TRANSPORT_HEADER`, `REPORTER_HEADER`, `REPORTER_STEP_HEADER`,
# `ATTEMPTED_HEADER`, and the Phase 3 `FAILURE_CLASS_HEADER`), and every VALUE
# below is a member of that module's closed vocabulary (`TRANSPORT_RUNGS`,
# `REPORTERS`, `FAILURE_CLASSES`). A value outside it is folded to `unknown` by
# the reader, so a typo here silently un-measures the rung - lint check #89
# (`scripts/lint-coord-transport-declaration.py`) pins these literals against
# the canonical copy of that vocabulary it carries.
#
# WHY THE SHIM DECLARES IT, and in CODE (Design decision 1): rung 1 and rung 2
# land on endpoints no observer can tell apart, so only a declaration separates
# them - and the most trustworthy declarer is fleet-provisioned transport code a
# session never touches. The values are NEVER read from the credential file:
# `load_credential` copies exactly three allowlisted headers, so a copied
# `.mcp.json` headers block cannot smuggle a `native_mcp` claim onto rung 2.
TRANSPORT_HEADER = "x-qontinui-transport"
REPORTER_HEADER = "x-qontinui-reporter"
REPORTER_STEP_HEADER = "x-qontinui-reporter-step"
ATTEMPTED_HEADER = "x-qontinui-transport-attempted"
FAILURE_CLASS_HEADER = "x-qontinui-failure-class"

TRANSPORT_NATIVE_MCP = "native_mcp"
TRANSPORT_REMOTE_MCP = "remote_mcp"
REPORTER_MCP_CLIENT = "mcp-client"
REPORTER_STEP_RUNG1 = "shim-r1"
REPORTER_STEP_RUNG2 = "shim-r2"

# Rung 1's declaration, sent on every loopback POST AFTER the credential's own
# headers so the in-code values are the ones on the wire.
RUNG1_DECLARATION = (
    (TRANSPORT_HEADER, TRANSPORT_NATIVE_MCP),
    (REPORTER_HEADER, REPORTER_MCP_CLIENT),
    (REPORTER_STEP_HEADER, REPORTER_STEP_RUNG1),
)

# This shim's rung-1 failure classes -> the runner's closed `FAILURE_CLASSES`
# (Design decision 3: the fault class is reported by the component that
# classified it). A class with no row maps to `unclassified` - never to a guess.
FAILURE_CLASS_UNCLASSIFIED = "unclassified"
FAILURE_CLASS_BY_SHIM_CLASS = {
    LAYER_RUNNER_NONCE: "runner_nonce",
    LAYER_RUNNER_TRANSPORT: "runner_transport",
    LAYER_COORD_UPSTREAM: "coord_upstream",
    HTTP_200_NOT_MCP: "http_200_not_mcp",
    RUNG1_CREDENTIAL_UNUSABLE: "credential_unusable",
    UNCLASSIFIED: FAILURE_CLASS_UNCLASSIFIED,
    # The runner's vocabulary has no value for a withheld tool.
    RUNNER_WITHHELD: FAILURE_CLASS_UNCLASSIFIED,
}

# Read-only classification for the `coord-upstream` / unclassified classes.
#
# THE RULE: a tool is a read iff its name, split on `_`, contains one of these
# token runs CONTIGUOUSLY. Token runs rather than substrings, because `_can`
# as a substring would also match `coord_cancel_continuation` (a write) and
# `_status` would match `coord_report_status` (a write) - so the two status
# reads are spelled with their qualifier. UNKNOWN = WRITE = NOT RETRIED: a tool
# absent from this table is treated as a write, and adding a read here is a
# reviewed change, never a runtime guess.
READ_ONLY_METHODS = ("initialize", "ping", "tools/list", "prompts/list", "resources/list", "resources/templates/list")
READ_ONLY_TOOL_MARKERS = (
    ("query",), ("list",), ("get",), ("inspect",), ("blockers",), ("orient",), ("inbox",),
    ("can",), ("diagnose",),
    ("recent", "findings"), ("memory", "search"), ("memory", "overview"),
    ("who", "is", "working", "on"), ("conflict", "check"), ("am", "i", "clear"),
    ("check", "gate", "predicate"), ("gate", "doctor"), ("gate", "status"), ("pr", "status"),
    ("reevaluate", "dry"), ("registry", "effective"), ("fixer", "arm", "readiness"),
    ("session", "worktrees"),
)


class CredentialError(Exception):
    """The credential file could not be read, parsed, or used."""


def refuse_forbidden_url(url):
    """Return a refusal string if `url` is one this shim must never address.

    Two classes, both hard:

    1. Anything under `/coord-mcp/provision-session`. That route MINTS, and
       minting re-provisions the one-slot workdir key, evicting whichever peer
       currently holds it. The shim inherits `coord-revive.sh`'s prohibition
       verbatim (plan Design decision 4.1).
    2. A non-loopback host. Rung 1 is the local runner; presenting a loopback
       nonce to a remote host would leak it to a door that never issued it.
    """
    parts = urlsplit(url)
    if parts.scheme not in ("http", "https"):
        return "refusing a non-HTTP scheme %r - rung 1 addresses the runner's loopback door only" % (
            parts.scheme,
        )
    host = (parts.hostname or "").lower()
    if host not in LOOPBACK_HOSTS:
        return (
            "refusing host %r - rung 1 addresses the loopback runner only; the remote "
            "door is rung 2's and never sees this nonce" % (host,)
        )
    if "provision-session" in parts.path:
        return (
            "refusing %r - POST /coord-mcp/provision-session MINTS, and minting "
            "re-provisions the ONE-SLOT workdir key, EVICTING the live peer's "
            "binding. This shim never mints." % (parts.path,)
        )
    return None


def normalize_loopback(url):
    """Rewrite a `localhost` authority to `127.0.0.1`, preserving the port.

    Not cosmetic: `localhost` resolves to `::1` first on some boxes and the
    runner binds IPv4 only, so the name costs a doomed ~2s connect before the
    socket that answers. A credential file written by an older runner - or by
    hand - is corrected here rather than paid for on every call.
    """
    parts = urlsplit(url)
    if (parts.hostname or "").lower() != "localhost":
        return url
    netloc = "127.0.0.1"
    if parts.port is not None:
        netloc += ":%d" % parts.port
    return urlunsplit((parts.scheme, netloc, parts.path, parts.query, parts.fragment))


def load_credential(path):
    """Read the runner-owned credential file and return `(url, headers)`.

    Called on EVERY request - that per-call re-read is the entire point of this
    shim - so it is deliberately cheap: one `open`, one `json.loads` of a file
    that is well under a kilobyte.

    Two file shapes are accepted, because Phase 1 rides the existing
    `.mcp.json` while the runner-owned sidecar is Phase 3's work:

      * a whole `.mcp.json`: {"mcpServers": {"coord-mcp": {"url":..., "headers":{...}}}}
        (any single server entry is accepted if `coord-mcp` is absent, so a
        renamed entry does not silently read as "no credential")
      * a flat object: {"url":..., "headers":{...}} or {"url":..., "nonce":...}

    Both header spellings are honoured, and a bare nonce under `nonce`/`key`/
    `proxy_key` is expanded into both - matching what the runner writes.

    Raises CredentialError with a NAMED cause. A vague "could not read the
    credential" is exactly the mask this whole plan exists to remove.
    """
    try:
        with open(path, "rb") as fh:
            raw = fh.read()
    except OSError as e:
        raise CredentialError(
            "credential file %r is unreadable (%s: %s). This is a LOCAL fault and "
            "says nothing about whether coord is up." % (path, type(e).__name__, e)
        )
    try:
        doc = json.loads(raw.decode("utf-8"))
    except (ValueError, UnicodeDecodeError, RecursionError) as e:
        raise CredentialError(
            "credential file %r is not valid UTF-8 JSON (%s). A half-written file "
            "reads this way; it is not evidence the credential is absent." % (path, e)
        )
    if not isinstance(doc, dict):
        raise CredentialError(
            "credential file %r parsed as %s, not a JSON object" % (path, type(doc).__name__)
        )

    entry = doc
    servers = doc.get("mcpServers")
    if isinstance(servers, dict) and servers:
        entry = servers.get("coord-mcp")
        if not isinstance(entry, dict):
            # Exactly one server and it is not spelled `coord-mcp`: use it rather
            # than reporting "no credential" over a rename.
            candidates = [v for v in servers.values() if isinstance(v, dict)]
            if len(candidates) != 1:
                raise CredentialError(
                    "credential file %r has an mcpServers block with no `coord-mcp` "
                    "entry and %d alternatives, so the intended one is UNKNOWN"
                    % (path, len(candidates))
                )
            entry = candidates[0]

    url = entry.get("url") or DEFAULT_URL
    if not isinstance(url, str):
        raise CredentialError("credential file %r carries a non-string url" % (path,))
    # `urlsplit` and `.port` RAISE ValueError on a malformed authority
    # (`http://[::1/coord-mcp`, `http://localhost:abc/coord-mcp`). Uncaught,
    # that is a traceback - in --print-door an rc=1 its caller must read as
    # "the shim never ran", and in serve a dead request - when it is simply a
    # credential this shim refuses. So it is a CredentialError like any other.
    try:
        url = normalize_loopback(url)
        refusal = refuse_forbidden_url(url)
    except ValueError as e:
        raise CredentialError(
            "credential file %r carries a malformed url (%s)" % (path, e)
        )
    if refusal:
        raise CredentialError("credential file %r: %s" % (path, refusal))

    headers = {}
    raw_headers = entry.get("headers")
    if isinstance(raw_headers, dict):
        for name, value in raw_headers.items():
            if not isinstance(value, str):
                continue
            # Case-insensitive match in, CANONICAL spelling out - so the proxy
            # sees exactly the header names the runner writes. Only these three
            # headers are ever expanded or forwarded; any other is ignored
            # before an env reference in it could be resolved.
            if name.lower() == KEY_HEADER.lower():
                canonical = KEY_HEADER
            elif name.lower() == AUTH_HEADER.lower():
                canonical = AUTH_HEADER
            elif name.lower() == PRINCIPAL_HEADER.lower():
                # Phase 3's agent config differs from its device config by this
                # ONE header. Forwarded verbatim on rung 1; `_rung2` never reads
                # the rung-1 header set at all, so it cannot leak there.
                canonical = PRINCIPAL_HEADER
            else:
                continue
            # A whole `.mcp.json` carries the runner's env-reference spelling;
            # resolve it from THIS process's environment, as Claude Code would -
            # for a `url` on 127.0.0.1 at this terminal's hosting-runner port
            # (QONTINUI_RUNNER_API_PORT) only - the credential file's own URL,
            # already normalized and door-checked above; any other URL resolves
            # on the default arm, so no environment value leaves this box.
            try:
                value = expand_env_ref_for_url(value, url)
            except EnvRefError as e:
                raise CredentialError("credential file %r: %s" % (path, e))
            # A header that expands to EMPTY (or a key to a bare `Bearer `) is
            # ABSENT: for a key the nonce/key field fallback below still runs,
            # and an empty principal is never forwarded.
            stripped = value.strip()
            if not stripped:
                continue
            if canonical in (KEY_HEADER, AUTH_HEADER) and stripped.lower() == "bearer":
                continue
            headers[canonical] = value

    has_nonce = KEY_HEADER in headers or AUTH_HEADER in headers
    if not has_nonce:
        nonce = None
        for field in ("nonce", "key", "proxy_key"):
            value = entry.get(field)
            if isinstance(value, str) and value:
                nonce = value
                break
        if nonce:
            headers[KEY_HEADER] = nonce
            headers[AUTH_HEADER] = "Bearer " + nonce
            has_nonce = True

    if not has_nonce:
        raise CredentialError(
            "credential file %r carries neither a %s/%s header nor a bare nonce"
            % (path, KEY_HEADER, AUTH_HEADER)
        )
    return url, headers


def _credential_fingerprint(headers):
    """A stable, non-revealing identity for a credential.

    Used ONLY to decide whether a re-read produced a DIFFERENT credential. It
    must never be logged in full and never leaves the process; the length-plus-
    tail shape is enough to compare two reads and useless to an observer.
    """
    return tuple(sorted((k, len(v), v[-4:]) for k, v in headers.items()))


def _error(request_id, code, message, data=None):
    err = {"code": code, "message": message}
    if data is not None:
        err["data"] = data
    return {"jsonrpc": "2.0", "error": err, "id": request_id}


def _post(url, headers, payload, timeout=REQUEST_TIMEOUT):
    """One POST of one JSON-RPC frame over rung 1. Returns `(status, raw_bytes)`.

    Raises HTTPError / URLError to the caller, which owns the retry decision.
    """
    body = json.dumps(payload).encode("utf-8")
    req = Request(url, data=body, method="POST")
    req.add_header("Content-Type", "application/json")
    req.add_header("Accept", "application/json")
    for name, value in headers.items():
        req.add_header(name, value)
    # AFTER the credential headers. Derived per call because the registry row
    # moves under a running shim. THE ORDER: the live `sessionId` in Claude
    # Code's registry row for the first ancestor with a valid one (pid and
    # procStart matched, `claude_session_registry`), then
    # QONTINUI_AGENT_SESSION_ID, CLAUDE_CODE_SESSION_ID and
    # QONTINUI_PINNED_SESSION_ID, first valid UUID.
    # KNOWN LIMITS: the env rungs are fixed at process start, so a shim that
    # reaches them (the helper absent, or no valid row) keeps asserting its
    # START-TIME id through an in-process `/resume` or `/clear`; `claude --resume`
    # is a new process, but its env rungs still read the launching shell's env,
    # earlier variables first. Reaching them from a serving shim is logged once
    # as `registry_rung_off`. And this is only the ASSERTION: on rung 1 the
    # runner may still reject it as a stale or foreign id before coord sees it,
    # and coord validates whatever arrives.
    # `load_credential` never copies this name out of the file; the explicit
    # drop below makes a hand-built header set unable to carry one either.
    # Rung 2 sends it through `rung2_declaration`; see CALLER_SESSION_HEADER.
    for name in list(req.headers):
        if name.lower() == CALLER_SESSION_HEADER.lower():
            del req.headers[name]
    session_id = caller_session_id()
    if session_id:
        req.add_header(CALLER_SESSION_HEADER, session_id)
    # Rung 1 DECLARES itself, in code and LAST, so the wire carries these values
    # whatever the credential file held (`load_credential` forwards none of them
    # anyway - three allowlisted headers only). The runner's proxy reads them
    # (`hand_off_transport_rung`) and strips them before forwarding upstream.
    for name, value in RUNG1_DECLARATION:
        req.add_header(name, value)
    req.add_header("User-Agent", USER_AGENT)
    with urlopen(req, timeout=timeout) as resp:
        return resp.status, resp.read()


class Rung1Failure:
    """What rung 1 produced when it did NOT produce a JSON-RPC response.

    `status` is the HTTP status, or None when no status line came back at all
    (connection refused, DNS, EOF, read timeout - the no-body class).
    `body` is the raw bytes the door answered with (empty for a no-body
    failure). `no_body` names the exception for that class. `response` is
    the JSON-RPC error the caller would have received from Phase 1 alone -
    the upstream body is inside its `data`, untouched, and it is what the
    caller still gets when rung 2 is not taken or does not serve.
    """

    def __init__(self, status, body, no_body, response, url, refused=False, headers=None):
        self.status = status
        self.body = body or b""
        self.no_body = no_body
        self.response = response
        self.url = url
        # True iff the connection itself failed - refused, or the connect timed
        # out - so nothing reached the runner. The boot-gap wait keys on it.
        self.refused = refused
        # The HTTP error's headers (for `Retry-After`), or None.
        self.headers = headers


def _rung1(credential_path, rpc_request, timeout=None):
    """Rung 1: re-read the credential, POST to the loopback door, decode.

    Returns `(response, None)` on a JSON-RPC response, or `(None, Rung1Failure)`.
    `timeout` bounds each POST (default REQUEST_TIMEOUT); the boot-gap wait
    passes what is left of its budget, so a retried rung 1 cannot outlive it.

    Retry policy INSIDE rung 1, unchanged from Phase 1 and deliberately narrow:
    an HTTP 401/403 - the runner's proxy refuses the caller BEFORE it forwards
    anything, so coord never saw the call - is re-issued in place ONCE, and
    only if a second read of the credential file yields a DIFFERENT credential.
    That is the rotated / evicted nonce this shim exists for. Everything else
    is handed back as a Rung1Failure for `forward_rpc` to classify; guessing at
    it here is how a fallthrough silently doubles a write.
    """
    request_id = rpc_request.get("id")
    # ONE deadline for the whole rung-1 attempt, set once: the credential
    # re-read's second POST gets only what the first left of it, so a 401/403
    # retry cannot double the bound. (urllib applies each value per socket
    # operation -- connect, each read -- so this bounds every wait, not a
    # trickle of bytes across many reads.)
    budget = REQUEST_TIMEOUT if timeout is None else timeout
    deadline = time.monotonic() + budget
    try:
        url, headers = load_credential(credential_path)
    except CredentialError as e:
        return None, Rung1Failure(
            None, b"", "CredentialError: %s" % e,
            _error(request_id, -32603, "coord-mcp-shim: %s" % e), None,
        )

    try:
        status, raw = _post(url, headers, rpc_request, timeout=budget)
    except HTTPError as e:
        body = e.read()
        if e.code in (401, 403):
            # Re-read. A rotated nonce is picked up with no reconnect - the
            # property the http transport cannot have.
            try:
                url2, headers2 = load_credential(credential_path)
            except CredentialError:
                url2, headers2 = url, headers
            if _credential_fingerprint(headers2) != _credential_fingerprint(headers):
                try:
                    status, raw = _post(url2, headers2, rpc_request, timeout=max(0.1, deadline - time.monotonic()))
                except HTTPError as e2:
                    body2 = e2.read()
                    return None, Rung1Failure(
                        e2.code, body2, None, _http_error_response(request_id, e2, body2, retried=True), url2,
                    )
                except URLError as e2:
                    return None, Rung1Failure(
                        None, b"", "%s: %s" % (type(e2).__name__, e2.reason),
                        _error(
                            request_id,
                            -32603,
                            "coord-mcp-shim: rung 1 unreachable after a credential "
                            "rotation was picked up: %s" % (e2.reason,),
                        ),
                        url2,
                    )
                except Exception as e2:  # noqa: BLE001 - see below
                    # The retry arm needs its own broad guard: it sits INSIDE an
                    # `except` block, so anything it raises escapes `forward_rpc`
                    # entirely, unwinds `serve`, and leaves the session
                    # coord-less for the rest of its life.
                    return None, Rung1Failure(
                        None, b"", "%s: %s" % (type(e2).__name__, str(e2)[:200]),
                        _error(
                            request_id,
                            -32603,
                            "coord-mcp-shim: unexpected %s during the post-rotation "
                            "retry: %s" % (type(e2).__name__, str(e2)[:200]),
                        ),
                        url2,
                    )
                return _decode_rung1(request_id, status, raw, url2)
        return None, Rung1Failure(
            e.code, body, None, _http_error_response(request_id, e, body, retried=False), url,
            headers=dict(e.headers.items()) if e.headers is not None else None,
        )
    except URLError as e:
        # urllib wraps a failure of the CONNECT and the request write in
        # URLError; a timeout waiting for the response is raised bare and lands
        # in the generic arm below. So a refusal or a timeout HERE means the
        # call never reached a handler.
        refused = isinstance(e.reason, (ConnectionRefusedError, socket.timeout, TimeoutError))
        return None, Rung1Failure(
            None, b"", "%s: %s" % (type(e).__name__, e.reason),
            _error(
                request_id,
                -32603,
                "coord-mcp-shim: rung 1 (%s) did not answer: %s. Neither credential is "
                "implicated - the hop itself did not complete, so nothing was applied."
                % (url, e.reason),
            ),
            url,
            refused=refused,
        )
    except Exception as e:  # noqa: BLE001 - a dead shim costs the session coord for its whole life
        return None, Rung1Failure(
            None, b"", "%s: %s" % (type(e).__name__, str(e)[:200]),
            _error(
                request_id,
                -32603,
                "coord-mcp-shim: unexpected %s: %s" % (type(e).__name__, str(e)[:200]),
            ),
            url,
        )
    return _decode_rung1(request_id, status, raw, url)


def _decode_rung1(request_id, status, raw, url):
    """A 2xx from rung 1: either a JSON-RPC response, or a Rung1Failure.

    `_parse_jsonrpc` decides; `_decode` only BUILDS the error for the failure
    arm. The two must stay separate: `_decode`'s own output is itself a
    JSON-RPC error object, so testing THAT for the response shape would read
    every HTTP_200_NOT_MCP as a served call.
    """
    decoded = _parse_jsonrpc(raw)
    if decoded is not None:
        return decoded, None
    return None, Rung1Failure(status, raw, None, _decode(request_id, raw), url)


def forward_rpc(credential_path, rpc_request):
    """Forward one JSON-RPC request: rung 1, then - when it is SAFE - rung 2.

    The decision is Design decision 2, and it is made on a CLASS the failure
    was sorted into by `classify_rung1_failure`, never on prose:

        runner-nonce / runner-transport / HTTP_200_NOT_MCP /
        rung1-credential-unusable          -> re-issue over rung 2
        coord-upstream / runner-withheld /
        unclassified                       -> re-issue ONLY a read-only call;
                                              a write is returned with the
                                              upstream body untouched

    A notification (no `id`) is never re-issued: it has no reply channel, so
    there is nothing a second door could deliver to the caller.
    """
    response, failure = _rung1(credential_path, rpc_request)
    if failure is None:
        return response
    if is_notification(rpc_request):
        return failure.response

    cls, detail = classify_rung1_failure(failure.status, failure.body, failure.no_body)
    reissue, why = fallthrough_decision(cls, rpc_request)
    if reissue and _boot_gap(failure) and not rung2_has_usable_credential():
        # D2's one shim arm: the runner is coming back and rung 2 cannot carry
        # the call, so wait for rung 1 - bounded, and only while the runner
        # itself says it is booting.
        served, failure = _loopback_boot_wait(credential_path, rpc_request, failure)
        if served is not None:
            return served
        cls, detail = classify_rung1_failure(failure.status, failure.body, failure.no_body)
        reissue, why = fallthrough_decision(cls, rpc_request)
    if not reissue:
        # The upstream body reaches the caller intact (it is `data`); only the
        # message gains the classification, so a reader can see the shim looked
        # and chose not to re-issue, and why.
        err = failure.response.get("error")
        if isinstance(err, dict):
            err["message"] = "%s [coord-mcp-shim: rung-1 failure classified %s (%s); rung 2 NOT taken: %s]" % (
                err.get("message", ""), cls, detail, why,
            )
            if cls == RUNNER_WITHHELD:
                refusal = _withheld_error(failure.body)
                err["message"] += " The proxy said: %s. Remedy: %s" % (refusal["message"], refusal["remedy"])
                if refusal["cause"] == "deliberate":
                    # The runner's generic remedy for a withheld tool names coord's
                    # /mcp, which is the bypass this shim just declined.
                    err["message"] += (
                        " A tool withheld on purpose is not re-issued over coord's /mcp, whatever the"
                        " remedy above says: use the specific door it names (coord_create_pr: `qontinui-pr create`)."
                    )
        return failure.response
    try:
        return _rung2(rpc_request, cls, detail, failure)
    except Exception as e:  # noqa: BLE001 - see below
        # Rung 2 runs INSIDE the long-lived process: anything it raises would
        # unwind `serve` and leave the session coord-less for the rest of its
        # life. `COORD_HTTP_URL` is operator-set, so a malformed value
        # (`https://[::1`, `https://host:abc`) is reachable with no code change;
        # rung 2 refuses those up front, and this guard is what holds for
        # everything neither of us thought of. The caller gets rung 1's error
        # with the exception NAMED, and the shim answers the next frame.
        err = failure.response.get("error")
        if isinstance(err, dict):
            err["message"] = "%s [coord-mcp-shim: rung-1 failure classified %s (%s); rung 2 raised %s: %s - the shim survived it and rung 1 is re-tried on the next request]" % (
                err.get("message", ""), cls, detail, type(e).__name__, str(e)[:200],
            )
        try:
            _log_shim_line({
                "ts": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "event": "rung2",
                "id": rpc_request.get("id"), "method": rpc_request.get("method"), "tool": None,
                "rung1_failure": cls, "rung1_detail": (detail or "")[:200], "rung1_http_status": failure.status,
                "door": None, "credential_source": None, "credential_len": None,
                "outcome": "shim_exception", "verdicts": ["%s: %s" % (type(e).__name__, str(e)[:200])],
            })
        except Exception:  # noqa: BLE001 - the log must never take the session down
            pass
        return failure.response


def _boot_gap(failure):
    """True iff a rung-1 failure is the runner's boot gap: its 503
    RUNNER_BOOTING answer, or a refused/timed-out CONNECT (the marker decides
    later whether that one is worth waiting on)."""
    if runner_call is None:
        return False
    if failure.refused:
        return True
    return runner_call.is_booting_answer(failure.status, failure.body)


def rung2_has_usable_credential():
    """True iff rung 2 has a JWT-shaped token to try. A shaped but stale token
    still counts: rung 2 then reports its 401s, as before this wait existed."""
    try:
        return any(token for _source, token, _why in rung2_credential_sources())
    except Exception:  # noqa: BLE001 - an unreadable source is not a usable one
        return False


def _url_port(url):
    try:
        return urlsplit(url).port if url else None
    except ValueError:
        return None


def _loopback_boot_wait(credential_path, rpc_request, failure):
    """Re-try rung 1 under the D2 rule (`runner_call.run_with_boot_retry`).

    Returns `(response, None)` when rung 1 served, else `(None, last_failure)`.
    A spent budget is LOUD: the returned failure's message says the runner
    was still booting when the wait gave up, and a `boot_wait` line is logged.
    The first attempt is the failure already in hand - it is never re-sent.
    """
    port = _url_port(failure.url)
    state = {"first": True, "last": failure, "served": None}

    def attempt(timeout):
        if state["first"]:
            state["first"] = False
            f = failure
        else:
            response, f = _rung1(credential_path, rpc_request, timeout=timeout)
            if f is None:
                state["served"] = response
                return "served", response
        state["last"] = f
        if f.refused:
            return runner_call.REFUSED, f
        if f.status is not None:
            return runner_call.ANSWER, (f.status, f.headers, f.body)
        return runner_call.FAILED, f

    def marker(p):
        if p is None:
            return False, "the rung-1 url names no port"
        return runner_call.booting_marker(p)

    record = {
        "ts": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "event": "boot_wait",
        "id": rpc_request.get("id"), "method": rpc_request.get("method"), "port": port,
        "outcome": None,
    }
    try:
        runner_call.run_with_boot_retry(attempt, port, budget=BOOT_WAIT_BUDGET, marker=marker)
    except runner_call.BudgetSpent as e:
        last = state["last"]
        err = last.response.get("error")
        if isinstance(err, dict):
            err["message"] = "%s [coord-mcp-shim: BOOT WAIT SPENT - %s; rung 2 has no usable credential to carry it instead]" % (
                err.get("message", ""), e,
            )
        record["outcome"] = "budget_spent"
        _log_shim_line(record)
        return None, last
    if state["served"] is not None:
        record["outcome"] = "served"
        _log_shim_line(record)
        return state["served"], None
    if state["last"] is not failure:
        # It waited, and the runner came back with something other than a
        # served call. A wait that never started (no live marker) logs nothing.
        record["outcome"] = "not_booting_after_wait"
        _log_shim_line(record)
    return None, state["last"]


def _http_error_response(request_id, exc, body, retried):
    try:
        parsed = json.loads(body.decode("utf-8", errors="replace"))
    except ValueError:
        parsed = {"body": body.decode("utf-8", errors="replace")[:500]}
    suffix = ""
    if exc.code in (401, 403):
        suffix = (
            " The credential file was re-read; it had ALSO changed and the retry was "
            "refused." if retried else
            " The credential file was re-read and had NOT changed, so no retry was "
            "issued. Rung 1 is exhausted for this call."
        )
    return _error(
        request_id,
        -32603,
        "coord-mcp-shim: rung 1 answered HTTP %d.%s" % (exc.code, suffix),
        parsed,
    )


def _is_jsonrpc_response(obj):
    """A JSON-RPC response is an object carrying `result`, or an `error` OBJECT.

    Anything else that arrived under a 200 - an empty body, a bare string, a
    `{"success": false, "error": "..."}` envelope whose `error` is a STRING - is
    NOT one, and `coord-revive.sh` says the same thing with `rpc_has_result`.
    The `error`-is-a-dict test matters: the runner's own envelopes spell their
    message under `error` as a string, and reading that as a JSON-RPC error
    would hand the caller a proxy failure dressed as a served call.
    """
    return isinstance(obj, dict) and ("result" in obj or isinstance(obj.get("error"), dict))


def _parse_jsonrpc(raw):
    """The bytes as a JSON-RPC response object, or None if they are not one."""
    if not raw:
        return None
    try:
        decoded = json.loads(raw.decode("utf-8"))
    except (ValueError, UnicodeDecodeError):
        return None
    return decoded if _is_jsonrpc_response(decoded) else None


def _decode(request_id, raw):
    """Turn the door's bytes into a JSON-RPC response object.

    An empty or non-JSON 200 is a FAILED call, not a success: the proxy passes
    coord's bytes through verbatim, so an empty-but-200 upstream answer is
    exactly the "Command failed with no output" shape this plan is named after.
    `coord-revive.sh` calls it HTTP_200_NOT_MCP and that word is reused here so
    the two classifiers stay legible against each other.
    """
    if not raw:
        return _error(
            request_id,
            -32603,
            "coord-mcp-shim: HTTP_200_NOT_MCP - rung 1 answered with an EMPTY body. "
            "No MCP result was returned, so nothing can have been observed as "
            "applied.",
        )
    try:
        decoded = json.loads(raw.decode("utf-8"))
    except (ValueError, UnicodeDecodeError) as e:
        return _error(
            request_id,
            -32603,
            "coord-mcp-shim: HTTP_200_NOT_MCP - rung 1 answered with a body that is "
            "not a JSON-RPC response (%s)." % (e,),
            {"response_length": len(raw)},
        )
    if not _is_jsonrpc_response(decoded):
        return _error(
            request_id,
            -32603,
            "coord-mcp-shim: HTTP_200_NOT_MCP - rung 1 answered 200 with JSON that "
            "carries neither `result` nor `error`, so it is not a JSON-RPC response.",
            {"response_length": len(raw)},
        )
    return decoded


# --------------------------------------------------------------------------
# Classification (Design decision 2) and the read-only rule
# --------------------------------------------------------------------------

def _bounded_text(value):
    return value[:600] if isinstance(value, str) and value else "none given"


def _withheld_error(body):
    """The proxy's allowlist refusal as `{cause, message, remedy}`, else None.

    `cause` is folded to the closed vocabulary, so it is safe to log. `message`
    and `data.remedy` (what to do instead; absent on a refused method) are the
    runner's prose, bounded; they go to the caller only, never to the log.
    """
    try:
        error = json.loads((body or b"").decode("utf-8", errors="replace"))["error"]
        data = error["data"]  # envelope-ok: the `data` of a JSON-RPC error object
        if error["code"] != -32601 or data["code"] != PROXY_WITHHELD_CODE:
            return None
    except (ValueError, KeyError, TypeError, IndexError):
        return None
    cause = data.get("cause")
    return {
        "cause": cause if cause in PROXY_WITHHELD_CAUSES else "unrecognised",
        "message": _bounded_text(error.get("message")),
        "remedy": _bounded_text(data.get("remedy")),
    }


def classify_rung1_failure(status, body, no_body):
    """Sort a rung-1 failure into its class. Returns `(class, detail)`.

    Design decision 2's four clauses, then a fifth added since, IN ORDER, and
    never on prose:

      1. `code`  - COORD_MCP_PROXY_UNAUTHORIZED / COORD_MCP_PROXY_AGENT_GONE are
                   `runner-nonce` BY CODE, envelope or not. The bare 401 has no
                   `layer`, and it is the 401 that matters most.
      2. `layer` - when present: runner-nonce | runner-transport | coord-upstream.
      3. no-body, no body at all (connection refused, DNS, EOF, read
         timeout, or a credential file that could not be used, so nothing was
         sent) -> runner-transport / rung1-credential-unusable.
      4. a 200 whose body is empty or not a JSON-RPC response -> HTTP_200_NOT_MCP.
         Re-issued even for a write: this is the fleet's "no output" write,
         PRESUMED LOST, and rung 2 is the LIVE door it is re-issued over. The
         same shape from rung 2 itself is handled differently in `_rung2` -
         there is no further door, so a write stops there with the verdict
         named. The two rungs differ on purpose; do not "fix" one to match.

      5. an HTTP error whose body is the proxy's own withheld-tool refusal
         (JSON-RPC -32601, `error.data.code` PROXY_WITHHELD_CODE) ->
         runner-withheld, naming the proxy's `cause`.

    An HTTP error carrying none of the above (an older runner build whose
    envelope has no `layer`, or a gateway's own error page) is `unclassified`
    and treated like `coord-upstream` by `fallthrough_decision`: coord MAY have
    seen it, so only a read is re-issued. A 200 that IS a JSON-RPC response is
    not a failure and classifies as None.
    """
    parsed = None
    if body:
        try:
            parsed = json.loads(body.decode("utf-8", errors="replace"))
        except ValueError:
            parsed = None
    envelope = parsed if isinstance(parsed, dict) else None

    if envelope is not None:
        code = envelope.get("code")
        if code in RUNNER_NONCE_CODES:
            return LAYER_RUNNER_NONCE, "code=%s (by code; the caller's key was refused before anything was forwarded)" % code
        if code == RUNNER_BOOTING_CODE:
            return LAYER_RUNNER_TRANSPORT, "code=%s (by code; the runner was booting and dispatched nothing)" % code
        layer = envelope.get("layer")
        if layer in LAYERS:
            # Only the typed field. `cause` is runner-supplied prose and the detail
            # reaches the log and the stdout message; the shim does not control
            # what a future build puts there.
            return layer, "layer=%s" % layer

    if status is None:
        if no_body and no_body.startswith("CredentialError"):
            return RUNG1_CREDENTIAL_UNUSABLE, no_body[:200]
        return LAYER_RUNNER_TRANSPORT, "no status line came back (%s); the hop itself did not complete" % (no_body or "unknown")[:200]

    if 200 <= status < 300:
        if _is_jsonrpc_response(parsed):
            return None, "a JSON-RPC response - not a failure"
        return HTTP_200_NOT_MCP, "HTTP %d with %s" % (
            status, "an EMPTY body" if not body else "a body that is not a JSON-RPC response",
        )

    withheld = _withheld_error(body)
    if withheld is not None:
        return RUNNER_WITHHELD, "code=%s cause=%s" % (PROXY_WITHHELD_CODE, withheld["cause"])

    return UNCLASSIFIED, "HTTP %d with no typed code and no layer" % status


def tool_name_is_read(name):
    """See READ_ONLY_TOOL_MARKERS: contiguous token runs, unknown = write."""
    tokens = name.split("_")
    for marker in READ_ONLY_TOOL_MARKERS:
        n = len(marker)
        for i in range(len(tokens) - n + 1):
            if tuple(tokens[i:i + n]) == marker:
                return True
    return False


def is_read_only_request(rpc_request):
    """True iff re-issuing this frame cannot apply anything twice."""
    method = rpc_request.get("method")
    if method in READ_ONLY_METHODS:
        return True
    if method == "tools/call":
        params = rpc_request.get("params")
        name = params.get("name") if isinstance(params, dict) else None
        return isinstance(name, str) and tool_name_is_read(name)
    return False


def fallthrough_decision(cls, rpc_request):
    """Returns `(reissue: bool, why: str)`. The rule lives in one place."""
    if cls in REISSUE_ALWAYS:
        if cls == HTTP_200_NOT_MCP:
            return True, "no MCP result was returned, so nothing can have been observed as applied"
        return True, "coord never saw the call"
    if is_read_only_request(rpc_request):
        return True, "this is a read-only call, so a re-issue cannot double a write"
    if cls == RUNNER_WITHHELD:
        return False, (
            "the runner's proxy refused this call at its allowlist and forwarded nothing, so coord "
            "never saw it and nothing was written. A refused write is not re-issued over rung 2"
        )
    return False, (
        "coord answered (or may have) and this is a write - a blind re-issue could "
        "double it. The upstream body is returned untouched; verify by read before retrying"
    )


# --------------------------------------------------------------------------
# Rung 2
# --------------------------------------------------------------------------

def jwt_shaped(token):
    """coord-revive.sh's `jwt_shaped`: three dot-separated base64url parts.

    A SHAPE test only. There is deliberately NO local `exp` decode - each source
    is PROBED against coord and a 401 falls through to the next, so no static
    token can shadow the source behind it (the script says so at its own
    header, and Phase 2's vet correction records why an `exp` gate here would
    have made check #59 unpassable).
    """
    if not token or not re.fullmatch(r"[A-Za-z0-9._-]+", token):
        return False
    return token.count(".") == 2


def _home_dir():
    """$HOME, else $USERPROFILE - the same two coord-revive.sh resolves."""
    return os.environ.get("HOME") or os.environ.get("USERPROFILE") or ""


def rung2_credential_sources():
    """The device-JWT sources in the fleet's order. Returns a list of
    `(source_name, token_or_None, verdict_when_none)`.

    jwt-cascade-selection: this copy selects on nothing local. Each shaped
    candidate is PROBED against coord by `_rung2` and a 401 falls through to
    the next source, mirroring coord-revive.sh L4 sources 1 and 2; there is no
    `exp` decode, so a stale static token cannot shadow the one behind it.

    Sources 3 and 4 of the script's cascade (the runner mints) are NOT here -
    rung 2 never mints (plan Design decision 4).
    """
    out = []
    env = os.environ.get("COORD_DEVICE_JWT")
    if env is None or not env.strip():
        out.append((ENV_JWT_SOURCE, None, "ENV_UNSET (unset or empty)"))
    else:
        tok = "".join(env.split())
        if jwt_shaped(tok):
            out.append((ENV_JWT_SOURCE, tok, None))
        else:
            out.append((ENV_JWT_SOURCE, None, "DEVICE_JWT_ENV_MALFORMED (set but not JWT-shaped; NOT sent)"))

    home = _home_dir()
    if not home:
        out.append((FILE_JWT_SOURCE, None, "HOME_UNRESOLVED (neither $HOME nor $USERPROFILE is set)"))
    else:
        path = os.path.join(home, ".qontinui", "coord-device-jwt")
        try:
            with open(path, "rb") as fh:
                raw = fh.read()
        except OSError:
            out.append((FILE_JWT_SOURCE, None, "FILE_ABSENT (no readable %s)" % path))
        else:
            tok = "".join(raw.decode("utf-8", errors="replace").split())
            if jwt_shaped(tok):
                out.append((FILE_JWT_SOURCE, tok, None))
            else:
                out.append((FILE_JWT_SOURCE, None, "DEVICE_JWT_FILE_MALFORMED (readable but not JWT-shaped; NOT sent)"))
    return out


def rung2_url():
    """`${COORD_HTTP_URL}/mcp`, resolved per call, default coord.qontinui.io."""
    base = (os.environ.get("COORD_HTTP_URL") or RUNG2_DEFAULT_COORD_URL).strip().rstrip("/")
    return base + RUNG2_PATH


def refuse_forbidden_rung2_url(url):
    """Return a refusal string if rung 2 must not address `url`.

    A device JWT is a REAL credential, so the door it is presented to is
    `${COORD_HTTP_URL}`'s host over https and nothing else. `http` is accepted
    ONLY for a loopback host - the regression tests' stub door - never for a
    remote one. The mint route is refused here too, for symmetry with rung 1,
    even though the path is fixed to `/mcp` by construction.
    """
    parts = urlsplit(url)
    host = (parts.hostname or "").lower()
    if "provision-session" in parts.path:
        return "refusing %r - this shim never mints" % (parts.path,)
    if parts.scheme == "https":
        return None
    if parts.scheme == "http":
        if host in LOOPBACK_HOSTS:
            return None
        return (
            "refusing http://%s - a device JWT travels over https only; plain http is "
            "accepted for a LOOPBACK stub alone" % (host,)
        )
    return "refusing scheme %r for rung 2" % (parts.scheme,)


class Rung2ConnectFailed(Exception):
    """The socket never opened (refused, DNS, TLS, connect timeout): the frame
    was NOT sent, so trying the next source cannot double anything. Every
    other failure out of `_post_rung2` is post-send and may have reached
    coord."""


def _rung2_timeout_budget(exc, bound, seconds, name="RUNG2_CONNECT_TIMEOUT"):
    """Name the budget that expired when `exc` is a socket timeout, else "".

    A bare `TimeoutError: timed out` says a bound fired and not which one or how
    long it was, so a reader cannot tell a 5 s connect bound from a 60 s call
    bound. `socket.timeout` is listed beside `TimeoutError` because they are one
    class only from Python 3.10; the call bound is PER SOCKET OPERATION, not a
    whole-call deadline (see RUNG2_CONNECT_TIMEOUT's comment), and the text says
    so rather than borrowing curl's "total"."""
    # A socket-timer expiry carries no errno; a kernel ETIMEDOUT is ALSO built
    # as TimeoutError (PEP 3151) and is not this budget, so it names nothing.
    if not isinstance(exc, (TimeoutError, socket.timeout)) or getattr(exc, "errno", None) is not None:
        return ""
    return "; %s bound %s=%gs expired" % (bound, name, seconds)


def failure_class_for(rung1_cls):
    """The runner's `FAILURE_CLASSES` value for one of this shim's classes."""
    return FAILURE_CLASS_BY_SHIM_CLASS.get(rung1_cls, FAILURE_CLASS_UNCLASSIFIED)


def rung2_declaration(rung1_cls):
    """The headers rung 2 declares, as `((name, value), ...)`.

    Rung 2 reaches coord DIRECTLY, so this is the declaration coord's own
    observer reads (plan Phase 3, D2: coord honours `remote_mcp` only when it
    arrives directly - which is the only way it can). It names the rung it
    fell back FROM (`native_mcp`) and WHY, in the shim's own classification;
    the caller-session header is added only when a candidate validates.
    """
    out = [
        (TRANSPORT_HEADER, TRANSPORT_REMOTE_MCP),
        (ATTEMPTED_HEADER, TRANSPORT_NATIVE_MCP),
        (FAILURE_CLASS_HEADER, failure_class_for(rung1_cls)),
        (REPORTER_HEADER, REPORTER_MCP_CLIENT),
        (REPORTER_STEP_HEADER, REPORTER_STEP_RUNG2),
    ]
    session = caller_session_id()
    if session:
        out.append((CALLER_SESSION_HEADER, session))
    return tuple(out)


def _post_rung2(url, token, payload, declaration=()):
    """One POST of one JSON-RPC frame over rung 2. Returns `(status, raw_bytes)`.

    Raises Rung2ConnectFailed when the connect phase fails (nothing sent);
    otherwise OSError (a read timeout, EOF) or http.client.HTTPException
    (RemoteDisconnected, BadStatusLine) for a post-send failure. Two budgets,
    see RUNG2_CONNECT_TIMEOUT's comment. `declaration` is `rung2_declaration()`'s
    output; the transport credential headers are set AFTER it, so no declared
    name can displace them.
    """
    parts = urlsplit(url)
    body = json.dumps(payload).encode("utf-8")
    headers = dict(declaration)
    headers.update({
        "Content-Type": "application/json",
        "Accept": "application/json",
        "User-Agent": USER_AGENT,
        "Authorization": "Bearer " + token,
    })
    if parts.scheme == "https":
        conn = http.client.HTTPSConnection(
            parts.hostname, parts.port or 443, timeout=RUNG2_CONNECT_TIMEOUT,
            context=ssl.create_default_context(),
        )
    else:
        conn = http.client.HTTPConnection(parts.hostname, parts.port or 80, timeout=RUNG2_CONNECT_TIMEOUT)
    try:
        try:
            conn.connect()
        except (OSError, http.client.HTTPException) as e:
            raise Rung2ConnectFailed("%s: %s%s" % (
                type(e).__name__, str(e)[:120], _rung2_timeout_budget(e, "connect", RUNG2_CONNECT_TIMEOUT)))
        conn.sock.settimeout(RUNG2_CALL_TIMEOUT)
        path = parts.path or "/"
        if parts.query:
            path += "?" + parts.query
        conn.request("POST", path, body=body, headers=headers)
        resp = conn.getresponse()
        return resp.status, resp.read()
    finally:
        conn.close()


def shim_log_path():
    return os.environ.get("QONTINUI_COORD_SHIM_LOG") or os.path.join(
        _home_dir() or os.path.expanduser("~"), ".qontinui", "logs", "coord-mcp-shim.log"
    )


def _log_shim_line(record):
    """Append ONE JSON line. Never stdout (that is the MCP channel); never a
    nonce or a token (the record names a credential SOURCE and a length).
    A failed write is noted on stderr and never fails the call."""
    path = shim_log_path()
    try:
        d = os.path.dirname(path)
        if d:
            os.makedirs(d, exist_ok=True)
        with open(path, "a", encoding="utf-8") as fh:
            fh.write(json.dumps(record, sort_keys=True) + "\n")
    except OSError as e:
        if sys.stderr is not None:  # None would send this to stdout, the MCP channel
            print("[coord-mcp-shim] could not append to the shim log at %s: %s" % (path, e), file=sys.stderr)


def _annotate_provenance(response, door, rung1_cls, source):
    """Telemetry, not an instruction: `result._meta.coord_mcp_shim` names the
    door that served the call. `_meta` is the MCP-reserved slot for exactly
    this, so the response stays a valid JSON-RPC / MCP result."""
    result = response.get("result")
    if not isinstance(result, dict):
        return
    meta = result.get("_meta")
    if not isinstance(meta, dict):
        meta = {}
        result["_meta"] = meta
    meta["coord_mcp_shim"] = {"door": door, "rung1_failure": rung1_cls, "credential_source": source}


def _rung2(rpc_request, rung1_cls, rung1_detail, failure):
    """Re-issue `rpc_request` over the live device-authed door.

    Sources are probed in `rung2_credential_sources()` order; a 401 falls
    through to the next source (the ACTUAL coord-revive.sh mechanism - shape
    test, probe, fall through on coord's 401), and so does a connect-phase
    failure, since nothing was sent. Any OTHER failure - a non-401 status, a
    post-send transport error, a 200 that is not a JSON-RPC response - may
    mean coord received the frame, so the next source is tried ONLY for a
    read-only call; a write stops there with the verdict named, because
    re-issuing it on the next token is exactly the blind double-write this
    shim refuses everywhere else. (The script tries every source because it
    is a diagnostic probe sending `tools/list`; a write forwarder cannot.)

    On exhaustion the caller gets rung 1's error with its upstream body still
    intact in `data`, and the message now carries BOTH rungs' named verdicts -
    never "no output".
    """
    request_id = rpc_request.get("id")
    method = rpc_request.get("method")
    params = rpc_request.get("params")
    tool = params.get("name") if isinstance(params, dict) else None
    url = rung2_url()
    # Parse ONCE, inside a guard: `urlsplit` raises on `https://[::1`, `.port`
    # raises on `https://host:abc`, and `https://` yields no host at all. Each
    # is a malformed operator value, refused here as a door verdict rather
    # than as an exception escaping the process (see forward_rpc's guard).
    door_fault = None
    try:
        parts = urlsplit(url)
        host, port, path = parts.hostname, parts.port, parts.path
    except ValueError as e:
        door_fault = "MALFORMED_COORD_HTTP_URL (%s: %s; NOT sent)" % (type(e).__name__, str(e)[:120])
        host, port, path = None, None, ""
    if door_fault is None and not host:
        door_fault = "MALFORMED_COORD_HTTP_URL (no host; NOT sent)"
    # Host and port only - never `netloc`, which carries `user:pass@` when a
    # URL has userinfo, and this string reaches the log and stdout.
    door = "rung2:%s%s%s" % (host or "<unparseable>", (":%d" % port) if port else "", path)
    read_only = is_read_only_request(rpc_request)
    record = {
        "ts": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "event": "rung2",
        "id": request_id,
        "method": method,
        "tool": tool,
        "rung1_failure": rung1_cls,
        "rung1_detail": (rung1_detail or "")[:200],
        "rung1_http_status": failure.status,
        "failure_class": failure_class_for(rung1_cls),
        "door": door,
        "credential_source": None,
        "credential_len": None,
        "outcome": None,
        "verdicts": [],
    }
    verdicts = record["verdicts"]

    refusal = door_fault or refuse_forbidden_rung2_url(url)
    if refusal:
        verdicts.append("door: %s" % refusal)
        record["outcome"] = "door_refused"
        _log_shim_line(record)
        return _rung2_exhausted(failure, rung1_cls, rung1_detail, door, verdicts)

    declaration = rung2_declaration(rung1_cls)
    for source, token, why in rung2_credential_sources():
        if token is None:
            verdicts.append("%s: %s" % (source, why))
            continue
        try:
            status, raw = _post_rung2(url, token, rpc_request, declaration)
        except Rung2ConnectFailed as e:
            verdicts.append("%s: UNREACHABLE (%s; nothing sent)" % (source, e))
            continue
        except (OSError, http.client.HTTPException) as e:
            verdicts.append("%s: TRANSPORT_FAILED_AFTER_SEND (%s: %s%s)" % (
                source, type(e).__name__, str(e)[:120],
                _rung2_timeout_budget(e, "per-operation", RUNG2_CALL_TIMEOUT, "RUNG2_CALL_TIMEOUT")))
            if _stop_for_write(read_only, verdicts):
                break
            continue
        if status == 401:
            verdicts.append(
                "%s: DEVICE_JWT_UNAUTHORIZED (coord rejected it; device JWTs live ~4h so a "
                "stale static token is the normal cause - falling through)" % source
            )
            continue
        if not (200 <= status < 300):
            verdicts.append("%s: HTTP %d from the door" % (source, status))
            if _stop_for_write(read_only, verdicts):
                break
            continue
        decoded = _parse_jsonrpc(raw)
        if decoded is None:
            verdicts.append("%s: %s (HTTP %d without a JSON-RPC result)" % (source, HTTP_200_NOT_MCP, status))
            if _stop_for_write(read_only, verdicts):
                break
            continue
        # SERVED. The response id is coord's echo of ours; keep it as answered.
        _annotate_provenance(decoded, door, rung1_cls, source)
        record["credential_source"] = source
        record["credential_len"] = len(token)
        record["outcome"] = "served_error" if "error" in decoded else "served"
        _log_shim_line(record)
        return decoded

    record["outcome"] = "exhausted"
    _log_shim_line(record)
    return _rung2_exhausted(failure, rung1_cls, rung1_detail, door, verdicts)


def _stop_for_write(read_only, verdicts):
    """After a failure that may have reached coord: True (and say so) iff the
    frame is a write, which must not be re-issued on the next source."""
    if read_only:
        return False
    verdicts.append(
        "stopping: this is a WRITE and the frame may have reached coord, so no further "
        "source is tried - verify by read before retrying"
    )
    return True


def _rung2_exhausted(failure, rung1_cls, rung1_detail, door, verdicts):
    response = failure.response
    err = response.get("error")
    if isinstance(err, dict):
        err["message"] = "%s [coord-mcp-shim: rung-1 failure classified %s (%s); rung 2 (%s) did not serve it: %s]" % (
            err.get("message", ""), rung1_cls, rung1_detail, door, "; ".join(verdicts) or "no source",
        )
    return response


def write_line(obj, out=None):
    """Emit one JSON-RPC message, encoded UTF-8 regardless of console codepage.

    Goes through the binary buffer rather than the text wrapper, which CPython
    builds with the LOCALE codec (cp1252 on a Windows box) and which would raise
    UnicodeEncodeError the moment a payload stopped being pure ASCII.
    `json.dumps` defaults to `ensure_ascii=True` today, so this is belt and
    braces - but it means correctness no longer silently depends on that default
    staying put. Copied from `coord-mcp-proxy.py:386-398`.
    """
    stream = out if out is not None else sys.stdout.buffer
    stream.write(json.dumps(obj).encode("utf-8"))
    stream.write(b"\n")
    stream.flush()


def parse_error(message, request_id=None):
    """A JSON-RPC parse-error response (-32700)."""
    return {"jsonrpc": "2.0", "error": {"code": -32700, "message": message}, "id": request_id}


def is_notification(rpc_request):
    """A JSON-RPC notification carries NO `id` and MUST NOT be answered.

    Phase 0 (finding ea780049, trap 1) measured this: the runner's /coord-mcp
    door answers EVERY frame, so a shim that relays the door's answer to an
    id-less frame - `notifications/initialized` above all - emits a response the
    client never asked for and DESYNCS it. Absence of the key is the test, not a
    null id: `{"id": null}` is a malformed request, not a notification.
    """
    return isinstance(rpc_request, dict) and "id" not in rpc_request


def serve(stdin_buffer, stdout_buffer, forward):
    """The read loop. Copied from `coord-mcp-proxy.py:467-492`.

    Iterates the BINARY buffer and decodes UTF-8 by hand rather than iterating
    the text wrapper, which CPython builds with the LOCALE codec while the MCP
    client writes UTF-8 - the 2026-08-07 defect that silently mangled every
    non-ASCII character in every coord MCP write (an em dash reached coord as
    mojibake, and the mangled text is itself valid UTF-8, so nothing downstream
    could detect it).

    `errors="strict"` is deliberate: silently substituting U+FFFD would put the
    corruption back, just less legibly. A genuinely undecodable line answers
    with a parse error and the loop continues, so one bad frame never costs the
    session its coord transport.

    `forward` is injected so the selftest and the regression tests can drive
    this exact loop with no network.
    """
    for raw in stdin_buffer:
        try:
            line = raw.decode("utf-8", errors="strict")
        except UnicodeDecodeError as e:
            write_line(parse_error("Parse error: stdin is not valid UTF-8: %s" % e), stdout_buffer)
            continue

        line = line.strip()
        # Strip a BOM if present (PowerShell output on Windows). U+FEFF encodes
        # as EF BB BF in UTF-8 and is not whitespace, so .strip() misses it.
        line = line.lstrip("﻿")
        if not line:
            continue

        try:
            rpc_request = json.loads(line)
        except ValueError as e:
            write_line(parse_error("Parse error: %s" % e), stdout_buffer)
            continue

        if not isinstance(rpc_request, dict):
            write_line(parse_error("Parse error: frame is not a JSON object"), stdout_buffer)
            continue

        if is_notification(rpc_request):
            # Swallow it. See is_notification's docstring: answering desyncs the
            # client. The frame is still forwarded so the door observes it.
            try:
                forward(rpc_request)
            except Exception as e:  # noqa: BLE001 - a notification can never fail the session
                # Named on stderr rather than swallowed silently: a notification
                # has no reply channel, so this is the ONLY place its failure can
                # ever be seen. It must not become an in-band response.
                print("[coord-mcp-shim] notification %r failed: %s: %s"
                      % (rpc_request.get("method"), type(e).__name__, str(e)[:200]),
                      file=sys.stderr)
            continue

        write_line(forward(rpc_request), stdout_buffer)


# --------------------------------------------------------------------------
# selftest
# --------------------------------------------------------------------------

def selftest():
    """Exit 0 iff the interpreter, the JSON codec and the stdio framing work.

    Phase 3 uses this as the PROVISIONING gate, which is why it must not touch
    the network, the runner, or any credential: a runner that is down, a nonce
    that is evicted, and a box with no coord at all must all still pass. What it
    proves is that this interpreter can run this shim - nothing about coord.
    """
    import io

    failures = []

    def check(name, ok, detail=""):
        print(("PASS  " if ok else "FAIL  ") + name + ("" if ok else "\n        " + detail))
        if not ok:
            failures.append(name)

    # The codec, over the exact class of payload the 2026-08-07 defect mangled.
    sample = "em[—] arr[→] eac[é] cjk[日]"
    round_tripped = json.loads(json.dumps({"c": sample}))["c"]
    check("JSON codec round-trips non-ASCII", round_tripped == sample, repr(round_tripped))
    check(
        "json.dumps still emits pure ASCII (ensure_ascii intact)",
        all(ord(c) < 128 for c in json.dumps({"c": sample})),
    )

    # The framing, driven through the real loop with the network absent.
    frames = (
        b"\n"
        + b"\xef\xbb\xbf" + json.dumps({"jsonrpc": "2.0", "id": 1, "method": "ping"}).encode("utf-8") + b"\n"
        + json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}).encode("utf-8") + b"\n"
        + b'{"jsonrpc":"2.0","id":2,\xff\xfe bad}\n'
        + json.dumps({"jsonrpc": "2.0", "id": 3, "params": {"c": sample}}).encode("utf-8") + b"\n"
    )
    seen = []
    out = io.BytesIO()

    def stub(req):
        seen.append(req)
        return {"jsonrpc": "2.0", "id": req.get("id"), "result": {"ok": True}}

    serve(io.BytesIO(frames), out, stub)
    lines = [json.loads(x) for x in out.getvalue().split(b"\n") if x.strip()]

    check("a BOM-prefixed frame parses", any(r.get("id") == 1 for r in seen), repr(seen))
    # The notification WAS forwarded (it is in `seen`) but produced no result
    # frame. The only id-less line permitted on stdout is the -32700 for the
    # undecodable frame, whose id is genuinely unknowable.
    check(
        "an id-less notification is SWALLOWED (no result frame emitted)",
        any(r.get("method") == "notifications/initialized" for r in seen)
        and [r.get("id") for r in lines if "result" in r] == [1, 3],
        repr(lines),
    )
    check(
        "an undecodable line answers -32700 and the loop survives",
        any(r.get("error", {}).get("code") == -32700 for r in lines)
        and any(r.get("id") == 3 for r in lines),
        repr(lines),
    )
    check(
        "non-ASCII survives the stdin decode intact",
        any(r.get("params", {}).get("c") == sample for r in seen),
        repr(seen),
    )
    check("stdout frames are pure ASCII", all(b < 128 for b in out.getvalue()))

    # The two hard prohibitions, proven on the code path that enforces them.
    check(
        "the provision-session mint route is refused",
        refuse_forbidden_url("http://127.0.0.1:9876/coord-mcp/provision-session") is not None,
    )
    check(
        "a non-loopback host is refused",
        refuse_forbidden_url("https://coord.qontinui.io/mcp") is not None,
    )
    check(
        "the ordinary loopback door is allowed",
        refuse_forbidden_url(DEFAULT_URL) is None,
    )
    check(
        "a localhost spelling is normalized to 127.0.0.1 (check #14)",
        normalize_loopback("http://localhost:9876/coord-mcp") == DEFAULT_URL,  # runner-localhost-ok: FIXTURE for the normalizer, not a live call - this literal exists to prove the spelling is rewritten before any request
        normalize_loopback("http://localhost:9876/coord-mcp"),  # runner-localhost-ok: same fixture, printed only on failure
    )

    # Phase 2: the rung-1 failure classifier on SYNTHETIC inputs - no network,
    # no runner, no credential. Design decision 2's four clauses in order.
    bare_401 = json.dumps({"success": False, "error": "stale key", "code": "COORD_MCP_PROXY_UNAUTHORIZED"}).encode()
    check("clause 1: the BARE 401 (code, no layer) is runner-nonce BY CODE",
          classify_rung1_failure(401, bare_401, None)[0] == LAYER_RUNNER_NONCE)
    gone = json.dumps({"success": False, "code": "COORD_MCP_PROXY_AGENT_GONE", "layer": "coord-upstream"}).encode()
    check("clause 1 precedes clause 2: AGENT_GONE is runner-nonce even with a contradicting layer",
          classify_rung1_failure(401, gone, None)[0] == LAYER_RUNNER_NONCE)
    for layer in LAYERS:
        env_body = json.dumps({"success": False, "code": "SOMETHING_ELSE", "layer": layer, "cause": "x"}).encode()
        check("clause 2: layer=%s is read from the envelope" % layer,
              classify_rung1_failure(502, env_body, None)[0] == layer)
    check("clause 3: no status line at all is runner-transport",
          classify_rung1_failure(None, b"", "URLError: [Errno 111] Connection refused")[0] == LAYER_RUNNER_TRANSPORT)
    check("clause 3: an unusable credential file (nothing sent) is its own class",
          classify_rung1_failure(None, b"", "CredentialError: unreadable")[0] == RUNG1_CREDENTIAL_UNUSABLE)
    check("clause 4: an EMPTY 200 is HTTP_200_NOT_MCP",
          classify_rung1_failure(200, b"", None)[0] == HTTP_200_NOT_MCP)
    check("clause 4: a 200 with non-JSON-RPC JSON is HTTP_200_NOT_MCP",
          classify_rung1_failure(200, b'{"success": true}', None)[0] == HTTP_200_NOT_MCP)
    check("a 200 that IS a JSON-RPC response is not a failure",
          classify_rung1_failure(200, b'{"jsonrpc":"2.0","id":1,"result":{}}', None)[0] is None)
    check("an HTTP error with no code and no layer is unclassified (treated as coord-upstream)",
          classify_rung1_failure(503, b"<html>gateway</html>", None)[0] == UNCLASSIFIED)

    withheld = json.dumps({"jsonrpc": "2.0", "id": 1, "error": {
        "code": -32601, "message": "withheld",
        "data": {"code": PROXY_WITHHELD_CODE, "cause": "deliberate"}}}).encode()
    check("the proxy's withheld-tool 403 is runner-withheld and names its cause",
          classify_rung1_failure(403, withheld, None)
          == (RUNNER_WITHHELD, "code=%s cause=deliberate" % PROXY_WITHHELD_CODE))
    check("a cause outside the closed set is never quoted",
          classify_rung1_failure(403, withheld.replace(b"deliberate", b"free prose"), None)[1].endswith("cause=unrecognised"))
    check("a -32601 without the proxy's code stays unclassified",
          classify_rung1_failure(403, withheld.replace(PROXY_WITHHELD_CODE.encode(), b"OTHER"), None)[0] == UNCLASSIFIED)

    # The re-issue rule: unknown = write = not retried.
    write_call = {"method": "tools/call", "params": {"name": "coord_post_finding"}}
    read_call = {"method": "tools/call", "params": {"name": "coord_query_health"}}
    check("runner-nonce re-issues a WRITE", fallthrough_decision(LAYER_RUNNER_NONCE, write_call)[0])
    check("runner-transport re-issues a WRITE", fallthrough_decision(LAYER_RUNNER_TRANSPORT, write_call)[0])
    check("HTTP_200_NOT_MCP re-issues a WRITE", fallthrough_decision(HTTP_200_NOT_MCP, write_call)[0])
    check("coord-upstream does NOT re-issue a WRITE", not fallthrough_decision(LAYER_COORD_UPSTREAM, write_call)[0])
    check("coord-upstream DOES re-issue a READ", fallthrough_decision(LAYER_COORD_UPSTREAM, read_call)[0])
    check("unclassified does NOT re-issue a WRITE", not fallthrough_decision(UNCLASSIFIED, write_call)[0])
    check("runner-withheld does NOT re-issue a WRITE", not fallthrough_decision(RUNNER_WITHHELD, write_call)[0])
    check("runner-withheld DOES re-issue a READ", fallthrough_decision(RUNNER_WITHHELD, read_call)[0])
    check("tools/list is read-only", is_read_only_request({"method": "tools/list"}))
    check("an unknown tool name is a WRITE", not tool_name_is_read("coord_frobnicate"))
    check("`_can` does not match `coord_cancel_continuation` (token runs, not substrings)",
          tool_name_is_read("coord_can") and not tool_name_is_read("coord_cancel_continuation"))
    check("`_status` does not make `coord_report_status` a read",
          not tool_name_is_read("coord_report_status") and tool_name_is_read("coord_gate_status"))
    for name in ("coord_memory_record", "coord_register_gate", "coord_declare_intent", "coord_work_unit_upsert",
                 "coord_write_prompt_document", "coord_send_message", "coord_attest_gate"):
        check("%s is a write" % name, not tool_name_is_read(name))

    # The caller-session id (rung 1's X-Coord-Caller-Session), under a
    # temporarily patched environment - no network, no credential.
    saved = {n: os.environ.get(n) for n in CALLER_SESSION_ENV}
    good = "0f3c2a1b-4d5e-4f60-8a7b-9c0d1e2f3a4b"
    try:
        for n in CALLER_SESSION_ENV:
            os.environ.pop(n, None)
        check("caller_session_id: unset -> None (header omitted)", caller_session_id() is None)
        os.environ["CLAUDE_CODE_SESSION_ID"] = good
        check("caller_session_id: a valid id is taken", caller_session_id() == good, repr(caller_session_id()))
        os.environ["QONTINUI_AGENT_SESSION_ID"] = "not-a-uuid"
        check("caller_session_id: junk ahead of a valid id falls through to it",
              caller_session_id() == good, repr(caller_session_id()))
        os.environ.pop("CLAUDE_CODE_SESSION_ID")
        check("caller_session_id: junk alone -> None", caller_session_id() is None, repr(caller_session_id()))
        os.environ["QONTINUI_AGENT_SESSION_ID"] = good + "\n"
        check("caller_session_id: a trailing newline -> None", caller_session_id() is None, repr(caller_session_id()))
    finally:
        for n, v in saved.items():
            if v is None:
                os.environ.pop(n, None)
            else:
                os.environ[n] = v

    # Rung 2's door rule and shape test.
    check("rung 2: https to any host is allowed", refuse_forbidden_rung2_url("https://coord.qontinui.io/mcp") is None)
    check("rung 2: http to a LOOPBACK stub is allowed (test seam)", refuse_forbidden_rung2_url("http://127.0.0.1:1234/mcp") is None)
    check("rung 2: http to a NON-loopback host is refused", refuse_forbidden_rung2_url("http://coord.qontinui.io/mcp") is not None)
    check("rung 2: the mint route is refused", refuse_forbidden_rung2_url("https://x/coord-mcp/provision-session") is not None)
    check("jwt_shaped: three dot-separated parts", jwt_shaped("aaa.bbb.ccc") and not jwt_shaped("aaa.bbb") and not jwt_shaped("a a.b.c"))

    # --describe: shape only, never a value (plan 2026-11-09-inspecting-a-coord-mcp-shim-...)
    import io as _io
    import contextlib as _ctx
    import tempfile as _tf
    _nonce1, _nonce2, _dflt = "N0NCE-aaaa1111bbbb", "KEY-cccc2222dddd", "DEFAULTNONCE-eeee3333"
    _fixtures = {
        "shim": {"url": "http://127.0.0.1:9876/coord-mcp", "ttl": 5, "ok": True, "x": None,
                 "headers": {"Authorization": "Bearer " + _nonce1, "X-Coord-Mcp-Proxy-Key": _nonce2}},
        "mcp": {"mcpServers": {"coord-mcp": {"type": "http", "url": "http://127.0.0.1:9876/coord-mcp",
                "headers": {"Authorization": "Bearer ${QONTINUI_COORD_MCP_NONCE_K:-" + _dflt + "}"}}}},
    }
    with _tf.TemporaryDirectory() as _d:
        for _name, _doc in _fixtures.items():
            _p = os.path.join(_d, _name + ".json")
            with open(_p, "w", encoding="utf-8") as _f:
                json.dump(_doc, _f)
            _buf = _io.StringIO()
            with _ctx.redirect_stdout(_buf):
                _rc = describe(_p)
            _out = _buf.getvalue()
            check("describe %s: exits 0" % _name, _rc == 0)
            check("describe %s: no leaf value appears" % _name,
                  not any(v in _out for v in (_nonce1, _nonce2, _dflt, "127.0.0.1", "Bearer ")))
        _buf = _io.StringIO()
        with _ctx.redirect_stdout(_buf):
            describe(os.path.join(_d, "shim.json"))
        _o = _buf.getvalue()
        check("describe shim: headers.Authorization and X-Coord-Mcp-Proxy-Key are key paths",
              '"Authorization": "<str len=' in _o and '"X-Coord-Mcp-Proxy-Key": "<str len=' in _o)
        _buf = _io.StringIO()
        with _ctx.redirect_stdout(_buf):
            describe(os.path.join(_d, "mcp.json"))
        _o = _buf.getvalue()
        check("describe mcp: env ref names VAR and the default's length only",
              "QONTINUI_COORD_MCP_NONCE_K default_len=%d" % len(_dflt) in _o)
        _bad = os.path.join(_d, "bad.json")
        with open(_bad, "w", encoding="utf-8") as _f:
            _f.write('{"secret": "' + _nonce1 + '" oops')
        _ebuf, _obuf = _io.StringIO(), _io.StringIO()
        with _ctx.redirect_stderr(_ebuf), _ctx.redirect_stdout(_obuf):
            _rc = describe(_bad)
        check("describe: non-JSON exits non-zero and echoes none of the bytes",
              _rc != 0 and _nonce1 not in _ebuf.getvalue() + _obuf.getvalue())
        _ebuf, _obuf = _io.StringIO(), _io.StringIO()
        with _ctx.redirect_stderr(_ebuf), _ctx.redirect_stdout(_obuf):
            _rc = describe(os.path.join(_d, "missing.json"))
        check("describe: an unreadable path exits non-zero", _rc != 0)

    print()
    if failures:
        print("SELFTEST: %d FAILED -> %s" % (len(failures), failures))
        return 1
    print("SELFTEST: all passed")
    return 0


# --------------------------------------------------------------------------
# argv
# --------------------------------------------------------------------------

USAGE = """usage: coord-mcp-shim.py --credential <abs path to credential file>
       coord-mcp-shim.py --credential <path> --print-door <outfile>
       coord-mcp-shim.py --credential <path> --describe
       coord-mcp-shim.py --selftest

A stdio MCP server forwarding to the runner's loopback /coord-mcp door, with
the credential re-read on every request (rung 1), and re-issuing the call over
POST ${COORD_HTTP_URL}/mcp with a device JWT from $COORD_DEVICE_JWT then
~/.qontinui/coord-device-jwt when rung 1 provably did not reach coord (rung 2).
NO credential may be passed on argv - only a path to a runner-owned file.

--print-door reads the credential ONCE, exactly as rung 1 would, writes its
headers to <outfile> (mode 0600, one `Name: value` line each - curl's `-H @file`
grammar) and prints ONLY the loopback url on stdout. Exit 0 printed, 3 the
credential is unusable or refused (named on stderr), 4 the OUTPUT file could
not be created or written (a local fault, not a credential verdict), 2 usage.
It is how
coord-revive.sh's `call`/`tools` ride a stdio-shim .mcp.json without a second
copy of the credential grammar."""


_ENV_REF_RE = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}")


def describe_value(value):
    """The type descriptor of one JSON value. A leaf NEVER contributes its value:
    a string is its length, and a `${VAR}` / `${VAR:-default}` reference inside
    it is named by VAR and the default's LENGTH only (the `.mcp.json` header
    values are `${QONTINUI_COORD_MCP_NONCE_<K>:-<nonce>}`, so the default IS
    the nonce)."""
    if isinstance(value, dict):
        return {k: describe_value(v) for k, v in value.items()}
    if isinstance(value, list):
        return [describe_value(v) for v in value]
    if value is None:
        return "<null>"
    if isinstance(value, bool):
        return "<bool>"
    if isinstance(value, int):
        return "<int>"
    if isinstance(value, float):
        return "<float>"
    if isinstance(value, str):
        refs = _ENV_REF_RE.findall(value)
        if refs:
            parts = [
                name if default is None else "%s default_len=%d" % (name, len(default))
                for name, default in ((m[0], (m[1] if "${%s:-" % m[0] in value else None)) for m in refs)
            ]
            return "<str len=%d env_ref %s>" % (len(value), "; ".join(parts))
        return "<str len=%d>" % len(value)
    return "<%s>" % type(value).__name__


def describe(credential_path):
    """`--describe`: the SHAPE of a JSON credential file, no values. Answers
    "what is in this file?" so no session ever needs an ad-hoc redaction (a
    top-level-only mask printed the nested `headers` nonce on five recorded
    occasions; plan `2026-11-09-inspecting-a-coord-mcp-shim-credential-file-
    prints-the-proxy-nonce-into-the-transcript`).

    Parses the RAW file: it never calls `load_credential`, never drops a header
    and never expands a reference. Every leaf at any depth becomes a type
    descriptor; keys are kept. Exit 0 printed, 3 unreadable or not JSON - named
    WITHOUT echoing any of the file's bytes (a JSON error's message can quote
    them, so only its class and position are reported).
    """
    try:
        with open(credential_path, "rb") as f:
            raw = f.read()
    except OSError as e:
        print("--describe: cannot read the file (%s)" % type(e).__name__, file=sys.stderr)
        return 3
    try:
        doc = json.loads(raw.decode("utf-8"))
    except (ValueError, UnicodeDecodeError) as e:
        where = ""
        if isinstance(e, json.JSONDecodeError):
            where = " at line %d column %d" % (e.lineno, e.colno)
        print("--describe: not JSON (%s%s); no bytes echoed" % (type(e).__name__, where), file=sys.stderr)
        return 3
    try:
        print(json.dumps(describe_value(doc), indent=2, sort_keys=True))
    except RecursionError:
        print("--describe: nested too deeply to describe; no bytes echoed", file=sys.stderr)
        return 3
    return 0


def print_door(credential_path, out_path):
    """`--print-door`: rung 1's door, handed to a non-Python caller. Returns an exit code:
    0 printed, 3 the credential is unusable or refused, 4 the output file could
    not be created or written (local, NOT a credential verdict).

    One parser, not two: coord-revive.sh's `call`/`tools` verbs used to ride
    only a PROXY-shaped `.mcp.json`, so on every session the runner provisions
    with this shim they exited NO_PROXY_CONFIG (plan
    `2026-10-01-coord-revive-call-cannot-ride-a-stdio-shim-mcp-json`). Rather
    than a third copy of `load_credential`'s grammar in bash, the caller asks
    THIS function - so the url normalisation, the loopback/provision-session
    refusal and the header allowlist are the ones rung 1 itself applies.

    The nonce never reaches stdout or argv: the headers go to `out_path`,
    created 0600, for `curl -H @file`. stdout carries the url alone - a
    loopback address, not a secret. `X-Coord-Caller-Session` is NOT written
    (`load_credential` never copies it out of the file); the caller derives
    and appends its own, as rung 1's `_post` does.
    """
    try:
        url, headers = load_credential(credential_path)
        # curl's header-file grammar is one header per LINE, so a CR or LF in a
        # value is an injected header, not a value. Refused, never sanitised.
        for name, value in headers.items():
            if "\r" in value or "\n" in value:
                raise CredentialError(
                    "credential file %r: header %s carries a CR/LF - refusing to "
                    "stage it (a line break in a header file is a second header)"
                    % (credential_path, name)
                )
    except CredentialError as e:
        print("coord-mcp-shim --print-door: %s" % e, file=sys.stderr)
        return 3
    try:
        fd = os.open(out_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    except OSError as e:
        print(
            "coord-mcp-shim --print-door: cannot create %r (%s) - LOCAL fault, says "
            "nothing about coord or the credential" % (out_path, type(e).__name__),
            file=sys.stderr,
        )
        return 4
    try:
        # O_CREAT's mode applies only to a NEW file; an existing one keeps its
        # bits, so tighten it explicitly before a byte of the nonce lands.
        try:
            os.chmod(out_path, 0o600)
        except OSError:
            pass
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as fh:
            for name, value in headers.items():
                fh.write("%s: %s\n" % (name, value))
    except OSError as e:
        print(
            "coord-mcp-shim --print-door: cannot write %r (%s) - LOCAL fault, says "
            "nothing about the credential" % (out_path, type(e).__name__),
            file=sys.stderr,
        )
        return 4
    print(url)
    return 0


def parse_args(argv):
    """Return `("selftest", None)`, `("serve", credential_path)` or
    `("print-door", (credential_path, out_path))`.

    Raises SystemExit(2) with a named reason on anything else. In particular a
    `--credential` value that is not a readable existing file is REFUSED rather
    than treated as a literal credential: that refusal is what makes "no
    credential on argv" mechanical instead of a convention.
    """
    if not argv:
        print(USAGE, file=sys.stderr)
        raise SystemExit(2)
    if argv[0] in ("-h", "--help"):
        print(USAGE)
        raise SystemExit(0)
    if argv[0] == "--selftest":
        if len(argv) > 1:
            print("--selftest takes no further arguments", file=sys.stderr)
            raise SystemExit(2)
        return "selftest", None
    if argv[0] == "--credential":
        out_path = None
        describe_only = len(argv) == 3 and argv[2] == "--describe"
        if describe_only:
            pass
        elif len(argv) == 4 and argv[2] == "--print-door":
            out_path = argv[3]
            if not out_path:
                print("--print-door takes exactly one value: an output path", file=sys.stderr)
                raise SystemExit(2)
        elif len(argv) != 2:
            print("--credential takes exactly one value: a path (optionally followed by --print-door <outfile> or --describe)", file=sys.stderr)
            raise SystemExit(2)
        path = argv[1]
        if env_ref_present(path):
            # Claude Code expands `${NAME:-default}` in `args` before exec, so a
            # reference reaching here is one it could not expand. Resolve it from
            # this process's environment (the same one), or name it - never
            # report it as a generic "not a file".
            try:
                path = expand_env_ref(path)
            except EnvRefError as e:
                print("--credential: %s" % e, file=sys.stderr)
                raise SystemExit(2)
        if not os.path.isfile(path):
            print(
                "--credential must name a READABLE EXISTING FILE, not a credential "
                "value. %r is not a file, so it was refused unsent - a nonce must "
                "never reach a process listing (security-and-autonomy credential "
                "hygiene)." % (path[:12] + "..." if len(path) > 12 else path),
                file=sys.stderr,
            )
            raise SystemExit(2)
        if describe_only:
            return "describe", path
        if out_path is not None:
            return "print-door", (path, out_path)
        return "serve", path
    print(USAGE, file=sys.stderr)
    raise SystemExit(2)


def main(argv=None):
    # Check #42: this file can write to a console and carries characters cp1252
    # has no byte for (U+2014/U+2192/U+65E5 in the selftest's data literal). On
    # the operator box `sys.stdout.encoding` IS cp1252, so one of them reaching
    # an output call raises UnicodeEncodeError and replaces this run's verdict
    # with a traceback AFTER the work is already done.
    #
    # At the TOP of the entry point, before any output: the --help and
    # argument-error paths print above everything else. Nothing at MODULE scope
    # writes in this file, which is what makes this placement sufficient.
    #
    # errors="replace" rather than something stricter: a mangled glyph costs
    # legibility, a raised exception costs the whole run.
    for _stream in (sys.stdout, sys.stderr):
        _reconfigure = getattr(_stream, "reconfigure", None)
        if _reconfigure is None:
            continue
        try:
            _reconfigure(encoding="utf-8", errors="replace")
        except (ValueError, OSError):
            pass

    mode, credential_path = parse_args(sys.argv[1:] if argv is None else argv)
    if mode == "selftest":
        return selftest()
    if mode == "print-door":
        return print_door(*credential_path)
    if mode == "describe":
        return describe(credential_path)

    cache_ancestor_chain()

    # A credential fault at launch is NOT fatal. A dead shim leaves the session
    # coord-less for its whole life with no recovery, while a live one that
    # re-reads per call self-heals the moment the runner rewrites the file -
    # which is the entire property this shim is built for.
    try:
        load_credential(credential_path)
    except CredentialError as e:
        print(
            "[coord-mcp-shim] credential not usable at launch: %s\n"
            "[coord-mcp-shim] serving anyway - it is re-read on every request, so a "
            "rewrite recovers with no reconnect." % e,
            file=sys.stderr,
        )

    try:
        serve(sys.stdin.buffer, sys.stdout.buffer, lambda req: forward_rpc(credential_path, req))
    except KeyboardInterrupt:
        return 0
    return 0


if __name__ == "__main__":
    sys.exit(main())
