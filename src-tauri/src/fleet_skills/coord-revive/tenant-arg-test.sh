#!/usr/bin/env bash
# Self-test for /coord-revive's SESSION TENANT on its two credential mints -- plan
# 2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential, P3 (the
# runner's get_coord_device_token) and P5a (coord's POST /agents/credential).
#
# WHAT IT ASSERTS. Every case runs the real cascade against ONE stub that plays
# both the runner (GET /health, GET /control/sessions/info, POST
# /ui-bridge/invoke/*) and coord (POST /mcp, POST /agents/credential), and reads
# back the request bodies the stub recorded:
#
#   (t1) $QONTINUI_TENANT_ID=B, a P3 runner      -> invoke body {"args":{"tenantId":B}}, L4 LIVE
#   (t2) no env; the census row for $QONTINUI_TERMINAL_ID says B
#                                                -> tenantId B, source named "tenancy.row"
#   (t3) the census row names no tenant but the credential is resolved to C
#                                                -> tenantId C, source "tenancy.credential"
#   (t4) the census has NO tenancy block (a build predating it), P3 runner
#                                                -> body {}, the 409 surfaces as
#                                                   RUNNER_MINT_TENANT_REQUIRED naming
#                                                   tenancy_block_absent, never
#                                                   RUNNER_SIGNED_OUT, and the
#                                                   default-slot websocket door is NOT asked
#   (t5) a runner that IGNORES tenantId answers A's token when B was asked
#                                                -> RUNNER_MINT_WRONG_TENANT, L4 not LIVE
#   (t6) no tenant known on a single-slot runner -> body {}, L4 LIVE (today's call)
#   (t7) L5 with $QONTINUI_TENANT_ID=B           -> credential body carries tenant_id B
#   (t8) L5 with no tenant, coord in `live` mode -> 422 tenant_ambiguous surfaces as
#                                                   BOOTSTRAP_TENANT_AMBIGUOUS naming the remedy
#
# L4 SOURCE 3 (the in-process nonce mint, POST /coord-mcp/provision-session, P2):
#   (n1) tenant B, a P2 runner pins the nonce    -> provision body carries tenant B,
#                                                   coord_query_identity over it names B,
#                                                   VERDICT LIVE transport=loopback-proxy-minted
#   (n2) tenant B, a runner that ignores the field mints for A
#                                                -> NONCE_MINT_WRONG_TENANT, not LIVE
#   (n3) tenant B, the identity read-back fails  -> NONCE_MINT_UNVERIFIED_TENANT, not LIVE
#   (n4) 403 COORD_MCP_PROVISION_TENANT_NOT_PAIRED -> NONCE_MINT_TENANT_NOT_PAIRED
#   (n5) 403 COORD_MCP_PROVISION_TENANT_WORKDIR_DECLARES_OTHER
#                                                -> NONCE_MINT_TENANT_WORKDIR_DECLARES_OTHER
#   (n6) 503 COORD_MCP_PROVISION_CREDENTIAL_STORE_UNREADABLE
#                                                -> NONCE_MINT_TENANT_UNKNOWN
#   (n7) no tenant known                         -> body {cwd} only, LIVE, and the LIVE
#                                                   names the acting tenant it read
#
# REVIEW ROUND (W1-W4, S2):
#   (w1) a named tenant answered 2xx null        -> RUNNER_MINT_TENANT_NOT_PAIRED
#   (w2) L5 400 tenant_not_bound                 -> BOOTSTRAP_TENANT_NOT_BOUND (stale var named)
#   (w3) $QONTINUI_RUNNER_URL unset              -> the census and the mint go to the port in
#                                                   $QONTINUI_RUNNER_API_PORT (a non-9876 stub)
#   (w4) every LIVE names its tenant; L5 checks the minted token's claim
#        (legacy coord -> BOOTSTRAP_WRONG_TENANT, claimless -> BOOTSTRAP_UNVERIFIED_TENANT)
#   (c1) TWO runners: the spawning runner A ($QONTINUI_RUNNER_API_PORT) lists the
#        terminal with tenant B but cannot mint; a SIBLING runner B (named by a
#        sibling .mcp.json) 404s the census and ignores tenant arguments
#                                                -> the session tenant stays B (never
#                                                   re-read from the sibling), both mints
#                                                   are WRONG_TENANT, never LIVE
#   (x1) a named tenant, the runner answers 401 DEVICE_TOKEN_EXPIRED
#                                                -> RUNNER_MINT_EXPIRED, never TENANT_NOT_PAIRED /
#                                                   SIGNED_OUT, the websocket door is NOT asked,
#                                                   and the cascade falls through to L5 LIVE
#   (x2) the same 401 on a tenant-less call      -> RUNNER_MINT_EXPIRED, not RUNNER_SIGNED_OUT
#   (x3) an older build returns an EXPIRED token as a success
#                                                -> RUNNER_MINT_EXPIRED, the token is NOT sent
#   (x4) the 401 on get_access_token_for_websocket -> RUNNER_MINT_EXPIRED
#   (s2) TERMINAL_ID unset, census non-200, census status != ok, malformed
#        $QONTINUI_TENANT_ID, row outranks credential, RUNNER_MINT_TENANT_INVALID,
#        and base64url `-`/`_` + every padding length in the claim decode
#
# THE RUNNER CONTRACT, modelled rather than assumed (plan
# 2026-10-05-fleet-scripts-act-for-an-unnamed-tenant-on-a-multi-bound-device
# Phase 3). qontinui-runner's InvokeRequestBody has ONE field, `args` (serde
# default {}), and DROPS every top-level key (a runner carrying that plan's
# Phase 7 refuses a top-level tenantId with 400 tenant_misplaced instead; this
# stub models the older, dropping runner, which is the harder case for a
# caller - a wrong-slot token rather than a refusal). This stub reads the tenant ONLY
# from body["args"] -- (k0) proves it does -- so a script that sends
# {"tenantId":…} at the top level makes a tenant-less call here exactly as it
# does against the real runner. The previous stub read the top-level key and was
# green against that defect. Mutant "send the tenant at the TOP level" proves
# the suite now reds on it.
#
# WHOSE door (same plan): every LIVE bearer door names its acting tenant by slug
# and id (the stub's coord answers coord_query_identity over a bearer with the
# claim's tenant and slugs alpha/beta/gamma), and prints
# `TENANT DIFFERS from expected <slug> (<id>)` when it acts for a tenant other
# than the session's:
#   (e1) a STATIC $COORD_DEVICE_JWT claiming A, session tenant B -> LIVE, and
#        TENANT DIFFERS from expected beta (B); the same token with session
#        tenant A is the negative control (no DIFFERS line)
#   (e2) no expected tenant -> the TENANT line says so, and no DIFFERS line
#   (e3) the identity read fails -> the acting tenant is the token's claim and
#        its slug reads `slug UNKNOWN`, never a guess
#
#   (e4) L3's acting bearer and (e5) L6's web-host token are named too, from the
#        token's own claim only (neither is spent on a coord identity read), with
#        TENANT DIFFERS against the session tenant and a same-tenant control
#
# THE DISCHARGE (last section): staged copies of coord-revive.sh with the tenant
# dropped from the invoke body, the wrong-tenant check deleted, the L5 tenant_id
# dropped, the nonce mint's tenant dropped, its identity verification skipped,
# and its tenant refusals collapsed must each redden a re-run. So must L6
# ignoring its override, which only the origin sentinel below can see. Every
# staged copy sits exactly three directories below $SANDBOX, behind the shared
# staging control; the isolation helper's STAGED COPIES says why.
#
# ISOLATION. Every run of the subject is `env -i` with an explicit allow-list:
# the shared PINNED_ENV that scripts/lib/coord-revive-test-isolation.sh builds
# -- its header says what it carries and keeps out, the three URL pins and an
# empty curl config among them -- plus this suite's own entries: a throwaway
# $HOME, $USERPROFILE and $CLAUDE_CONFIG_DIR, $QONTINUI_ROOT at the sandbox
# (one link to this repo's scripts/), the mint knobs, and each case's own
# assignments. The (w3) and (c1) runs leave $QONTINUI_RUNNER_URL out altogether,
# which is the condition they test. Until plan
# 2026-11-15-coord-revive-tenant-arg-and-interrupt-verdict-suites-pin-by-name-read-no-origins-and-stage-copies-one-level-shallow
# run_case unset seven variables by name and passed everything else through.
# Measured then, under a caller environment built to provoke it, every
# assertion passed while $BASH_ENV was sourced inside the subject 45 times, the
# caller's $CURL_HOME/.curlrc was obeyed, and the timing file, the
# guard-decision log and the capability-negative ledger were written in the
# caller's directories. Its staged copies resolved their helpers on
# $TMPDIR/scripts, where a planted envelope.sh was sourced while every
# assertion passed. The helper's origin sentinel now reads every run and
# fails one that names an origin other than the dead port or this suite's
# stubs. No token is printed: the stub's tokens are unsigned fixtures.

set -u

HERE="$(cd -P "$(dirname "$0")" && pwd)"
SCRIPT="${MC_SUBJECT:-$HERE/coord-revive.sh}"
REPO_ROOT="$(cd -P "$HERE/../../.." && pwd)"
PASS=0
FAIL=0
FAILED_CASES=()

