#!/bin/bash
# coord-revive-call-tenant.sh -- WHOSE tenant a `coord-revive.sh call` / `tools`
# acts in, which tenant it was EXPECTED to act in, and whether it may send.
#
# SOURCE this; do not execute it. coord-revive.sh sources it through
# __resolve_fleet_script exactly as it sources lib/envelope.sh, and refuses
# (typed exit 127, LOCAL) without it. It is carried to checkout-less devices
# through the skill's `_scripts/lib/` render (check #64's ROSTER).
#
# Plan 2026-11-23-coord-revive-call-acts-in-an-unchecked-tenant, Phase 1.
# The verbs ride the NEAREST .mcp.json above $PWD, and the runner proxy decides
# the acting tenant per nonce AND per request. So on a device bound to several
# tenants a `call` run from another session's worktree (shape 1), or over an
# unpinned nonce that re-resolved since the last call (shape 2), answered about
# another tenant -- and a write landed there -- while the OK line named a file
# and no tenant. Reproduced 2026-11-23 (coord finding 2791c71f).
#
# WHAT LIVES HERE (and why not in coord-revive.sh): the verb block runs and
# EXITS before the cascade's tenant helpers are defined, so the verbs could
# not call them; and the script is already ~6,000 lines. The helpers the
# cascade ALSO uses (is_uuid, slug_of, tenant_label, tenant_label_or, the
# identity-answer parse, the census row read) MOVED here rather than being
# copied. The caller provides: $TMPD, $JSON_READER, $PROBE_TIMEOUT,
# $PROBE_CONNECT_TIMEOUT, $RUNNER_DEFAULT_ORIGIN, curl_path, build_rpc and
# find_own_cfg -- all resolved at CALL time, never at source time.
#
#   is_uuid <s>                     0 when <s> is a uuid
#   identity_parse <body-file>      IDP_* from a coord_query_identity answer
#                                   (and the answer stamp / runner notice of ANY
#                                   tool answer)
#   slug_of / tenant_label / tenant_label_or
#                                   labels from the last identity read (BID_*)
#   census_terminal_row             CENSUS_* from the runner's session census row
#                                   for $QONTINUI_TERMINAL_ID (one GET per run)
#   resolve_call_expected_tenant    D1: CX_TENANT / CX_KIND / CX_SRC / CX_NOTE
#   call_tool_class <tool>          D2: `read` only when the tool is on
#                                   lib/coord-read-only-tools.txt; else `write`
#   door_acting_tenant <url> <hdr-file>
#                                   D4: DAT_* -- coord_query_identity over the
#                                   SAME door and header file the verb will send
#   call_tenant_verdict <class>     D3: CTV_VERDICT proceed|refuse, CTV_CODE,
#                                   CTV_LINE, CTV_DIFFERS
#   cfg_ownership_label <kind>      D5: the `source=` label of the verb's OK line
#   call_tenant_refuse_invalid_name <verb> <tool>
#                                   TENANT_INVALID for a non-uuid named tenant,
#                                   run once before the verb resolves any door
#   call_tenant_gate <attempt>      the per-POST-attempt pre-flight the verb runs
#   call_tenant_after <body-file>   the TENANT lines read off the call's answer
#
# Every line this module prints starts `coord-revive: TENANT` (never
# `coord-revive: <verb> -> `, which is the ONE verdict line a run prints) except
# the refusal, which IS the verdict: `coord-revive: <verb> -> TENANT_MISMATCH`,
# `-> TENANT_UNKNOWN` or `-> TENANT_INVALID`, after which the verb exits 8 with
# NOTHING sent. Exit 8 always means the identity pre-flight ANSWERED and the
# tenant it named differs or none could be settled (call_tenant_gate), or the
# named one is not a uuid (TENANT_INVALID, call_tenant_refuse_invalid_name,
# before any door is resolved): a pre-flight the door did not carry is the
# door's own verdict (call_tenant_gate's return 11), never a TENANT_* one.
#
# shellcheck disable=SC2034  # the CENSUS_* / BID_* globals are read by the sourcing script

is_uuid() {
  local re='^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}$'
  [[ "$1" =~ $re ]]
}

_ct_lower() { printf '%s' "$1" | tr 'A-F' 'a-f'; }

# _ct_trim <s> -> <s> without surrounding ASCII whitespace: space, tab, LF, CR,
# VT and FF, and nothing else -- never a no-break space or any other Unicode
# space, in any locale (the set is spelled out, so the locale's [:space:] does
# not decide it). A NAMED tenant is read through this in both places below,
# and the PowerShell twin trims the SAME six characters
# ($script:CoordTenantTrimChars, coord-credential.psm1): a uuid read from a
# CRLF file is that uuid in both twins, and one padded with a no-break space
# is TENANT_INVALID in both.
_ct_trim() {
  local v="$1" ws=$' \t\n\r\v\f'
  v="${v#"${v%%[!"$ws"]*}"}"; v="${v%"${v##*[!"$ws"]}"}"
  printf '%s' "$v"
}

# call_tenant_refuse_invalid_name <verb> <tool label> -> 0 to go on, 8 refused.
# A $QONTINUI_TENANT_ID that is set but is not a uuid (after the trim above)
# NAMES a tenant nobody can honour, so it is refused as TENANT_INVALID -- for
# every call and `tools`, `call coord_query_identity` included -- BEFORE the
# verb resolves a door or reads a credential, exactly where the PowerShell twin
# refuses it (coord-read.ps1 Invoke-CoordProxyVerb, before
# Get-CoordOwnProxyConfig). Read as "nothing named" instead, a read would run
# unguarded on the tenant the caller tried and failed to name. The refusal
# names no door because none was resolved; NOTHING was sent.
call_tenant_refuse_invalid_name() { # <verb> <tool label>
  [ -n "${QONTINUI_TENANT_ID:-}" ] || return 0
  local ct_named ct_shown
  ct_named="$(_ct_trim "$QONTINUI_TENANT_ID")"
  is_uuid "$ct_named" && return 0
  ct_shown="$(printf '%s' "$ct_named" | LC_ALL=C tr -c ' -~' '?')"
  [ "${#ct_shown}" -gt 80 ] && ct_shown="${ct_shown:0:80}..."
  echo "coord-revive: $1 -> TENANT_INVALID (\$QONTINUI_TENANT_ID is '$ct_shown', which is not a uuid, so the tenant it names cannot be honoured. Tool $2; refused before any door was resolved or any credential read, so NOTHING was sent, not even the identity pre-flight - a decision, not a fault. Remedy: set \$QONTINUI_TENANT_ID to the tenant's uuid (a slug is not accepted), or unset it)" >&2
  return 8
}

# _ct_py -> the python that reads answers: the JSON reader when it is one, else
# the first python on PATH. Empty when there is none.
_ct_py() {
  case "$JSON_READER" in
    jq) command -v python3 || command -v python || true ;;
    *) printf '%s' "$JSON_READER" ;;
  esac
}

