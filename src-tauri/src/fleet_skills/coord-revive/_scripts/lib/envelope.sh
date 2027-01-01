#!/bin/bash
# Shared helper - SOURCE this, do not execute it.
#
# The bash twin of scripts/lib/envelope.py: typed envelope reads for every
# coord / qontinui-web / runner response a shell script parses.
#
#   envelope_require       <door> <dotted.path>          <file|->   -> the value as JSON
#   envelope_first_present <door> <path,path,...>        <file|->   -> the first NON-EMPTY STRING among the paths, bare
#   envelope_collection    [--allow-truncated] <door> <collection.key> <file|->
#                            -> the rows as a JSON array, iff sibling `count` == length
#                               (--allow-truncated: a partial page is what the caller means to read)
#   envelope_truncation    <door> <collection.key>       <file|->   -> the page's bound disclosure as JSON {state, ...}
#   envelope_walk          [--allow-truncated] <door> <collection.key> <fetch-cmd...>
#                            -> EVERY page's rows as one array, following next_cursor to exhaustion
#   envelope_mcp_body      <door>                        <file|->   -> an MCP tools/call result's BODY (content[0].text decoded)
#
# A page is not the corpus. envelope_collection always refuses `available:
# false` (exit 3, nothing on stdout). A page whose own envelope says it is
# partial still passes, acknowledged or not. The rules, and why a
# door that discloses nothing reads `undisclosed` and passes, are envelope.py's
# "A page is not the corpus" section; this file implements them for jq.
#
# envelope_mcp_body is the one that reads `coord-revive.sh call` stdout, whose
# body is a JSON STRING one decode below the result. It composes:
#   envelope_mcp_body coord_memory_search "$R" | envelope_require coord_memory_search hits -
# (`hits` with envelope_require: coord_memory_search carries no `count`, so
# envelope_collection would answer UNKNOWN on every call - envelope.py's table.)
#
# Stdout carries a value or NOTHING. An absent key, a `count` that disagrees
# with the rows, a body that is not JSON: `UNKNOWN: <door>: ...` on stderr,
# exit 3 (ENVELOPE_UNKNOWN_EXIT), nothing on stdout - so a caller that
# ignores the status still cannot capture an empty string as a value. The
# key-name table (which door answers which shape) lives in envelope.py's
# docstring; this file carries none of it.
#
# ── Two arms, one reader picked up front ─────────────────────────────────────
# `jq` is ABSENT on the Windows operator box (coord-revive.sh, "jq is NOT
# guaranteed to exist"), and `command -v python` proves a NAME resolves, not
# that it WORKS (the App Execution Alias stubs). So the reader is chosen once,
# with the same smoke test coord-revive.sh runs, into ENVELOPE_READER:
#   jq          - the jq arm below
#   python[3]   - the python arm: `python envelope.py require ...`
#   ""          - neither: every call prints a LOCAL fault on stderr and exits
#                 127. Never a coord verdict, never an empty value.
# A caller that already chose a reader (coord-revive.sh's JSON_READER) may
# export ENVELOPE_READER before sourcing and it is honoured unchanged.
#
# ── The path boundary, honoured rather than re-solved ────────────────────────
# Bodies are fed on STDIN: bash opens the file (`< "$file"`), so no POSIX path
# ever crosses to a NATIVE jq.exe / python.exe (coord-revive.sh read_cfg, the
# MSYS_NO_PATHCONV=1 note). The one path that MUST cross - envelope.py's own
# location, for the python arm - goes through native_path_m, the boundary's
# single owner (scripts/lib/native-path.sh).

ENVELOPE_UNKNOWN_EXIT=3

# shellcheck disable=SC2034  # read by callers that want the script location
ENVELOPE_LIB_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ENVELOPE_PY_POSIX="$ENVELOPE_LIB_DIR/envelope.py"

