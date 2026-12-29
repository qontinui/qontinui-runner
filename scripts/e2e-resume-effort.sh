#!/usr/bin/env bash
# e2e-resume-effort.sh — a resumed claude session runs at the effort it last ran at.
#
# Plan: qontinui-dev-notes/plans/2026-10-26-layout-boot-restore-resumes-a-claude-session-without-its-effort-level.md
# (Phase 3). Linux only (it reads /proc). The subject is a throwaway test runner
# the dev supervisor builds from the checkout you name; the script signals, stops
# and closes nothing it did not start: every id it acts on must begin `test-`.
#
# Usage:
#   scripts/e2e-resume-effort.sh --account <claude config dir> [--id <test runner id>] [--keep]
#
# --account is a LOGGED-IN Claude account on this box; each session sends it one
# one-word prompt, because a session with no conversation cannot be resumed.
# --id hands over a test runner YOU already spawned from this checkout with
# CLAUDE_CONFIG_DIR=<account>, instead of building one. It is refused unless it
# lists no terminals; once accepted it is the run's own, killed and stopped.
# --keep leaves the runner, its sessions and the working dir behind.
#
# Sessions (all in one fresh working dir, with PTY holders off, so that no pane
# outlives the runner and every one of them has to be resumed):
#   S1  `claude`, then `/effort max`
#   S2  `claude --effort xhigh`
#   S3  `claude`                       (records the account's default level)
#   S4  `claude --model sonnet`
# `/model` is deliberately not driven: it rewrites the account's default model,
# which every other session on the account shares. That the transcript's model
# replaces an older launch `--model` is pinned by the unit tests in
# src-tauri/src/commands/config.rs.
#
# Checks. "Recorded" is what this script reads out of the session's transcript,
# not what the runner says it read.
#   A. S1-S3, closed and then resumed through POST /control/sessions/resume, run
#      `--effort <recorded>` once, and the row's effort_rendered says the same.
#   B. After a SIGKILL of the runner and a start, the layout boot restore brings
#      all four back as new processes running `--resume <id>` with
#      `--effort <recorded>` and `--model <recorded>` once each, under the same
#      account and working dir.
#
# The device must take agent sessions: where coord's dispatch role closes the agent
# lane (`ci_node`, `bench`), the subject refuses the first session and this exits 2.
#
# Exit: 0 every check passed; 1 a check failed; 2 usage or environment; 3 the
# subject was never built or never became healthy.
#
# State it leaves: accepting claude's folder-trust dialog records the (deleted)
# working dir in the account's .claude.json, which this script does not rewrite.

set -u

SUP=http://127.0.0.1:9875
CHECKOUT=$(cd "$(dirname "$0")/.." && pwd -P)
ACCOUNT="" ID="" KEEP=0
while [ $# -gt 0 ]; do
  case "$1" in
    --account) ACCOUNT="${2:-}"; shift 2 || exit 2 ;;
    --id) ID="${2:-}"; shift 2 || exit 2 ;;
    --keep) KEEP=1; shift ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
[ -d "$ACCOUNT/projects" ] || { echo "--account must name a claude config dir that has been used" >&2; exit 2; }
ACCOUNT=$(readlink -f "$ACCOUNT")
for tool in curl jq python3 git base64; do
  command -v "$tool" >/dev/null || { echo "$tool not found" >&2; exit 2; }
done

FAILS=0
fail() { echo "FAIL: $*"; FAILS=$((FAILS + 1)); }
pass() { echo "PASS: $*"; }
post() { curl -sS -m "${3:-30}" -X POST "$1" -H 'Content-Type: application/json' -d "$2"; }

WORK=$(mktemp -d "${TMPDIR:-/tmp}/qontinui-resume-effort.XXXXXX") && WORK=$(readlink -f "$WORK")
case "$WORK" in ""|/|*[[:space:]]*) echo "unusable working dir '$WORK'" >&2; exit 2 ;; esac
OWNED=0   # 1 once $ID is this run's to signal, close and stop
PROJECT="$ACCOUNT/projects/$(printf '%s' "$WORK" | sed 's/[^A-Za-z0-9]/-/g')"
BASE=""