# ----- identity_parse <body-file> ---------------------------------------------
# ONE parser for every coord_query_identity answer (bearer_identity's and
# door_acting_tenant's used to differ: one read structuredContent, the other
# only content[]). Sets:
#   IDP_TENANT  the acting tenant_id (a uuid), or empty with IDP_REASON set
#   IDP_SLUG    its slug when coord named one as a plain word, else empty
#   IDP_NBIND   how many device_tenant_bindings coord listed, or empty when the
#               answer carried no readable bindings block (UNKNOWN, not zero)
#   IDP_PAIRS   `<uuid>=<slug>` per binding, the slug `-` when unnamed
#   IDP_STAMP   coord's `_meta["io.qontinui/answered_by"]` tenant: a uuid, `-`
#               (stamped, naming no tenant), or empty (no stamp at all)
#   IDP_NOTICE  the runner proxy's `io.qontinui/tenant_notice`, one line, or empty
# The stamp and notice are read off ANY tool answer, so call_tenant_after uses
# this for a call that is not an identity read too (its IDP_TENANT is then
# empty, which it does not read).
IDP_TENANT=""; IDP_SLUG=""; IDP_NBIND=""; IDP_PAIRS=""; IDP_REASON=""; IDP_STAMP=""; IDP_NOTICE=""
identity_parse() { # <body-file>
  local py out l
  IDP_TENANT=""; IDP_SLUG=""; IDP_NBIND=""; IDP_PAIRS=""; IDP_REASON=""; IDP_STAMP=""; IDP_NOTICE=""
  py="$(_ct_py)"
  if [ -z "$py" ]; then IDP_REASON="no python to read the identity answer (LOCAL)"; return 0; fi
  # Three lines out: `ok <tenant> <slug|-> <nbind|-> <uuid=slug ...>` or
  # `reason <text>`; `stamp <uuid|-|none>`; `notice <one line|->`. Slugs are
  # kept only when they are plain words: they are printed.
  out="$(CT_BODY="$(curl_path "$1")" "$py" -c 'import json,os,re,sys
raw=open(os.environ["CT_BODY"],encoding="utf-8",errors="replace").read()
m=re.search(r"^data:\s*(\{.*\})\s*$", raw, re.M)
word=re.compile(r"[A-Za-z0-9._-]{1,64}")
uuid=re.compile(r"[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}")
def w(v): return v if isinstance(v,str) and word.fullmatch(v) else "-"
try: d=json.loads(m.group(1) if m else raw)
except Exception:
    print("reason not JSON\nstamp none\nnotice -"); sys.exit(0)
if not isinstance(d,dict):
    print("reason not a JSON-RPC object\nstamp none\nnotice -"); sys.exit(0)
r=d.get("result")  # envelope-ok: a missing result prints a named reason below, never a tenant
stamp="none"; notice="-"
if isinstance(r,dict):
    meta=r.get("_meta")
    s=meta.get("io.qontinui/answered_by") if isinstance(meta,dict) else None
    if isinstance(s,dict):
        t=s.get("tenant_id")
        stamp=t.lower() if isinstance(t,str) and uuid.fullmatch(t.strip()) else "-"
    sc=r.get("structuredContent")
    n=sc.get("io.qontinui/tenant_notice") if isinstance(sc,dict) else None
    if isinstance(n,str) and n.strip():
        notice="".join(ch if ch.isprintable() else " " for ch in n)[:300]
first=None
if "error" in d:
    e=d.get("error"); c=e.get("code") if isinstance(e,dict) else None
    first="reason JSON-RPC error %s" % (c if isinstance(c,int) else w(c))
elif not isinstance(r,dict) or r.get("isError"):
    first="reason the identity call carried no usable result"
else:
    objs=[r.get("structuredContent")]+[c.get("text") for c in (r.get("content") or []) if isinstance(c,dict)]
    o=None
    for x in objs:
        if isinstance(x,str):
            try: x=json.loads(x)
            except Exception: continue
        if isinstance(x,dict) and isinstance(x.get("tenant_id"),str) and x.get("tenant_id"):
            o=x; break
    if o is None:
        first="reason the identity answer carried no string tenant_id"
    elif not uuid.fullmatch(o["tenant_id"]):
        first="reason the acting tenant_id is not a uuid"
    else:
        b=o.get("device_tenant_bindings")
        ids=(b or {}).get("tenant_ids") if isinstance(b,dict) else None
        pairs=[]; n="-"
        if isinstance(ids,list):
            for x in ids:
                if isinstance(x,dict) and isinstance(x.get("tenant_id"),str) and uuid.fullmatch(x["tenant_id"]):
                    pairs.append("%s=%s" % (x["tenant_id"].lower(), w(x.get("tenant_slug"))))
            n=str(len(pairs)) if len(pairs)==len(ids) else "-"
        first="ok %s %s %s %s" % (o["tenant_id"], w(o.get("tenant_slug")), n, " ".join(pairs))
print(first); print("stamp "+stamp); print("notice "+notice)' 2>/dev/null | tr -d '\r')"
  while IFS= read -r l; do
    case "$l" in
      "ok "*)
        l="${l#ok }"; IDP_TENANT="${l%% *}"; l="${l#* }"
        IDP_SLUG="${l%% *}"; [ "$IDP_SLUG" = "-" ] && IDP_SLUG=""; l="${l#* }"
        IDP_NBIND="${l%% *}"; [ "$IDP_NBIND" = "-" ] && IDP_NBIND=""
        case "$l" in *" "*) IDP_PAIRS="${l#* }" ;; *) IDP_PAIRS="" ;; esac ;;
      "reason "*) IDP_REASON="${l#reason }" ;;
      "stamp none") IDP_STAMP="" ;;
      "stamp "*) IDP_STAMP="${l#stamp }" ;;
      "notice -") IDP_NOTICE="" ;;
      "notice "*) IDP_NOTICE="${l#notice }" ;;
    esac
  done <<EOF
$out
EOF
  [ -n "$IDP_TENANT" ] || [ -n "$IDP_REASON" ] || IDP_REASON="the identity answer could not be read (LOCAL)"
  return 0
}

# ----- labels ------------------------------------------------------------------
# slug_of <tenant> -> the slug coord named for it in the last identity read
# (BID_TENANT / BID_SLUG / BID_SLUGS, set by bearer_identity or the verb's
# pre-flight), or nothing.
BID_TENANT=""; BID_SLUG=""; BID_SLUGS=""; BID_REASON=""
slug_of() {
  local want p
  want="$(_ct_lower "$1")"
  [ -n "$want" ] || return 0
  [ "$(_ct_lower "$BID_TENANT")" = "$want" ] && [ -n "$BID_SLUG" ] && { printf '%s' "$BID_SLUG"; return 0; }
  for p in $BID_SLUGS; do
    [ "${p%%=*}" = "$want" ] && [ "${p#*=}" != "-" ] && { printf '%s' "${p#*=}"; return 0; }
  done
  return 0
}
tenant_label() { local g; g="$(slug_of "$1")"; printf '%s (%s)' "${g:-slug UNKNOWN}" "$1"; }
tenant_label_or() { if [ -n "$1" ]; then tenant_label "$1"; else printf '%s' "$2"; fi; } # <tenant> <when-empty>