if [ -r "$ENVELOPE_LIB_DIR/native-path.sh" ]; then
  # shellcheck source=native-path.sh
  . "$ENVELOPE_LIB_DIR/native-path.sh"
  ENVELOPE_PY="$(native_path_m "$ENVELOPE_PY_POSIX")"
else
  ENVELOPE_PY="$ENVELOPE_PY_POSIX"
fi

if [ -z "${ENVELOPE_READER:-}" ]; then
  ENVELOPE_READER=""
  if command -v jq >/dev/null 2>&1; then
    ENVELOPE_READER=jq
  else
    for __env_c in python python3; do
      if command -v "$__env_c" >/dev/null 2>&1 \
         && [ "$("$__env_c" -c 'import json;print(1)' </dev/null 2>/dev/null | tr -d '\r\n')" = "1" ]; then
        ENVELOPE_READER="$__env_c"; break
      fi
    done
    unset __env_c
  fi
fi

# _envelope_no_reader: the LOCAL fault, typed and loud. Exit 127, not 3: a
# missing binary is not an absent key, and the two have different fixes.
_envelope_no_reader() {
  echo "UNKNOWN: $1: neither jq nor a working python can read JSON (LOCAL fault, not a door verdict)" >&2
  return 127
}

# _envelope_python_missing: the python arm was chosen but envelope.py is gone.
_envelope_python_missing() {
  echo "UNKNOWN: $1: scripts/lib/envelope.py not found beside envelope.sh at $ENVELOPE_PY_POSIX (LOCAL fault)" >&2
  return 127
}

# _envelope_feed <file|-> <cmd...>: run the reader with the body on stdin.
# `-` (or an empty file argument) means the caller's own stdin. Bash opens the
# file, so the reader never sees a path.
_envelope_feed() {
  local file="$1"; shift
  if [ -z "$file" ] || [ "$file" = "-" ]; then
    "$@"
  else
    "$@" < "$file"
  fi
}

# _envelope_jq <door> <file|-> <jq args...>: the jq arm. jq's own exit codes
# are folded onto the contract: 3 (our halt_error) passes through, 0 passes
# through, and anything else - a body that is not JSON is exit 2 or 5 - is
# ALSO an UNKNOWN, typed on stderr, exit 3. Never a bare parse error the
# caller reads as "no value".
#
# An EMPTY body is the one input jq accepts silently - no value, exit 0 - and
# it is exactly what the right-hand side of a pipe sees when the left-hand
# reader failed (`envelope_mcp_body ... | envelope_collection ... -`). Every
# success here prints at least one character (`null`, `[]`, a non-empty
# string), so empty output with exit 0 can only mean no input: UNKNOWN, exit 3,
# the same answer the python arm gives.
#
# The capture keeps the value BYTE-EXACT: jq always ends its output with a
# newline, and `$(...)` strips every trailing newline - a raw string value that
# itself ends in one would lose it. A sentinel after jq's output survives the
# strip and carries the exit status; jq's final newline is then the only one
# removed, and put back on print.
#
# `-s` with a one-document guard: jq would otherwise read `{}{}` as TWO values
# and answer for each, where the python arm (json.loads) refuses the body. So
# both arms now say the same thing: exactly one JSON document, else UNKNOWN -
# and an empty body (zero documents) is caught here too.
_envelope_jq() {
  local door="$1" file="$2" rc out filter; shift 2
  filter="${*: -1}"; set -- "${@:1:$#-1}"
  filter='if length != 1 then ("UNKNOWN: \($door): body is \(length) JSON document(s), not one; source=\($source)\n") | halt_error(3) else .[0] | ('"$filter"') end'
  out="$(_envelope_feed "$file" jq -s "$@" "$filter"; printf 'x%s' "$?")"
  rc="${out##*x}"; out="${out%x*}"
  case "$rc" in
    0)
      if [ -z "$out" ]; then
        echo "UNKNOWN: $door: empty body (no JSON value on input); source=${file:--}; nothing on stdout" >&2
        return 3
      fi
      printf '%s' "$out"; return 0 ;;
    3) return 3 ;;
    *) echo "UNKNOWN: $door: body is not JSON (jq exit $rc); source=${file:--}; nothing on stdout" >&2; return 3 ;;
  esac
}

