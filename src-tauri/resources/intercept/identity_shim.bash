#!/usr/bin/env bash
# qontinui session-restore IDENTITY shim (bash / Git-Bash / Unix).
#
# Always-on (NOT gated by QONTINUI_INSTALL_INTERCEPT_ENABLED — the out-of-box
# session-restore guarantee, plan §3b). Materialized per-terminal by the runner
# (`install_effects_producer::intercept::shim_materializer::materialize_identity`)
# from this TEMPLATE; the runner substitutes the `@@…@@` placeholders. Do NOT
# run it raw.
#
# Job (plan §3b "Determinism mechanism"):
#   The runner pre-generates a session UUID per terminal and injects it as
#   QONTINUI_PINNED_SESSION_ID. This shim wraps the provider CLI (claude/gemini)
#   and APPENDS `--session-id $QONTINUI_PINNED_SESSION_ID` to the real argv so a
#   HAND-STARTED `claude`/`gemini` is pinned to the runner-known id — the same
#   deterministic identity the "Launch AI Session" path already gets. The runner
#   already recorded the session authoritatively at spawn (zero round-trip); the
#   SessionStart hook POST is confirmation/liveness only.
#
# Hard invariants (mirrored from the install shim, plan §6):
#   * FAIL-OPEN: any failure -> exec the REAL provider unchanged. A user's
#     shell must NEVER be bricked by session-restore being unavailable.
#   * TRANSPARENT: stdio is inherited (exec), so the provider sees its TTY and
#     the user sees byte-identical output + exit code.
#   * RECURSION-GUARD: QONTINUI_INSTALL_INTERCEPT_GUARD=1 already set -> pure
#     passthrough (a nested invocation, e.g. a subagent, must not re-pin).
#   * DON'T DOUBLE-PIN: if the user already passed --session-id/--resume/
#     --continue, do NOT append our id — their explicit choice wins. (A bare
#     `resume` is a prompt: Claude Code has no `resume` subcommand.)
#   * BOUNDED RESOLVE WAIT: a real tool that is momentarily ABSENT, or is
#     npm's placeholder stub (mid-reinstall), or resolved but changed under
#     ~3 s ago (whole seconds; see the SETTLE check -- an install still
#     writing it), is re-scanned for at most
#     QONTINUI_SHIM_RESOLVE_WAIT_SECS (default 10; 0 disables both waits)
#     before the fail-open fall-through. One deadline covers both waits; a
#     candidate still changing at it is launched anyway. A SETTLED tool never
#     waits, and the only output added is on STDERR, on the miss and
#     still-changing paths alone.
#   * LAUNCH FAILURE IS REPORTED: a top-level invocation that gives up on the
#     real tool (`resolve-failed`) or cannot exec it (`exec-failed`) tells the
#     runner so before it falls through, so the pane's session row can close
#     `launch-failed` instead of reading as a session that died.
#
# Placeholders:
#   @@TOOL@@      the wrapped provider program name (claude/gemini)
#   @@SHIM_DIR@@  absolute path of this shim's own bin dir (skipped in the
#                 real-tool PATH scan to avoid recursion)
set -u

TOOL="@@TOOL@@"
SHIM_DIR="@@SHIM_DIR@@"

# ---------------------------------------------------------------------------
# npm's PLACEHOLDER stub. @anthropic-ai/claude-code ships `bin/claude.exe` as a
# ~500-byte shell script that only prints "claude native binary not installed"
# and exits 1; its postinstall then links the native binary over it. So a
# reinstall has a SECOND window, after npm has re-linked `bin/claude` but
# before postinstall has run, in which the tool is present but is the stub.
# Execing it there failed a peer pane's launch on 2026-10-21. The stub is
# matched by its message in its first bytes (a native binary starts with its
# ELF/PE/Mach-O magic), so a stub reads as a MISS and the bounded wait below
# covers both windows. Should the stub outlive the wait, the fall-through runs
# it and its own message is what the user sees. Builtins only, so a hit forks
# nothing extra. Scope: npm on Linux/macOS, where `bin/claude` links straight to
# the placeholder; on Windows npm's cmd-shim wrapper sits in front of it and is
# what this check sees, so that window stays open there.
# ---------------------------------------------------------------------------
is_npm_placeholder() {
  local head=''
  IFS= read -r -d '' -n 256 head 2>/dev/null <"$1"
  case "$head" in
    *'native binary not installed'*) return 0 ;;
  esac
  return 1
}

# ---------------------------------------------------------------------------
# is_qontinui_shim_dir <dir>: true for ANY qontinui shim dir, not only ours.
# A PATH inherited from another runner session (a supervisor started inside a
# session, then a temp runner spawned from it) carries THAT session's shim dir
# too; resolving its shim as the "real" tool made two shims exec each other for
# ever, keeping the pid (plan 2026-11-04-identity-shim-foreign-shim-ping-pong-
# and-secondary-runner-pty-socket-overflow, Phase 1). The same predicate as
# intercept_core::shim_dir::is_qontinui_shim_dir: the dir's final name starts
# with qontinui-identity- or qontinui-shim-, or it holds the identity-build
# marker. Trailing separators are ignored, and the name splits on `/` and `\`
# alike, so the MSYS and Windows spellings of one dir (our own included) read
# the same. The name match is ASCII-case-insensitive like the Rust and .cmd
# copies (a case-changed Windows `Path` entry under Git Bash), spelled as
# bracket classes because `${x,,}` needs bash 4 and macOS ships 3.2.
# Builtins only (no fork per PATH entry).
# ---------------------------------------------------------------------------
is_qontinui_shim_dir() {
  local d="$1" name
  while :; do
    case "$d" in
      */|*\\) d="${d%?}" ;;
      *) break ;;
    esac
  done
  [ -n "$d" ] || return 1
  name="${d##*/}"
  name="${name##*\\}"
  case "$name" in
    [qQ][oO][nN][tT][iI][nN][uU][iI]-[iI][dD][eE][nN][tT][iI][tT][yY]-*) return 0 ;;
    [qQ][oO][nN][tT][iI][nN][uU][iI]-[sS][hH][iI][mM]-*) return 0 ;;
  esac
  [ -e "$d/.qontinui-identity-build" ]
}