[ -r "$SCRIPT" ] || { echo "FATAL: $SCRIPT not readable"; exit 1; }
# The pinned environment and the origin sentinel, shared with the other suites
# that run coord-revive.sh. Without it the subject cannot be isolated, so the
# suite refuses rather than run it.
ISOLATION_LIB="$REPO_ROOT/scripts/lib/coord-revive-test-isolation.sh"
# shellcheck source=/dev/null
. "$ISOLATION_LIB" || { echo "FATAL: cannot source $ISOLATION_LIB (resolved from HERE=$HERE), so the subject cannot be isolated"; exit 1; }
# The suite's own python -- the stubs and mkjwt, all stdlib-only -- runs with
# -I, so a caller's PYTHON* variables and its cwd never join sys.path.
PY="$(command -v python3 || command -v python || true)"
[ -n "$PY" ] || { echo "FATAL: no python3/python for the stub"; exit 1; }
# The stubs run under fixture_launch so they die with this suite however the
# suite dies (plan 2026-11-10-guard-suite-fixtures-die-with-a-cancelled-ci-job).
# A copy of this skill dir outside the repo has no scripts/lib: fail, never
# fall back to a raw `&` launch.
[ -r "$REPO_ROOT/scripts/lib/fixture-port.sh" ] || { echo "FATAL: no scripts/lib/fixture-port.sh under $REPO_ROOT (this suite runs from the qontinui-claude-config checkout only)"; exit 1; }
# shellcheck source=../../../scripts/lib/fixture-port.sh
. "$REPO_ROOT/scripts/lib/fixture-port.sh"

ok()  { PASS=$((PASS + 1)); echo "ok    $1"; }
bad() { FAIL=$((FAIL + 1)); FAILED_CASES+=("$1"); echo "FAIL  $1"; }
assert_eq() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1 (want '$2', got '$3')"; fi; }
assert_has() { case "$3" in *"$2"*) ok "$1" ;; *) bad "$1 (missing '$2')" ;; esac; }
assert_lacks() { case "$3" in *"$2"*) bad "$1 (found '$2')" ;; *) ok "$1" ;; esac; }
# hdr <label>: print a section header and name the runs under it for the origin
# sentinel -- "(t1) ..." names them t1.
CUR=""
hdr() { CUR="${1%%)*}"; CUR="${CUR#(}"; echo "== $1"; }

SANDBOX="$(mktemp -d)" || { echo "FATAL: mktemp -d failed"; exit 1; }
STUB_PID=""; STUB_B_PID=""
# Links come off first, never recursed through: see the helper's make_link.
cleanup() {
  [ -n "$STUB_PID" ] && kill "$STUB_PID" 2>/dev/null
  [ -n "$STUB_B_PID" ] && kill "$STUB_B_PID" 2>/dev/null
  isolation_unlink_all
  rm -rf "$SANDBOX"
}
trap cleanup EXIT

FAKE_HOME="$SANDBOX/home"; mkdir -p "$FAKE_HOME/.qontinui"
mkdir -p "$FAKE_HOME/.qontinui/runner"
# The handshake secret is resolved PER ORIGIN from the runner's breadcrumb
# record (scripts/coord-provision-nonce.sh, #993): a schema-2 record whose .port
# is the stub's port names the per-port key file. write_stub_breadcrumb runs
# once each stub has reported its port.
# The secret is PER PORT, and each stub accepts only its own: a helper that
# reused one origin's key for the next would be refused rather than silently
# served (#993's central property; the reviewer's caching mutant).
write_stub_breadcrumb() {
  local port="$1" key="$FAKE_HOME/.qontinui/runner-loopback-key-$1"
  printf 'stub-loopback-key-%s\n' "$port" > "$key"
  printf '{\n  "schema": 2,\n  "port": %s,\n  "pid": 4242,\n  "started_at_ms": 1789000000000,\n  "primary": false,\n  "loopback_key_path": "%s"\n}\n' \
    "$port" "$key" > "$FAKE_HOME/.qontinui/runner/api-port-$port.json"
}
printf '{"device_id":"11111111-1111-4111-8111-111111111111"}\n' > "$FAKE_HOME/.qontinui/machine.json"
ROOT="$SANDBOX/root"; mkdir -p "$ROOT/qontinui-claude-config"
make_link "$ROOT/qontinui-claude-config/scripts" "$REPO_ROOT/scripts"
# Where a staged lone copy's resolver looks first: every copy sits exactly
# three directories below $SANDBOX (see the discharge), so its rungs 1 and 2
# land here.
make_link "$SANDBOX/scripts" "$REPO_ROOT/scripts"
# THE PINNED ENVIRONMENT -- with what run_case adds per run, the WHOLE
# environment the subject sees (the header's ISOLATION says why). The shared
# part, the dead port included, comes from the isolation helper.
isolation_init "$SANDBOX"
DEAD="$ISOLATION_DEAD"
PINNED_ENV+=(
  HOME="$FAKE_HOME" USERPROFILE="$FAKE_HOME" CLAUDE_CONFIG_DIR="$FAKE_HOME/cc"
  QONTINUI_ROOT="$ROOT"
  COORD_REVIVE_NO_MINT=1 COORD_REVIVE_PROBE_TIMEOUT=5 COORD_REVIVE_MINT_TIMEOUT=10
)
TA="aaaaaaaa-0000-4000-8000-00000000000a"
TB="bbbbbbbb-0000-4000-8000-00000000000b"
TC="cccccccc-0000-4000-8000-00000000000c"

MODE_DIR="$SANDBOX/mode"; mkdir -p "$MODE_DIR"
setmode() { printf '%s' "$2" > "$MODE_DIR/$1"; }
cat > "$SANDBOX/stub.py" <<'PYEOF'
import base64, json, os, sys, time
from http.server import BaseHTTPRequestHandler, HTTPServer

MODE_DIR, LOG = sys.argv[1], sys.argv[2]


def mode(name, default=""):
    try:
        with open(os.path.join(MODE_DIR, name), encoding="utf-8") as fh:
            return fh.read().strip()
    except OSError:
        return default


# The runner's typed expired-credential refusal (plan
# 2026-10-09-runner-credential-expires-when-coord-is-down-across-its-only-refresh-window):
# HTTP 401, success:false, the stable DEVICE_TOKEN_EXPIRED: prefix, wrapped by
# the invoke proxy's own prefix exactly as the other refusals are.
EXPIRED_ERR = ("invoke proxy: in-process invoke of '%s' refused: DEVICE_TOKEN_EXPIRED: "
               "the device token expired at 2026-10-09T00:35:23Z (coordCredential=expired, cta=sign_in)")


def b64(obj):
    return base64.urlsafe_b64encode(json.dumps(obj).encode()).decode().rstrip("=")


TA = "aaaaaaaa-0000-4000-8000-00000000000a"
TB = "bbbbbbbb-0000-4000-8000-00000000000b"
TC = "cccccccc-0000-4000-8000-00000000000c"


def bearer_claim(h):
    try:
        seg = h.split("Bearer ", 1)[1].strip().split(".")[1]
        seg += "=" * (-len(seg) % 4)
        return json.loads(base64.urlsafe_b64decode(seg)).get("tenant_id")
    except Exception:
        return None


