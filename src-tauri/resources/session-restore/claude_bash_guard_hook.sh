#!/usr/bin/env bash
# qontinui command-safety rewrite — Claude `PreToolUse` HOOK on `Bash`.
# Plan `2026-10-03-runner-sessions-stop-on-builtin-command-safety-prompts`,
# Phase 2.
#
# Delivered to Claude Code ADDITIVELY via the runner-owned `--settings`
# carrier. Its REGISTRATION is gated on the tenant's `command_safety_rewrite`
# fleet-policy dial (default on): a tenant that turned it off gets a carrier
# that does not name this script. See `session::claude_hook`.
#
# WHY IT EXISTS. Claude Code runs built-in command-safety checks that survive
# `--permission-mode bypassPermissions` and stop the session for operator
# approval. No allow rule silences them, and none should: the check is right
# that the command is fragile. This hook answers a command it RECOGNISES as one
# the check will stop on with `permissionDecision: "deny"` and a reason that
# says how to rewrite it, so the agent rewrites and retries and the operator
# sees nothing. The deny pre-empts the built-in prompt in bypass, default and
# auto modes and inside a subagent (probed on Claude Code 2.1.288 and 2.1.358).
#
# INVARIANTS
#   - NEVER `allow`. Only `deny`, and only on a positive rule match. Silencing
#     the built-in check would remove a real safety net.
#   - FAIL OPEN: empty / non-JSON stdin, another tool, no match, anything
#     unexpected -> exit 0 with NO output, so Claude behaves exactly as it
#     would without this hook (it may still prompt).
#   - ZERO CHILD PROCESSES on every path: no `cat`, `grep`, `jq`, `python`,
#     `sed`, no `$( )`. Process creation on Windows/MSYS boxes costs 0.5-2.3 s
#     per spawn. The registration also carries an `if: "Bash(*rm *)"` filter,
#     so Claude does not start this script for a command with no `rm` in it.
#   - NOTHING FROM THE COMMAND IS EVER EVALUATED. It is only ever text in a
#     variable, matched and trimmed with parameter expansion.
#
# A rule that fails to match costs exactly what having no hook costs (one
# prompt); a false match costs the agent one rewrite turn. So every shortcut
# below is chosen to miss rather than to over-match. Add a rule only when a new
# built-in prompt has been observed: quote the prompt beside it, record what was
# probed, and add matching and non-matching fixtures to
# `session/claude_hook/bash_guard/tests.rs`.
set -u
set -f # no globbing: a command's `*` must never expand against the cwd
IFS=$' \t\n'

# Drain stdin with a BUILTIN, not `cat` (see `claude_stop_hook.sh`): `read -d ''`
# slurps to EOF; `-t 1` bounds an event that attaches no stdin.
payload=""
IFS= read -r -t 1 -d '' payload || true
[ -z "$payload" ] && exit 0

# Only `Bash` (the closing quote is part of the needle, so not `BashOutput`).
case "$payload" in
  *'"tool_name":"Bash"'* | *'"tool_name": "Bash"'*) ;;
  *) exit 0 ;;
esac

# The `command` string value, still JSON-escaped, up to its first unescaped
# `"`. A `"command"` key inside another field's TEXT is spelled `\"command\"`
# in the payload, so `description` can never be judged as the command.
cmd_re='"command": ?"(([^"\]|\\.)*)"'
[[ $payload =~ $cmd_re ]] || exit 0
cmd="${BASH_REMATCH[1]}"

# A heredoc's prose cannot be told from command text without a real parser, and
# the loops below are quadratic in the command's length: judge neither.
case "$cmd" in *'<<'*) exit 0 ;; esac
[ "${#cmd}" -gt 8192 ] && exit 0

# ── JSON text -> shell text ──────────────────────────────────────────────────
# SUB stands for one command substitution, BS for a backslash while the JSON
# escapes are undone. Neither control character occurs in JSON text (it must
# escape them), so neither can be forged by the command.
SUB=$'\002' BS=$'\001' NL=$'\n' BSL=\\ SQ="'" DQ='"'
cmd="${cmd//"$BSL$BSL"/$BS}"
cmd="${cmd//"$BSL$DQ"/$DQ}"
cmd="${cmd//"${BSL}n"/$NL}"
cmd="${cmd//"${BSL}t"/ }"
cmd="${cmd//"${BSL}r"/ }"
# A shell backslash: a line continuation joins the lines, any other escaped
# character is literal text (`%`), so `\$x` is not an expansion.
cmd="${cmd//"$BS$NL"/}"
esc_re="$BS."
while [[ $cmd =~ $esc_re ]]; do cmd="${cmd//"${BASH_REMATCH[0]}"/%}"; done