# ONE DEADLINE for the whole verb. The verb sets CT_DEADLINE_MS (epoch ms) to
# its start plus COORD_REVIVE_CALL_TIMEOUT before its first request
# (ct_deadline_start); the census GET, the identity pre-flight and the call
# POST all spend from it, so the cap bounds the verb, not each request (a
# caller such as coord-inbox-drain.sh runs a write under a 2 s cap inside an
# outer `timeout cap+1`, and three separately-capped requests could take 3x
# that and be killed mid-POST). Unset, every request keeps its own budget.
#   _ct_now_ms             epoch milliseconds, or empty when unmeasurable
#   ct_deadline_start <s>  CT_DEADLINE_MS = now + <s> (a positive number), else unset
#   ct_remaining           seconds left, 3 decimals; `0` when under 0.1 s is left
#                          (curl's -m 0 means NO limit, so 0 is never passed on);
#                          empty when no deadline is set
#   _ct_budget             the -m for this module's own requests:
#                          min(PROBE_TIMEOUT, ct_remaining), `0` when spent
CT_DEADLINE_MS=""
_ct_now_ms() {
  local t="${EPOCHREALTIME:-}"
  t="${t/[.,]/}"
  case "$t" in
    ''|*[!0-9]*) t="$(date +%s%3N 2>/dev/null)"; case "$t" in ''|*[!0-9]*) return 0 ;; esac; printf '%s' "$t" ;;
    *) printf '%s' "${t%???}" ;;
  esac
}
ct_deadline_start() { # <seconds>
  CT_DEADLINE_MS=""
  local now ms
  now="$(_ct_now_ms)"; [ -n "$now" ] || return 0
  ms="$(awk -v c="$1" 'BEGIN { if (c ~ /^[0-9]+(\.[0-9]+)?$/ && c + 0 > 0) printf "%d", c * 1000 }')"
  [ -n "$ms" ] && CT_DEADLINE_MS=$((now + ms))
  return 0
}
ct_remaining() {
  [ -n "$CT_DEADLINE_MS" ] || return 0
  local now
  now="$(_ct_now_ms)"
  [ -n "$now" ] || { printf '0'; return 0; }
  awk -v d="$CT_DEADLINE_MS" -v n="$now" 'BEGIN { r = (d - n) / 1000; if (r < 0.1) print "0"; else printf "%.3f\n", r }'
}
_ct_budget() {
  local p="${PROBE_TIMEOUT:-15}" r
  r="$(ct_remaining)"
  [ -n "$r" ] || { printf '%s' "$p"; return 0; }
  awk -v p="$p" -v r="$r" 'BEGIN {
    if (p !~ /^[0-9]+(\.[0-9]+)?$/ || r + 0 < p + 0) print r; else print p }'
}