def token(tenant):
    # `token_exp_offset`: seconds from now; negative mints an EXPIRED token.
    exp = int(time.time()) + int(mode("token_exp_offset", "3600"))
    payload = {"sub_type": "device", "exp": exp}
    if tenant:
        payload["tenant_id"] = tenant
    # `claim_pad`: a filler that puts base64url `-` and `_` into the payload
    # segment and moves its length through every value mod 4.
    pad = mode("claim_pad", "")
    if pad != "":
        payload["f"] = "??~~" * 3 + "x" * int(pad)
    seg = b64(payload)
    with open(os.path.join(MODE_DIR, "last_payload_segment"), "w", encoding="utf-8") as fh:
        fh.write(seg)
    return "%s.%s.sig" % (b64({"alg": "none"}), seg)


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _send(self, code, payload):
        body = json.dumps(payload).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _log(self, raw):
        with open(LOG, "a", encoding="utf-8") as fh:
            fh.write("%s %s %s\n" % (self.command, self.path, raw.decode("utf-8", "replace")))

    def do_GET(self):
        self._log(b"")
        if self.path.startswith("/health"):
            self._send(200, {"frontendReady": True, "frontendState": "ready", "buildId": "stub-build"})
            return
        if self.path.startswith("/control/sessions/info"):
            census = mode("census", "none")
            row = {"identity": {"terminalId": "term-1", "claudeSessionId": "s"}, "available": True}
            if census == "row":
                row["tenancy"] = {"row": {"tenantId": mode("row_tenant")}, "credential": {"status": "unknown", "tenantId": None, "reason": "no_session_nonce"}}
            elif census == "credential":
                row["tenancy"] = {"row": {"tenantId": None}, "credential": {"status": "resolved", "tenantId": mode("cred_tenant"), "slot": "tenant"}}
            elif census == "both":
                row["tenancy"] = {"row": {"tenantId": mode("row_tenant")}, "credential": {"status": "resolved", "tenantId": mode("cred_tenant"), "slot": "tenant"}}
            elif census == "no-tenancy":
                pass
            elif census == "down":
                self._send(503, {"error": "census down"})
                return
            elif census == "unavailable":
                self._send(200, {"success": True, "data": {"status": "unavailable", "reason": "lifecycle_store_unavailable", "sessions": []}})
                return
            else:
                self._send(404, {"error": "not found"})
                return
            other = {"identity": {"terminalId": "term-other"}, "tenancy": {"row": {"tenantId": "dddddddd-0000-4000-8000-00000000000d"}}}
            self._send(200, {"success": True, "data": {"status": "ok", "reason": None, "sessions": [other, row]}})
            return
        if self.path.startswith("/coord/agent-findings"):
            self._send(200, {"findings": [], "count": 0})
            return
        if self.path.startswith("/api/v1/plan-library"):
            # The WEB host (L6): anonymous is the served-and-refused 401.
            if (self.headers.get("Authorization") or "").startswith("Bearer "):
                self._send(200, {"items": [], "total": 0})
            else:
                self._send(401, {"detail": "Not authenticated"})
            return
        self._send(404, {"error": "not found"})

    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(n) if n else b""
        self._log(raw)
        try:
            req = json.loads(raw.decode("utf-8")) if raw else {}
        except Exception:
            req = {}
        if self.path == "/coord-mcp/provision-session":
            if self.headers.get("X-Qontinui-Loopback-Key") != "stub-loopback-key-%d" % self.server.server_address[1]:
                self._send(403, {"success": False, "code": "COORD_MCP_PROVISION_NO_HANDSHAKE", "error": "no handshake"})
                return
            nm = mode("nonce_runner", "absent")
            port = self.server.server_address[1]
            refusals = {
                "refuse-workdir": (403, "COORD_MCP_PROVISION_TENANT_WORKDIR_DECLARES_OTHER"),
                "refuse-not-paired": (403, "COORD_MCP_PROVISION_TENANT_NOT_PAIRED"),
                "refuse-unknown": (503, "COORD_MCP_PROVISION_CREDENTIAL_STORE_UNREADABLE"),
            }
            if nm == "absent":
                self._send(404, {"error": "not found"})
                return
            if nm in refusals:
                code, c = refusals[nm]
                self._send(code, {"success": False, "code": c, "error": "stub refusal"})
                return
            # Models a runner predating qontinui-runner 6b2346280: the field is
            # `tenant` (ProvisionSessionBody), with no `tenant_id` alias, and
            # unknown fields are ignored rather than refused.
            tenant = req.get("tenant") if nm == "p2" else None
            nonce = "n-" + (tenant or mode("default_tenant"))
            url = "http://127.0.0.1:%d/coord-mcp" % port
            self._send(200, {"mcpServers": {"coord-mcp": {"type": "http", "url": url,
                "headers": {"Authorization": "Bearer " + nonce, "X-Coord-Mcp-Proxy-Key": nonce}}}})
            return
        if self.path == "/coord-mcp":
            key = self.headers.get("X-Coord-Mcp-Proxy-Key") or ""
            if not key.startswith("n-"):
                self._send(401, {"code": "COORD_MCP_PROXY_UNAUTHORIZED"})
                return
            rid = req.get("id", 1)
            if req.get("method") == "tools/list":
                self._send(200, {"jsonrpc": "2.0", "id": rid, "result": {"tools": [{"name": "coord_query_identity"}, {"name": "coord_memory_search"}]}})
                return
            name = (req.get("params") or {}).get("name")
            if name == "coord_query_identity":
                if mode("identity", "ok") == "no-tenant":
                    text = json.dumps({"principal_kind": "device", "tenant_slug": "x"})
                    self._send(200, {"jsonrpc": "2.0", "id": rid, "result": {"content": [{"type": "text", "text": text}]}})
                    return
                text = json.dumps({"principal_kind": "device", "tenant_id": key[2:]})
                self._send(200, {"jsonrpc": "2.0", "id": rid, "result": {"content": [{"type": "text", "text": text}]}})
                return
            text = json.dumps({"hits": [{"id": "m1", "title": "x"}], "count": 1})
            self._send(200, {"jsonrpc": "2.0", "id": rid, "result": {"content": [{"type": "text", "text": text}]}})
            return
        if self.path == "/ui-bridge/invoke/get_coord_device_token":
            # The REAL contract: only body["args"] is read; a top-level
            # tenantId is ignored, exactly as InvokeRequestBody ignores it.
            args = req.get("args") if isinstance(req.get("args"), dict) else {}
            asked = args.get("tenantId")
            runner = mode("runner", "p3")
            if runner == "absent":
                self._send(404, {"error": "not found"})
            elif runner == "old":
                self._send(200, {"success": True, "data": token(mode("default_tenant"))})
            elif runner == "p3-expired":
                self._send(401, {"success": False, "error": EXPIRED_ERR % "get_coord_device_token"})
            elif runner == "p3-null-named":
                self._send(200, {"success": True, "data": None})
            elif runner == "p3-invalid":
                self._send(400, {"success": False, "error": "invoke proxy: invalid args for in-process command 'get_coord_device_token': get_coord_device_token:tenant_invalid: tenant_id is not a tenant uuid"})
            elif runner == "p3-multi":
                if asked:
                    self._send(200, {"success": True, "data": token(asked)})
                else:
                    self._send(409, {"success": False, "error": "invoke proxy: in-process invoke of 'get_coord_device_token' refused: get_coord_device_token:tenant_required: this runner holds coord credentials for 2 tenants"})
            else:  # p3-single
                self._send(200, {"success": True, "data": token(asked or mode("default_tenant"))})
            return
        if self.path == "/ui-bridge/invoke/get_access_token_for_websocket":
            if mode("websocket", "live") == "absent":
                self._send(404, {"error": "not found"})
                return
            if mode("websocket", "live") == "expired":
                self._send(401, {"success": False, "error": EXPIRED_ERR % "get_access_token_for_websocket"})
                return
            self._send(200, {"success": True, "data": token(mode("default_tenant"))})
            return
        if self.path == "/mcp":
            rid = req.get("id", 1)
            if (req.get("params") or {}).get("name") == "coord_query_identity":
                if mode("identity_bearer", "ok") == "fail":
                    # Answers (so the probe's own end-to-end call stays LIVE)
                    # but names no tenant: the identity READ has failed.
                    self._send(200, {"jsonrpc": "2.0", "id": rid, "result": {"content": [{"type": "text", "text": json.dumps({"principal_kind": "device"})}]}})
                    return
                t = bearer_claim(self.headers.get("Authorization") or "")
                slugs = {TA: "alpha", TB: "beta", TC: "gamma"}
                text = json.dumps({"principal_kind": "device", "tenant_id": t, "tenant_slug": slugs.get(t),
                                   "device_tenant_bindings": {"tenant_ids": [{"tenant_id": k, "tenant_slug": v} for k, v in slugs.items()],
                                                              "source": "coord.tenant_devices"}})
                self._send(200, {"jsonrpc": "2.0", "id": rid, "result": {"content": [{"type": "text", "text": text}]}})
                return
            self._send(200, {"jsonrpc": "2.0", "id": rid, "result": {"tools": [{"name": "coord_query_identity"}, {"name": "coord_memory_search"}]}})
            return
        if self.path == "/coord/auth/acting-user-service-token":
            # L3's acting-bearer mint: a token for the presented bearer's tenant.
            t = bearer_claim(self.headers.get("Authorization") or "")
            self._send(200, {"token": token(t)})
            return
        if self.path == "/agents/credential":
            cm = mode("coord", "live")
            if cm == "not-bound" and req.get("tenant_id"):
                self._send(400, {"error": "tenant_not_bound"})
                return
            if cm == "legacy":
                self._send(200, {"token": token(mode("default_tenant")), "token_exp": 0})
                return
            if cm == "claimless":
                self._send(200, {"token": token(None), "token_exp": 0})
                return
            if not req.get("tenant_id") and cm == "live":
                self._send(422, {"error": "tenant_ambiguous", "code": "tenant_ambiguous", "message": "device bound to 2 tenants; send tenant_id"})
                return
            self._send(200, {"token": token(req.get("tenant_id") or mode("default_tenant")), "token_exp": 0})
            return
        self._send(404, {"error": "not found"})


srv = HTTPServer(("127.0.0.1", 0), H)
print(srv.server_address[1], flush=True)
srv.serve_forever()
PYEOF
REQLOG="$SANDBOX/requests.log"; : > "$REQLOG"
fixture_launch $$ -- "$PY" -I "$SANDBOX/stub.py" "$MODE_DIR" "$REQLOG" > "$SANDBOX/port" 2>"$SANDBOX/stub.err" \
  || { echo "FATAL: fixture_launch did not start the stub"; cat "$SANDBOX/stub.err"; exit 1; }
STUB_PID=$FIXTURE_PID
PORT=""
for _ in $(seq 1 25); do
  PORT="$(tr -d '[:space:]' < "$SANDBOX/port" 2>/dev/null)"
  [ -n "$PORT" ] && break
  sleep 0.2
done
[ -n "$PORT" ] || { echo "FATAL: the stub never reported a port"; cat "$SANDBOX/stub.err"; exit 1; }
STUB="http://127.0.0.1:$PORT"
write_stub_breadcrumb "$PORT"
# The origin sentinel's pins: the dead port (from the helper) and this stub;
# (c1) adds its sibling's when it starts it. No case is exempt: every run asks
# at least one door, and a door names the address it dialled.
ORIGIN_PINS+=("$STUB")