# jq: walk $path with `has()` so a key holding null is PRESENT (only absence
# is UNKNOWN), naming the keys present at the level the walk stopped.
_ENVELOPE_JQ_WALK='
def walk_path($door; $path):
  if $path == "." or $path == "" then . else
  ($path | split(".")) as $segs
  | . as $root
  | reduce range(0; $segs | length) as $i ({cur: $root, at: []};
      ($segs[$i]) as $seg
      | if (.cur | type) == "object" and (.cur | has($seg)) then
          {cur: .cur[$seg], at: (.at + [$seg])}
        elif (.cur | type) == "array" and ($seg | test("^[0-9]+$")) and (($seg | tonumber) < (.cur | length)) then
          {cur: .cur[$seg | tonumber], at: (.at + [$seg])}
        else
          ("UNKNOWN: \($door): key `\($path)` absent; present: ["
            + (if (.cur | type) == "object" then (.cur | keys | join(", "))
               elif (.cur | type) == "array" then "<list of \(.cur | length)>"
               else "<\(.cur | type)>" end)
            + "]; source=\($source) at \(now | todate)"
            + (if (.at | length) > 0 then "; stopped at `\(.at | join("."))`" else "" end)
            + "\n") | halt_error(3)
        end)
  | .cur end;
'

envelope_require() {
  local door="$1" path="$2" file="${3:--}"
  case "$ENVELOPE_READER" in
    jq)
      _envelope_jq "$door" "$file" -c --arg door "$door" --arg path "$path" --arg source "${file:--}" \
        "$_ENVELOPE_JQ_WALK"'walk_path($door; $path)' ;;
    "") _envelope_no_reader "$door" ;;
    *)
      [ -r "$ENVELOPE_PY_POSIX" ] || { _envelope_python_missing "$door"; return $?; }
      _envelope_feed "$file" "$ENVELOPE_READER" "$ENVELOPE_PY" require --door "$door" --key "$path" --source "${file:--}" ;;
  esac
}

# envelope_first_present: the first path that is present AND a non-empty
# string, printed BARE (jq -r). The mint read: the paths are
# `data.value,data.result.value,data` - live eval shape first, boxed second,
# the invoke door's bare-string `data` last - and the non-empty-string
# predicate is what stops the always-present `data` OBJECT from winning.
envelope_first_present() {
  local door="$1" paths="$2" file="${3:--}"
  case "$ENVELOPE_READER" in
    jq)
      _envelope_jq "$door" "$file" -r --arg door "$door" --arg paths "$paths" --arg source "${file:--}" '
        ($paths | split(",")) as $ps
        | . as $root
        | [ $ps[] | . as $p
            # Same segment rule as walk_path (and envelope.py `_walk`): `.` or
            # "" is the root; an object key wins over an array index.
            | (if $p == "." or $p == "" then $root
               else reduce ($p | split("."))[] as $seg ($root;
                 if . == null then null
                 elif type == "object" then (if has($seg) then .[$seg] else null end)
                 elif type == "array" and ($seg | test("^[0-9]+$")) then .[$seg | tonumber]
                 else null end)
               end)
            | select(type == "string" and test("\\S")) ]
        | if length > 0 then .[0]
          else ("UNKNOWN: \($door): key `\($ps | join(" | "))` absent; present: ["
                + (if ($root | type) == "object" then ($root | keys | join(", ")) else "<\($root | type)>" end)
                + "]; source=\($source) at \(now | todate); tried: "
                + ($ps | map("`" + . + "` absent or rejected") | join("; ")) + "\n") | halt_error(3)
          end' ;;
    "") _envelope_no_reader "$door" ;;
    *)
      [ -r "$ENVELOPE_PY_POSIX" ] || { _envelope_python_missing "$door"; return $?; }
      _envelope_feed "$file" "$ENVELOPE_READER" "$ENVELOPE_PY" require --door "$door" --first-of "$paths" \
        --accept non-empty-str --raw --source "${file:--}" ;;
  esac
}