# ---------------------------------------------------------------------------
# Scan PATH, skipping SHIM_DIR and every other qontinui shim dir, for the first candidate of one kind:
# `scan_path real` wants a tool that is NOT npm's placeholder stub,
# `scan_path placeholder` wants the stub itself (only for the give-up message).
# ---------------------------------------------------------------------------
scan_path() {
  local want="$1"
  local IFS=':'
  local dir cand
  for dir in $PATH; do
    [ -z "$dir" ] && continue
    case "${dir%/}" in
      "${SHIM_DIR%/}") continue ;;
    esac
    is_qontinui_shim_dir "$dir" && continue
    for cand in "$dir/$TOOL" "$dir/$TOOL.cmd" "$dir/$TOOL.exe"; do
      if [ -x "$cand" ] || [ -f "$cand" ]; then
        if is_npm_placeholder "$cand"; then
          [ "$want" = placeholder ] || continue
        else
          # A real tool ahead of any stub: dispatch would reach it, so there
          # is no stub to report.
          [ "$want" = real ] || return 1
        fi
        printf '%s' "$cand"
        return 0
      fi
    done
  done
  return 1
}

# Resolve the REAL provider: first match on PATH that is NOT inside SHIM_DIR
# (or any other qontinui shim dir) and is not npm's placeholder stub.
resolve_real() { scan_path real; }

# ---------------------------------------------------------------------------
# Bounded wait on a MISS. A package manager reinstalling the tool (Claude Code's
# auto-updater runs `npm install --global` of the SAME version, and npm's reify
# RENAMES `bin/<tool>` and the package dir aside before re-linking) leaves a
# window of a second or two in which the tool is on no PATH entry at all. One
# scan inside that window used to fall straight through to `exec "$TOOL"`,
# which failed `not found` 73 ms after spawn and silently lost a runner-spawned
# gate continuation (2026-10-01, merytshost). So a miss re-scans with short
# sleeps for up to QONTINUI_SHIM_RESOLVE_WAIT_SECS (default 10; 0 disables)
# before giving up. A SETTLED hit costs one `stat` and no wait (see the settle
# check below) — the wait is only ever paid by an invocation that would
# otherwise have failed, or launched a tool still being written. One stderr
# line announces the wait so a genuinely absent tool is not a silent 10 s stall.
# ---------------------------------------------------------------------------
# The bound is counted in whole-second SECONDS, so it can end up to ~1 s
# early, and a bound of 3 s or less may not see a fresh write settle (settled
# needs `now - ctime >= 3`): such a launch goes out with the launch-anyway line.
resolve_wait_secs() {
  local w="${QONTINUI_SHIM_RESOLVE_WAIT_SECS:-10}"
  case "$w" in ''|*[!0-9]*) w=10 ;; esac
  # Base 10 explicitly: `08` would otherwise be an invalid OCTAL literal in
  # the $(( )) below, and `010` would mean 8.
  printf '%s' "$((10#$w))"
}

# ---------------------------------------------------------------------------
# SETTLE check (plan 2026-11-10-shim-settle-wait-and-in-memory-launch-liveness,
# Phase 3, D3). npm re-links `bin/claude` and THEN writes the 340 MB native
# image behind it, so a resolved, executable, non-stub `claude` can still be
# mid-write: a sampler saw one as small as 11.8 MB of 341.9 MB, in partial-ELF
# windows of up to 1.7 s, settling at p95 3.1 s (coord finding 18ee5471). A candidate is SETTLED when its target's change time is
# old enough -- the runner's intercept_core::settled predicate, carried here as
# a copy the way is_npm_placeholder is. Both clocks are whole seconds here, so
# settled means `now - ctime >= 3`, which guarantees more than 2 s.
#
# file_changed_at <path>: the TARGET's change time (`-L` follows a symlink,
# so a long-standing bin/claude link to a freshly rewritten image reads the
# image), in epoch seconds. GNU/MSYS `stat -c %Z`, else BSD/macOS
# `stat -f %c`. Both run with 2>/dev/null: BSD stat rejects `-c` with a usage
# error that would otherwise reach the pane on EVERY launch (TRANSPARENT), and
# a missing `stat` stays silent too. Fails when neither prints an integer.
file_changed_at() {
  local t
  t="$(stat -L -c %Z "$1" 2>/dev/null)" || t=''
  case "$t" in ''|*[!0-9]*) t="$(stat -L -f %c "$1" 2>/dev/null)" || t='' ;; esac
  case "$t" in ''|*[!0-9]*) return 1 ;; esac
  printf '%s' "$t"
}

# now_epoch: the current time in epoch seconds. $EPOCHSECONDS is a builtin
# from bash 5; a bash before 5 (e.g. 3.2) falls back to `date +%s`.
now_epoch() {
  local n="${EPOCHSECONDS:-}"
  [ -n "$n" ] || n="$(date +%s 2>/dev/null)" || n=''
  case "$n" in ''|*[!0-9]*) return 1 ;; esac
  printf '%s' "$n"
}