# run_case <runner-url> <coord-url> [env assignments...] -> RC, OUT, ERR; REQLOG reset per case
CASE_N=0
run_case() {
  local runner="$1" coord="$2" e; shift 2
  CASE_N=$((CASE_N + 1))
  local cwd="$SANDBOX/case-$CASE_N"; mkdir -p "$cwd"
  : > "$REQLOG"
  # `-` as the runner leaves $QONTINUI_RUNNER_URL ABSENT (the W3 and C1 cases
  # pass the stub through $QONTINUI_RUNNER_API_PORT instead), so that one entry
  # comes out of this run's copy of the pinned list. Every other case pins it.
  # Under `env -i` nothing else of the caller's reaches the subject, so no case
  # can reach a real runner on this box.
  # A `-` runner with no $QONTINUI_RUNNER_API_PORT among the case's arguments
  # would fall back to :9876, the live runner on this box, whose /health and
  # census reads print no address the sentinel could see. Refused, not run.
  # An empty or non-numeric value is the same hazard: the subject reads it as
  # absent.
  if [ "$runner" = "-" ]; then
    local api_port=""
    for e in "$@"; do
      case "$e" in QONTINUI_RUNNER_API_PORT=*) api_port="${e#QONTINUI_RUNNER_API_PORT=}" ;; esac
    done
    case "$api_port" in
      ''|*[!0-9]*)
        bad "(${CUR}) run_case: a '-' runner names no numeric QONTINUI_RUNNER_API_PORT, so it would reach :9876; not run"
        OUT=""; ERR=""; RC=99; REQS=""; return 1 ;;
    esac
  fi
  local envl=()
  for e in "${PINNED_ENV[@]}"; do
    case "$e" in QONTINUI_RUNNER_URL=*) [ "$runner" = "-" ] && continue ;; esac
    envl+=("$e")
  done
  [ "$runner" = "-" ] || envl+=(QONTINUI_RUNNER_URL="$runner")
  OUT="$(cd "$cwd" && env -i "${envl[@]}" PWD="$PWD" COORD_HTTP_URL="$coord" \
        "$@" bash "$SCRIPT" 2>"$SANDBOX/err")"
  RC=$?
  ERR="$(cat "$SANDBOX/err")"
  REQS="$(cat "$REQLOG")"
  check_origins "$CUR" "$OUT" "$ERR"
}
identity_calls() { printf '%s\n' "$REQS" | grep -c 'coord_query_identity'; }
provision_body() { printf '%s\n' "$REQS" | sed -n 's#^POST /coord-mcp/provision-session ##p' | head -n 1; }
invoke_body() { printf '%s\n' "$REQS" | sed -n 's#^POST /ui-bridge/invoke/get_coord_device_token ##p' | head -n 1; }
cred_body() { printf '%s\n' "$REQS" | sed -n 's#^POST /agents/credential ##p' | head -n 1; }

hdr "(t1) \$QONTINUI_TENANT_ID names the tenant -> sent to a P3 runner, L4 LIVE"
setmode runner p3-multi; setmode census none; setmode default_tenant "$TA"
run_case "$STUB" "$STUB" QONTINUI_TENANT_ID="$TB"
assert_eq  "(t1) the invoke body names tenant B" "{\"args\":{\"tenantId\":\"$TB\"}}" "$(invoke_body)"
assert_has "(t1) VERDICT: LIVE" "VERDICT: LIVE" "$OUT"
assert_has "(t1) the PARTIAL block states the tenant established" "PARTIAL: tenant established: the minted token's tenant_id claim is beta ($TB); sent tenant $TB (from \$QONTINUI_TENANT_ID)" "$OUT"
assert_has "(t1) the TENANT line names the acting tenant by slug and id, read from coord" "TENANT: acting tenant beta ($TB) (coord_query_identity over this bearer); expected beta ($TB) from \$QONTINUI_TENANT_ID" "$OUT"
assert_lacks "(t1) acting == expected: no DIFFERS line" "TENANT DIFFERS" "$OUT"
assert_lacks "(t1) no token on stdout" "sig" "$(printf '%s' "$OUT" | grep -o 'eyJ[A-Za-z0-9_-]*\.[A-Za-z0-9_-]*\.sig' || true)"

hdr "(t2) the runner's session census row names the tenant"
setmode census row; setmode row_tenant "$TB"
run_case "$STUB" "$STUB" QONTINUI_TERMINAL_ID=term-1
assert_eq  "(t2) the invoke body names the row tenant" "{\"args\":{\"tenantId\":\"$TB\"}}" "$(invoke_body)"
assert_has "(t2) VERDICT: LIVE" "VERDICT: LIVE" "$OUT"
assert_has "(t2) the census was asked" "GET /control/sessions/info" "$REQS"

hdr "(t3) the row names none; the resolved credential tenant is used"
setmode census credential; setmode cred_tenant "$TC"
run_case "$STUB" "$STUB" QONTINUI_TERMINAL_ID=term-1
assert_eq  "(t3) the invoke body names the credential tenant" "{\"args\":{\"tenantId\":\"$TC\"}}" "$(invoke_body)"

hdr "(t4) a census with no tenancy block, on a multi-slot P3 runner -> typed refusal"
setmode census no-tenancy
run_case "$STUB" "$DEAD" QONTINUI_TERMINAL_ID=term-1 COORD_REVIVE_NO_BOOTSTRAP=1
assert_eq  "(t4) no tenant is invented" "{}" "$(invoke_body)"
assert_has "(t4) RUNNER_MINT_TENANT_REQUIRED" "RUNNER_MINT_TENANT_REQUIRED" "$ERR"
assert_has "(t4) the reason names the absent block" "tenancy_block_absent" "$ERR"
assert_has "(t4) the runner's own text is surfaced verbatim" "get_coord_device_token:tenant_required" "$ERR"
assert_lacks "(t4) never read as signed out" "RUNNER_SIGNED_OUT" "$ERR"
assert_lacks "(t4) the default-slot websocket door is NOT asked" "get_access_token_for_websocket" "$REQS"
assert_lacks "(t4) not LIVE" "VERDICT: LIVE" "$OUT"

hdr "(t5) a runner that ignores tenantId answers the default slot -> refused, not LIVE"
setmode runner old; setmode default_tenant "$TA"; setmode census none
run_case "$STUB" "$STUB" QONTINUI_TENANT_ID="$TB" COORD_REVIVE_NO_BOOTSTRAP=1
assert_has "(t5) RUNNER_MINT_WRONG_TENANT" "RUNNER_MINT_WRONG_TENANT" "$ERR"
assert_has "(t5) names the claim that came back" "claims tenant $TA" "$ERR"
assert_lacks "(t5) the wrong tenant's token is not probed against coord" "POST /mcp" "$REQS"
assert_lacks "(t5) not LIVE" "VERDICT: LIVE" "$OUT"

hdr "(t6) no tenant known, single-slot runner -> today's call, LIVE"
setmode runner p3-single; setmode default_tenant "$TA"
run_case "$STUB" "$STUB"
assert_eq  "(t6) the invoke body is empty" "{}" "$(invoke_body)"
assert_has "(t6) VERDICT: LIVE" "VERDICT: LIVE" "$OUT"

hdr "(t7) L5 carries the session tenant"
setmode coord live
run_case "$DEAD" "$STUB" QONTINUI_TENANT_ID="$TB"
assert_has "(t7) the credential body names tenant_id B" "\"tenant_id\":\"$TB\"" "$(cred_body)"
assert_has "(t7) the device_id is still sent" "\"device_id\":\"11111111-1111-4111-8111-111111111111\"" "$(cred_body)"
assert_has "(t7) L5 LIVE" "transport=https-bootstrap-agent-jwt" "$OUT"
assert_has "(t7) the LIVE names the acting tenant by slug and id" "TENANT: acting tenant beta ($TB) (coord_query_identity over this bearer); expected beta ($TB) from" "$OUT"
assert_has "(t7) and the token's own claim and what was sent" "token tenant_id claim $TB; sent tenant $TB (from" "$OUT"

hdr "(t8) L5 with no tenant on a multi-bound device -> BOOTSTRAP_TENANT_AMBIGUOUS"
run_case "$DEAD" "$STUB"
assert_lacks "(t8) no tenant_id invented" "tenant_id" "$(cred_body)"
assert_has "(t8) BOOTSTRAP_TENANT_AMBIGUOUS" "BOOTSTRAP_TENANT_AMBIGUOUS" "$ERR"
assert_has "(t8) the remedy names the variable" "QONTINUI_TENANT_ID" "$ERR"
assert_lacks "(t8) not the generic device-rejected verdict" "BOOTSTRAP_DEVICE_REJECTED" "$ERR"

# ================================================================ L4 source 3
# The nonce mint runs only with the mint enabled (COORD_REVIVE_NO_MINT= empty) and
# BEFORE the invoke door, so the invoke door is made absent (404) and L5 is off:
# a LIVE here can only be the nonce's.
setmode runner absent; setmode census none; setmode default_tenant "$TA"; setmode identity ok

hdr "(n1) tenant B, a P2 runner pins the nonce -> verified, LIVE"
setmode nonce_runner p2
run_case "$STUB" "$DEAD" QONTINUI_TENANT_ID="$TB" COORD_REVIVE_NO_MINT= COORD_REVIVE_NO_BOOTSTRAP=1
assert_has "(n1) the provision body names tenant B" "\"tenant\": \"$TB\"" "$(provision_body | sed 's/":"/": "/g')"
assert_lacks "(n1) under the runner's own field name, never tenant_id" "tenant_id" "$(provision_body)"
assert_eq "(n1) the acting tenant was read back (probe e2e + verification)" "2" "$(identity_calls)"
assert_has "(n1) VERDICT LIVE over the minted nonce" "transport=loopback-proxy-minted" "$OUT"
assert_has "(n1) the LIVE names the verified acting tenant" "TENANT: acting tenant $TB, verified" "$OUT"
assert_has "(n1) and says what was sent" "sent tenant $TB (from \$QONTINUI_TENANT_ID)" "$OUT"