# ----- census_terminal_row ------------------------------------------------------
# The runner's session census row for THIS terminal ($QONTINUI_TERMINAL_ID), read
# from the spawning runner ($RUNNER_DEFAULT_ORIGIN) ONCE per run. Sets
# CENSUS_STATE (row | unknown), CENSUS_REASON (why unknown, a whole phrase the
# caller appends), and for a row the fields D1 and D5 read, each EMPTY when
# absent or not a string -- never defaulted:
#   CENSUS_TENANCY          object | absent (a build predating the block)
#   CENSUS_ROW_TENANT       tenancy.row.tenantId
#   CENSUS_CRED_STATUS / CENSUS_CRED_TENANT / CENSUS_CRED_REASON
#                           tenancy.credential.{status,tenantId,reason}
#   CENSUS_REPO_STATUS / CENSUS_REPO_TENANT / CENSUS_REPO_CALLER_NAMED
#                           tenancy.repoExpected.{status,tenantId,callerNamedTenantId}
#   CENSUS_SPAWN_DEFAULT / CENSUS_SPAWN_DEFAULT_STATUS
#                           tenancy.row.{spawnDeviceDefaultTenantId,spawnDeviceDefaultStatus}
#   CENSUS_WORKDIR          placement.workingDir
# Field names verified against a live row 2026-11-23 (the plan's Phase 1 step 0).
CENSUS_DONE=""; CENSUS_STATE=""; CENSUS_REASON=""
census_terminal_row() {
  [ -n "$CENSUS_DONE" ] && return 0
  CENSUS_DONE=1
  CENSUS_STATE=unknown; CENSUS_REASON=""
  CENSUS_TENANCY=""; CENSUS_ROW_TENANT=""; CENSUS_CRED_STATUS=""; CENSUS_CRED_TENANT=""; CENSUS_CRED_REASON=""
  CENSUS_REPO_STATUS=""; CENSUS_REPO_TENANT=""; CENSUS_REPO_CALLER_NAMED=""
  CENSUS_SPAWN_DEFAULT=""; CENSUS_SPAWN_DEFAULT_STATUS=""; CENSUS_WORKDIR=""
  if [ -z "${QONTINUI_TERMINAL_ID:-}" ]; then
    CENSUS_REASON="\$QONTINUI_TERMINAL_ID is unset, so the runner's session census cannot name this session (not a runner-spawned terminal)"
    return 0
  fi
  local url="$RUNNER_DEFAULT_ORIGIN/control/sessions/info"
  local body="$TMPD/sessinfo" code ce out l budget
  budget="$(_ct_budget)"
  if [ "$budget" = 0 ]; then
    CENSUS_REASON="the session census was not read: the COORD_REVIVE_CALL_TIMEOUT budget was already spent, so this session's tenant is UNKNOWN"
    return 0
  fi
  : > "$body" 2>/dev/null
  code=$(curl -sS -o "$(curl_path "$body")" -w '%{http_code}' \
    --connect-timeout "$PROBE_CONNECT_TIMEOUT" -m "$budget" "$url" 2>/dev/null)
  ce=$?
  if [ "$ce" != "0" ] || [ "$code" != "200" ]; then
    CENSUS_REASON="the session census $url did not answer 200 (curl exit $ce, HTTP ${code:-none}), so this session's tenant is UNKNOWN"
    return 0
  fi
  # `key=value` lines out; `unknown=<reason>` when there is no row. A missing
  # key is a NAMED reason or an empty field, never a default -- the census is
  # read with a predicate (find this terminal), which the envelope helper's path
  # reads cannot express, so the absence arms are spelled out here instead.
  # Every nested read goes through g(), which reads a NON-object on the way (a
  # `tenancy` or `placement` that is a string or a number) as absent, exactly
  # as the python arm's g() does: `$t.row.tenantId?` raised on a string `$t`
  # or `$t.row` (the `?` covers only the last step), which aborted jq at that
  # line and dropped every LATER field the python arm still read.
  # Both arms print one field per line, and both strip CR: a native Windows jq or
  # python writes CRLF, and Git Bash's `$( )` drops only the LAST line's, so an
  # unstripped `tenancy=object<CR>` read as no tenancy block and a multi-bound
  # device's writes were refused TENANT_UNKNOWN (2026-12-24, jq 1.8.2).
  if [ "$JSON_READER" = jq ]; then
    out="$(jq -r --arg term "$QONTINUI_TERMINAL_ID" '
      def s(v): if (v | type) == "string" then (v | gsub("[\r\n]"; " ")) else "" end;
      def g($o; $p): ($o | try getpath($p) catch null);
      if (.data | type) != "object" then "unknown=census_envelope_absent"
      elif .data.status != "ok" then "unknown=census_unavailable:\(.data.reason // "no_reason")"
      else ([.data.sessions[]? | select(.identity.terminalId? == $term)] | first) as $r
        | if $r == null then "unknown=terminal_not_listed"
          else ($r.tenancy) as $t
            | "tenancy=\(if ($t | type) == "object" then "object" else "absent" end)",
              "row_tenant=\(s(g($t; ["row","tenantId"])))",
              "cred_status=\(s(g($t; ["credential","status"])))",
              "cred_tenant=\(s(g($t; ["credential","tenantId"])))",
              "cred_reason=\(s(g($t; ["credential","reason"])))",
              "repo_status=\(s(g($t; ["repoExpected","status"])))",
              "repo_tenant=\(s(g($t; ["repoExpected","tenantId"])))",
              "repo_caller_named=\(s(g($t; ["repoExpected","callerNamedTenantId"])))",
              "spawn_default=\(s(g($t; ["row","spawnDeviceDefaultTenantId"])))",
              "spawn_default_status=\(s(g($t; ["row","spawnDeviceDefaultStatus"])))",
              "working_dir=\(s(g($r; ["placement","workingDir"])))"
          end
      end' < "$body" 2>/dev/null | tr -d '\r')"  # envelope-ok: a predicate search over the census rows; every absent key maps to a named `unknown` reason or an empty field, never to a tenant
  else
    out="$(QT="$QONTINUI_TERMINAL_ID" "$JSON_READER" -c 'import json,os,sys
try: d=json.load(sys.stdin)
except Exception: print("unknown=census_unparseable"); sys.exit(0)
data=d.get("data") if isinstance(d,dict) else None  # envelope-ok: an absent data object prints the named census_envelope_absent reason below, never a tenant
if not isinstance(data,dict): print("unknown=census_envelope_absent"); sys.exit(0)
if data.get("status")!="ok": print("unknown=census_unavailable:%s" % (data.get("reason") or "no_reason")); sys.exit(0)
rows=[r for r in (data.get("sessions") or []) if isinstance(r,dict) and isinstance(r.get("identity"),dict) and r["identity"].get("terminalId")==os.environ["QT"]]
if not rows: print("unknown=terminal_not_listed"); sys.exit(0)
r=rows[0]; t=r.get("tenancy")
def g(o,*ks):
    for k in ks:
        o=o.get(k) if isinstance(o,dict) else None
    return o.replace("\r"," ").replace("\n"," ") if isinstance(o,str) else ""
print("tenancy=%s" % ("object" if isinstance(t,dict) else "absent"))
print("row_tenant="+g(t,"row","tenantId"))
print("cred_status="+g(t,"credential","status"))
print("cred_tenant="+g(t,"credential","tenantId"))
print("cred_reason="+g(t,"credential","reason"))
print("repo_status="+g(t,"repoExpected","status"))
print("repo_tenant="+g(t,"repoExpected","tenantId"))
print("repo_caller_named="+g(t,"repoExpected","callerNamedTenantId"))
print("spawn_default="+g(t,"row","spawnDeviceDefaultTenantId"))
print("spawn_default_status="+g(t,"row","spawnDeviceDefaultStatus"))
print("working_dir="+g(r,"placement","workingDir"))' < "$body" 2>/dev/null | tr -d '\r')"  # envelope-ok: the same predicate search as the jq arm; every absent key is a named `unknown` reason or an empty field
  fi
  case "$out" in
    "") CENSUS_REASON="session census answered but could not be read (no JSON reader output)"; return 0 ;;
    unknown=*) CENSUS_REASON="session census: ${out#unknown=}"; return 0 ;;
  esac
  while IFS= read -r l; do
    case "$l" in
      tenancy=*) CENSUS_TENANCY="${l#*=}" ;;
      row_tenant=*) CENSUS_ROW_TENANT="${l#*=}" ;;
      cred_status=*) CENSUS_CRED_STATUS="${l#*=}" ;;
      cred_tenant=*) CENSUS_CRED_TENANT="${l#*=}" ;;
      cred_reason=*) CENSUS_CRED_REASON="${l#*=}" ;;
      repo_status=*) CENSUS_REPO_STATUS="${l#*=}" ;;
      repo_tenant=*) CENSUS_REPO_TENANT="${l#*=}" ;;
      repo_caller_named=*) CENSUS_REPO_CALLER_NAMED="${l#*=}" ;;
      spawn_default=*) CENSUS_SPAWN_DEFAULT="${l#*=}" ;;
      spawn_default_status=*) CENSUS_SPAWN_DEFAULT_STATUS="${l#*=}" ;;
      working_dir=*) CENSUS_WORKDIR="${l#*=}" ;;
    esac
  done <<EOF
$out
EOF
  CENSUS_STATE=row
  return 0
}

# ----- D1: the EXPECTED tenant of a call ---------------------------------------
# The authority order of the runner's decide_session_tenant (qontinui-runner
# src-tauri/src/coord_mcp.rs) with the ONE tier that drifts per request -- the
# machine's live pin -- replaced by the FROZEN spawn-time default:
#   $QONTINUI_TENANT_ID                                   NAMED
#   census tenancy.row.tenantId                           derived
#   census tenancy.repoExpected.callerNamedTenantId       derived (a workspace declaration)
#   census tenancy.repoExpected.tenantId, status resolved derived (the repo owner)
#   census tenancy.row.spawnDeviceDefaultTenantId, status recorded
#                                                         derived (frozen at spawn)
#   otherwise UNKNOWN, with every reason kept.
# NOT tenancy.credential.tenantId: that is "the tenant whose slot the proxy
# selects", computed by the SAME per-request decision this guard checks, so for
# an unnamed session it drifts WITH the acting tenant and the comparison could
# never fail. NOT currentDeviceDefaultTenantId either (context only).
# A NEW resolver beside resolve_session_tenant, not a change to it: that one
# answers which tenant a MINT sends, a different question.
# Sets CX_TENANT, CX_KIND (named | derived | ""), CX_SRC, CX_NOTE.
CX_DONE=""; CX_TENANT=""; CX_KIND=""; CX_SRC=""; CX_NOTE=""
resolve_call_expected_tenant() {
  [ -n "$CX_DONE" ] && return 0
  CX_DONE=1
  if [ -n "${QONTINUI_TENANT_ID:-}" ]; then
    local cx_named; cx_named="$(_ct_trim "$QONTINUI_TENANT_ID")"
    if is_uuid "$cx_named"; then
      CX_TENANT="$(_ct_lower "$cx_named")"; CX_KIND=named; CX_SRC="\$QONTINUI_TENANT_ID"
    else
      # call_tenant_refuse_invalid_name refuses this as TENANT_INVALID before
      # the verb resolves a door; the note stays for any other reader.
      CX_NOTE="\$QONTINUI_TENANT_ID is set but is not a uuid, so no tenant was named and the census was not consulted in its place"
    fi
    return 0
  fi
  census_terminal_row
  if [ "$CENSUS_STATE" != row ]; then CX_NOTE="$CENSUS_REASON"; return 0; fi
  if [ "$CENSUS_TENANCY" != object ]; then CX_NOTE="session census: tenancy_block_absent"; return 0; fi
  local cand src
  for cand in row repo_named repo_owner spawn_default; do
    case "$cand" in
      row)          src="tenancy.row.tenantId"; set -- "$CENSUS_ROW_TENANT" ;;
      repo_named)   src="tenancy.repoExpected.callerNamedTenantId"; set -- "$CENSUS_REPO_CALLER_NAMED" ;;
      repo_owner)   src="tenancy.repoExpected.tenantId (status resolved)"
                    if [ "$CENSUS_REPO_STATUS" = resolved ]; then set -- "$CENSUS_REPO_TENANT"; else set -- ""; fi ;;
      spawn_default) src="tenancy.row.spawnDeviceDefaultTenantId (frozen at spawn)"
                    if [ "$CENSUS_SPAWN_DEFAULT_STATUS" = recorded ]; then set -- "$CENSUS_SPAWN_DEFAULT"; else set -- ""; fi ;;
    esac
    if [ -n "$1" ]; then
      if is_uuid "$1"; then
        CX_TENANT="$1"; CX_KIND=derived; CX_SRC="the runner's session census ($src)"
        return 0
      fi
      CX_NOTE="${CX_NOTE}census $src is not a uuid; "
    fi
  done
  CX_NOTE="${CX_NOTE}the session census names no tenant for this terminal (row tenantId, repoExpected status=${CENSUS_REPO_STATUS:-absent}, spawnDeviceDefaultStatus=${CENSUS_SPAWN_DEFAULT_STATUS:-absent})"
}