# Collapse `$( … )` and `$(( … ))`, innermost first, to one SUB.
sub_re='\$\(\([^()]*\)\)|\$\([^()]*\)'
while [[ $cmd =~ $sub_re ]]; do cmd="${cmd//"${BASH_REMATCH[0]}"/$SUB}"; done

# Remove quoting, left to right. A single-quoted segment is literal text: `%`.
# A double-quoted one keeps its expansions (the check judges `"$S/$d"` exactly
# like `$S/$d`) with everything that could read as shell syntax blanked, so an
# `rm` inside quotes is never a command. A comment is dropped.
rest="$cmd" cmd=""
while :; do
  pre="${rest%%["$SQ$DQ"#]*}"
  cmd="$cmd$pre"
  [ "$pre" = "$rest" ] && break
  rest="${rest#"$pre"}"
  q="${rest:0:1}" rest="${rest:1}"
  if [ "$q" = '#' ]; then
    case "$cmd" in
      '' | *[[:space:]\;]) case "$rest" in *"$NL"*) rest="$NL${rest#*"$NL"}" ;; *) rest="" ;; esac ;;
      *) cmd="$cmd#" ;;
    esac
    continue
  fi
  # An unterminated quote: not a command this can read.
  case "$rest" in *"$q"*) ;; *) exit 0 ;; esac
  seg="${rest%%"$q"*}" rest="${rest#*"$q"}"
  if [ "$q" = "$SQ" ]; then
    [ -n "$seg" ] && cmd="$cmd%"
  else
    cmd="$cmd${seg//[[:space:];&|()<>=#]/%}"
  fi
done

# Squeeze whitespace, keeping line breaks: matching `rm_re` over a long run of
# line breaks costs far more than its length.
for run in '  ' " $NL" "$NL " "$NL$NL"; do
  case "$run" in *"$NL"*) one="$NL" ;; *) one=' ' ;; esac
  while case "$cmd" in *"$run"*) ;; *) false ;; esac; do cmd="${cmd//"$run"/$one}"; done
done

# ── RULE: `rm` on a path that collapses toward the filesystem root ───────────
#
# The rule table: index-aligned, one entry per rule. `rule_class` is the class
# key the runner files the captured prompt under
# (`session/permission_prompt_capture.rs`); the `/permission-prompts` command
# reads it out of this file to say which captured classes are covered. The
# script itself does not.
# shellcheck disable=SC2034
rule_class=(
  'permission-prompt-bash-rm'
)
# shellcheck disable=SC2034,SC2016
rule_observed_prompt=(
  'Dangerous rm operation detected in `rm -f $f`. This command sets $f from `$S/$d`, which is the filesystem root when the variable in it is empty, so this rm can remove that directory.'
)
#
# The check's other wordings: "Dangerous rm operation on possibly-empty variable
# path: $f in `rm -f $f`" (2.1.288), and for a path given to `rm` directly "The
# target X is a shell variable expansion: when $S or $d is unset or empty it
# becomes `/`, `/*` or a top-level path" (2.1.358).
#
# What it stops on, probed on 2.1.358 (2026-12-30), quoted or not: a path that
# BEGINS with a variable followed by `/`, where nothing, another expansion or a
# glob (`*`, `?`, `{`) comes DIRECTLY after the slash — `$D/`, `$S/$d`,
# `$S/$d/a`, `$S/$(cmd)`, `${S%/}/$d`, `$HOME/$d`, `$1/$2`, `$S/*` — either as
# the operand of `rm` itself or as the value the same command assigns to the
# variable that `rm` is given (through further variables too: `f=$S/$d; g=$f;
# rm "$g"`).
# What it lets through, and this rule therefore ignores: `$S`, `$S/a`,
# `$S/x-$d`, `$S$d`, `$(cmd)/$d`, `/tmp/$x`, `$f` from `mktemp` or from nothing
# in this command, a `for` or `unset` variable (but not a `read` one), a default
# that names a path (`${TMPDIR:-/tmp}/$x`, `${S:-$HOME/.cache}/$x`), and
# `${S:?}/$d`: `:?` on the LEADING variable is what clears it. `:?` on a later one does not, nor does `${f:?}`,
# quoting, or `[ -n "$f" ]` at the `rm`. So the reason never offers any of
# those: each was seen to leave the command stopping. (The check also stops on
# `rmdir`, which the `if` filter keeps from reaching this script.)
N='[A-Za-z_][A-Za-z0-9_]*'
V="$N|[0-9]"
# After the name in braces: `:?` guards it, and so does any default but an empty
# one or a bare variable. (`:%` is a quoted `:=`, blanked above.) Only a trim of
# a trailing slash is matched: after any other trim, substitution or array index
# (`${S%/*}`, `${S/a/b}`, `${a[2]}`) the reason would name a different path.
op="%%?/|:?[+][^}]*|[?][^}]*|(:?[=-]|:%)(\\\$($V))?"
root_re="^\\\$($V|\\{($V)($op)?\\})/+([\$*?{$SUB]|\$)"
var_re="^\\\$($N|\\{($N)([^A-Za-z0-9_}/[][^}]*)?\\})\$"
start="(^|[;&|(){$NL])[[:space:]]*"
rm_re="$start((then|do|else|if|elif|while|until|!|sudo|command|xargs([[:space:]]+-[^[:space:]]+)*)[[:space:]]+)*rm[[:space:]]+([^;&|()<>$NL]*)"