hdr "(n2) tenant B, a runner that ignores tenant mints for A -> WRONG_TENANT, not LIVE"
setmode nonce_runner old
run_case "$STUB" "$DEAD" QONTINUI_TENANT_ID="$TB" COORD_REVIVE_NO_MINT= COORD_REVIVE_NO_BOOTSTRAP=1
assert_has "(n2) NONCE_MINT_WRONG_TENANT" "NONCE_MINT_WRONG_TENANT" "$ERR"
assert_has "(n2) names the tenant coord reported" "names tenant $TA" "$ERR"
assert_lacks "(n2) not LIVE" "VERDICT: LIVE" "$OUT"

hdr "(n3) tenant B, the identity answer names no tenant -> UNVERIFIED_TENANT, not LIVE"
setmode nonce_runner p2; setmode identity no-tenant
run_case "$STUB" "$DEAD" QONTINUI_TENANT_ID="$TB" COORD_REVIVE_NO_MINT= COORD_REVIVE_NO_BOOTSTRAP=1
setmode identity ok
assert_has "(n3) NONCE_MINT_UNVERIFIED_TENANT" "NONCE_MINT_UNVERIFIED_TENANT" "$ERR"
assert_has "(n3) names why it could not be read" "carried no string tenant_id" "$ERR"
assert_lacks "(n3) not LIVE" "VERDICT: LIVE" "$OUT"

for spec in "n4 refuse-not-paired NONCE_MINT_TENANT_NOT_PAIRED device pair --tenant-id" \
            "n5 refuse-workdir NONCE_MINT_TENANT_WORKDIR_DECLARES_OTHER WORKDIR fault" \
            "n6 refuse-unknown NONCE_MINT_TENANT_UNKNOWN NOT 'unpaired'"; do
  set -- $spec
  cid="$1"; rmode="$2"; verdict="$3"; shift 3; hint="$*"
  hdr "($cid) $rmode -> $verdict"
  setmode nonce_runner "$rmode"
  run_case "$STUB" "$DEAD" QONTINUI_TENANT_ID="$TB" COORD_REVIVE_NO_MINT= COORD_REVIVE_NO_BOOTSTRAP=1
  assert_has "($cid) $verdict" "$verdict" "$ERR"
  assert_has "($cid) names its remedy" "$hint" "$ERR"
  assert_lacks "($cid) never MINT_REFUSED (the opt-in/handshake verdict)" "MINT_REFUSED (" "$ERR"
  assert_lacks "($cid) not LIVE" "VERDICT: LIVE" "$OUT"
done

hdr "(n7) no tenant known -> {cwd} only, no identity read, LIVE as before"
setmode nonce_runner p2
run_case "$STUB" "$DEAD" COORD_REVIVE_NO_MINT= COORD_REVIVE_NO_BOOTSTRAP=1
assert_lacks "(n7) no tenant sent" "\"tenant" "$(provision_body)"
assert_eq "(n7) the probe's end-to-end identity call plus the tenant read-back" "2" "$(identity_calls)"
assert_has "(n7) the LIVE still names the acting tenant it read" "TENANT: acting tenant $TA (coord_query_identity" "$OUT"
assert_has "(n7) VERDICT LIVE over the minted nonce" "transport=loopback-proxy-minted" "$OUT"
setmode nonce_runner absent

# ================================================================ review round
setmode nonce_runner absent; setmode census none; setmode default_tenant "$TA"; setmode coord live

hdr "(w1) a named tenant answered with null -> RUNNER_MINT_TENANT_NOT_PAIRED"
setmode runner p3-null-named
run_case "$STUB" "$DEAD" QONTINUI_TENANT_ID="$TB" COORD_REVIVE_NO_BOOTSTRAP=1
assert_has   "(w1) RUNNER_MINT_TENANT_NOT_PAIRED" "RUNNER_MINT_TENANT_NOT_PAIRED" "$ERR"
assert_has   "(w1) names the tenant asked for" "tenant $TB from" "$ERR"
assert_lacks "(w1) never RUNNER_SIGNED_OUT" "RUNNER_SIGNED_OUT" "$ERR"

hdr "(w1b) a tenant-less null is still RUNNER_SIGNED_OUT"
run_case "$STUB" "$DEAD" COORD_REVIVE_NO_BOOTSTRAP=1
assert_has   "(w1b) RUNNER_SIGNED_OUT" "RUNNER_SIGNED_OUT" "$ERR"

hdr "(w2) L5 400 tenant_not_bound -> BOOTSTRAP_TENANT_NOT_BOUND"
setmode coord not-bound
run_case "$DEAD" "$STUB" QONTINUI_TENANT_ID="$TB"
assert_has   "(w2) BOOTSTRAP_TENANT_NOT_BOUND" "BOOTSTRAP_TENANT_NOT_BOUND" "$ERR"
assert_has   "(w2) names a stale variable as the likely cause" "STALE \$QONTINUI_TENANT_ID" "$ERR"
assert_lacks "(w2) not the generic device-rejected verdict" "BOOTSTRAP_DEVICE_REJECTED" "$ERR"

hdr "(w4) L5 against a coord that ignores tenant_id -> BOOTSTRAP_WRONG_TENANT"
setmode coord legacy
run_case "$DEAD" "$STUB" QONTINUI_TENANT_ID="$TB"
assert_has   "(w4) BOOTSTRAP_WRONG_TENANT" "BOOTSTRAP_WRONG_TENANT" "$ERR"
assert_has   "(w4) names the claim" "claims tenant $TA" "$ERR"
assert_lacks "(w4) not LIVE" "VERDICT: LIVE" "$OUT"
assert_lacks "(w4) the wrong token is not used for the control read" "GET /coord/agent-findings" "$REQS"

hdr "(w4b) L5 token with no tenant claim -> BOOTSTRAP_UNVERIFIED_TENANT"
setmode coord claimless
run_case "$DEAD" "$STUB" QONTINUI_TENANT_ID="$TB"
assert_has   "(w4b) BOOTSTRAP_UNVERIFIED_TENANT" "BOOTSTRAP_UNVERIFIED_TENANT" "$ERR"
assert_lacks "(w4b) not LIVE" "VERDICT: LIVE" "$OUT"
setmode coord live

hdr "(w3) \$QONTINUI_RUNNER_URL unset -> the spawning runner's \$QONTINUI_RUNNER_API_PORT"
setmode runner p3-multi; setmode census row; setmode row_tenant "$TB"
case "$PORT" in 9876) bad "(w3) the stub must not be on 9876 for this case to mean anything" ;; esac
run_case - "$STUB" QONTINUI_RUNNER_API_PORT="$PORT" QONTINUI_TERMINAL_ID=term-1
assert_has "(w3) the census on the API_PORT runner was asked" "GET /control/sessions/info" "$REQS"
assert_eq  "(w3) and its row tenant was sent to that runner's mint" "{\"args\":{\"tenantId\":\"$TB\"}}" "$(invoke_body)"
assert_has "(w3) the mint that went LIVE was that runner's" "device-jwt@http://127.0.0.1:$PORT source=runner-invoke" "$ERR"
assert_has "(w3) VERDICT: LIVE" "VERDICT: LIVE" "$OUT"

hdr "(x1) a named tenant, the runner's credential EXPIRED (401 DEVICE_TOKEN_EXPIRED) -> RUNNER_MINT_EXPIRED, L5 next"
setmode runner p3-expired; setmode census none; setmode default_tenant "$TA"; setmode coord live
run_case "$STUB" "$STUB" QONTINUI_TENANT_ID="$TB"
assert_has   "(x1) RUNNER_MINT_EXPIRED" "RUNNER_MINT_EXPIRED" "$ERR"
assert_has   "(x1) names the remedy" "the runner's coord credential has expired - sign in to the runner" "$ERR"
assert_has   "(x1) quotes the runner's own prefix" "DEVICE_TOKEN_EXPIRED:" "$ERR"
assert_has   "(x1) names the 401" "HTTP 401" "$ERR"
assert_lacks "(x1) never RUNNER_MINT_TENANT_NOT_PAIRED" "RUNNER_MINT_TENANT_NOT_PAIRED" "$ERR"
assert_lacks "(x1) never RUNNER_SIGNED_OUT" "RUNNER_SIGNED_OUT" "$ERR"
assert_lacks "(x1) never the generic RUNNER_EVAL_FAILED" "RUNNER_EVAL_FAILED" "$ERR"
assert_lacks "(x1) the mint is not retried on the websocket name" "get_access_token_for_websocket" "$REQS"
assert_eq    "(x1) the invoke mint was asked exactly once" "1" "$(printf '%s\n' "$REQS" | grep -c '^POST /ui-bridge/invoke/get_coord_device_token')"
assert_has   "(x1) the cascade falls through to L5" "POST /agents/credential" "$REQS"
assert_has   "(x1) and L5 is LIVE" "transport=https-bootstrap-agent-jwt" "$OUT"

hdr "(x2) the same 401 on a tenant-less call -> RUNNER_MINT_EXPIRED, not RUNNER_SIGNED_OUT"
run_case "$STUB" "$DEAD" COORD_REVIVE_NO_BOOTSTRAP=1
assert_has   "(x2) RUNNER_MINT_EXPIRED" "RUNNER_MINT_EXPIRED" "$ERR"
assert_lacks "(x2) never RUNNER_SIGNED_OUT" "RUNNER_SIGNED_OUT" "$ERR"
assert_lacks "(x2) not LIVE" "VERDICT: LIVE" "$OUT"

