#!/usr/bin/env bash
# run-bounded.sh -- run each stage of a whole-run-bounded script under a budget,
# kill the stage's process GROUP when the budget runs out, and backstop the run
# with a watchdog that still EMITS a verdict. Sourced, never executed.
#
# Plan 2026-11-21-quiesce-check-whole-run-bound (Phases 2 and 3, D2 and D5).
# Its one consumer is .claude/skills/return-to-main/machine-quiesce-check.sh,
# which the runner scheduler runs as a probe it kills (whole tree) at 120 s: a
# killed probe reads NOT met with no reason, so every stage is cut on a budget
# carved from one run deadline, and a cut stage reads UNKNOWN with its name.
#
# The caller sets, before using anything here:
#   RB_WORK          this run's private directory. Written here: stage.pgid
#                    (the process group of the stage running now), stages.cut
#                    (one stage name per line, each cut stage once), cut.<stage>
#                    (the whole second of the run the stage was cut at), and
#                    emit.lock (taken by whoever prints the one document).
#                    Read here: stages.tsv (the stage ledger: name, status,
#                    elapsed_ms, budget_s, detail) and stage.current (`<name>
#                    TAB <start_ms>` of the stage running now).
#   RB_START_MS      the run's start on the real clock, in milliseconds
#   RB_PY            (array) a proven python argv prefix: the no-`timeout`
#                    fallback, and nothing else
#   RB_DEADLINE_JSON, RB_RESERVE_JSON
#                    the deadline and the emit reserve as JSON numbers, for the
#                    minimal document
# and calls rb_init once (after lib/hook-json.sh is sourced, so its `timeout`
# resolution is reused).
#
# run_bounded <stage> <secs> <cmd...>
#   Runs <cmd> for at most <secs> seconds (a decimal). GNU `timeout -k 2` when one
#   resolves -- through hook-json.sh's _hp3_timeout, which refuses Windows'
#   System32\timeout.exe (a key-press wait Git Bash can resolve), never a bare
#   `command -v timeout`; it puts the command in a process group of its own and
#   signals the group, so a stage's grandchildren die with it (a census killed
#   while its ps child lives keeps the caller's pipe open, and the bound is
#   fiction). Without one, RB_PY runs the command with start_new_session and
#   kills the group with os.killpg (stock macOS has no `timeout`). Either way
#   the group's id goes to $RB_WORK/stage.pgid for the watchdog, and on a cut
#   the group is sent SIGKILL once more (a member that ignored SIGTERM and
#   outlived its leader). <secs> under 0.1 runs nothing. A cut returns 124,
#   marks the stage in stages.cut, records cut.<stage>, and writes ONE stderr
#   line per stage, `machine-quiesce-check: stage <name> cut at <n> s by the
#   run deadline`, to fd 8 (rb_init dups the caller's stderr there, so a
#   caller redirecting the command's stderr to a file does not swallow it).
#   Any other exit is passed through. It signals only process groups it
#   created, and never uses a Windows /T process-tree kill.
#
# rb_watchdog_start <fire_ms> <main_pid>
#   A background watchdog that, at <fire_ms> on the real clock, kills the
#   group in stage.pgid, prints the minimal UNKNOWN document only if it wins
#   `mkdir $RB_WORK/emit.lock` (the final python takes the same lock before it
#   prints, so exactly one document reaches stdout), and sends SIGTERM to
#   <main_pid>. Sets RB_WATCHDOG to its pid. The caller's EXIT trap kills it --
#   unless it has won the lock (emit.lock/watchdog exists): then the trap waits
#   for it, so the document it is printing is never cut short.
#
# rb_minimal_doc <detail>
#   Prints the minimal UNKNOWN document (the no-python fallback's shape) with
#   stages[] read from stages.tsv, the running stage appended as cut, and a
#   run_backstop probe carrying <detail>.

_rb_ms() {
  local t="${EPOCHREALTIME:-}"
  if [ -n "$t" ]; then t="${t/[.,]/}"; _RB_MS=$(( 10#$t / 1000 )); return 0; fi
  t="$(date +%s%N 2>/dev/null)"
  case "$t" in ''|*[!0-9]*) _RB_MS=$(( $(date +%s) * 1000 )) ;; *) _RB_MS=$(( t / 1000000 )) ;; esac
}