cleanup() {
  [ "$KEEP" = 1 ] && { echo "kept: runner ${ID:-none}, $WORK"; return; }
  if [ "$OWNED" = 1 ]; then
    [ -n "$BASE" ] && terminals | while read -r tid _; do curl -s -m 20 -o /dev/null -X DELETE "$BASE/terminals/$tid"; done
    post "$SUP/runners/$ID/stop" '{}' 60 >/dev/null; sleep 3
  fi
  local left; left=$(claudes | awk '{print $1}' | tr '\n' ' ')
  if [ -n "$left" ]; then kill -TERM $left 2>/dev/null; sleep 3; fi
  left=$(claudes | awk '{print $1}' | tr '\n' ' ')
  [ -n "$left" ] && echo "WARN: still running in $WORK: $left"
  [ "$OWNED" = 1 ] && [ -n "$BASE" ] && healthy && echo "WARN: runner $ID still answers on $BASE"
  rm -rf "$WORK" "$PROJECT"
}
trap cleanup EXIT

# `<pid> <cmdline>` of every claude working in this run's dir. The dir is fresh
# and unique, so nothing else on the box can be in it.
claudes() {
  local d
  for d in /proc/[0-9]*; do
    [ "$(readlink "$d/cwd" 2>/dev/null)" = "$WORK" ] || continue
    [ "$(cat "$d/comm" 2>/dev/null)" = claude ] || continue
    echo "${d#/proc/} $({ tr '\0' ' ' < "$d/cmdline"; } 2>/dev/null)"
  done
}
# Fails when the listing cannot be read: no answer is not "no terminals".
terminals() { curl -sf -m 10 "$BASE/terminals" | jq -er '(.data.terminals // .terminals) | if type == "array" then "read", (.[] | "\(.id) \(.pid)") else error("no listing") end' 2>/dev/null | sed 1d; return "${PIPESTATUS[1]}"; }
screen() { curl -s -m 10 "$BASE/terminals/$1/buffer" | jq -r '.data.data // empty' | base64 -d 2>/dev/null | sed 's/\x1b\[[0-9;?]*[a-zA-Z]//g'; }
keys() { post "$BASE/terminals/$1/write" "$(jq -nc --arg d "$(printf "$2" | base64)" '{data:$d}')" >/dev/null; }
prompt() { post "$BASE/terminals/$1/submit-prompt" "$(jq -nc --arg m "$2" '{message:$m}')" >/dev/null; }
wait_for() {   # <seconds> <command…>
  local end=$((SECONDS + $1)); shift
  until "$@"; do [ $SECONDS -lt $end ] || return 1; sleep 2; done
}
healthy() { curl -s -m 5 -o /dev/null "$BASE/health"; }

# What a transcript last recorded: `<model> <level>`, `-` for neither.
recorded() {
  python3 - "$PROJECT/$1.jsonl" <<'PY'
import json, re, sys
model = level = None
for line in open(sys.argv[1], encoding="utf-8"):
    try: e = json.loads(line)
    except ValueError: continue
    m = e.get("message") if isinstance(e.get("message"), dict) else {}
    if e.get("type") == "assistant" and str(m.get("model", "")).startswith("claude"):
        model, level = m["model"], e.get("effort", level)
    elif e.get("type") == "user" and isinstance(m.get("content"), str):
        s = re.match(r"<local-command-stdout>Set effort level to (\w+)", m["content"])
        level = s.group(1) if s else level
print(model or "-", level or "-")
PY
}