hdr "(x3) an older build returns an EXPIRED token as a success -> decoded, RUNNER_MINT_EXPIRED, not sent"
setmode runner p3-single; setmode token_exp_offset -600
run_case "$STUB" "$STUB" COORD_REVIVE_NO_BOOTSTRAP=1
rm -f "$MODE_DIR/token_exp_offset"
assert_has   "(x3) RUNNER_MINT_EXPIRED" "RUNNER_MINT_EXPIRED" "$ERR"
assert_has   "(x3) names the older build" "predates the typed DEVICE_TOKEN_EXPIRED answer" "$ERR"
assert_lacks "(x3) the expired token is never probed against coord" "POST /mcp" "$REQS"
assert_lacks "(x3) not LIVE" "VERDICT: LIVE" "$OUT"

hdr "(x4) the 401 on get_access_token_for_websocket -> RUNNER_MINT_EXPIRED"
setmode runner absent; setmode websocket expired
run_case "$STUB" "$DEAD" COORD_REVIVE_NO_BOOTSTRAP=1
rm -f "$MODE_DIR/websocket"
assert_has   "(x4) RUNNER_MINT_EXPIRED on the websocket name" "source=runner-invoke:get_access_token_for_websocket -> RUNNER_MINT_EXPIRED" "$ERR"
assert_lacks "(x4) never RUNNER_SIGNED_OUT" "RUNNER_SIGNED_OUT" "$ERR"
setmode runner p3-multi

hdr "(s2) \$QONTINUI_TERMINAL_ID unset -> census not asked, the refusal says why"
setmode census row
run_case "$STUB" "$DEAD" COORD_REVIVE_NO_BOOTSTRAP=1
assert_lacks "(s2a) census not asked" "GET /control/sessions/info" "$REQS"
assert_has   "(s2a) reason named" "QONTINUI_TERMINAL_ID is unset" "$ERR"

hdr "(s2) census answers non-200 -> UNKNOWN, reason names the HTTP code"
setmode census down
run_case "$STUB" "$DEAD" QONTINUI_TERMINAL_ID=term-1 COORD_REVIVE_NO_BOOTSTRAP=1
assert_eq  "(s2b) no tenant sent" "{}" "$(invoke_body)"
assert_has "(s2b) reason names the census HTTP code" "HTTP 503" "$ERR"

hdr "(s2) census status != ok -> UNKNOWN with its reason"
setmode census unavailable
run_case "$STUB" "$DEAD" QONTINUI_TERMINAL_ID=term-1 COORD_REVIVE_NO_BOOTSTRAP=1
assert_eq  "(s2c) no tenant sent" "{}" "$(invoke_body)"
assert_has "(s2c) reason names the census's own reason" "census_unavailable:lifecycle_store_unavailable" "$ERR"

hdr "(s2) malformed \$QONTINUI_TENANT_ID -> not sent, and said"
setmode census none
run_case "$STUB" "$DEAD" QONTINUI_TENANT_ID=not-a-uuid COORD_REVIVE_NO_BOOTSTRAP=1
assert_eq  "(s2d) nothing sent" "{}" "$(invoke_body)"
assert_has "(s2d) reason names the variable" "QONTINUI_TENANT_ID is set but is not a uuid" "$ERR"

hdr "(s2) the census row outranks the credential"
setmode census both; setmode row_tenant "$TB"; setmode cred_tenant "$TC"
run_case "$STUB" "$STUB" QONTINUI_TERMINAL_ID=term-1
assert_eq "(s2e) the row tenant is sent" "{\"args\":{\"tenantId\":\"$TB\"}}" "$(invoke_body)"

hdr "(s2) the runner answers tenant_invalid -> RUNNER_MINT_TENANT_INVALID"
setmode runner p3-invalid; setmode census none
run_case "$STUB" "$DEAD" QONTINUI_TENANT_ID="$TB" COORD_REVIVE_NO_BOOTSTRAP=1
assert_has   "(s2f) RUNNER_MINT_TENANT_INVALID" "RUNNER_MINT_TENANT_INVALID" "$ERR"
assert_lacks "(s2f) never RUNNER_SIGNED_OUT" "RUNNER_SIGNED_OUT" "$ERR"

hdr "(s2) base64url '-'/'_' and every padding length decode to the right claim"
# GNU base64 decodes unpadded input, so on this box a missing pad step would go
# unseen. A STRICT decoder (the BSD/macOS shape) refuses input whose length is
# not a multiple of 4; the shim below stands in for it, so the padding the
# script restores is actually exercised.
REAL_BASE64="$(command -v base64)"
mkdir -p "$SANDBOX/strictbin"
cat > "$SANDBOX/strictbin/base64" <<EOF
#!/usr/bin/env bash
if [ "\${1:-}" = "-d" ]; then
  in="\$(cat)"
  if [ \$(( \${#in} % 4 )) -ne 0 ]; then echo "base64: invalid input (strict: unpadded)" >&2; exit 1; fi
  printf '%s' "\$in" | "$REAL_BASE64" -d
  exit \$?
fi
exec "$REAL_BASE64" "\$@"
EOF
chmod +x "$SANDBOX/strictbin/base64"
setmode runner p3-multi
SEEN_LENS=""
for n in 0 1 2 3; do
  setmode claim_pad "$n"
  run_case "$STUB" "$STUB" QONTINUI_TENANT_ID="$TB" PATH="$SANDBOX/strictbin:$PATH"
  seg="$(cat "$MODE_DIR/last_payload_segment")"
  SEEN_LENS="$SEEN_LENS $(( ${#seg} % 4 ))"
  case "$seg" in *-*) ;; *) bad "(s2g) pad=$n: the payload segment carries no '-' (fixture did not exercise it)" ;; esac
  case "$seg" in *_*) ;; *) bad "(s2g) pad=$n: the payload segment carries no '_' (fixture did not exercise it)" ;; esac
  assert_lacks "(s2g) pad=$n: no false WRONG_TENANT" "RUNNER_MINT_WRONG_TENANT" "$ERR"
  assert_has   "(s2g) pad=$n: LIVE" "VERDICT: LIVE" "$OUT"
done
rm -f "$MODE_DIR/claim_pad"
for want in 0 2 3; do
  case " $SEEN_LENS " in *" $want "*) ok "(s2g) payload length mod 4 = $want was exercised" ;; *) bad "(s2g) payload length mod 4 = $want never exercised (saw:$SEEN_LENS)" ;; esac
done

# ================================================================ (c1) two runners
hdr "(c1) spawning runner A names tenant B; a sibling runner B ignores it -> never LIVE"
MODE_DIR_B="$SANDBOX/mode-b"; mkdir -p "$MODE_DIR_B"
REQLOG_B="$SANDBOX/requests-b.log"; : > "$REQLOG_B"
fixture_launch $$ -- "$PY" -I "$SANDBOX/stub.py" "$MODE_DIR_B" "$REQLOG_B" > "$SANDBOX/port-b" 2>"$SANDBOX/stub-b.err" \
  || { echo "FATAL: fixture_launch did not start the sibling stub"; cat "$SANDBOX/stub-b.err"; exit 1; }
STUB_B_PID=$FIXTURE_PID
PORT_B=""
for _ in $(seq 1 25); do
  PORT_B="$(tr -d '[:space:]' < "$SANDBOX/port-b" 2>/dev/null)"
  [ -n "$PORT_B" ] && break
  sleep 0.2
done
if [ -z "$PORT_B" ]; then
  bad "(c1) the sibling stub never reported a port"