# jq: the page's bound disclosure beside the collection <key> - envelope.py
# `require_truncation`, rule for rule and key order for key order, so both
# arms print the same JSON. A malformed disclosure halts UNKNOWN. (The filter
# holds no single quote: the shell string it lives in is single-quoted.)
_ENVELOPE_JQ_TRUNC='
def trunc_state($door; $key):
  ($key | split(".")) as $kp
  | (if ($kp | length) > 1 then ($kp[:-1] | join(".")) else "." end) as $pp
  | (if $pp == "." then "" else $pp + "." end) as $pre
  | walk_path($door; $pp) as $p
  | (if ($p | type) == "object" then ($p | keys | join(", ")) else "<\($p | type)>" end) as $present
  | def bad($k; $what): ("UNKNOWN: \($door): key `\($pre)\($k)` is malformed; present: [" + $present
        + "]; source=\($source) at \(now | todate); the bound disclosure is malformed: " + $what + "\n") | halt_error(3);
  if ($p | type) != "object" then
    ("UNKNOWN: \($door): key `\(if $pp == "." then "<root>" else $pp end)` absent; present: [" + $present
      + "]; source=\($source) at \(now | todate); the object holding `\($key)` is not an object\n") | halt_error(3)
  else
    ($p.truncated) as $tr | ($p.bound_kind) as $bk | ($p.next_cursor) as $nc
    | ($p.total) as $tot | ($p.enumerate_via) as $ev | ($p.available) as $av
    | if ($tr | type) != "boolean" and ($tr | type) != "null" then bad("truncated"; "\($tr | tojson) is not a bool or null")
      elif $bk != null and ([ "exact", "at_least", "complete", "unknown" ] | map(. == $bk) | any | not) then
        bad("bound_kind"; "\($bk | tojson) is not one of exact, at_least, complete, unknown")
      elif ($p | has("bound_kind")) and ($p | has("truncated") | not) then
        bad("truncated"; "absent beside `bound_kind` - a bounded-read page carries every key")
      elif $nc != null and (($nc | type) != "string" or ($nc | test("^\\s*$")) or ($nc | test("[\\n\\r]"))) then bad("next_cursor"; "\($nc | tojson) is not a non-blank single-line string or null")
      elif $tot != null and (($tot | type) != "number" or ($tot | floor) != $tot) then bad("total"; "\($tot | tojson) is not an int or null")
      elif $ev != null and ($ev | type) != "string" then bad("enumerate_via"; "\($ev | tojson) is not a string or null")
      elif ($av | type) != "boolean" and ($av | type) != "null" then bad("available"; "\($av | tojson) is not a bool or null")
      elif ($p | has("truncated")) and $nc != null and $tr != true then
        bad("next_cursor"; "a cursor beside truncated=\($tr | tojson) - a cursor sits only on a truncated page")
      else
        { state: (if ($p | has("truncated")) then
                    (if $tr == true or $bk == "at_least" then "truncated"
                     elif $tr == null or $bk == "unknown" then "unknown" else "complete" end)
                  elif ($p | has("next_cursor")) then (if $nc != null then "truncated" else "complete" end)
                  else "undisclosed" end),
          truncated: $tr, bound_kind: $bk, next_cursor: $nc, total: $tot, enumerate_via: $ev,
          available: $av, filter_narrowed: $p.filter_narrowed,
          disclosed: [ "truncated", "bound_kind", "next_cursor", "total", "enumerate_via", "available", "filter_narrowed"
                       | select(. as $k | $p | has($k)) ] }
      end
  end;