# is_settled <path>: 0 settled, 1 changing, 2 unknown (no readable change time
# or clock). The caller treats unknown as settled: waiting on it would delay
# every launch by the full bound on such a box, and launching at once is the
# behaviour that predates this check. Sets SETTLE_AGE to the age in whole
# seconds (0 for a change time in the future, which reads as changing).
SETTLE_AGE=0
is_settled() {
  local changed now
  changed="$(file_changed_at "$1")" || return 2
  now="$(now_epoch)" || return 2
  SETTLE_AGE=$((10#$now - 10#$changed))
  if [ "$SETTLE_AGE" -ge 3 ]; then return 0; fi
  [ "$SETTLE_AGE" -ge 0 ] || SETTLE_AGE=0
  return 1
}

# One deadline over both waits: a MISS (absent, or only npm's stub) and a
# candidate still CHANGING. Prints a settled (or unknown) candidate at once;
# announces each kind of wait once on stderr; at the deadline prints the last
# probe's still-changing candidate with a `launching it anyway` line (something
# launchable DID resolve, so this is no resolve-failed -- FAIL-OPEN, and an
# exec that then fails still reports exec-failed), or returns 1 so that
# report_unresolved runs as before. A zero wait disables both: the first hit is
# printed as found, with no stat. A candidate whose change time could not be
# read AND that no longer exists is a MISS, not an unknown: npm's reify renames
# bin/claude aside between the scan and the stat, which is the very window this
# wait is for, and launching the vanished path would fail.
resolve_real_waiting() {
  local found='' last='' rc=0 said_missing=0 said_changing=0
  local wait_secs; wait_secs="$(resolve_wait_secs)"
  if [ "$wait_secs" -le 0 ]; then
    if found="$(resolve_real)"; then printf '%s' "$found"; return 0; fi
    return 1
  fi
  local deadline=$((SECONDS + wait_secs))
  while :; do
    rc=0
    if found="$(resolve_real)"; then
      is_settled "$found" || rc=$?
      if [ "$rc" -eq 2 ] && [ ! -e "$found" ]; then found=''; fi
    else
      found=''
    fi
    if [ -n "$found" ]; then
      if [ "$rc" -ne 1 ]; then printf '%s' "$found"; return 0; fi
      last="$found"
      if [ "$said_changing" -eq 0 ]; then
        said_changing=1
        printf 'qontinui shim: %s changed %ss ago (an install may still be writing it); waiting up to %ss for it to settle\n' \
          "$found" "$SETTLE_AGE" "$wait_secs" >&2
      fi
    else
      last=''
      if [ "$said_missing" -eq 0 ]; then
        said_missing=1
        printf 'qontinui shim: %s not found on PATH (excluding %s); waiting up to %ss for it to reappear (a package-manager reinstall briefly removes it, or leaves the npm placeholder stub in its place)\n' \
          "$TOOL" "$SHIM_DIR" "$wait_secs" >&2
      fi
    fi
    [ "$SECONDS" -lt "$deadline" ] || break
    sleep 0.25 2>/dev/null || sleep 1
  done
  if [ -n "$last" ]; then
    printf 'qontinui shim: %s has not settled after %ss; launching it anyway\n' \
      "$last" "$wait_secs" >&2
    printf '%s' "$last"
    return 0
  fi
  return 1
}

# ---------------------------------------------------------------------------
# Launch-failure beacon (plan 2026-11-10-migration-holds-for-missing-claude-cli,
# Phase 2). When this shim gives up on the real tool (`resolve-failed`) or
# cannot exec the one it resolved (`exec-failed`), it POSTs that to the runner
# BEFORE its fall-through, so the pane's session row closes `launch-failed`
# rather than reading as a session that died. `curl -fsS` waits for the reply,
# so the runner holds the record before the exec that exits 127. Same fail-open
# curl options as notify_shim_beacon below: no port, no curl or no runner means
# no record, and the row keeps its old close reason (UNKNOWN, never a guess).
# Defined up here because the guard passthrough reaches report_unresolved long
# before notify_shim_beacon is defined.
#
# Only a TOP-LEVEL invocation posts. A nested `claude` (a subagent's, under an
# INHERITED guard) must never mark its parent's pane, which may be running
# fine. SHIM_NESTED is captured once, below, before anything here can run.
# Nor does a non-session invocation (`claude --version`, SHIM_NON_SESSION, set
# where it is detected): it launches no session, so it must not close the
# pane's session row `launch-failed`, as the exe's passthrough does not.
# ---------------------------------------------------------------------------
notify_launch_failure() {
  [ "${SHIM_NESTED:-}" = "1" ] && return 0
  [ "${SHIM_NON_SESSION:-}" = "1" ] && return 0
  local port="${QONTINUI_INSTALL_INTERCEPT_PORT:-}"
  [ -z "$port" ] && return 0
  command -v curl >/dev/null 2>&1 || return 0
  local body
  body="{\"terminal_id\":\"${QONTINUI_TERMINAL_ID:-}\",\"tool\":\"$TOOL\",\"event\":\"$1\",\"detail\":\"$2\"}"
  curl -fsS --connect-timeout 3 --max-time 10 \
      -X POST "http://127.0.0.1:$port/control/shim-beacon" \
      -H 'Content-Type: application/json' \
      -d "$body" >/dev/null 2>&1 || true
}

# The flags every launch-failure event carries, both read by the runner's
# `launch-failed` decider: whether this shim delivers the SessionStart hook
# (`settings=`, the same flag notify_shim_beacon reports) and whether the argv
# chose its own session (`user_session_id=`: `--resume` / `--session-id`).
# `set -u` safe on purpose: the guard passthrough reaches report_unresolved
# before SETTINGS_ARGS and user_chose_session are assigned, and a plain
# expansion of either there would abort the shim before its fall-through exec.
# `[*]`, never `[@]`: a quoted "${a[@]+set}" expands to ZERO words when the
# array is unset or empty, which leaves `[ -n ]` -- one argument, always true.
launch_failure_flags() {
  local settings=false user_chose=false
  [ -n "${SETTINGS_ARGS[*]+set}" ] && settings=true
  [ "${user_chose_session:-0}" = "1" ] && user_chose=true
  printf 'settings=%s user_session_id=%s' "$settings" "$user_chose"
}

# The last-resort fall-through is about to dispatch by NAME — say plainly what
# was searched, so a `not found` that follows is diagnosable from the pane.
# When what IS on PATH is npm's placeholder stub, say so: "not found" alone
# would hide that the reinstall's postinstall never replaced it. Then tell the
# runner the launch failed (`resolve-failed`), before the fall-through runs.
report_unresolved() {
  local stub stub_found=false
  if stub="$(scan_path placeholder)"; then
    stub_found=true
    printf 'qontinui shim: the real %s was not found on PATH after waiting %ss; only the npm placeholder stub is there (%s), which the reinstall has not replaced. Falling back to PATH dispatch, which runs the stub. PATH searched (excluding %s): %s\n' \
      "$TOOL" "$(resolve_wait_secs)" "$stub" "$SHIM_DIR" "$PATH" >&2
  else
    printf 'qontinui shim: the real %s was not found on PATH after waiting %ss; falling back to PATH dispatch. PATH searched (excluding %s): %s\n' \
      "$TOOL" "$(resolve_wait_secs)" "$SHIM_DIR" "$PATH" >&2
  fi
  notify_launch_failure resolve-failed \
    "waited=$(resolve_wait_secs) stub=$stub_found $(launch_failure_flags)"
}

# Is THIS invocation nested inside another `claude` (a subagent)? Read once,
# here, from the INHERITED environment, because the live variable cannot answer
# it later: exec_real below runs `QONTINUI_INSTALL_INTERCEPT_GUARD=1
# exec_with_retry …`, and bash keeps a prefix assignment in force inside the
# function it calls, so inside exec_with_retry the guard reads 1 even for a
# top-level invocation. Both launch-failure call sites gate on this instead.
SHIM_NESTED="${QONTINUI_INSTALL_INTERCEPT_GUARD:-}"
# Set to 1 only where a non-session invocation is detected, below. Cleared
# here, before anything can reach notify_launch_failure (report_unresolved and
# exec_with_retry, both through exec_real below, the guard passthrough's
# included), so a value exported by the caller cannot silence a real launch
# failure.
SHIM_NON_SESSION=

REAL="$(resolve_real_waiting || true)"

# ---------------------------------------------------------------------------
# Bounded retry on a FAILED exec of the resolved tool. Claude Code's
# auto-updater rewrites `claude.exe` in place; an exec that lands while the
# updater still holds the file open for writing fails ETXTBSY ("Text file
# busy"), and a non-interactive bash exits on a failed exec -- so the terminal
# dropped to a bare prompt with the session lost (2026-10-05, merytshost,
# `/spawn-ai 2`). The file IS present, so resolve_real_waiting above never
# fires. `execfail` makes a failed exec return instead of exiting; we retry for
# at most QONTINUI_SHIM_RESOLVE_WAIT_SECS (default 10; 0 disables -> the old
# exit-on-failure behaviour), then exit with exec's own status. A SUCCESSFUL
# exec replaces this process, so a healthy launch pays nothing. Giving up is a
# launch failure, reported once (`exec-failed`) after the last attempt.
# ---------------------------------------------------------------------------
exec_with_retry() {
  shopt -s execfail 2>/dev/null || true
  local wait_secs deadline rc announced=0
  wait_secs="$(resolve_wait_secs)"
  deadline=$((SECONDS + wait_secs))
  while :; do
    "$@"
    rc=$?
    [ "$SECONDS" -lt "$deadline" ] || break
    if [ "$announced" -eq 0 ]; then
      printf 'qontinui shim: exec of %s failed (status %s; likely a reinstall holding it open); retrying for up to %ss\n' \
        "$REAL" "$rc" "$wait_secs" >&2
      announced=1
    fi
    sleep 0.5 2>/dev/null || sleep 1
  done
  notify_launch_failure exec-failed \
    "status=$rc waited=$wait_secs $(launch_failure_flags)"
  exit "$rc"
}

# Run the real provider, replacing this process (we don't need an exit code
# beyond what exec propagates). Strips our dir, and every other qontinui shim
# dir, from PATH as a last resort when the real tool couldn't be resolved.
exec_real() {
  if [ -n "${REAL:-}" ]; then
    QONTINUI_INSTALL_INTERCEPT_GUARD=1 exec_with_retry exec "$REAL" "$@"
  fi
  report_unresolved
  local newpath="" d
  local IFS=':'
  for d in $PATH; do
    case "${d%/}" in "${SHIM_DIR%/}") continue ;; esac
    is_qontinui_shim_dir "$d" && continue
    if [ -z "$newpath" ]; then newpath="$d"; else newpath="$newpath:$d"; fi
  done
  # Whatever answers the name-dispatch below must not wait again: if it is
  # another shim of ours, the wait was already paid here.
  export QONTINUI_SHIM_RESOLVE_WAIT_SECS=0
  QONTINUI_INSTALL_INTERCEPT_GUARD=1 PATH="$newpath" exec "$TOOL" "$@"
}

# Recursion guard: a nested invocation is a pure passthrough — never re-pin.
# It also must not inherit its PARENT's launch argv (below): its own
# SessionStart hook would otherwise report the parent's flags under the nested
# session's id.
if [ "${QONTINUI_INSTALL_INTERCEPT_GUARD:-}" = "1" ]; then
  unset QONTINUI_LAUNCH_ARGV
  exec_real "$@"
fi

PINNED="${QONTINUI_PINNED_SESSION_ID:-}"

# ---------------------------------------------------------------------------
# Launch flags for a tier-2 relaunch (plan
# 2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions, Phase 6 /
# D11). For TOOL=claude, export in QONTINUI_LAUNCH_ARGV — as a JSON array —
# ONLY the replay-allowlisted flags this launch received, with their values:
# never the initial prompt, never any other flag, never another flag's value
# (review r2, N1). Every child of claude inherits this variable (its Bash-tool
# shells, hooks, MCP servers), so an `env` in a tool would print it; an inline
# `--settings` / `--mcp-config` JSON with a credential must never be in it.
# The runner-bundled SessionStart hook sends it in the body of its LOOPBACK
# POST /control/session-open (never over the PTY), and the runner re-derives
# and persists only the relaunch flags from it — it stays the authority
# (`session::resume_argv`), and refuses what it must.
#
# The allowlist below is a COPY of the runner's (`resume_argv::
# REPLAY_ALLOWLIST_*`), pinned equal to it by the runner's test
# `the_shim_allowlists_match_the_runners`. Two markers carry what the runner
# must refuse without carrying the token itself: print mode exports
# `--print`, and a combined short flag (`-pc`, `-rID`) exports `-??`.
#
# Every value is JSON-escaped into printable ASCII: control characters AND
# every non-ASCII character become `\uXXXX` (UTF-16 surrogate pairs above
# U+FFFF; a byte that is not valid UTF-8 becomes U+FFFD), so C1 controls such
# as U+009C cannot survive. Fail-open: past 4 KiB the encoding stops at once
# and nothing is exported; a relaunch then uses the default resume command.
QS_REPLAY_ONE=" --model --fallback-model --permission-mode "
QS_REPLAY_MANY=" --add-dir "
QS_REPLAY_OPTIONAL=" --debug "
QS_REPLAY_BOOL=" --verbose --ide --chrome --no-chrome "
QS_ARGV_MAX=4096

# Append `$1`, JSON-escaped, to QS_OUT (with a comma when it is not the first
# element). Returns 1 — leaving QS_OUT unusable — as soon as QS_OUT passes
# QS_ARGV_MAX bytes, so a huge value is never escaped in full.
qs_json_push() {
  # C locale: every comparison below is on BYTES (`'$c` yields a byte value,
  # `${#s}` a byte count), whatever the operator's locale.
  local LC_ALL=C
  local s="$1" i=0 n b c cp need k u
  [ "$QS_OUT" = "[" ] || QS_OUT+=","
  QS_OUT+='"'
  # Fast path: printable ASCII with no quote or backslash needs no escaping.
  if [[ $s != *[^\ -~]* && $s != *[\"\\]* ]]; then
    QS_OUT+="$s\""
    [ "${#QS_OUT}" -le "$QS_ARGV_MAX" ]
    return
  fi
  n=${#s}
  while [ "$i" -lt "$n" ]; do
    [ "${#QS_OUT}" -le "$QS_ARGV_MAX" ] || return 1
    c="${s:i:1}"
    printf -v b '%d' "'$c"
    (( b < 0 )) && b=$((b + 256))
    i=$((i + 1))
    if (( b == 34 )); then
      QS_OUT+='\"'
    elif (( b == 92 )); then
      QS_OUT+='\\'
    elif (( b >= 32 && b < 127 )); then
      QS_OUT+="$c"
    elif (( b < 128 )); then
      printf -v u '\\u%04x' "$b"
      QS_OUT+="$u"
    else
      if (( b >= 0xC2 && b <= 0xDF )); then
        need=1; cp=$((b & 0x1F))
      elif (( b >= 0xE0 && b <= 0xEF )); then
        need=2; cp=$((b & 0x0F))
      elif (( b >= 0xF0 && b <= 0xF4 )); then
        need=3; cp=$((b & 0x07))
      else
        need=0; cp=$((0xFFFD))
      fi
      k=0
      while (( k < need )); do
        if (( i >= n )); then cp=$((0xFFFD)); break; fi
        c="${s:i:1}"
        printf -v b '%d' "'$c"
        (( b < 0 )) && b=$((b + 256))
        if (( b < 0x80 || b > 0xBF )); then cp=$((0xFFFD)); break; fi
        cp=$(( (cp << 6) | (b & 0x3F) ))
        i=$((i + 1))
        k=$((k + 1))
      done
      if (( cp >= 0x10000 )); then
        cp=$((cp - 0x10000))
        printf -v u '\\u%04x\\u%04x' $((0xD800 + (cp >> 10))) $((0xDC00 + (cp & 0x3FF)))
      else
        printf -v u '\\u%04x' "$cp"
      fi
      QS_OUT+="$u"
    fi
  done
  QS_OUT+='"'
  [ "${#QS_OUT}" -le "$QS_ARGV_MAX" ]
}

# Build QS_OUT: the allowlisted flags of "$@" with their values, as a JSON
# array. Returns 1 when it would pass QS_ARGV_MAX bytes.
qs_launch_flags_json() {
  local args=("$@") n=$# i=0 a name next
  QS_OUT="["
  while (( i < n )); do
    a="${args[i]}"
    i=$((i + 1))
    [ "$a" = "--" ] && break
    # A positional — the initial prompt, or a dropped flag's value: never.
    [[ $a == -?* ]] || continue
    if [[ $a != --* && ${#a} -gt 2 ]]; then
      qs_json_push "-??" || return 1
      continue
    fi
    case "$a" in
      -p | --print) qs_json_push "--print" || return 1; continue ;;
    esac
    name="${a%%=*}"
    if [[ $QS_REPLAY_BOOL == *" $name "* ]]; then
      qs_json_push "$a" || return 1
      continue
    fi
    if [[ $QS_REPLAY_ONE != *" $name "* && $QS_REPLAY_MANY != *" $name "* \
        && $QS_REPLAY_OPTIONAL != *" $name "* ]]; then
      continue # not on the allowlist: dropped, and its value with it
    fi
    qs_json_push "$a" || return 1
    [[ $a == --*=* ]] && continue
    if [[ $QS_REPLAY_ONE == *" $name "* ]]; then
      # A required value is taken greedily, as claude takes it.
      if (( i < n )); then
        qs_json_push "${args[i]}" || return 1
        i=$((i + 1))
      fi
    elif [[ $QS_REPLAY_OPTIONAL == *" $name "* ]]; then
      if (( i < n )) && [[ ${args[i]} != -?* ]]; then
        qs_json_push "${args[i]}" || return 1
        i=$((i + 1))
      fi
    else
      while (( i < n )); do
        next="${args[i]}"
        [[ $next == -?* ]] && break
        qs_json_push "$next" || return 1
        i=$((i + 1))
      done
    fi
  done
  QS_OUT+="]"
  [ "${#QS_OUT}" -le "$QS_ARGV_MAX" ]
}

unset QONTINUI_LAUNCH_ARGV
if [ "$TOOL" = "claude" ] && qs_launch_flags_json "$@"; then
  export QONTINUI_LAUNCH_ARGV="$QS_OUT"
fi
unset QS_OUT

# ---------------------------------------------------------------------------
# Claude SessionStart hook delivery (plan §4, Phase 2).
# For TOOL=claude ONLY, append `--settings <runner-app-data hook file>` so the
# runner's SessionStart confirmation hook is delivered ADDITIVELY — Claude
# merges it on top of any ~/.claude config WITHOUT writing to it. The flag rides
# alongside `--session-id`. Other providers (gemini) have no `--settings` flag,
# so this is gated on the tool name (Phase 3 delivers gemini's hook differently).
# The runner injects QONTINUI_CLAUDE_HOOK_SETTINGS with the absolute settings
# path; empty/unset => append nothing (fail-open — identity still rides the pin).
SETTINGS_ARGS=()
if [ "$TOOL" = "claude" ] && [ -n "${QONTINUI_CLAUDE_HOOK_SETTINGS:-}" ] \
    && [ -f "${QONTINUI_CLAUDE_HOOK_SETTINGS}" ]; then
  SETTINGS_ARGS=(--settings "${QONTINUI_CLAUDE_HOOK_SETTINGS}")
fi

# ---------------------------------------------------------------------------
# Universal coord-mcp delivery (mcp-config-universal-provisioning plan).
# For TOOL=claude ONLY, append `--mcp-config <runner-app-data file>` so a
# hand-typed `claude` in ANY cwd (or a fresh install whose cwd has no
# `.mcp.json`) still gets coord-mcp out of the box. The runner injects
# QONTINUI_MCP_CONFIG with the absolute path (a DEVICE loopback-proxy config);
# empty/unset => append nothing (fail-open — the session simply has no
# coord-mcp, never a broken/FAILED server). NOTE: `--mcp-config` is VARIADIC
# (`<configs...>`), so it MUST be placed so a `--`-flag follows it in the exec
# lines below (before `--session-id`) — otherwise it would swallow a trailing
# positional. Same fail-open/recursion-guard/no-clobber contract as --settings.
MCP_CONFIG_ARGS=()
if [ "$TOOL" = "claude" ] && [ -n "${QONTINUI_MCP_CONFIG:-}" ] \
    && [ -f "${QONTINUI_MCP_CONFIG}" ]; then
  MCP_CONFIG_ARGS=(--mcp-config "${QONTINUI_MCP_CONFIG}")
fi

# Does the user's argv already choose a session? Then don't double-pin.
# `resume` is not one: Claude Code has no `resume` subcommand, so it is a
# prompt word. --from-pr, --teleport, --cloud and its deprecated alias
# --remote are: they resume or attach a session that is not the runner's pin. The choice line below is the Rust
# CLAUDE_SESSION_CHOICE_FLAGS (+ _INLINE_PREFIXES, as `X=*`); keep it on ONE
# line starting with --session-id|.
# The VALUE of a Claude Code option is not a session choice (`--name resume`,
# `--model -c`), so it is skipped, by commander's rules as the 2.1.334 bundle
# carries them: an option that takes a value takes its FIRST value
# unconditionally, even `--`, `-h` or `-c`; a variadic one then goes on taking
# tokens while they are not option-looking (longer than `-` and starting with
# it; a lone `-` is a value). The two long lists below are the Rust
# CLAUDE_VALUE_FLAGS / CLAUDE_VARIADIC_FLAGS in src/claude_env.rs, and a test
# there pins them together: keep each list on ONE line, starting with --name|
# and --add-dir| respectively.
# A short-option cluster is read as commander reads it (`-pc` is `-p -c`): a
# boolean letter (`-[cpv]`, CLAUDE_SHORT_FLAGS) is that option, and the rest
# of the cluster is re-read as a token of its own (`-pn x` re-reads `-n`,
# which takes `x`; `-p-` re-reads `--`, the terminator); the first letter that
# takes a value (`-[dnrw]`, CLAUDE_SHORT_VALUE_OPTIONS) takes the rest of the
# cluster as that value (`-rabc` is `--resume abc`). The same test pins both
# letter sets. Any other single-dash token is one token, as before.
# The same walk reads a NON-SESSION invocation: --version / -v / -V / --help / -h
# as a token that is neither an option value nor after a bare `--`, exact
# case (`-ph` re-reads `-h`: Claude Code prints help). A session choice
# therefore no longer ends the walk (`--resume x --help` is an info call).
# Mirrors `non_session_invocation` in src/bin/qontinui_shim.rs, which reads
# the same walk (`claude_env::claude_argv_scanned_tokens`).
# The same walk reads the policy-delivery flags (see the marker block below),
# as `keeps_policy_delivered_sha` reads them (`claude_argv_scanned_options`):
# `--append-system-prompt-file` counts only as an option, so
# `--name --append-system-prompt-file <f>` (the flag is the session's name)
# reads no file, while `--name -- --append-system-prompt-file <f>` (the `--`
# is the name) reads it. The flag is not variadic, so its LAST occurrence
# decides (review 35 A7).
# It also finds where the options END (opts_end, the 1-based index of the
# argument holding the terminator Claude Code reads: a `--` that is no
# option's value, or a cluster that re-reads one, `-p-`). The exec lines put
# our flags before that argument, not before the first literal `--`, which
# may be a value (`claude_env::claude_argv_options_end`, review 35 A1).
user_chose_session=0
non_session=0
keep_policy_sha=0
replacement_prompt=0
apf_value=0     # 1 = the value being consumed is --append-system-prompt-file's
delivered_file="${QONTINUI_POLICY_DELIVERED_FILE:-}"
skip_values=0   # 1 = consume one value; 2 = a variadic run; 3 = a variadic's first value
opts_end=0      # 0 = no terminator; else the argument index that holds it
scan_i=0
pending=""      # the rest of a short-option cluster, re-read as a token
while :; do
  if [ -n "$pending" ]; then
    a="$pending"; pending=""
  else
    [ "$scan_i" -lt "$#" ] || break
    scan_i=$((scan_i + 1))
    a="${!scan_i}"
    if [ "$skip_values" = 1 ]; then
      skip_values=0
      if [ "$apf_value" = 1 ] && [ -n "$delivered_file" ] && [ "$a" = "$delivered_file" ]; then
        keep_policy_sha=1
      fi
      apf_value=0
      continue
    fi
    if [ "$skip_values" = 3 ]; then skip_values=2; continue; fi
    if [ "$skip_values" = 2 ]; then
      case "$a" in -?*) skip_values=0 ;; *) continue ;; esac
    fi
  fi
  inline_value=0
  case "$a" in
    --*|-?) ;;
    -[cpv]?*) pending="-${a:2}"; a="${a:0:2}" ;;
    -[dnrw]?*) a="${a:0:2}"; inline_value=1 ;;
  esac
  case "$a" in
    --) opts_end=$scan_i; break ;;
    --session-id|--resume|-r|--continue|-c|--from-pr|--teleport|--cloud|--remote|--session-id=*|--resume=*|--from-pr=*|--teleport=*|--cloud=*|--remote=*)
      user_chose_session=1 ;;
    --version|-v|-V|--help|-h) non_session=1 ;;
    --name|-n|--model|--fallback-model|--permission-mode|--permission-prompt-tool|--append-system-prompt|--append-system-prompt-file|--system-prompt|--system-prompt-file|--output-format|--input-format|--settings|--setting-sources|--agent|--agents|--effort|--max-turns|--max-budget-usd|--json-schema|--plugin-dir|--autocompact|--debug-file|--environment|--permission-prompts|--plugin-url|--remote-control-session-name-prefix|--system-prompt-snapshot|--prefill|--prefill-b64|--deep-link-cwd-b64|--thinking|--thinking-display|--max-thinking-tokens|--task-budget|--advisor|--agent-name|--agent-id|--agent-color|--agent-type|--team-name|--teammate-mode|--parent-session-id|--lead-verify-key|--append-subagent-system-prompt|--append-subagent-system-prompt-file|--plan-mode-instructions|--inherit-permission-mode|--launch-model-request|--watch-artifact|--watch-artifact-no-autoreact|--deep-link-repo|--deep-link-last-fetch|--resume-session-at|--resume-drops-turn|--rewind-files|--fast-mode|--workload|--client-data-url|--managed-settings|--project-config-root|--plugin-dir-no-mcp|--proactivity|--messaging-socket-path|--sdk-url|--runner-declares|--session-began-as-copy|--initialize-fields|--instruction-dirs|--forward-home-settings|--attach-serve|--pool|--correlation-id|--metadata|--ref|--on-branch)
      skip_values=1 ;;
    --add-dir|--allowedTools|--allowed-tools|--disallowedTools|--disallowed-tools|--mcp-config|--tools|--betas|--file|--channels|--dangerously-load-development-channels)
      skip_values=3 ;;
  esac
  # A value carried inside the cluster is already consumed.
  if [ "$inline_value" = 1 ]; then skip_values=0; fi
  case "$a" in
    --append-system-prompt-file) keep_policy_sha=0; apf_value=1 ;;
    --append-system-prompt-file=*)
      keep_policy_sha=0
      if [ -n "$delivered_file" ] && [ "${a#--append-system-prompt-file=}" = "$delivered_file" ]; then
        keep_policy_sha=1
      fi ;;
    --system-prompt|--system-prompt=*|--system-prompt-file|--system-prompt-file=*)
      replacement_prompt=1 ;;
  esac