# ----- D2: read or write --------------------------------------------------------
# An explicit READ allowlist, lib/coord-read-only-tools.txt; EVERY tool not on
# it is a write, so a write tool shipped tomorrow is guarded the day it ships.
# A list this run cannot read classes every tool a write (fail-safe) and says so
# in CT_CLASS_NOTE. `tools` (a tools/list) is a read by construction.
CT_READ_LIST=""; CT_READ_LIST_DONE=""; CT_CLASS_NOTE=""
call_tool_class() { # <tool>
  if [ -z "$CT_READ_LIST_DONE" ]; then
    CT_READ_LIST_DONE=1
    __resolve_fleet_script "lib/coord-read-only-tools.txt"
    if [ -n "$__RFS_PATH" ] && [ -r "$__RFS_PATH" ]; then
      CT_READ_LIST="$(sed -e 's/#.*$//' -e 's/[[:space:]]//g' -e '/^$/d' "$__RFS_PATH" 2>/dev/null)"
    fi
    [ -n "$CT_READ_LIST" ] || CT_CLASS_NOTE=" (the read list lib/coord-read-only-tools.txt was not found or is empty, so EVERY tool is classed a write)"
  fi
  if [ -n "$1" ] && printf '%s\n' "$CT_READ_LIST" | grep -qxF -- "$1"; then
    printf 'read'
  else
    printf 'write'
  fi
}

# ----- D4: the acting tenant, over the door the verb will send -----------------
# door_acting_tenant <url> <header-file>: one tools/call coord_query_identity
# over <url> with a COPY of <header-file> plus `x-qontinui-reporter-step: probe`
# (so rung telemetry does not count it as a real call); the credential headers
# stay byte-identical, whatever the door's shape -- a proxy nonce, a stdio
# shim's staged headers, an Authorization bearer. Sets DAT_TENANT / DAT_SLUG /
# DAT_PAIRS / DAT_NBIND (identity_parse's fields) or DAT_REASON, plus DAT_CE /
# DAT_CODE (curl exit, HTTP status), DAT_BODY / DAT_ERR (the answer and curl's
# stderr, as files) and DAT_BUDGET (the -m it was given), and DAT_CARRIED:
#   yes      the door answered a JSON-RPC object (a tenant, or a NAMED reason
#            why the answer settles none -- a JSON-RPC error, no tenant_id)
#   no       the pre-flight was NOT carried to an answer: a curl failure, any
#            non-200 status (a stale nonce's 401, a 5xx), or a 200 that is not
#            JSON-RPC at all. The DOOR's own verdict then belongs to the caller,
#            never a tenant verdict -- nothing about a tenant was learned.
#   local    a LOCAL fault, nothing about the door: header staging failed (no
#            request left this box), or this box could not read the answer
#            (no python, an unreadable body) -- a reason ending `(LOCAL)`
#   budget   the COORD_REVIVE_CALL_TIMEOUT budget was spent before it: not sent
door_acting_tenant() { # <url> <header-file>
  local url="$1" src="$2" hdr="$TMPD/dat-hdr" body="$TMPD/dat-body" err="$TMPD/dat-err" code ce payload
  DAT_TENANT=""; DAT_SLUG=""; DAT_PAIRS=""; DAT_NBIND=""; DAT_REASON=""; DAT_CE=""; DAT_CODE=""
  DAT_CARRIED=""; DAT_BODY="$body"; DAT_ERR="$err"; DAT_BUDGET="$(_ct_budget)"
  if [ "$DAT_BUDGET" = 0 ]; then
    DAT_REASON="the identity read was not sent: the COORD_REVIVE_CALL_TIMEOUT budget was already spent"; DAT_CARRIED=budget; return 0
  fi
  if ! { cat "$src" > "$hdr" && printf 'x-qontinui-reporter-step: probe\n' >> "$hdr"; } 2>/dev/null || [ ! -s "$hdr" ]; then
    rm -f "$hdr"; DAT_REASON="header staging failed under $TMPD (LOCAL)"; DAT_CARRIED=local; return 0
  fi
  payload="$(build_rpc tools/call coord_query_identity '{}')"
  : > "$body" 2>/dev/null; : > "$err" 2>/dev/null
  code=$(curl -sS -o "$(curl_path "$body")" -w '%{http_code}' --connect-timeout "$PROBE_CONNECT_TIMEOUT" -m "$DAT_BUDGET" \
    -X POST "$url" -H "Content-Type: application/json" -H "Accept: application/json, text/event-stream" \
    -H "@$(curl_path "$hdr")" -d "$payload" 2>"$err")
  ce=$?
  rm -f "$hdr"
  DAT_CE="$ce"; DAT_CODE="${code:-000}"
  if [ "$ce" != "0" ] || [ "$code" != "200" ]; then
    DAT_CARRIED=no
    DAT_REASON="coord_query_identity over this door answered curl exit $ce / HTTP ${code:-none}"; return 0
  fi
  identity_parse "$body"
  DAT_TENANT="$IDP_TENANT"; DAT_SLUG="$IDP_SLUG"; DAT_PAIRS="$IDP_PAIRS"; DAT_NBIND="$IDP_NBIND"; DAT_REASON="$IDP_REASON"
  case "$IDP_REASON" in
    "not JSON"|"not a JSON-RPC object") DAT_CARRIED=no ;;
    *"(LOCAL)") DAT_CARRIED=local ;;
    *) DAT_CARRIED=yes ;;
  esac
}