# The one process resuming $1 carries `$2 $3` exactly once.
carries() {
  python3 - "$1" "$2" "$3" <<'PY'
import sys
argv = open(f"/proc/{sys.argv[1]}/cmdline", "rb").read().decode().split("\0")
flag, want = sys.argv[2:]
got = [argv[i + 1] for i, a in enumerate(argv[:-1]) if a == flag]
got += [a.split("=", 1)[1] for a in argv if a.startswith(flag + "=")]
sys.exit(got != [want])
PY
}
pid_resuming() { claudes | awk -v s="$1" '{for (i=2;i<NF;i++) if ($i=="--resume" && $(i+1)==s) print $1}'; }

check_resumed() {   # <leg> <label> <session id> [flags…]
  local leg=$1 name=$2 sid=$3 pid model level account
  pid=$(pid_resuming "$sid")
  if ! [[ "$pid" =~ ^[0-9]+$ ]]; then fail "$leg $name: not exactly one claude resuming $sid (pids: ${pid:-none})"; return; fi
  read -r model level <<< "$(recorded "$sid")"
  echo "  $leg $name: recorded model=$model effort=$level; pid $pid: $({ tr '\0' ' ' < "/proc/$pid/cmdline"; })"
  if [ "$level" = - ]; then fail "$leg $name: its transcript records no effort, so nothing was tested"
  elif carries "$pid" --effort "$level"; then pass "$leg $name runs at --effort $level"
  else fail "$leg $name does not run at --effort $level"; fi
  carries "$pid" --model "$model" && pass "$leg $name runs --model $model" || fail "$leg $name does not run one --model $model"
  account=$({ tr '\0' '\n' < "/proc/$pid/environ"; } 2>/dev/null | sed -n 's/^CLAUDE_CONFIG_DIR=//p')
  [ "$account" = "$ACCOUNT" ] || fail "$leg $name runs under account '$account'"
}

# ── The subject ───────────────────────────────────────────────────────────────
HEAD_SHA=$(git -C "$CHECKOUT" rev-parse HEAD)
[ -z "$(git -C "$CHECKOUT" status --porcelain)" ] || echo "NOTE: $CHECKOUT is dirty; the subject is not exactly $HEAD_SHA"
if [ -z "$ID" ]; then
  RESP=$(post "$SUP/runners/spawn-test" "$(jq -nc --arg w "$CHECKOUT" --arg a "$ACCOUNT" --arg r "e2e-resume-effort-$$-$(date +%s)" \
    '{rebuild:true, async:true, frontend_strict:true, worktree_path:$w, requester_id:$r, extra_env:{CLAUDE_CONFIG_DIR:$a}}')")
  ID=$(echo "$RESP" | jq -r '.id // empty'); SUB=$(echo "$RESP" | jq -r '.submission_id // empty')
  [ -n "$SUB" ] || { echo "spawn-test refused: $RESP" >&2; ID=""; exit 3; }
  OWNED=1
  built() { STATE=$(curl -s -m 10 "$SUP/build/$SUB/status" | jq -r '.status.state // empty'); [ "$STATE" = succeeded ] || [ "$STATE" = failed ]; }
  wait_for 3600 built; [ "${STATE:-}" = succeeded ] || { echo "the subject was not built (state '${STATE:-none}')" >&2; exit 3; }
fi
case "$ID" in test-*) ;; *) echo "'$ID' is not a test runner" >&2; OWNED=0; exit 2 ;; esac
runner_field() { curl -s -m 10 "$SUP/runners" | jq -r --arg id "$ID" --arg f "$1" '(if type=="array" then . else (.runners // .data) end)[] | select(.id==$id) | .[$f] // empty'; }
PORT=$(runner_field port)
[[ "$PORT" =~ ^[0-9]+$ ]] && [ "$PORT" != 9876 ] || { echo "no test runner $ID (port '$PORT')" >&2; exit 3; }
BASE=http://127.0.0.1:$PORT
wait_for 180 healthy || { echo "$ID never answered on $BASE" >&2; exit 3; }
if [ "$OWNED" = 0 ]; then
  HELD=$(terminals) || { echo "$ID's terminals could not be read; not touching it" >&2; exit 2; }
  [ -z "$HELD" ] || { echo "$ID already has terminals; not touching it" >&2; exit 2; }
  OWNED=1