done

# Non-session invocation (claude --version / --help / a management subcommand
# such as `claude mcp list`): the same pure passthrough as the recursion guard,
# so an info call gets no --settings / --mcp-config / --session-id, sends no
# session-open and no beacon, and reports no launch failure (no session is
# being launched; see notify_launch_failure). Exact case: Claude Code's own
# command lookup is exact, so `claude Update the README` is a PROMPT. The
# subcommand counts only as the FIRST argument; the version/help flags were
# read in the walk above. Mirrors `non_session_invocation` in
# src/bin/qontinui_shim.rs, the SOURCE OF TRUTH for both lists; a test there
# pins these two lines to it. Only commands that open no conversation at all
# are listed, with exceptions kept on purpose: `mcp serve` runs Claude Code
# as an MCP server, which may run model work for its client.
# It passes through bare because bare is the only form that works: on main
# the appended --settings / --mcp-config / --session-id reached its own
# parser, which refused them as unknown options, so it never started.
# Whatever it runs is UNPINNED. `agents`, `import` and `plugin` / `plugins` are
# listed for the same reason: each can start a conversation, but 2.1.334's
# parser refuses their pinned form, so the conversations they start run
# UNPINNED.
case "${1:-}" in
  mcp|doctor|update|upgrade|install|setup-token|plugin|plugins|auth|auto-mode|agents|logs|rm|stop|kill|purge|import|project) non_session=1 ;;