# collapses <word> <text before the rm>: sets `lead` to the leading variable of
# the path <word> stands for, when that path has the shape above.
collapses() {
  local w="$1" before="$2" hops=0 name assign_re reset_re
  while :; do
    if [[ $w =~ $root_re ]]; then
      lead="${BASH_REMATCH[2]:-${BASH_REMATCH[1]}}"
      return 0
    fi
    [[ $w =~ $var_re ]] || return 1
    name="${BASH_REMATCH[2]:-${BASH_REMATCH[1]}}"
    # Its LAST assignment before the `rm` (`.*` is greedy). The optional group is
    # `( )?`, never an empty alternative `( |)`: the regex library of Git Bash
    # refuses to compile that, and `=~` then reads as "no match".
    assign_re="^(.*[;&|(){$NL])?[[:space:]]*((then|do|else|export|local|readonly|declare)[[:space:]]+)*$name=([^[:space:];&|()<>]*)"
    [[ $before =~ $assign_re ]] || return 1
    w="${BASH_REMATCH[4]}"
    reset_re="${start}((do|then|else)[[:space:]]+)?(for|unset([[:space:]]+[^;&|$NL]*)?)[[:space:]]+$name([[:space:];]|\$)"
    [[ ${before:${#BASH_REMATCH[0]}} =~ $reset_re ]] && return 1
    [[ $before =~ $assign_re ]] && before="${BASH_REMATCH[1]}"
    hops=$((hops + 1))
    [ "$hops" -gt 8 ] && return 1
  done
}

lead="" seen="" rest="$cmd"
while [[ $rest =~ $rm_re ]]; do
  hit="${BASH_REMATCH[0]}" operands="${BASH_REMATCH[5]}"
  seen="$seen${rest%%"$hit"*}"
  rest="${rest#*"$hit"}"
  for word in $operands; do
    collapses "$word" "$seen" && break 2
  done
  seen="$seen$hit"
done
[ -n "$lead" ] || exit 0

# `lead` is a shell identifier or one digit, so nothing here needs JSON escaping at runtime.
printf '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"%s"}}\n' \
  "Not run: this command gives rm a path that begins with \$$lead and has no literal name straight after the slash. Claude Code stops that for operator approval (\\\"Dangerous rm operation\\\"), because the path becomes / or a top-level directory when those values are empty. Rewrite the command so no approval is needed, then run it again. Best: drop the rm if it only cleans up something the command does not need. Otherwise build the path on a literal directory or one made by mktemp -d, with a literal name after the slash; or, where the path is built, write \${$lead:?} in place of \$$lead (and the same form for every other variable in it), so an empty value aborts the command instead of widening the delete. Quoting the path, testing it with [ -n ], or adding :? only at the rm does not clear this check."
exit 0