def trunc_render: "state=\(.state) truncated=\(.truncated | tojson) bound_kind=\(.bound_kind // "null") total=\(.total | tojson) next_cursor=\(if .next_cursor != null then "set" else "null" end) enumerate_via=\(.enumerate_via // "null")";
'

# _envelope_take_allow "$@": whether the first argument is `--allow-truncated`.
# Sets __env_allow (declared local by the caller) to 1 or "".
_envelope_take_allow() {
  __env_allow=""
  if [ "${1:-}" = "--allow-truncated" ]; then __env_allow=1; fi
}

# envelope_collection [--allow-truncated] <door> <key> <file|->: the rows under
# <key> iff the sibling `count` is present and equals their length. Absent `count` is UNKNOWN (a backend predating the phase
# that added it), a mismatch is UNKNOWN naming both numbers, `available: false`
# is UNKNOWN. --allow-truncated ACKNOWLEDGES that a partial page is what the
# caller reads; it changes no answer yet.
envelope_collection() {
  local __env_allow; _envelope_take_allow "$@"; [ -n "$__env_allow" ] && shift
  local door="$1" key="$2" file="${3:--}"
  case "$ENVELOPE_READER" in
    jq)
      _envelope_jq "$door" "$file" -c --arg door "$door" --arg key "$key" --arg source "${file:--}" \
        "$_ENVELOPE_JQ_WALK$_ENVELOPE_JQ_TRUNC"'
        . as $root
        | ($key | split(".")) as $kp
        | (if ($kp | length) > 1 then ($kp[:-1] | join(".") + ".count") else "count" end) as $cpath
        | (if ($kp | length) > 1 then ($kp[:-1] | join(".") + ".") else "" end) as $pre
        | ($root | walk_path($door; $key)) as $rows
        | ($root | walk_path($door; $cpath)) as $count
        | if ($rows | type) != "array" then
            ("UNKNOWN: \($door): key `\($key)` absent; present: [<\($rows | type)>]; source=\($source) at \(now | todate); `\($key)` is not a list\n") | halt_error(3)
          elif ($count | type) != "number" or ($count | floor) != $count then
            ("UNKNOWN: \($door): key `\($cpath)` absent; present: [<\($count | type)>]; source=\($source) at \(now | todate); `\($cpath)` is not an int\n") | halt_error(3)
          elif $count != ($rows | length) then
            ("UNKNOWN: \($door): key `\($cpath)` absent; present: [" + ($root | keys | join(", ")) + "]; source=\($source) at \(now | todate); `\($cpath)`=\($count) but `\($key)` holds \($rows | length) row(s) - the page is not self-consistent\n") | halt_error(3)
          else
            ($root | trunc_state($door; $key)) as $t
            | ($root | walk_path($door; (if ($kp | length) > 1 then ($kp[:-1] | join(".")) else "." end)) | keys | join(", ")) as $present
            | if $t.available == false then
                ("UNKNOWN: \($door): key `\($pre)available` is false; present: [\($present)]; source=\($source) at \(now | todate); the store answered unavailable - an empty or short page here is UNKNOWN, never zero; acknowledging truncation does not make it a read\n") | halt_error(3)
              else $rows end
          end' ;;
    "") _envelope_no_reader "$door" ;;
    *)
      [ -r "$ENVELOPE_PY_POSIX" ] || { _envelope_python_missing "$door"; return $?; }
      _envelope_feed "$file" "$ENVELOPE_READER" "$ENVELOPE_PY" require --door "$door" --collection "$key" \
        ${__env_allow:+--allow-truncated} --source "${file:--}" ;;
  esac
}