esac
if [ "$TOOL" = "claude" ] && [ "$non_session" = "1" ]; then
  # Never told it holds the policy body: an info call runs no SessionStart
  # hook, and a session misread as one gets the full body (the safe way).
  unset QONTINUI_POLICY_DELIVERED_SHA QONTINUI_POLICY_DELIVERED_FILE
  SHIM_NON_SESSION=1
  exec_real "$@"
fi

# ---------------------------------------------------------------------------
# Spawn-time policy delivery marker (plan
# 2026-09-15-runner-policy-injection-off-sessionstart-hook-channel).
# QONTINUI_POLICY_DELIVERED_SHA tells the runner's policy hook that THIS
# `claude` received the policy body in its system prompt, so the hook may skip
# re-sending it; QONTINUI_POLICY_DELIVERED_FILE names the composed file that
# body rode in. Both are inherited by every descendant, but only a `claude`
# whose argv passes THAT file to --append-system-prompt-file (either spelling)
# actually received the body — a nested `claude --append-system-prompt-file
# ./eval.md` did not. This shim is what delivers the hook (--settings) to a
# nested `claude` typed inside a session, so it is where an inherited marker
# must be dropped — otherwise that nested session would be told it has a body
# it was never given. The walk above read both flags as Claude Code reads
# them (keep_policy_sha, replacement_prompt). A REPLACEMENT prompt
# (--system-prompt[-file]) drops it too, read there or ahead of the first
# `--` (the rule every path shares): whether Claude Code still applies the
# append file beside one is not behaviourally verified, so it is withheld.
if [ "$TOOL" = "claude" ]; then
  for a in "$@"; do
    case "$a" in
      --) break ;;
      --system-prompt|--system-prompt=*|--system-prompt-file|--system-prompt-file=*)
        replacement_prompt=1; break ;;
    esac
  done
  if [ "$keep_policy_sha" != "1" ] || [ "$replacement_prompt" = "1" ]; then
    unset QONTINUI_POLICY_DELIVERED_SHA QONTINUI_POLICY_DELIVERED_FILE
  fi