# The fallback runner: the command in a new session (its own process group),
# its pgid written for the watchdog, SIGTERM to the group at the budget, SIGKILL
# two seconds later, exit 124. Windows python has no process groups to signal:
# there the direct child is killed (never a /T tree kill).
RB_PYRUN='import os, signal, subprocess, sys, time
pf, secs, cmd = sys.argv[1], float(sys.argv[2]), sys.argv[3:]
posix = os.name == "posix"
kw = {"start_new_session": True} if posix else {"creationflags": getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)}
try:
    p = subprocess.Popen(cmd, **kw)
except OSError as e:
    sys.stderr.write("run_bounded: cannot run %s: %s\n" % (cmd[:1], e))
    sys.exit(127)
try:
    with open(pf, "w") as fh:
        fh.write("%d\n" % p.pid)
except OSError:
    pass
try:
    sys.exit(p.wait(timeout=secs))
except subprocess.TimeoutExpired:
    pass
def sig(s):
    try:
        if posix:
            os.killpg(p.pid, s)
        else:
            p.kill()
    except OSError:
        pass
sig(signal.SIGTERM)
try:
    p.wait(timeout=2)
except subprocess.TimeoutExpired:
    pass
sig(signal.SIGKILL if posix else signal.SIGTERM)
p.wait()
sys.exit(124)'

rb_init() {
  RB_TIMEOUT=""
  if declare -F _hp3_timeout >/dev/null 2>&1; then _hp3_timeout; RB_TIMEOUT="${_HP3_TO:-}"; fi
  exec 8>&2
}

rb_was_cut() { [ -f "$RB_WORK/stages.cut" ] && grep -qx -- "$1" "$RB_WORK/stages.cut"; }

# rb_mark_cut <stage>: the stage is cut (once): stages.cut, cut.<stage>, the stderr line.
rb_mark_cut() {
  rb_was_cut "$1" && return 0
  _rb_ms
  local at=$(( (_RB_MS - RB_START_MS) / 1000 ))
  [ "$at" -ge 0 ] || at=0
  printf '%s\n' "$1" >>"$RB_WORK/stages.cut"
  printf '%s\n' "$at" >"$RB_WORK/cut.$1"
  printf 'machine-quiesce-check: stage %s cut at %s s by the run deadline\n' "$1" "$at" >&8
}

run_bounded() {
  local stage="$1" secs="$2" pid rc
  shift 2
  # Decimal seconds (GNU timeout, curl and the fallback all read a fraction);
  # under 100 ms nothing is started.
  local whole="${secs%%.*}" frac=""
  case "$secs" in *.*) frac="${secs#*.}" ;; esac
  frac="${frac}000"; frac="${frac:0:3}"
  case "$whole$frac" in ''|*[!0-9]*) whole=0; frac=000 ;; esac
  if [ $(( 10#${whole:-0} * 1000 + 10#$frac )) -lt 100 ]; then rb_mark_cut "$stage"; return 124; fi
  if [ -n "$RB_TIMEOUT" ]; then
    # Backgrounded so its pid -- the group GNU timeout makes for itself -- is known.
    "$RB_TIMEOUT" -k 2 "$secs" "$@" 6>&- 7>&- 8>&- &
    pid=$!
    printf '%s\n' "$pid" >"$RB_WORK/stage.pgid"
  else
    "${RB_PY[@]}" -c "$RB_PYRUN" "$RB_WORK/stage.pgid" "$secs" "$@" 6>&- 7>&- 8>&- &
    pid=$!
  fi
  wait "$pid"; rc=$?
  case "$rc" in
    124|137)
      local pg; pg="$(cat "$RB_WORK/stage.pgid" 2>/dev/null)"
      case "$pg" in ''|*[!0-9]*) ;; *) kill -KILL -- "-$pg" 2>/dev/null ;; esac
      : >"$RB_WORK/stage.pgid"
      rb_mark_cut "$stage"
      return 124 ;;
  esac
  : >"$RB_WORK/stage.pgid"
  return "$rc"
}

# rb_json <text>: <text> as the inside of a JSON string.
rb_json() {
  local s="$1"
  s="${s//\\/\\\\}"; s="${s//\"/\\\"}"; s="${s//[[:cntrl:]]/ }"
  printf '%s' "$s"
}