# envelope_truncation <door> <key> <file|->: the page's bound disclosure beside
# <key> as one JSON object - {state, truncated, bound_kind, next_cursor, total,
# enumerate_via, available, filter_narrowed, disclosed} - with `state` one of
# complete | truncated | unknown | undisclosed. A malformed disclosure is UNKNOWN.
envelope_truncation() {
  local door="$1" key="$2" file="${3:--}"
  case "$ENVELOPE_READER" in
    jq)
      _envelope_jq "$door" "$file" -c --arg door "$door" --arg key "$key" --arg source "${file:--}" \
        "$_ENVELOPE_JQ_WALK$_ENVELOPE_JQ_TRUNC"'trunc_state($door; $key)' ;;
    "") _envelope_no_reader "$door" ;;
    *)
      [ -r "$ENVELOPE_PY_POSIX" ] || { _envelope_python_missing "$door"; return $?; }
      _envelope_feed "$file" "$ENVELOPE_READER" "$ENVELOPE_PY" require --door "$door" --truncation "$key" --source "${file:--}" ;;
  esac
}

# envelope_walk [--allow-truncated] <door> <key> <fetch-cmd...>: read a CORPUS.
# Runs `<fetch-cmd...> <cursor>` - the cursor is the LAST argument, empty for
# the first page - which must print one page body on stdout; reads each page
# through envelope_collection (count checked, `available: false` refused) and
# follows `next_cursor` until a page says `complete`. Prints every row as ONE
# JSON array, or NOTHING with exit 3 when: a fetch fails, a cursor repeats, the
# page cap (ENVELOPE_WALK_MAX_PAGES, default 1000) is reached, or the last page
# - no cursor - is not `complete` (a ranking: read the door its `enumerate_via`
# names; an `unknown` bound; an `undisclosed` door, which cannot show its first
# page was its last). --allow-truncated accepts that last page as the end. No JSON
# reader on the box is 127, as for every other call.
# <fetch-cmd> may be a caller's FUNCTION, which runs in this shell: bash scoping is
# dynamic, so every local here is `__env_w_`-prefixed. A plain `dir` would hand the
# fetch our scratch dir in place of its own `$dir`, and a fetch that assigned `dir`
# would aim the `rm -rf` below at the caller's directory.
envelope_walk() {
  local __env_allow; _envelope_take_allow "$@"; [ -n "$__env_allow" ] && shift
  local __env_w_door="${1:-}" __env_w_key="${2:-}"
  [ "$#" -ge 3 ] || { echo "UNKNOWN: $__env_w_door: envelope_walk needs <door> <key> <fetch-cmd...> (LOCAL fault)" >&2; return 3; }
  shift 2
  local __env_w_max="${ENVELOPE_WALK_MAX_PAGES:-1000}" __env_w_dir __env_w_page=0 __env_w_cursor="" __env_w_state __env_w_next __env_w_ev __env_w_rc __env_w_out
  case "$__env_w_max" in ''|*[!0-9]*|0) echo "UNKNOWN: $__env_w_door: ENVELOPE_WALK_MAX_PAGES='$__env_w_max' is not a positive integer (LOCAL fault)" >&2; return 3 ;; esac
  [ -n "$ENVELOPE_READER" ] || { _envelope_no_reader "$__env_w_door"; return $?; }
  # A SOURCED library installs no EXIT trap (it would replace the caller's), so
  # every return path below removes "$__env_w_dir" itself; a TERM/INT/KILL mid-walk can
  # still leave it, which the caller's own trap or the OS temp sweep covers.
  __env_w_dir="$(mktemp -d)" || { echo "UNKNOWN: $__env_w_door: envelope_walk could not make a scratch dir (LOCAL fault)" >&2; return 3; } # mktemp-ok: sourced library - an EXIT trap would clobber the caller's; every return path removes "$__env_w_dir"
  { : > "$__env_w_dir/rows" && : > "$__env_w_dir/seen"; } || { rm -rf "$__env_w_dir"; return 3; }
  while :; do
    __env_w_page=$((__env_w_page + 1))
    if [ "$__env_w_page" -gt "$__env_w_max" ]; then
      echo "UNKNOWN: $__env_w_door: key \`$__env_w_key\` walk exceeded its page cap; the walk reached its $__env_w_max-page cap with a cursor still served; nothing on stdout" >&2
      rm -rf "$__env_w_dir"; return 3
    fi
    __env_w_rc=0; "$@" "$__env_w_cursor" > "$__env_w_dir/page" || __env_w_rc=$?
    if [ "$__env_w_rc" -ne 0 ]; then
      echo "UNKNOWN: $__env_w_door: the fetch for page $__env_w_page failed (exit $__env_w_rc); nothing on stdout" >&2
      rm -rf "$__env_w_dir"; return 3
    fi
    envelope_collection --allow-truncated "$__env_w_door" "$__env_w_key" "$__env_w_dir/page" > "$__env_w_dir/r" || { rm -rf "$__env_w_dir"; return 3; }
    { cat "$__env_w_dir/r"; echo; } >> "$__env_w_dir/rows" || { rm -rf "$__env_w_dir"; return 3; }
    envelope_truncation "$__env_w_door" "$__env_w_key" "$__env_w_dir/page" > "$__env_w_dir/t" || { rm -rf "$__env_w_dir"; return 3; }
    __env_w_state="$(envelope_first_present "$__env_w_door" state "$__env_w_dir/t")" || { rm -rf "$__env_w_dir"; return 3; }
    [ "$__env_w_state" = complete ] && break
    if __env_w_next="$(envelope_first_present "$__env_w_door" next_cursor "$__env_w_dir/t" 2>/dev/null)"; then
      if grep -Fxq -- "$__env_w_next" "$__env_w_dir/seen"; then
        echo "UNKNOWN: $__env_w_door: key \`next_cursor\` repeats; page $__env_w_page; the door served a cursor it had already served - the walk would loop; nothing on stdout" >&2
        rm -rf "$__env_w_dir"; return 3
      fi
      printf '%s\n' "$__env_w_next" >> "$__env_w_dir/seen" || { rm -rf "$__env_w_dir"; return 3; }
      __env_w_cursor="$__env_w_next"; continue
    fi
    [ -n "$__env_allow" ] && break
    __env_w_ev="$(envelope_first_present "$__env_w_door" enumerate_via "$__env_w_dir/t" 2>/dev/null)" || __env_w_ev=""
    if [ "$__env_w_state" = undisclosed ]; then
      echo "UNKNOWN: $__env_w_door: key \`$__env_w_key\` walk did not reach the end; page $__env_w_page; the door discloses no bound and serves no cursor, so its last page cannot be shown to be the last; nothing on stdout" >&2
    elif [ -n "$__env_w_ev" ]; then
      echo "UNKNOWN: $__env_w_door: key \`$__env_w_key\` walk did not reach the end; page $__env_w_page; a ranking with no cursor - enumerate the corpus through \`$__env_w_ev\`; nothing on stdout" >&2
    else
      echo "UNKNOWN: $__env_w_door: key \`$__env_w_key\` walk did not reach the end; page $__env_w_page; the last page is $__env_w_state with no cursor to continue; nothing on stdout" >&2
    fi
    rm -rf "$__env_w_dir"; return 3
  done
  # The join, on stdin like every other read (no path crosses to a native
  # reader): one compact JSON array per line in, one array out.
  case "$ENVELOPE_READER" in
    jq) __env_w_rc=0; __env_w_out="$(jq -c -s 'add // []' < "$__env_w_dir/rows")" || __env_w_rc=$? ;;
    *)  __env_w_rc=0; __env_w_out="$("$ENVELOPE_READER" "$ENVELOPE_PY" concat-pages < "$__env_w_dir/rows")" || __env_w_rc=$? ;;
  esac
  rm -rf "$__env_w_dir"
  if [ "$__env_w_rc" -ne 0 ] || [ -z "$__env_w_out" ]; then
    echo "UNKNOWN: $__env_w_door: key \`$__env_w_key\` the pages could not be joined (exit $__env_w_rc); nothing on stdout" >&2
    return 3
  fi
  printf '%s\n' "$__env_w_out"
}