# ----- D3: the verdict ------------------------------------------------------------
# call_tenant_verdict <class> -- reads CX_* (resolve_call_expected_tenant),
# CT_ACTING / CT_ACTING_BASIS / CT_ACTING_REASON / CT_NBIND / CT_PAIRS (the
# acting read) and CT_TENANT_OK (the override). Sets CTV_VERDICT (proceed |
# refuse), CTV_CODE (TENANT_MISMATCH | TENANT_UNKNOWN, on refuse), CTV_WHY (the
# refusal's reason), CTV_LINE (the TENANT: line), CTV_DIFFERS (a TENANT DIFFERS
# line or empty). Every remedy it names is a STATEMENT the agent can make, never
# a credential or an approval.
call_tenant_verdict() { # <class>
  local class="$1" exp_note acting_l ok_note=""
  CTV_VERDICT=proceed; CTV_CODE=""; CTV_WHY=""; CTV_DIFFERS=""
  if [ -n "$CT_ACTING" ]; then acting_l="$(tenant_label "$CT_ACTING") ($CT_ACTING_BASIS)"
  else acting_l="UNKNOWN ($CT_ACTING_REASON)"; fi
  if [ -n "$CX_TENANT" ]; then exp_note="expected $(tenant_label "$CX_TENANT") from $CX_SRC"
  else exp_note="expected UNKNOWN (${CX_NOTE:-no source named one})"; fi
  [ -n "${CT_TENANT_OK:-}" ] && ok_note="; acknowledged by --tenant-ok $CT_TENANT_OK"
  CTV_LINE="acting $acting_l; $exp_note; tool ${CT_TOOL_NAME:-tools/list} classed $class$ok_note"
  if [ -z "$CT_ACTING" ]; then
    # The identity read is the only evidence of the acting tenant; without it a
    # write cannot be shown to land where it should, and an answer cannot be
    # shown to be a NAMED tenant's -- so a named tenant refuses reads too, here
    # exactly as on a proven mismatch below.
    if [ "$class" = write ]; then
      CTV_VERDICT=refuse; CTV_CODE=TENANT_UNKNOWN
      CTV_WHY="the acting tenant could not be read ($CT_ACTING_REASON), and a write is never sent into a tenant nobody established"
    elif [ "$CX_KIND" = named ]; then
      CTV_VERDICT=refuse; CTV_CODE=TENANT_UNKNOWN
      CTV_WHY="the acting tenant could not be read ($CT_ACTING_REASON), and $CX_SRC NAMES $(tenant_label "$CX_TENANT"); a named tenant refuses reads too, because an answer from a tenant nobody read cannot be shown to be the named one's"
    fi
    return 0
  fi
  if [ -n "${CT_TENANT_OK:-}" ]; then
    # The override acknowledges ONE tenant: the one this call acts in.
    # Folded into variables and proven non-empty (lint #73): an empty fold is
    # a refusal, never an equality.
    local ok_l act_l
    ok_l="$(_ct_lower "$CT_TENANT_OK")"; act_l="$(_ct_lower "$CT_ACTING")"
    if [ -z "$ok_l" ] || [ -z "$act_l" ] || [ "$ok_l" != "$act_l" ]; then
      CTV_VERDICT=refuse; CTV_CODE=TENANT_MISMATCH
      CTV_WHY="--tenant-ok names $(tenant_label "$CT_TENANT_OK"), but this door acts as $(tenant_label "$CT_ACTING"); the override acknowledges only the tenant the call acts in"
    fi
    return 0
  fi
  if [ -n "$CX_TENANT" ]; then
    local cx_l act_l2
    cx_l="$(_ct_lower "$CX_TENANT")"; act_l2="$(_ct_lower "$CT_ACTING")"
    [ -n "$cx_l" ] && [ -n "$act_l2" ] && [ "$cx_l" = "$act_l2" ] && return 0
    CTV_DIFFERS="TENANT DIFFERS from expected $(tenant_label "$CX_TENANT") from $CX_SRC: this door acts as $(tenant_label "$CT_ACTING"), so a tenant-scoped answer is about THAT tenant"
    if [ "$CX_KIND" = named ] || [ "$class" = write ]; then
      CTV_VERDICT=refuse; CTV_CODE=TENANT_MISMATCH
      if [ "$CX_KIND" = named ]; then
        CTV_WHY="this door acts as $(tenant_label "$CT_ACTING"), but $CX_SRC NAMES $(tenant_label "$CX_TENANT"); a named tenant refuses reads too"
      else
        CTV_WHY="this door acts as $(tenant_label "$CT_ACTING"), but this session is expected to act as $(tenant_label "$CX_TENANT") (from $CX_SRC), and $CT_TOOL_NAME is classed a write"
      fi
    fi
    return 0
  fi
  # No expected tenant. A device PROVEN bound to exactly one tenant -- the acting
  # one -- has no ambiguity to resolve (served `coordination`
  # repo-writes-go-to-the-owning-tenant, its ANTI-TRIGGER).
  if [ "${CT_NBIND:-}" = 1 ] && [ "${CT_PAIRS%%=*}" = "$(_ct_lower "$CT_ACTING")" ]; then
    CTV_LINE="$CTV_LINE; the device is bound to that one tenant only"
    return 0
  fi
  if [ "$class" = write ]; then
    CTV_VERDICT=refuse; CTV_CODE=TENANT_UNKNOWN
    if [ -n "${CT_NBIND:-}" ]; then
      CTV_WHY="no expected tenant could be established (${CX_NOTE:-no source named one}) and the device is bound to $CT_NBIND tenants, so this write could land in the wrong one"
    else
      CTV_WHY="no expected tenant could be established (${CX_NOTE:-no source named one}) and the device's bindings could not be read, so a single-tenant device is not proven"
    fi
  fi
}