fi
build() { curl -s -m 10 "$BASE/health" | jq -r '.gitSha // .data.gitSha // empty'; }
BUILT=$(build)
echo "== $ID on $BASE, gitSha ${BUILT:-unknown}, checkout HEAD $HEAD_SHA, account $ACCOUNT, dir $WORK"
case "$BUILT" in ""|unknown) fail "the subject does not say what it was built from" ;;
  *) case "$HEAD_SHA" in "${BUILT%%-*}"*) ;; *) fail "the subject was built from $BUILT, not $HEAD_SHA" ;; esac ;; esac

# PTY holders off, before any pane opens.
SETTINGS="${XDG_CONFIG_HOME:-$HOME/.config}/com.qontinui.runner/instances/$ID/settings.json"
[ -d "$(dirname "$SETTINGS")" ] || { echo "no instance config dir for $ID" >&2; exit 2; }
[ -s "$SETTINGS" ] || echo '{}' > "$SETTINGS"
jq '.terminal = ((.terminal // {}) + {pty_holder:false})' "$SETTINGS" > "$WORK/.settings" && cat "$WORK/.settings" > "$SETTINGS"; rm -f "$WORK/.settings"

# ── The sessions ──────────────────────────────────────────────────────────────
declare -A TID=() SID=()
NAMES="S1 S2 S3 S4"
declare -A CMD=([S1]="claude" [S2]="claude --effort xhigh" [S3]="claude" [S4]="claude --model sonnet")
trusting() { screen "$1" | tr -d ' \r\n' | grep -aq 'Itrustthisfolder'; }
for n in $NAMES; do
  OPENED=$(post "$BASE/terminals" "$(jq -nc --arg t "effort-e2e-$n" --arg c "${CMD[$n]}" --arg w "$WORK" \
    '{title:$t, initial_command:$c, working_dir:$w, page_id:"default"}')")
  TID[$n]=$(echo "$OPENED" | jq -r '.data.id // empty')
  if [ "$(echo "$OPENED" | jq -r '.code // empty')" = role_closes_agent_lane ]; then
    echo "NOT RUN: this device's coord dispatch role takes no agent sessions; run this on a device whose agent lane is open" >&2
    exit 2
  fi
  [ -n "${TID[$n]}" ] || { fail "$n did not open: $(echo "$OPENED" | head -c 300)"; exit 1; }
  # The first claude in a fresh dir asks whether to trust it, with "No, exit"
  # selected; once accepted, the later ones do not ask.
  if [ "$n" = S1 ]; then
    wait_for 60 trusting "${TID[$n]}" || { fail "$n never showed the folder-trust dialog"; screen "${TID[$n]}" | tail -20; exit 1; }
    screen "${TID[$n]}" | tr -d ' ' | grep -aqE '❯[0-9.]*No,exit' && { keys "${TID[$n]}" '\033[B'; sleep 1; }
    keys "${TID[$n]}" '\r'; sleep 8
  fi
done
sleep 20
prompt "${TID[S1]}" "/effort max"; sleep 5
for n in $NAMES; do prompt "${TID[$n]}" "Reply with the single word: ok"; done

session_of() { python3 - "$SETTINGS" "$1" <<'PY'
import json, os, sys
root = os.path.dirname(sys.argv[1]); out = None
for d, _, fs in os.walk(root):
    for f in ("terminal-sessions.json", "terminal-sessions.wal.jsonl"):
        if f not in fs: continue
        text = open(os.path.join(d, f), encoding="utf-8").read()
        for chunk in ([text] if f.endswith("s.json") else text.splitlines()):
            try: stack = [json.loads(chunk)]
            except ValueError: continue
            while stack:
                o = stack.pop()
                if isinstance(o, dict):
                    if o.get("terminalId") == sys.argv[2] and o.get("claudeSessionId"): out = o["claudeSessionId"]
                    stack.extend(o.values())
                elif isinstance(o, list): stack.extend(o)
print(out or "")
PY
}
answered() { local s; s=$(session_of "$1"); [ -n "$s" ] && [ -f "$PROJECT/$s.jsonl" ] && [ "$(recorded "$s" | cut -d' ' -f1)" != - ]; }
for n in $NAMES; do
  wait_for 120 answered "${TID[$n]}" || { fail "$n never answered its prompt"; screen "${TID[$n]}" | tail -20; exit 1; }
  SID[$n]=$(session_of "${TID[$n]}")
  echo "  $n: terminal ${TID[$n]} session ${SID[$n]} recorded $(recorded "${SID[$n]}")"