rb_minimal_doc() {
  local detail="$1" rows="" sep="" cuts="" csep="" n st ms b d cur="" cur_st="" el
  if [ -f "$RB_WORK/stages.tsv" ]; then
    while IFS=$'\t' read -r n st ms b d; do
      [ -n "$n" ] || continue
      case "$ms" in ''|*[!0-9]*) ms=0 ;; esac
      case "$b" in ''|*[!0-9.]*) b=null ;; esac
      rows="$rows$sep{\"name\":\"$(rb_json "$n")\",\"status\":\"$(rb_json "$st")\",\"elapsed_ms\":$ms,\"budget_s\":$b,\"detail\":\"$(rb_json "$d")\"}"; sep=","
      [ "$st" = cut ] && { cuts="$cuts$csep\"$(rb_json "$n")\""; csep=","; }
    done <"$RB_WORK/stages.tsv"
  fi
  if [ -f "$RB_WORK/stage.current" ]; then IFS=$'\t' read -r cur cur_st <"$RB_WORK/stage.current"; fi
  _rb_ms
  if [ -n "$cur" ] && ! grep -q "^$cur	" "$RB_WORK/stages.tsv" 2>/dev/null; then
    case "$cur_st" in ''|*[!0-9]*) cur_st="$_RB_MS" ;; esac
    el=$(( _RB_MS - cur_st )); [ "$el" -ge 0 ] || el=0
    rows="$rows$sep{\"name\":\"$(rb_json "$cur")\",\"status\":\"cut\",\"elapsed_ms\":$el,\"budget_s\":null,\"detail\":\"running when the run backstop fired\"}"
    cuts="$cuts$csep\"$(rb_json "$cur")\""
    printf '%s\tcut\t%s\t-\trunning when the run backstop fired\n' "$cur" "$el" >>"$RB_WORK/stages.tsv" 2>/dev/null
    rb_mark_cut "$cur"
  fi
  el=$(( _RB_MS - RB_START_MS )); [ "$el" -ge 0 ] || el=0
  printf '{"verdict":"UNKNOWN","override_eligible":false,"blocking":[],"overridable":[],"per_repo":{},"self":{"pids":[]},"probes":[{"name":"run_backstop","status":"unknown","detail":"%s"}],"stages":[%s],"run":{"deadline_s":%s,"emit_reserve_s":%s,"elapsed_ms":%s,"cut":[%s]}}\n' \
    "$(rb_json "$detail${cur:+ (stage $cur was running)}")" "$rows" "${RB_DEADLINE_JSON:-null}" "${RB_RESERVE_JSON:-null}" "$el" "$cuts"
}

rb_watchdog_start() {
  local fire="$1" main="$2"
  (
    while :; do
      _rb_ms
      [ "$_RB_MS" -ge "$fire" ] && break
      sleep 1 >/dev/null 2>&1 6>&- 7>&- 8>&-
    done
    # Firing: a SIGTERM from the exiting caller must not cut the one document
    # short; the caller waits for it instead (emit.lock/watchdog marks the win).
    trap '' TERM
    pg="$(cat "$RB_WORK/stage.pgid" 2>/dev/null)"
    case "$pg" in ''|*[!0-9]*) pg="" ;; esac
    [ -n "$pg" ] && kill -TERM -- "-$pg" 2>/dev/null
    if mkdir "$RB_WORK/emit.lock" 2>/dev/null; then
      : >"$RB_WORK/emit.lock/watchdog"
      rb_minimal_doc "the run deadline passed and the shell watchdog fired before any verdict was printed"
    fi
    if [ -n "$pg" ]; then
      sleep 1 >/dev/null 2>&1 6>&- 7>&- 8>&-
      # A final python holding emit.lock (no watchdog marker) is writing THE
      # document with TERM ignored: let it finish rather than truncate it.
      if ! { [ -d "$RB_WORK/emit.lock" ] && [ ! -e "$RB_WORK/emit.lock/watchdog" ]; }; then
        kill -KILL -- "-$pg" 2>/dev/null
      fi
    fi
    kill -TERM "$main" 2>/dev/null
  ) &
  # shellcheck disable=SC2034  # the caller's EXIT trap kills it
  RB_WATCHDOG=$!
}