else
  STUB_B="http://127.0.0.1:$PORT_B"
  ORIGIN_PINS+=("$STUB_B")
  write_stub_breadcrumb "$PORT_B"
  # Runner A: the spawning runner. Its census lists term-1 with tenant B; it
  # cannot mint (both mint routes 404, and its websocket door hands back a
  # claimless default-slot token).
  setmode runner absent; setmode nonce_runner absent; setmode census row; setmode row_tenant "$TB"
  rm -f "$MODE_DIR/default_tenant"
  # Runner B: a sibling, reached only through a sibling .mcp.json. It does not
  # list this terminal and IGNORES tenant arguments, minting for tenant A.
  printf 'absent' > "$MODE_DIR_B/census"; printf 'old' > "$MODE_DIR_B/nonce_runner"
  printf 'old' > "$MODE_DIR_B/runner"; printf '%s' "$TA" > "$MODE_DIR_B/default_tenant"
  mkdir -p "$ROOT/sibling-b"
  printf '{"mcpServers":{"coord-mcp":{"type":"http","url":"%s/coord-mcp","headers":{"X-Coord-Mcp-Proxy-Key":"stale"}}}}\n' "$STUB_B" > "$ROOT/sibling-b/.mcp.json"
  : > "$REQLOG_B"
  run_case - "$DEAD" QONTINUI_RUNNER_API_PORT="$PORT" QONTINUI_TERMINAL_ID=term-1 \
    COORD_REVIVE_NO_MINT= COORD_REVIVE_NO_BOOTSTRAP=1
  REQS_B="$(cat "$REQLOG_B")"
  rm -rf "$ROOT/sibling-b"
  assert_has   "(c1) the spawning runner's census was read" "GET /control/sessions/info" "$REQS"
  assert_lacks "(c1) the sibling's census is never read" "GET /control/sessions/info" "$REQS_B"
  assert_has   "(c1) the spawning runner was asked to mint first" "POST /coord-mcp/provision-session" "$REQS"
  assert_has   "(c1) the sibling's nonce is WRONG_TENANT" "NONCE_MINT_WRONG_TENANT" "$ERR"
  assert_has   "(c1) and names the tenant it acts in" "names tenant $TA" "$ERR"
  assert_has   "(c1) the sibling's invoke token is WRONG_TENANT too" "RUNNER_MINT_WRONG_TENANT" "$ERR"
  assert_lacks "(c1) never reported LIVE" "VERDICT: LIVE" "$OUT"
  # Both spellings the lost-tenant state has had: the pre-C1 describe_session_tenant
  # ("no tenant sent (") and describe_sent_tenant ("sent no tenant ("), on stdout
  # AND stderr — the old bug printed it on the LIVE line.
  assert_lacks "(c1) the session tenant was never lost (old spelling)" "no tenant sent (the session census" "$OUT$ERR"
  assert_lacks "(c1) the session tenant was never lost (new spelling)" "sent no tenant (the session census" "$OUT$ERR"
  printf '%s' "$TA" > "$MODE_DIR/default_tenant"

  hdr "(c1b) the ONLY barrier is the websocket answer's claim check (coord would accept any bearer)"
  # Runner A: its get_coord_device_token route is absent, so the cascade falls to
  # get_access_token_for_websocket, which never takes a tenant and returns A's
  # default slot - tenant A. The sibling B serves no mint of any kind: both mint
  # routes AND its websocket route 404, so the refusal asserted below can only be
  # A's answer. coord is a stub whose /mcp accepts every bearer, so a skipped
  # claim check would go LIVE.
  setmode runner absent; setmode nonce_runner absent; setmode census row; setmode row_tenant "$TB"
  printf 'absent' > "$MODE_DIR_B/runner"; printf 'absent' > "$MODE_DIR_B/nonce_runner"
  printf 'absent' > "$MODE_DIR_B/websocket"
  mkdir -p "$ROOT/sibling-b"
  printf '{"mcpServers":{"coord-mcp":{"type":"http","url":"%s/coord-mcp","headers":{"X-Coord-Mcp-Proxy-Key":"stale"}}}}\n' "$STUB_B" > "$ROOT/sibling-b/.mcp.json"
  run_case - "$STUB" QONTINUI_RUNNER_API_PORT="$PORT" QONTINUI_TERMINAL_ID=term-1 \
    COORD_REVIVE_NO_MINT= COORD_REVIVE_NO_BOOTSTRAP=1
  rm -rf "$ROOT/sibling-b"; rm -f "$MODE_DIR_B/websocket"
  assert_has   "(c1b) the websocket answer is refused by its claim" "source=runner-invoke:get_access_token_for_websocket -> RUNNER_MINT_WRONG_TENANT" "$ERR"
  assert_has   "(c1b) and the reason names the door, not a runner build" "get_access_token_for_websocket never takes a tenant" "$ERR"
  assert_lacks "(c1b) never LIVE" "VERDICT: LIVE" "$OUT"
fi

# ================================================================ the runner contract + WHOSE door
hdr "(k0) the stub models the runner's contract: a top-level tenantId is IGNORED"
setmode runner p3-multi
K0="$(curl -q -sS -o /dev/null -w '%{http_code}' -X POST "$STUB/ui-bridge/invoke/get_coord_device_token" -H 'Content-Type: application/json' -d "{\"tenantId\":\"$TB\"}")"
assert_eq "(k0) top-level {\"tenantId\":B} on a multi-slot stub is tenant-less: 409" "409" "$K0"
K0="$(curl -q -sS -o /dev/null -w '%{http_code}' -X POST "$STUB/ui-bridge/invoke/get_coord_device_token" -H 'Content-Type: application/json' -d "{\"args\":{\"tenantId\":\"$TB\"}}")"
assert_eq "(k0) {\"args\":{\"tenantId\":B}} is the tenant: 200" "200" "$K0"

mkjwt() { "$PY" -I - "$1" <<'PYJ'
import base64, json, sys, time
enc = lambda o: base64.urlsafe_b64encode(json.dumps(o).encode()).decode().rstrip("=")
print(enc({"alg": "none"}) + "." + enc({"sub_type": "device", "tenant_id": sys.argv[1], "exp": int(time.time()) + 3600}) + ".sig")
PYJ
}
JWT_A="$(mkjwt "$TA")"

hdr "(e1) a STATIC token claiming A, session tenant B -> LIVE, TENANT DIFFERS from expected beta (B)"
setmode census none; setmode identity_bearer ok
run_case "$DEAD" "$STUB" QONTINUI_TENANT_ID="$TB" COORD_DEVICE_JWT="$JWT_A" COORD_REVIVE_NO_BOOTSTRAP=1
assert_has "(e1) LIVE over the env token" "transport=https-device-jwt-env" "$OUT"
assert_has "(e1) the acting tenant is named by slug and id" "TENANT: acting tenant alpha ($TA) (coord_query_identity over this bearer); expected beta ($TB) from \$QONTINUI_TENANT_ID" "$OUT"
assert_has "(e1) TENANT DIFFERS from expected beta (B)" "TENANT DIFFERS from expected beta ($TB): this door acts as alpha ($TA)" "$OUT"
assert_lacks "(e1) no token on stdout" ".sig" "$(printf '%s' "$OUT" | grep -o 'eyJ[A-Za-z0-9_-]*\.[A-Za-z0-9_-]*\.sig' || true)"
run_case "$DEAD" "$STUB" QONTINUI_TENANT_ID="$TA" COORD_DEVICE_JWT="$JWT_A" COORD_REVIVE_NO_BOOTSTRAP=1
assert_has "(e1 control) the same token for the session's own tenant is LIVE" "transport=https-device-jwt-env" "$OUT"
assert_lacks "(e1 control) acting == expected: no DIFFERS line" "TENANT DIFFERS" "$OUT"

hdr "(e2) no expected tenant -> said, and no DIFFERS line"
run_case "$DEAD" "$STUB" COORD_DEVICE_JWT="$JWT_A" COORD_REVIVE_NO_BOOTSTRAP=1
assert_has "(e2) acting tenant named" "TENANT: acting tenant alpha ($TA)" "$OUT"
assert_has "(e2) no expected tenant, and why" "no expected tenant (" "$OUT"
assert_lacks "(e2) nothing to differ from" "TENANT DIFFERS" "$OUT"

hdr "(e3) the identity read fails -> the claim, with slug UNKNOWN"
setmode identity_bearer fail
run_case "$DEAD" "$STUB" QONTINUI_TENANT_ID="$TB" COORD_DEVICE_JWT="$JWT_A" COORD_REVIVE_NO_BOOTSTRAP=1
setmode identity_bearer ok
assert_has "(e3) the claim is used and the slug is UNKNOWN, never guessed" "TENANT: acting tenant slug UNKNOWN ($TA) (the token's tenant_id claim; the identity read failed" "$OUT"
assert_has "(e3) and it still DIFFERS from the expected tenant" "TENANT DIFFERS from expected slug UNKNOWN ($TB)" "$OUT"

hdr "(e4) L3 acting bearer claiming A, session tenant B -> TENANT + TENANT DIFFERS (claim only)"
setmode census none
run_case "$DEAD" "$STUB" QONTINUI_TENANT_ID="$TB" COORD_AGENT_JWT="$JWT_A" COORD_REVIVE_NO_BOOTSTRAP=1
assert_has "(e4) LIVE over the acting bearer" "transport=https-acting-bearer" "$OUT"
assert_has "(e4) the acting tenant is the token's claim" "TENANT: acting tenant slug UNKNOWN ($TA) (the token's tenant_id claim); expected slug UNKNOWN ($TB) from \$QONTINUI_TENANT_ID" "$OUT"
assert_has "(e4) TENANT DIFFERS" "TENANT DIFFERS from expected slug UNKNOWN ($TB): this door acts as slug UNKNOWN ($TA)" "$OUT"
run_case "$DEAD" "$STUB" QONTINUI_TENANT_ID="$TA" COORD_AGENT_JWT="$JWT_A" COORD_REVIVE_NO_BOOTSTRAP=1
assert_has "(e4 control) same tenant: LIVE" "transport=https-acting-bearer" "$OUT"
assert_lacks "(e4 control) no DIFFERS line" "TENANT DIFFERS" "$OUT"

hdr "(e5) L6 web-host token claiming A, session tenant B -> TENANT + TENANT DIFFERS (claim only)"
run_case "$DEAD" "$DEAD" QONTINUI_TENANT_ID="$TB" COORD_DEVICE_JWT="$JWT_A" COORD_REVIVE_NO_BOOTSTRAP=1 QONTINUI_WEB_HTTP_URL="$STUB"
assert_has "(e5) LIVE over the web host" "transport=https-web-device-jwt" "$OUT"
assert_has "(e5) the acting tenant is the token's claim" "TENANT: acting tenant slug UNKNOWN ($TA) (the token's tenant_id claim)" "$OUT"
assert_has "(e5) TENANT DIFFERS" "TENANT DIFFERS from expected slug UNKNOWN ($TB)" "$OUT"
run_case "$DEAD" "$DEAD" QONTINUI_TENANT_ID="$TA" COORD_DEVICE_JWT="$JWT_A" COORD_REVIVE_NO_BOOTSTRAP=1 QONTINUI_WEB_HTTP_URL="$STUB"
assert_has "(e5 control) same tenant: LIVE" "transport=https-web-device-jwt" "$OUT"
assert_lacks "(e5 control) no DIFFERS line" "TENANT DIFFERS" "$OUT"