# envelope_mcp_body: the tool's own body out of an MCP `tools/call` result -
# what `coord-revive.sh call` prints. A full JSON-RPC envelope descends into
# `result` (an `error` is UNKNOWN); `isError: true` is UNKNOWN naming the
# tool's error text; `content[0].text` must be a string holding JSON; an object
# with no `content` falls through unchanged. More than one content item is
# UNKNOWN, except a second item that is the runner coord-mcp proxy's
# `TENANT UNVERIFIED:` notice, which is dropped; a `TENANT MISMATCH:` notice is
# UNKNOWN naming it (envelope.py `unwrap_mcp_text` says why).
# Same contract as the rest: the body JSON on stdout, or NOTHING + exit 3 +
# `UNKNOWN:` on stderr.
envelope_mcp_body() {
  local door="$1" file="${2:--}"
  case "$ENVELOPE_READER" in
    jq)
      _envelope_jq "$door" "$file" -c --arg door "$door" --arg source "${file:--}" '
        def fail($m): ("UNKNOWN: \($door): " + $m + "; source=\($source) at \(now | todate)\n") | halt_error(3);
        (if type == "object" and has("jsonrpc") then
           (if has("error") then fail("key `error` present; the JSON-RPC call failed: \(.error | tojson | .[0:300])")
            elif has("result") then .result
            else fail("key `result` absent; present: [" + (keys | join(", ")) + "]") end)
         else . end)
        | (if type == "object" and (.content | type) == "array" and (.content | length) == 2
              and (.content[1] | type) == "object" and (.content[1].text | type) == "string"
              and (.content[1].text | startswith("TENANT UNVERIFIED:"))
           then .content = [.content[0]] else . end)
        | if type != "object" then .
          elif has("isError") and (.isError as $e | [false, null, 0, "", "false", "False"] | any(. == $e) | not) then
            fail("key `isError` is true; present: [" + (keys | join(", ")) + "]; the tool answered an error, not a body: "
                 + ((if (.content | type) == "array" and (.content | length) > 0 and (.content[0] | type) == "object"
                     then (.content[0].text // "") else "" end) | tostring | .[0:300]))
          elif has("content") | not then .
          elif (.content | type) == "array" and (.content | length) == 2
               and (.content[1] | type) == "object" and (.content[1].text | type) == "string"
               and (.content[1].text | startswith("TENANT MISMATCH:")) then
            fail("key `content.1.text` is a TENANT MISMATCH notice; the runner'"'"'s tenant check names this answer another project'"'"'s data: \(.content[1].text | .[0:300] | tojson)")
          elif (.content | type) == "array" and (.content | length) > 1 then
            fail("key `content` holds more than one item; present: [" + (keys | join(", ")) + "]; an MCP result carrying \(.content | length) content items; exactly one is read")
          elif (.content | type) == "array" and (.content | length) > 0 and (.content[0] | type) == "object"
               and (.content[0].text | type) == "string" then
            (.content[0].text as $t | try ($t | fromjson)
               catch fail("key `content.0.text` not JSON; first 120 chars: \($t | .[0:120] | tojson)"))
          else fail("key `content.0.text` absent or not a string; present: [" + (keys | join(", ")) + "]") end' ;;
    "") _envelope_no_reader "$door" ;;
    *)
      [ -r "$ENVELOPE_PY_POSIX" ] || { _envelope_python_missing "$door"; return $?; }
      _envelope_feed "$file" "$ENVELOPE_READER" "$ENVELOPE_PY" require --door "$door" --mcp-text --key . --source "${file:--}" ;;
  esac
}