done
[ "$(recorded "${SID[S1]}")" = "$(recorded "${SID[S1]}" | cut -d' ' -f1) max" ] || fail "S1 did not record max"
[ "$(recorded "${SID[S2]}" | cut -d' ' -f2)" = xhigh ] || fail "S2 did not record xhigh"

# ── Leg A: close, then the resume door ────────────────────────────────────────
for n in S1 S2 S3; do curl -s -m 20 -o /dev/null -X DELETE "$BASE/terminals/${TID[$n]}"; done
only_s4() { [ "$(claudes | wc -l)" = 1 ]; }
wait_for 30 only_s4 || fail "the closed sessions are still running"
REPORT=$(post "$BASE/control/sessions/resume" "$(jq -nc '{ids:$ARGS.positional}' --args "${SID[S1]}" "${SID[S2]}" "${SID[S3]}")" 300)
echo "leg A report:"; echo "$REPORT" | jq -c '(.data.results // .data.rows // .results // .data)' 2>/dev/null || echo "$REPORT"
for n in S1 S2 S3; do
  check_resumed A "$n" "${SID[$n]}"
  SAID=$(echo "$REPORT" | jq -r --arg s "${SID[$n]}" '[.. | objects | select(.id? == $s and has("verdict"))][0].effort_rendered // "null"')
  [ "$SAID" = "$(recorded "${SID[$n]}" | cut -d' ' -f2)" ] && pass "A $n: its row says effort_rendered=$SAID" || fail "A $n: its row says effort_rendered=$SAID"
done

# ── Leg B: SIGKILL, start, layout boot restore ────────────────────────────────
BEFORE=$(claudes | awk '{print $1}')
[ "$(echo "$BEFORE" | grep -c .)" = 4 ] || fail "expected 4 claude processes before the kill, found: $(echo $BEFORE)"
RPID=$(runner_field pid)
if ! [[ "$RPID" =~ ^[0-9]+$ ]] || ! { tr '\0' '\n' < "/proc/$RPID/environ"; } 2>/dev/null | grep -qxF "QONTINUI_PORT=$PORT"; then
  fail "cannot prove which process $ID is (pid '$RPID'); not killing anything"; exit 1
fi
echo "SIGKILL $ID (pid $RPID)"
kill -KILL "$RPID"
down() { ! healthy; }
wait_for 30 down || { fail "$ID still answers after SIGKILL"; exit 1; }
none() { [ -z "$(claudes)" ]; }
wait_for 30 none || fail "claude processes outlived the runner: $(claudes | cut -c1-120)"
echo "start: $(post "$SUP/runners/$ID/start" '{}' 120 | head -c 200)"
wait_for 180 healthy || { fail "$ID did not come back"; exit 1; }
[ -n "$BUILT" ] && [ "$(build)" = "$BUILT" ] && pass "B the restarted runner is the same build" || fail "B the restarted runner is $(build), not $BUILT"
all_back() { local m; for m in $NAMES; do [ -n "$(pid_resuming "${SID[$m]}")" ] || return 1; done; }
wait_for 240 all_back || echo "not every session came back within 240 s"
for n in $NAMES; do
  check_resumed B "$n" "${SID[$n]}"
  echo "$BEFORE" | grep -qx "$(pid_resuming "${SID[$n]}")" && fail "B $n is a process from before the kill"
done

echo "== $FAILS failure(s)"
[ "$FAILS" = 0 ]