# ================================================================ the canary
# The isolation helper's canary: one cascade that walks to a LIVE L5 -- the
# shape whose guard-decision log, timing file and capability-negative ledger
# reached the caller's directories before the `env -i` -- run with hostile
# values for those variables and $BASH_ENV exported in THIS
# shell, the caller's side. Nothing may reach the markers.
hdr "(isolation) the caller's own environment never reaches the subject"
CANARY_DIR="$SANDBOX/canary"
isolation_canary_prepare "$CANARY_DIR"
setmode runner p3-multi; setmode census none; setmode default_tenant "$TA"; setmode coord live
isolation_canary_export
run_case "$DEAD" "$STUB" QONTINUI_TENANT_ID="$TB"
isolation_canary_restore
assert_has "(isolation) the run walked to a LIVE L5" "transport=https-bootstrap-agent-jwt" "$OUT"
isolation_canary_check isolation "$CANARY_DIR"

# ================================================================ the discharge
if [ "${MC_MUTANT:-0}" = "1" ]; then
  :
else
  MC_LIB="$REPO_ROOT/scripts/lib/mutation-control.sh"
  # FATAL rather than a skip, as in floor-claim-test.sh: a run that cannot
  # discharge must not read as one that did.
  if [ -r "$MC_LIB" ]; then
    echo "== discharge: the assertions above are shown to be able to fail"
    # shellcheck source=/dev/null
    . "$MC_LIB"
    mc_ok()  { ok "$*"; }
    mc_bad() { bad "$*"; }
    # Staged under $SANDBOX/stage, so every mutant is
    # $SANDBOX/stage/mutation-control/mN/coord-revive.sh: three directories
    # below $SANDBOX, where its resolver's first two rungs find $SANDBOX/scripts.
    mc_init ".claude/skills/coord-revive/tenant-arg-test.sh" "$SANDBOX/stage"
    # The staging control -- an unmutated copy in the mutants' own layout,
    # which must run green, and its rung-1 check -- lives in the shared helper.
    isolation_staging_control "$SCRIPT" "$REPO_ROOT" -- bash "$0"
    # The origin sentinel's own discharge. L6 is re-pointed at ANOTHER loopback
    # address rather than back at its remote default, so the re-run that must
    # redden sends nothing off the box either.
    # Killed only by the sentinel's own FAIL line (isolation_sentinel_reds):
    # (e5)'s LIVE-over-L6 assertions redden on this mutation too, and a kill
    # they alone made would prove nothing about the sentinel.
    mc_expect_red "L6 ignores its override, so the web host is not the pinned dead port" \
      "$SCRIPT" 's|^WEB_URL="\${QONTINUI_WEB_HTTP_URL:-https://api.qontinui.io}"$|WEB_URL="http://127.0.0.2:1"|' \
      -- isolation_sentinel_reds bash "$0"
    mc_expect_red "never put the tenant on the invoke body" \
      "$SCRIPT" 's/^      MINVOKE_BODY="{\\"args\\":{\\"tenantId\\":\\"\$SESSION_TENANT\\"}}"$/      MINVOKE_BODY="{}"/' \
      -- bash "$0"
    mc_expect_red "send the tenant at the TOP level (the pre-fix body the runner drops)" \
      "$SCRIPT" 's/^      MINVOKE_BODY="{\\"args\\":{\\"tenantId\\":\\"\$SESSION_TENANT\\"}}"$/      MINVOKE_BODY="{\\"tenantId\\":\\"$SESSION_TENANT\\"}"/' \
      -- bash "$0"
    mc_expect_red "never say TENANT DIFFERS" \
      "$SCRIPT" 's/^  \[ -n "\${LIVE_TENANT_DIFFERS:-}" \] && echo "\$LIVE_TENANT_DIFFERS"$/  :/' \
      -- bash "$0"
    mc_expect_red "L3 acting-bearer LIVE names no tenant" \
      "$SCRIPT" 's/tenant_lines "\$TOKEN" .* claim-only$/:/' \
      -- bash "$0"
    mc_expect_red "L6 web-host LIVE names no tenant" \
      "$SCRIPT" 's/tenant_lines "\$WEBJWT" .* claim-only$/:/' \
      -- bash "$0"
    # tenant_label moved to the call-tenant module beside envelope.sh (plan
    # 2026-11-23-coord-revive-call-acts-in-an-unchecked-tenant, D6), so the
    # mutant now drops the label at the TENANT line's own call site.
    mc_expect_red "name the acting tenant without its slug" \
      "$SCRIPT" 's/^  LIVE_TENANT_NOTE="acting tenant \$(tenant_label_or "\$acting" UNKNOWN) /  LIVE_TENANT_NOTE="acting tenant ${acting:-UNKNOWN} /' \
      -- bash "$0"
    mc_expect_red "trust whatever token comes back, whichever tenant it claims" \
      "$SCRIPT" 's/^      if \[ "\$MCLAIM" != /      if false \&\& [ "$MCLAIM" != /' \
      -- bash "$0"
    mc_expect_red "never send the tenant to the nonce mint" \
      "$SCRIPT" 's/^      NTENANT_ARGS="--tenant \$SESSION_TENANT"$/      NTENANT_ARGS=""/' \
      -- bash "$0"
    mc_expect_red "call a minted nonce LIVE without reading its tenant back" \
      "$SCRIPT" 's/^      if \[ -z "\$SESSION_TENANT" \]; then$/      if true; then/' \
      -- bash "$0"
    mc_expect_red "collapse the nonce mint's tenant refusals into MINT_UNKNOWN" \
      "$SCRIPT" '/^      6)   NREF=/,/^           esac ;;$/d' \
      -- bash "$0"
    mc_expect_red "decode the claim without mapping base64url - and _" \
      "$SCRIPT" "s/ | cut -d. -f2 | tr '_-' '\\/+')\"\$/ | cut -d. -f2)\"/" \
      -- bash "$0"
    mc_expect_red "decode the claim without restoring base64 padding" \
      "$SCRIPT" '/^  \[ "\$pad" -gt 0 \] && seg=/d' \
      -- bash "$0"
    mc_expect_red "read a named tenant's null as RUNNER_SIGNED_OUT" \
      "$SCRIPT" 's/^                 \*get_coord_device_token) if \[ -n "\$SESSION_TENANT" \]; then$/                 *get_coord_device_token) if false; then/' \
      -- bash "$0"
    # Mutated to a DEAD port, never to the real default: a mutant that reached
    # 9876 would talk to whatever runner really runs on this box.
    mc_expect_red "ignore QONTINUI_RUNNER_API_PORT when choosing the runner" \
      "$SCRIPT" 's/^  \*) RUNNER_DEFAULT_ORIGIN=.*$/  *) RUNNER_DEFAULT_ORIGIN="${QONTINUI_RUNNER_URL:-http:\/\/127.0.0.1:1}" ;;/' \
      -- bash "$0"
    mc_expect_red "trust an L5 token whatever tenant it claims" \
      "$SCRIPT" 's/^            if \[ -n "\$SESSION_TENANT" \]; then$/            if false; then/' \
      -- bash "$0"
    mc_expect_red "re-read the census on the runner that answered the mint (C1)" \
      "$SCRIPT" '/^      # The session tenant was resolved ONCE, before the mint; nothing here re-reads it\.$/a\      SESSION_TENANT_DONE=""; CENSUS_DONE=""; SESSION_TENANT=""; SESSION_TENANT_SRC=""; RUNNER_DEFAULT_ORIGIN="${NURL%/coord-mcp}"; resolve_session_tenant' \
      -- bash "$0"
    mc_expect_red "check the invoke token's claim only for get_coord_device_token (W1)" \
      "$SCRIPT" 's/^    if \[ -n "\$SESSION_TENANT" \]; then$/    if [ -n "$SESSION_TENANT" ] \&\& [ "$MCMD" = get_coord_device_token ]; then/' \
      -- bash "$0"
    mc_expect_red "read the runner's 401 DEVICE_TOKEN_EXPIRED as a generic mint failure" \
      "$SCRIPT" '/^    \*"DEVICE_TOKEN_EXPIRED:"\*)$/,+1d' \
      -- bash "$0"
    mc_expect_red "send an older build's expired token instead of decoding its exp" \
      "$SCRIPT" 's/^    if \[ -n "\$MEXP" \] && /    if false \&\& /' \
      -- bash "$0"
    mc_expect_red "never put the tenant on the L5 credential body" \
      "$SCRIPT" '/^    \[ -n "\$SESSION_TENANT" \] && BOOT_REQ=/d' \
      -- bash "$0"
    mc_trailer "$((PASS + FAIL))"
  else
    echo "FATAL: cannot read $MC_LIB (resolved from HERE=$HERE), so the discharge cannot run"
    exit 1
  fi
fi

echo "--------------------------------------------------------------"
if [ "$FAIL" -eq 0 ]; then
  echo "PASS  $PASS assertions, 0 failures"
  exit 0
fi
echo "$FAIL of $((PASS + FAIL)) assertions FAILED:"
for f in "${FAILED_CASES[@]}"; do echo "  - $f"; done
exit 1