# ----- D5: is the .mcp.json this verb rode the session's own? -------------------
# "own" only when the walk from the session's OWN working directory (census
# placement.workingDir, the same terminal row D1 reads) finds the same .mcp.json
# pair -- the nearest entry and the proxy entry above a stdio one -- as the walk
# from $PWD did (CT_WALK_PAIR, recorded by the verb right after find_own_cfg).
# A census that does not answer NEVER prints `own`. A label, not a refusal: the
# tenant guard is what bounds the harm.
_ct_phys_file() { # <file> -> the file with its directory resolved physically
  [ -n "$1" ] || return 0
  local d
  d="$(realpath -e -- "$(dirname "$1")" 2>/dev/null)" || d=""
  [ -n "$d" ] || d="$(cd -P "$(dirname "$1")" 2>/dev/null && pwd)" || d=""
  [ -n "$d" ] || d="$(dirname "$1")"
  printf '%s/%s' "$d" "$(basename "$1")"
}
cfg_ownership_label() { # <stdio|proxy>
  local own_word="own-mcp-json" wd pair here_n there_n there_rc there_own
  [ "$1" = stdio ] && own_word="own-mcp-json-stdio-shim"
  census_terminal_row
  if [ "$CENSUS_STATE" != row ]; then
    printf 'source=nearest-mcp-json-above-pwd (ownership UNKNOWN: %s)' "$CENSUS_REASON"; return 0
  fi
  wd="$CENSUS_WORKDIR"
  if [ -z "$wd" ]; then
    printf 'source=nearest-mcp-json-above-pwd (ownership UNKNOWN: the census row carries no placement.workingDir)'; return 0
  fi
  if [ ! -d "$wd" ]; then
    printf 'source=nearest-mcp-json-above-pwd (ownership UNKNOWN: this session'"'"'s workdir %s is not a directory on this box)' "$wd"; return 0
  fi
  # The same walk, from the session's own directory, in a subshell so none of
  # find_own_cfg's globals leak back into the verb.
  pair="$(cd "$wd" 2>/dev/null && { find_own_cfg >/dev/null 2>&1; printf '%s|%s|%s' "$?" "$OWN_CFG_PATH" "$PX_PATH"; })"
  there_rc="${pair%%|*}"; pair="${pair#*|}"
  there_own="${pair%%|*}"
  here_n="$(_ct_phys_file "${CT_WALK_PAIR%%|*}")|$(_ct_phys_file "${CT_WALK_PAIR#*|}")"
  there_n="$(_ct_phys_file "$there_own")|$(_ct_phys_file "${pair#*|}")"
  # Both NEAREST entries are proven non-empty on the line itself; the proxy
  # halves may legitimately both be empty (no proxy entry above a stdio one).
  if [ "$there_rc" = 0 ] && [ -n "${CT_WALK_PAIR%%|*}" ] && [ -n "$there_own" ] && [ "$here_n" = "$there_n" ]; then  # [unconditional-verdict-lint: allow -- the walk's status is observed (there_rc) and both nearest config paths are tested non-empty first; an empty proxy half on both sides is a genuinely equal "no proxy entry"]
    printf 'source=%s' "$own_word"; return 0
  fi
  if [ "$there_rc" = 0 ] && [ -n "$there_own" ]; then
    printf "source=nearest-mcp-json-above-pwd (NOT this session's: its workdir %s resolves %s)" "$wd" "$there_own"
  else
    printf "source=nearest-mcp-json-above-pwd (NOT this session's: its workdir %s resolves no coord-mcp .mcp.json)" "$wd"
  fi
}

# ----- the verb's per-attempt gate ---------------------------------------------
# call_tenant_gate <attempt> -- run INSIDE the verb's POST loop, once per
# attempt, over that attempt's staged $TMPD/vhdr, before its POST. Reads the
# verb's VERB, V_TOOL, CFG_URL, OWN_CFG_KIND, OWN_CFG_PATH, CFG_CRED_PATH,
# PX_PATH and CT_TENANT_OK. Returns:
#   0   proceed (the TENANT: line, and any DIFFERS line, already on stderr)
#   8   refused (the typed verdict line already on stderr; NOTHING was sent)
#   10  the pre-flight itself was provably NOT CARRIED over a stdio door on the
#       first attempt (HTTP 401, curl 6/7) and a proxy entry sits above it: the
#       verb switches to that entry exactly as for a not-carried POST, and the
#       next attempt re-reads its own acting tenant
#   11  a WRITE -- or any call under a NAMED tenant, which refuses reads too --
#       whose pre-flight was NOT carried to an answer (DAT_CARRIED=no:
#       a curl failure, a timeout, a stale nonce's 401, a 5xx, a 200 that is not
#       JSON-RPC). NOTHING was sent, and no tenant verdict is printed -- the
#       verb renders the DOOR's own verdict from DAT_CE / DAT_CODE / DAT_BODY /
#       DAT_ERR with its own classify() and recovery text, because a dead or
#       unauthorised door is not a tenant decision and no tenant remedy clears
#       it. An UNNAMED read whose pre-flight was not carried still proceeds (`acting
#       UNKNOWN`), and its own POST meets the same door.
#   12  a WRITE (or a call under a NAMED tenant) whose pre-flight could not
#       run or be read for a LOCAL reason
#       (DAT_CARRIED=local: header staging, no python, an unreadable answer).
#       NOTHING was sent; the verb reports NOT_STARTED_LOCAL_RESOURCE, exit 7.
#   13  a WRITE (or a call under a NAMED tenant) whose pre-flight found the
#       COORD_REVIVE_CALL_TIMEOUT budget
#       already spent (DAT_CARRIED=budget) -- which is also where a census
#       that ate the whole budget ends, since the census is read first.
#       Over this door nothing was sent. A stdio door tried first may have
#       been sent an identity read (return 10), or the read and a call POST
#       it refused (401, curl 6/7). The verb reports
#       CALL_BUDGET_EXHAUSTED, exit 1.
# `call coord_query_identity` has no pre-flight (its own answer is read by
# call_tenant_after; it is a read, so this gate never refuses it). Only a
# non-uuid $QONTINUI_TENANT_ID refuses it, and that refusal is
# call_tenant_refuse_invalid_name's, made before any door is resolved.
CT_GATED=""; CT_ACTING=""; CT_ACTING_BASIS=""; CT_ACTING_REASON=""; CT_NBIND=""; CT_PAIRS=""; CT_TOOL_NAME=""; CT_CLASS=""
# door_acting_tenant's results, initialised here as the CT_* above are: a
# `call coord_query_identity` never runs the pre-flight, so an inherited
# DAT_CARRIED=no would otherwise send the verb into its pre-flight verdict for
# a pre-flight that was never sent, where `set -u` aborts it on the first
# unset DAT_* it reads (DAT_CE): exit 1 with no verdict line at all.
DAT_TENANT=""; DAT_SLUG=""; DAT_PAIRS=""; DAT_NBIND=""; DAT_REASON=""; DAT_CE=""; DAT_CODE=""
DAT_CARRIED=""; DAT_BODY=""; DAT_ERR=""; DAT_BUDGET=""
call_tenant_gate() { # <attempt>
  CT_GATED=""
  CT_TOOL_NAME="${V_TOOL:-}"; [ "$VERB" = tools ] && CT_TOOL_NAME="tools/list"
  if [ "$VERB" = call ] && [ "$V_TOOL" = coord_query_identity ]; then return 0; fi
  if [ "$VERB" = tools ]; then CT_CLASS="read"; else CT_CLASS="$(call_tool_class "$V_TOOL")"; fi
  # The EXPECTED tenant (and so the census, when no tenant is named) is read
  # BEFORE the identity pre-flight, as the PowerShell twin does: under the one
  # COORD_REVIVE_CALL_TIMEOUT deadline a slow pre-flight must not starve the
  # census and turn a budget fault into a TENANT_UNKNOWN refusal. A census that
  # eats the whole budget instead leaves the pre-flight nothing, and ends at its
  # own budget return (13). Idempotent (CX_DONE), so the later call below is a
  # no-op.
  resolve_call_expected_tenant  # census before the pre-flight
  door_acting_tenant "$CFG_URL" "$TMPD/vhdr"
  if [ "$1" = 1 ] && [ "$OWN_CFG_KIND" = stdio ] && [ -n "${PX_PATH:-}" ]; then
    case "$DAT_CE:$DAT_CODE" in
      0:401|6:*|7:*)
        echo "coord-revive: TENANT: the identity pre-flight over the stdio door $CFG_URL (credential $CFG_CRED_PATH) was NOT carried (curl exit $DAT_CE, HTTP $DAT_CODE) - nothing was sent; moving to the proxy-shaped entry in $PX_PATH, whose own acting tenant is read before anything is sent over it" >&2
        return 10 ;;
    esac
  fi
  # A pre-flight that settled nothing stops a WRITE, and any call under a NAMED
  # tenant (which refuses reads too): neither may run on an acting tenant nobody
  # read. An unnamed read proceeds (`acting UNKNOWN`).
  local ct_strict="" ct_cls_note="classed $CT_CLASS"
  if [ "$CT_CLASS" = write ]; then ct_strict=1
  elif [ "$CX_KIND" = named ]; then ct_strict=1; ct_cls_note="classed $CT_CLASS, under a tenant $CX_SRC NAMES, which refuses reads too"; fi
  if [ "$DAT_CARRIED" = no ] && [ -n "$ct_strict" ]; then
    echo "coord-revive: TENANT: the identity pre-flight over $CFG_URL was NOT carried to an answer (curl exit $DAT_CE, HTTP $DAT_CODE), so this door's acting tenant is unread and $CT_TOOL_NAME ($ct_cls_note) was NOT sent - the door's own verdict follows" >&2
    return 11
  fi
  if [ "$DAT_CARRIED" = local ] && [ -n "$ct_strict" ]; then
    CT_LOCAL_REASON="$DAT_REASON"
    return 12
  fi
  if [ "$DAT_CARRIED" = budget ] && [ -n "$ct_strict" ]; then
    return 13
  fi
  CT_GATED=1
  CT_ACTING="$DAT_TENANT"; CT_ACTING_REASON="$DAT_REASON"; CT_NBIND="$DAT_NBIND"; CT_PAIRS="$DAT_PAIRS"
  CT_ACTING_BASIS="coord_query_identity over this door, before the call"
  BID_TENANT="$DAT_TENANT"; BID_SLUG="$DAT_SLUG"; BID_SLUGS="$DAT_PAIRS"; BID_REASON="$DAT_REASON"
  resolve_call_expected_tenant
  call_tenant_verdict "$CT_CLASS"
  echo "coord-revive: TENANT: $CTV_LINE" >&2
  [ -n "$CTV_DIFFERS" ] && echo "coord-revive: $CTV_DIFFERS" >&2
  [ "$CTV_VERDICT" = refuse ] || return 0
  local door="$OWN_CFG_PATH"
  [ "$OWN_CFG_KIND" = stdio ] && door="the stdio shim entry in $OWN_CFG_PATH (credential $CFG_CRED_PATH)"
  if [ -z "$CT_ACTING" ]; then
    # The door ANSWERED the identity read but its answer named no tenant (a
    # JSON-RPC error, an isError result, no tenant_id). --tenant-ok cannot
    # acknowledge a tenant nobody read, so it is not offered.
    echo "coord-revive: $VERB -> $CTV_CODE ($CTV_WHY. Tool $CT_TOOL_NAME, classed $CT_CLASS$CT_CLASS_NOTE; door $CFG_URL from $door. NOTHING was sent - the door answered the identity read but named no tenant, so this is a decision, not a transport fault. Remedy: read the door's own answer with 'coord-revive.sh call coord_query_identity' (never refused) and settle why it names no tenant; --tenant-ok cannot acknowledge a tenant that was not read)" >&2
    return 8
  fi
  echo "coord-revive: $VERB -> $CTV_CODE ($CTV_WHY. Tool $CT_TOOL_NAME, classed $CT_CLASS$CT_CLASS_NOTE; door $CFG_URL from $door. NOTHING was sent - a decision, not a fault. Remedy, any one: run from this session's own working directory; name the tenant you mean with \$QONTINUI_TENANT_ID; or, when the acting tenant IS the one you mean, acknowledge it with --tenant-ok $CT_ACTING (or COORD_REVIVE_CALL_TENANT_OK=$CT_ACTING))" >&2
  return 8
}

# ----- after the answer -----------------------------------------------------------
# call_tenant_after <body-file> -- the TENANT lines a carried answer adds:
#   * for `call coord_query_identity` (no pre-flight) the TENANT: line itself,
#     read off the answer (a read: printed, never refused);
#   * coord's answer stamp, `_meta["io.qontinui/answered_by"]`, compared with
#     the pre-flight: `TENANT CHANGED DURING CALL` when they differ, and
#     `answer unstamped` when coord set none (the pre-flight and the call are
#     two requests, so an unpinned nonce may re-resolve between them; the stamp
#     -- qontinui-coord#2582 -- is what closes that);
#   * the runner proxy's own `io.qontinui/tenant_notice`, ECHOED, never used as
#     the expectation (it compares against the nonce OWNER's repo, so another
#     session's nonce reads as agreeing).
call_tenant_after() { # <body-file>
  identity_parse "$1"
  if [ -z "$CT_GATED" ]; then
    CT_ACTING="$IDP_TENANT"; CT_ACTING_REASON="$IDP_REASON"; CT_NBIND="$IDP_NBIND"; CT_PAIRS="$IDP_PAIRS"
    CT_ACTING_BASIS="coord_query_identity's own answer"
    BID_TENANT="$IDP_TENANT"; BID_SLUG="$IDP_SLUG"; BID_SLUGS="$IDP_PAIRS"
    resolve_call_expected_tenant
    CT_TENANT_OK_SAVED="${CT_TENANT_OK:-}"; CT_TENANT_OK=""
    call_tenant_verdict read
    CT_TENANT_OK="$CT_TENANT_OK_SAVED"
    echo "coord-revive: TENANT: $CTV_LINE" >&2
    [ -n "$CTV_DIFFERS" ] && echo "coord-revive: $CTV_DIFFERS" >&2
  fi
  if [ -z "$IDP_STAMP" ]; then
    echo "coord-revive: TENANT: answer unstamped (coord set no io.qontinui/answered_by; the identity read and the call are separate requests, so a re-resolution between them is not excluded)" >&2
  elif [ "$IDP_STAMP" = "-" ]; then
    echo "coord-revive: TENANT: answer stamped with no tenant (its principal carries none)" >&2
  elif [ -n "$CT_ACTING" ] && [ "$IDP_STAMP" != "$(_ct_lower "$CT_ACTING")" ]; then
    echo "coord-revive: TENANT CHANGED DURING CALL: the identity read said $(tenant_label "$CT_ACTING"), the answer is stamped $(tenant_label "$IDP_STAMP") - read that answer as THAT tenant's" >&2
  else
    echo "coord-revive: TENANT: answer stamped $(tenant_label "$IDP_STAMP")" >&2
  fi
  [ -n "$IDP_NOTICE" ] && echo "coord-revive: TENANT: runner notice: $IDP_NOTICE" >&2
  return 0
}