fi

# Best-effort confirmation/liveness POST to the runner loopback (the existing
# install-effects server on the seam-injected port). Identity is ALREADY pinned
# + recorded at spawn; this is the "hook fired" signal, never load-bearing.
notify_session_open() {
  local port="${QONTINUI_INSTALL_INTERCEPT_PORT:-}"
  local term="${QONTINUI_TERMINAL_ID:-}"
  local sid="$1" source="$2"
  [ -z "$port" ] && return 0
  [ -z "$sid" ] && return 0
  command -v curl >/dev/null 2>&1 || return 0
  local cwd_json
  cwd_json=$(printf '%s' "$PWD" | sed 's/\\/\\\\/g; s/"/\\"/g')
  local body
  body="{\"terminal_id\":\"$term\",\"session_id\":\"$sid\",\"source\":\"$source\",\"provider\":\"$TOOL\",\"cwd\":\"$cwd_json\"}"
  curl -fsS --connect-timeout 3 --max-time 10 \
      -X POST "http://127.0.0.1:$port/control/session-open" \
      -H 'Content-Type: application/json' \
      -d "$body" >/dev/null 2>&1 || true
}

# Fire-and-forget DIAGNOSTIC beacon on every shim invocation that reaches here
# (not a nested one or a non-session info call, both exec'd above; even the
# don't-double-pin passthrough that sends no session-open). Log-only on the
# runner side — makes "did the shim run for this terminal, and will it deliver
# --session-id/--settings?" observable in the logs. Never blocks the exec.
notify_shim_beacon() {
  local port="${QONTINUI_INSTALL_INTERCEPT_PORT:-}"
  [ -z "$port" ] && return 0
  command -v curl >/dev/null 2>&1 || return 0
  local settings="false"
  [ "${#SETTINGS_ARGS[@]}" -gt 0 ] && settings="true"
  local mcp_config="false"
  [ "${#MCP_CONFIG_ARGS[@]}" -gt 0 ] && mcp_config="true"
  local pinned="false"; [ -n "$PINNED" ] && pinned="true"
  local user_chose="false"; [ "$user_chose_session" -eq 1 ] && user_chose="true"
  local detail="user_session_id=$user_chose settings=$settings mcp_config=$mcp_config pinned=$pinned"
  local body
  body="{\"terminal_id\":\"${QONTINUI_TERMINAL_ID:-}\",\"tool\":\"$TOOL\",\"event\":\"invoked\",\"detail\":\"$detail\"}"
  curl -fsS --connect-timeout 3 --max-time 10 \
      -X POST "http://127.0.0.1:$port/control/shim-beacon" \
      -H 'Content-Type: application/json' \
      -d "$body" >/dev/null 2>&1 || true
}
notify_shim_beacon

# Our flags go BEFORE the terminator that ends the options. Everything after
# it is positional, so a flag appended there would reach the provider as a
# prompt word and deliver nothing. A runner continuation's argv carries `--`
# before its prompt, and it reaches this shim by bare name when the runner
# could not pin a real binary. For claude the terminator is the one the walk
# above found (opts_end), so a `--` that is an option's value stays where it
# is (review 35 A1); any other tool splits at its first literal `--`.
# Below 4.4 an empty array's "${a[@]}" is an unbound variable under `set -u`,
# hence the ${a[@]+...} spelling on every array the exec lines expand.
ARGS_HEAD=()
ARGS_TAIL=()
arg_i=0
for a in "$@"; do
  arg_i=$((arg_i + 1))
  if [ "${#ARGS_TAIL[@]}" -gt 0 ]; then
    ARGS_TAIL+=("$a")
  elif [ "$TOOL" = "claude" ] && [ "$arg_i" = "$opts_end" ]; then
    ARGS_TAIL+=("$a")
  elif [ "$TOOL" != "claude" ] && [ "$a" = "--" ]; then
    ARGS_TAIL+=("$a")
  else
    ARGS_HEAD+=("$a")
  fi
done

if [ "$user_chose_session" -eq 1 ] || [ -z "$PINNED" ]; then
  # User chose their own session (or we have no pinned id) — don't append our
  # `--session-id`, but STILL deliver the `--settings` hook (claude) so a
  # `--resume`/`--continue` confirms via the SessionStart hook. Also send a
  # best-effort confirmation when WE know the pinned id and the user did not
  # override it (so a bare `claude` with our pin still confirms).
  if [ "$user_chose_session" -eq 0 ] && [ -n "$PINNED" ]; then
    notify_session_open "$PINNED" "startup"
  fi
  exec_real ${ARGS_HEAD[@]+"${ARGS_HEAD[@]}"} \
    ${SETTINGS_ARGS[@]+"${SETTINGS_ARGS[@]}"} ${MCP_CONFIG_ARGS[@]+"${MCP_CONFIG_ARGS[@]}"} \
    ${ARGS_TAIL[@]+"${ARGS_TAIL[@]}"}
fi

# Append our pinned id (+ the claude --settings hook) and run the real provider.
# Confirmation POST first (fire-and-forget); then exec so stdio/exit are
# transparent.
notify_session_open "$PINNED" "startup"
exec_real ${ARGS_HEAD[@]+"${ARGS_HEAD[@]}"} \
  ${SETTINGS_ARGS[@]+"${SETTINGS_ARGS[@]}"} ${MCP_CONFIG_ARGS[@]+"${MCP_CONFIG_ARGS[@]}"} \
  --session-id "$PINNED" ${ARGS_TAIL[@]+"${ARGS_TAIL[@]}"}
