#!/usr/bin/env bash
# bot-owned-paths.sh — flag a PR that edits a BOT-OWNED path alongside other work.
#
# Plan: qontinui-dev-notes plans/2026-11-04-runner-generated-and-ledger-files-are-
# merge-neutral-and-land-behind-a-drain.md, Phase 0 and Design decision 4; arm
# (b)'s SHIPPED_AGENTS admission is plans/2026-12-06-a-fleet-bundle-carry-fails-
# bot-owned-paths-on-its-shipped-agents-line.md, Phase 1.
# Driven by .github/workflows/bot-owned-paths.yml; tested, with no network, by
# scripts/ci/bot-owned-paths-test.sh.
#
# ---------------------------------------------------------------------------
# WHY
# ---------------------------------------------------------------------------
# Bot-owned paths have an automation as their author of record:
#   .github/sibling-pins.conf        moved by sibling-pin-bump.yml (whose PRs are
#                                    opened under the CLORINDE_AUTOCOMMIT_TOKEN
#                                    user, so they pass on arm (b), not arm (a))
#                                    and by schemas-pair-follow.yml
#   src-tauri/src/fleet_commands/**  bytes copied from qontinui-claude-config and
#   src-tauri/src/fleet_skills/**    resynced by the fleet-bundle-sync PRs
#   src-tauri/src/fleet_agents/**    (author qontinui-dev[bot], e.g. #2549; the three
#                                    directories are qontinui-claude-config
#                                    scripts/fleet-bundle-sync.sh's PAIRS)
# Sweep 2's conflict census (2026-11-04) found 21 conflicting PRs on the pin file
# and 27 on fleet_commands/**, almost all of them feature PRs that carried a pin
# bump or a hand copy of a bundled file beside their code, then collided with the
# bot's next resync. A feature that needs a newer sibling lands a standalone pin
# bump first and declares the order with `coord:downstream-of=qontinui-runner#<pin PR>`.
#
# A carry that writes an agent definition also adds that definition's blob to
# the agent's line of SHIPPED_AGENTS in src-tauri/src/fleet_agents.rs, in the
# same commit (plan 2026-11-19-fleet-bundle-sync-appends-the-new-agent-blob-to-
# shipped-agents): without it the runner test every_bundled_definition_is_in_the_
# shipped_table fails. That file is ordinary code, so arm (b) admits it only when
# the PR's own patch proves the whole change rewrites SHIPPED_AGENTS entries, each
# keeping its agent and every blob it listed (such a blob addition, or a reorder),
# for agents whose bundled file is in the PR's file list. For `pr` that list
# holds a rename's and a copy's old name too, so a copied agent file counts; the
# check asks no more, since a PR that changes the file can add ids for it all
# the same. A carry opened under a person's login (the sync falls back to `gh pr
# create`) then still passes: the sync only adds blobs to an agent's existing
# line and never adds a line (shipped-agents-line.py has no insert branch). Any
# other edit to that file still fails arm (b), an added entry with no removed
# partner (such as a new agent's first line) included, with one exception: a
# RETIRED_AGENTS line has the same shape, and the check judges lines, not the
# table they sit in, so a blob addition to one is admitted too when that agent's
# bundled file is in the PR's file list. The runner tests
# the_retired_table_carries_every_blob_test_generator_shipped_as and
# every_retired_line_is_well_formed_and_no_longer_bundled fail such a PR. The
# check proves scope, not content: the runner test
# every_bundled_definition_is_in_the_shipped_table checks that the table lists
# each bundled definition's current blob, and no runner test checks that an id a
# pair adds is a blob that agent shipped as. Nor does it see the file's mode:
# the files API's patch is the hunk text alone, with no old mode/new mode
# lines, so a mode change riding with an admitted content change passes unseen
# (a risk the plan accepts).
#
# ---------------------------------------------------------------------------
# THE RULE (decision 4)
# ---------------------------------------------------------------------------
# A PR whose changed files include a bot-owned path FAILS unless one arm holds:
#   (a) its author login is github-actions[bot] or qontinui-dev[bot];
#   (b) EVERY changed file is a bot-owned path or the root Cargo.lock (a pin bump
#       must move Cargo.lock with it), or is src-tauri/src/fleet_agents.rs when
#       its patch only rewrites SHIPPED_AGENTS entries, each keeping its agent
#       and every blob it listed (blob additions, or a reorder), and each for an
#       agent whose src-tauri/src/fleet_agents/<agent> is in the file list (a
#       RETIRED_AGENTS entry has the same shape and is admitted the same way;
#       see above). A decision over a file list holding that file prints one
#       `SHIPPED_AGENTS:` line saying whether it was admitted and why (an UNKNOWN
#       that stops a run before its `author:` line prints none); no patch, or a
#       patch that does not prove it, leaves the file an ordinary "other" file,
#       and so does a `pr` patch that cannot be proven complete, which is never
#       judged; a patch file that cannot be read is UNKNOWN (see exit 3);
#   (c) it carries `coord:downstream-of=[qontinui/]qontinui-schemas#N`, a declared
#       schemas-leads adaptation (form 2 of scripts/schemas-pair-follow.sh) where
#       the pin and the lock MUST ride with the code — OR its label history shows
#       that label last REMOVED BY AUTOMATION: coord's App strips it when the
#       partner lands, and schemas-pair-follow.sh deletes a remaining copy (as
#       github-actions[bot]) before it pushes the pin in. So the push that brings
#       the pin in is exactly the run that no longer sees the label. A label a
#       person removed is NOT a declaration. That is the intent of
#       schemas-pair-follow.sh's stripped_by_coord, but the rule here is stricter:
#       the LAST event per label decides, and two automations count (coord's App
#       and github-actions[bot]). stripped_by_coord accepts a coord strip anywhere
#       in the history, so a strip, a re-add and then a hand removal satisfies it
#       and fails here. One residual: if the events API has not yet shown
#       pair-follow's delete when its push fires `synchronize`, that run reds. It
#       fails safe, and the next label event or push re-decides. The verdict
#       prints an AUDIT line naming the label and everyone who applied it;
#   (d) it carries the label `ci:bot-owned-path-override`. The verdict prints an
#       AUDIT line naming the label, who applied it, and the paths it covered.
# A PR touching no bot-owned path passes untouched. The arms are tried in the
# order above and the first that holds is named in the verdict.
#
# ---------------------------------------------------------------------------
# SUBCOMMANDS
# ---------------------------------------------------------------------------
#   check <author> <labels-file> <files-file> [<events-file> [<patch-file>]]
#     Pure decision over local inputs, one label / one path per line. The optional
#     events file holds the PR's label history, one `<event>\t<label>\t<actor>`
#     line per labeled/unlabeled event, oldest first. The optional patch file is
#     the unified-diff patch of src-tauri/src/fleet_agents.rs (the files API's
#     `patch`, no file headers); without it that file is never admitted. A
#     named patch file that does not exist is a usage error (exit 2); one that
#     exists but cannot be read is UNKNOWN (exit 3). No network.
#   pr <owner/repo> <number>
#     Read the PR's author, labels, label history and changed files (renames
#     contribute both names, and src-tauri/src/fleet_agents.rs its patch) through
#     `gh api`, then decide as `check` does, except that a patch of that file
#     which cannot be proven complete is never judged, and the verdict is
#     UNKNOWN where it turns on that patch (see exit 3).
#
# Exit codes: 0 = pass (a named arm, or no bot-owned path touched);
#             1 = fail (a bot-owned path and no arm holds);
#             3 = UNKNOWN, never read as a pass: the temp dir could not be
#                 made, an API read failed, a jq, grep, awk, tr or wc read
#                 failed (of the PR, its labels, its label history, its file
#                 list, or the table's entry or patch), the labels or patch
#                 file `check` was given cannot be read, the file list is
#                 truncated, lists one file twice or holds a name with a CR or
#                 LF in it, or the verdict turns on a `pr` patch of
#                 src-tauri/src/fleet_agents.rs that cannot be proven complete
#                 (its change lines disagree with that entry's own counts, or a
#                 count is not a non-negative integer served as a JSON number).
#                 A failed read stops the run where it fails, even when an arm
#                 not yet tried would have decided without it: a failing tool
#                 is this job's fault, and every run says so until it is fixed.
#                 An unproven patch is a fact about the PR, so it waits: it is
#                 never judged, and the verdict turns on it only when the PR
#                 touches a bot-owned path, the table is its one other file,
#                 and no other arm holds; anywhere else the table is an
#                 ordinary "other" file and the verdict stands. A
#                 table entry served with no patch is not UNKNOWN: the table is
#                 then an ordinary "other" file (exit 1 beside a bot-owned path,
#                 unless arm (a), (c) or (d) holds). The two differ on purpose
#                 (plan decision D4). A missing patch is the files API's answer
#                 about that file (its schema makes `patch` optional): nothing
#                 proves the change, so the admission is withheld, as for any
#                 patch that does not prove it. Change lines that disagree with
#                 the counts mean the read itself was not whole, as with a
#                 short file list, so that patch is UNKNOWN;
#             2 = usage: an argument missing, extra or malformed, or a named
#                 input file that does not exist.
set -euo pipefail
# Two shell options a caller can pass in through SHELLOPTS are reset before
# anything else runs. xtrace would print each command with its arguments, patch
# text included, so a line of the patch could start a `::` workflow command in
# the job log. keyword would make every assignment-shaped argument, such as
# `export LC_ALL=C` below or `local name="$1"`, an environment assignment for
# that one command, so none of them would be set. Two cannot be reset from
# inside a script: under noexec nothing runs and under onecmd only the first
# command does, so the run exits 0 with no verdict, and either cuts the
# workflow's own step shell short as well. The workflow passes no SHELLOPTS.
set +o xtrace +o keyword
# Byte order for every `=~` regex below: under en_US.UTF-8, a bracket range such
# as [0-9a-f] in bash's `=~` (the C library's regex) also matches letters such
# as é, which would let a non-ASCII letter into a "hex" blob id. (bash's glob
# ranges are ASCII-ordered already, by bash 5's default globasciiranges.) The
# export reaches every tool the script runs too (gh, jq, grep, awk, tr, wc), and
# changes no answer they give here: gh (whose --jq is its built-in gojq) and jq
# pass UTF-8 through; grep -xF and tr compare bytes, and wc -c counts them;
# grep -ac's patterns are the ASCII anchors ^+ and ^-; grep -c . counts any
# non-empty line under C, where a UTF-8 locale would skip a line of invalid
# UTF-8, and every line it counts is a JSON object gh's --jq wrote; and awk's
# one regex (arm (c)'s label) is ASCII.
export LC_ALL=C
# Two shell options a caller can pass in through BASHOPTS change how this
# script treats the PR's text: nocasematch makes `=~`, `==` and `case` match
# without regard to case, so [0-9a-f] would take an uppercase hex id, and
# xpg_echo makes `echo` expand a backslash escape in a file name it prints, so
# a `\n` there would start a line of its own, which could be a `::` workflow
# command. The workflow passes no BASHOPTS; reset both.
shopt -u nocasematch xpg_echo

OVERRIDE_LABEL="ci:bot-owned-path-override"
BOT_AUTHORS=("github-actions[bot]" "qontinui-dev[bot]")
SCHEMAS_FORM2_RE='^coord:downstream-of=(qontinui/)?qontinui-schemas#[0-9]+$'
SHIPPED_TABLE="src-tauri/src/fleet_agents.rs"
# One SHIPPED_AGENTS entry as a patch change line: the table's own four-space
# indent, an agent file name, one or more 40-hex blob ids, and nothing after the
# comma (no CR). Modelled on qontinui-claude-config scripts/lib/shipped-agents-
# line.py's LINE, the grammar the fleet-bundle sync writes and guards.
SHIPPED_ENTRY_RE='^[-+]    "([A-Za-z0-9][A-Za-z0-9._-]*\.md)(( [0-9a-f]{40})+)",$'
HUNK_HEADER_RE='^@@ -[0-9]+(,[0-9]+)? \+[0-9]+(,[0-9]+)? @@'
# shipped_pair's verdict on the pair it judged last (see there).
SHIPPED_PAIR=""

err() { printf 'bot-owned-paths: %s\n' "$*" >&2; }

# Workflow-command data must have %, CR and LF escaped, or a crafted file name
# can end the command early and inject another.
wf_escape() {
  local s="$1"
  s="${s//'%'/%25}"
  s="${s//$'\r'/%0D}"
  s="${s//$'\n'/%0A}"
  printf '%s' "$s"
}

# is_bot_owned PATH -> 0 when PATH is a bot-owned path.
is_bot_owned() {
  case "$1" in
    .github/sibling-pins.conf) return 0 ;;
    src-tauri/src/fleet_commands/*) return 0 ;;
    src-tauri/src/fleet_skills/*) return 0 ;;
    src-tauri/src/fleet_agents/*) return 0 ;;
  esac
  return 1
}

# is_bot_only_scope PATH -> 0 when PATH may ride in a bot-paths-only PR (arm b):
# besides the bot-owned paths, Cargo.lock and the list of every text a skill's
# helper files were ever bundled with. A carry of a helper extends that list in the
# same commit, or the runner test every_bundled_helper_is_in_the_shipped_list reds.
# The list is not bot-owned: it holds data alone, and a PR that changes how the
# runner reads it may edit it too.
is_bot_only_scope() {
  is_bot_owned "$1" && return 0
  [ "$1" = "Cargo.lock" ] || [ "$1" = "src-tauri/src/fleet_skill_helpers.txt" ]
}

# shipped_pair REMOVED_LINE ADDED_LINE REMOVED_NO ADDED_NO -> one SHIPPED_AGENTS
# entry rewritten by a `-`/`+` pair. Sets SHIPPED_PAIR to `<agent>[ +<id>...]`,
# the blob ids the entry gains, and returns 0 when the pair keeps the agent and
# every blob it listed; otherwise sets it to the reason and returns 1. It sets a
# variable rather than printing, so shipped_block judges its pairs in its own
# process: a fork per pair costs more as that process grows, which made a block
# of many pairs take superlinear time. For the same bound it joins a list of
# ids once, with printf -v: appending id by id copies the whole string each
# time, which took quadratic time in the ids a line holds.
#
# The ids are split by IFS, never read from a here-string: the judges run with
# errexit off (decide runs the admission on the left of `||`), and a here-string
# whose pipe or temp file cannot be made reads nothing, so a pair that drops a
# blob would read as dropping none. The grammar leaves only spaces and hex
# digits, which the default IFS splits (only append_lines sets another, for its
# own call) and nothing globs.
# shellcheck disable=SC2206
shipped_pair() {
  local agent added_agent id ids=""
  local -a had_ids=() has_ids=() lost=() gained=()
  local -A had=() has=()
  SHIPPED_PAIR=""
  [[ "$1" =~ $SHIPPED_ENTRY_RE ]] || { SHIPPED_PAIR="patch line $3 is not a SHIPPED_AGENTS entry"; return 1; }
  agent="${BASH_REMATCH[1]}"
  had_ids=(${BASH_REMATCH[2]})
  [[ "$2" =~ $SHIPPED_ENTRY_RE ]] || { SHIPPED_PAIR="patch line $4 is not a SHIPPED_AGENTS entry"; return 1; }
  added_agent="${BASH_REMATCH[1]}"
  has_ids=(${BASH_REMATCH[2]})
  if [ "$agent" != "$added_agent" ]; then SHIPPED_PAIR="patch line $4 renames $agent to $added_agent"; return 1; fi
  for id in "${had_ids[@]}"; do
    if [ -n "${had[$id]:-}" ]; then SHIPPED_PAIR="$agent lists a blob twice"; return 1; fi
    had[$id]=1
  done
  for id in "${has_ids[@]}"; do
    if [ -n "${has[$id]:-}" ]; then SHIPPED_PAIR="$agent lists a blob twice"; return 1; fi
    has[$id]=1
  done
  for id in "${had_ids[@]}"; do [ -n "${has[$id]:-}" ] || lost+=("$id"); done
  if [ "${#lost[@]}" != 0 ]; then
    printf -v ids ' %s' "${lost[@]}"
    SHIPPED_PAIR="$agent loses blob(s)$ids"
    return 1
  fi
  for id in "${has_ids[@]}"; do [ -n "${had[$id]:-}" ] || gained+=("+$id"); done
  [ "${#gained[@]}" = 0 ] || printf -v ids ' %s' "${gained[@]}"
  SHIPPED_PAIR="$agent$ids"
}

# shipped_block FIRST LINE... -> one change block: the patch lines LINE..., the
# first of them patch line FIRST. Returns 0 when the block is k `-` lines then k
# `+` lines (k >= 1) and each `-` line passes shipped_pair with the `+` line
# paired with it in order, printing the pairs' verdicts, one per line; otherwise
# prints only the reason and returns 1.
shipped_block() {
  local first="$1" k=0 j
  shift
  local -a b=("$@") verdicts=()
  while [ "$k" -lt "${#b[@]}" ] && [ "${b[k]:0:1}" = "-" ]; do k=$((k + 1)); done
  for ((j = k; j < ${#b[@]}; j++)); do
    if [ "${b[j]:0:1}" = "-" ]; then
      echo "patch line $((first + j)) removes a line after an added line"
      return 1
    fi
  done
  if [ "$k" -ne $((${#b[@]} - k)) ]; then
    echo "the change block at patch line $first removes $k and adds $((${#b[@]} - k)) lines"
    return 1
  fi
  for ((j = 0; j < k; j++)); do
    if ! shipped_pair "${b[j]}" "${b[k + j]}" "$((first + j))" "$((first + k + j))"; then
      echo "$SHIPPED_PAIR"
      return 1
    fi
    verdicts+=("$SHIPPED_PAIR")
  done
  printf '%s\n' "${verdicts[@]}"
}

# append_lines NAME TEXT: appends each line of TEXT to the indexed array NAME,
# dropping a blank line. The lines are split by IFS, never read from a
# here-string (see shipped_pair), so TEXT must hold nothing that globs: its one
# caller passes block verdicts, an agent name and blob ids each, and checks the
# count it gets back.
append_lines() {
  local -n into="$1"
  local IFS=$'\n'
  # shellcheck disable=SC2206
  into+=($2)
}

# shipped_agents_addition_only PATCH_FILE FILES_FILE -> 0 when the patch of
# $SHIPPED_TABLE only rewrites SHIPPED_AGENTS entries, each keeping its agent and
# every blob it listed (blob additions, or a reorder), and each for an agent whose
# src-tauri/src/fleet_agents/<agent> is in FILES_FILE; arm (b) then admits the
# table. It judges each line's shape, not the table the line sits in, so a
# RETIRED_AGENTS line is admitted the same way and named as an entry like any
# other. Pure: no network. It proves SCOPE, not content (the header says more on
# both). The admission lets arm (b) pass, so anything it cannot prove withholds
# it, the absent or empty patch and a judge that dies without a reason included.
# Prints exactly ONE line beginning `SHIPPED_AGENTS: `, naming patch line numbers
# and grammar-checked agent names and blob ids only, never patch text: a patch
# line could carry a `::` workflow command into the job log. The exception: a
# patch file that cannot be read, or a tool that fails reading the patch (tr,
# wc) or FILES_FILE (grep), is said on stderr, prints no such line and returns
# 3, which decide answers as UNKNOWN.
#
# The grammar: hunk headers; context lines (leading space); change blocks, each
# a maximal run of `-`/`+` lines after the first hunk header, judged by
# shipped_block. A blank line carries nothing and is skipped (`jq -r` writes an
# empty patch as one blank line); like any other line, it ends a change block.
# Anything else -- `\ No newline at end of file`, a `---`/`+++` file header, a
# line before the first hunk header -- is outside the grammar.
shipped_agents_addition_only() {
  local patch="${1:-}" files="${2:-}"
  if [ -z "$patch" ]; then
    echo "SHIPPED_AGENTS: not admitted: no patch for $SHIPPED_TABLE was read"
    return 1
  fi
  # Only `check` can name a patch file it did not write; a failed read is this
  # job's fault, not the PR's.
  if [ ! -r "$patch" ]; then
    err "UNKNOWN: the patch file of $SHIPPED_TABLE cannot be read"
    return 3
  fi
  # A NUL ends a bash string, so `mapfile` would keep each line only up to its
  # first NUL and every byte after it would go unjudged. tr and wc both read to
  # the end (neither stops early, so no SIGPIPE), and a failure of either is
  # this job's fault, not the PR's: UNKNOWN, never a verdict.
  local nuls
  nuls="$(tr -cd '\000' <"$patch" | wc -c)" || nuls=""
  if ! [[ "$nuls" =~ ^[[:space:]]*([0-9]+)[[:space:]]*$ ]]; then
    err "UNKNOWN: tr or wc failed counting the NUL bytes in the patch of $SHIPPED_TABLE"
    return 3
  fi
  if [ "${BASH_REMATCH[1]}" -gt 0 ]; then
    echo "SHIPPED_AGENTS: not admitted: the patch carries a NUL byte"
    return 1
  fi
  local -a lines=() block=() admitted=()
  local n i l out brc first=0 pair why="" hunks=0 joined="" judged=0 carried
  # mapfile reports no read error. It re-reads the file the checked read above
  # has just read whole, so it fails or stops short only if that file changes,
  # or the disk fails, in between; a redirect that fails reads as an empty
  # patch, which is refused.
  mapfile -t lines <"$patch"
  n="${#lines[@]}"
  # Index n is a virtual end line, so the last change block is judged too.
  for ((i = 0; i <= n; i++)); do
    l="${lines[i]:-}"
    if [ "$i" -lt "$n" ] && [ "$hunks" -gt 0 ] && [[ "$l" == [-+]* ]]; then
      if [ "${#block[@]}" -eq 0 ]; then first=$((i + 1)); fi
      block+=("$l")
      continue
    fi
    # Any other line, and the end, close the change block in progress.
    if [ "${#block[@]}" -gt 0 ]; then
      # A judge that refuses prints its reason and returns 1. One that fails any
      # other way (a signal, say) must still withhold, and what it printed
      # before it died (nothing, or verdicts) is not a reason: an empty reason
      # would read as no refusal at all.
      brc=0
      out="$(shipped_block "$first" "${block[@]}")" || brc=$?
      if [ "$brc" != 0 ]; then
        why="the change block at patch line $first could not be judged"
        if [ "$brc" = 1 ] && [ -n "$out" ]; then why="$out"; fi
        break
      fi
      append_lines admitted "$out"
      judged=$((judged + ${#block[@]} / 2))
      block=()
    fi
    [ "$i" -lt "$n" ] || break
    [ -n "$l" ] || continue
    if [ "$hunks" -gt 0 ] && [ "${l:0:1}" = " " ]; then continue; fi
    if [[ "$l" =~ $HUNK_HEADER_RE ]]; then
      hunks=$((hunks + 1))
      continue
    fi
    why="patch line $((i + 1)) is not a hunk header, context or change line"
    break
  done
  if [ -z "$why" ] && [ "$hunks" -eq 0 ]; then why="the patch is empty"; fi
  if [ -z "$why" ] && [ "${#admitted[@]}" -eq 0 ]; then why="the patch changes no line"; fi
  # One verdict per judged pair: a judge that printed fewer (or more) must not
  # change which agents are checked below.
  if [ -z "$why" ] && [ "${#admitted[@]}" -ne "$judged" ]; then why="the change blocks gave ${#admitted[@]} verdicts for $judged pairs"; fi
  if [ -z "$why" ]; then
    # grep exits 1 for no match; any other failure is UNKNOWN, never a verdict.
    for pair in "${admitted[@]}"; do
      carried=0
      grep -qxF "src-tauri/src/fleet_agents/${pair%% *}" "$files" || carried=$?
      if [ "$carried" -gt 1 ]; then err "UNKNOWN: grep failed (exit $carried) looking for src-tauri/src/fleet_agents/${pair%% *} in the changed-file list"; return 3; fi
      if [ "$carried" != 0 ]; then
        why="${pair%% *} is not among this PR's changed files"
        break
      fi
    done
  fi
  if [ -n "$why" ]; then
    echo "SHIPPED_AGENTS: not admitted: $why"
    return 1
  fi
  # Joined once, as in shipped_pair: appending pair by pair is quadratic.
  printf -v joined '%s; ' "${admitted[@]}"
  joined="${joined%; }"
  echo "SHIPPED_AGENTS: admitted as bundle scope: $joined"
}

summary() {
  if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then printf '%s\n' "$*" >>"$GITHUB_STEP_SUMMARY"; fi
}

verdict_pass() {
  echo "PASS: $1"
  summary "**bot-owned-paths: PASS** — $1"
  exit 0
}

audit() {
  echo "$1"
  echo "::warning title=bot-owned-paths audit::$(wf_escape "$1")"
  summary "$1"
}

# Who may remove a form-2 label without withdrawing the declaration (arm c):
# coord's App, and schemas-pair-follow.sh's own GITHUB_TOKEN delete.
STRIP_ACTOR_COORD="qontinui-merge-orchestrator[bot]"
STRIP_ACTOR_ACTIONS="github-actions[bot]"

# applier EVENTS-FILE LABEL -> every distinct actor of a `labeled` event for LABEL,
# in first-seen order and comma-joined, or UNKNOWN when the history names none.
# All of them, because a label re-added by automation (pair-follow's restore)
# would otherwise hide the person. Returns 1 when awk fails: its callers run it
# in a command substitution, where errexit is off, so a failure must be returned.
applier() {
  local events="$1" label="$2" a=""
  if [ -n "$events" ] && [ -f "$events" ]; then
    a="$(awk -F'\t' -v l="$label" '$1 == "labeled" && $2 == l && !seen[$3]++ { out = out (out == "" ? "" : ",") $3 } END { print out }' "$events")" || return 1
  fi
  printf '%s' "${a:-UNKNOWN}"
}

cmd_check() {
  if [ $# -lt 3 ] || [ $# -gt 5 ]; then err "usage: check <author> <labels-file> <files-file> [<events-file> [<patch-file>]]"; exit 2; fi
  decide "$1" "$2" "$3" "${4:-}" "${5:-}" ""
}

# decide AUTHOR LABELS_FILE FILES_FILE EVENTS_FILE PATCH_FILE UNPROVEN -> the
# verdict `check` documents, as its exit code. UNPROVEN is empty, or (from `pr`
# only) why the patch of $SHIPPED_TABLE cannot be proven complete: the table is
# then never judged, and a verdict that turns on it is UNKNOWN (exit 3).
decide() {
  local author="$1" labels_file="$2" files_file="$3" events_file="$4" patch_file="$5" unproven="$6"
  [ -f "$labels_file" ] || { err "no labels file: $labels_file"; exit 2; }
  [ -f "$files_file" ] || { err "no files file: $files_file"; exit 2; }
  if [ -n "$events_file" ] && [ ! -f "$events_file" ]; then err "no events file: $events_file"; exit 2; fi
  if [ -n "$patch_file" ] && [ ! -f "$patch_file" ]; then err "no patch file: $patch_file"; exit 2; fi

  # The SHIPPED_AGENTS table rides as bundle scope only when its patch proves it
  # (shipped_agents_addition_only); it then counts as neither owned nor other.
  # A grep exits 1 for no match; any other failure is UNKNOWN, never a verdict.
  local table_admitted=0 listed=0 judge=0
  grep -qxF "$SHIPPED_TABLE" "$files_file" || listed=$?
  if [ "$listed" -gt 1 ]; then err "UNKNOWN: grep failed (exit $listed) looking for $SHIPPED_TABLE in the changed-file list"; exit 3; fi
  if [ "$listed" = 0 ]; then
    if [ -n "$unproven" ]; then
      echo "SHIPPED_AGENTS: not admitted: $unproven"
    else
      shipped_agents_addition_only "$patch_file" "$files_file" || judge=$?
      # 3: a tool failed inside the judge (on the patch or the file list), as it
      # said on stderr.
      case "$judge" in 0) table_admitted=1 ;; 3) exit 3 ;; esac
    fi
  fi

  local owned=() others=() f
  while IFS= read -r f || [ -n "$f" ]; do
    [ -n "$f" ] || continue
    if [ "$table_admitted" = 1 ] && [ "$f" = "$SHIPPED_TABLE" ]; then continue; fi
    if is_bot_owned "$f"; then owned+=("$f"); fi
    if ! is_bot_only_scope "$f"; then others+=("$f"); fi
  done <"$files_file"

  echo "author: $author"
  echo "bot-owned paths touched: ${#owned[@]}"
  if [ "${#owned[@]}" -eq 0 ]; then
    verdict_pass "no bot-owned path touched"
  fi
  printf '  %s\n' "${owned[@]}"

  local b
  for b in "${BOT_AUTHORS[@]}"; do
    if [ "$author" = "$b" ]; then verdict_pass "arm (a): authored by $author"; fi
  done

  if [ "${#others[@]}" -eq 0 ]; then
    verdict_pass "arm (b): the diff touches only bot-owned paths, Cargo.lock and/or SHIPPED_AGENTS entries admitted as bundle scope"
  fi

  # Arm (c): a form-2 label now present first, else one the label history shows.
  # A labels file that cannot be read (only `check` can name one it did not
  # write) is this job's fault, not the PR's: UNKNOWN, never a verdict.
  local l state=""
  local form2=""
  while IFS= read -r l || [ -n "$l" ]; do
    if [[ "$l" =~ $SCHEMAS_FORM2_RE ]]; then form2="$l"; state="present"; break; fi
  done <"$labels_file" || { err "UNKNOWN: the labels file cannot be read"; exit 3; }
  if [ -z "$form2" ] && [ -n "$events_file" ]; then
    # The LAST event per form-2 label decides; accept one last unlabeled by automation.
    form2="$(awk -F'\t' -v re="$SCHEMAS_FORM2_RE" -v s1="$STRIP_ACTOR_COORD" -v s2="$STRIP_ACTOR_ACTIONS" '
      $2 ~ re { ev[$2] = $1; who[$2] = $3; if (!($2 in ord)) { ord[$2] = ++k; name[k] = $2 } }
      END { for (i = 1; i <= k; i++) { l = name[i]; if (ev[l] == "unlabeled" && (who[l] == s1 || who[l] == s2)) last = l } print last }
    ' "$events_file")" || { err "UNKNOWN: awk failed reading the label history"; exit 3; }
    [ -z "$form2" ] || state="since removed by automation"
  fi
  local who
  if [ -n "$form2" ]; then
    who="$(applier "$events_file" "$form2")" || { err "UNKNOWN: awk failed reading who applied $form2"; exit 3; }
    audit "AUDIT: arm (c) label $form2 ($state; applied by $who) admits bot-owned paths: ${owned[*]}"
    verdict_pass "arm (c): declared schemas-leads adaptation ($form2, $state)"
  fi

  local overridden=0
  grep -qxF "$OVERRIDE_LABEL" "$labels_file" || overridden=$?
  if [ "$overridden" -gt 1 ]; then err "UNKNOWN: grep failed (exit $overridden) reading the labels"; exit 3; fi
  if [ "$overridden" = 0 ]; then
    who="$(applier "$events_file" "$OVERRIDE_LABEL")" || { err "UNKNOWN: awk failed reading who applied $OVERRIDE_LABEL"; exit 3; }
    audit "AUDIT: label $OVERRIDE_LABEL (applied by $who) overrides bot-owned-paths for: ${owned[*]}"
    verdict_pass "arm (d): override label $OVERRIDE_LABEL"
  fi

  # Arm (b) turns on the table alone, and its patch was not judged.
  if [ -n "$unproven" ] && [ "${#others[@]}" -eq 1 ] && [ "${others[0]}" = "$SHIPPED_TABLE" ]; then
    err "UNKNOWN: arm (b) turns on $SHIPPED_TABLE, the one other file, and its patch was not judged (see the SHIPPED_AGENTS: line): re-run this job to read the PR again, and if it reads the same, the label $OVERRIDE_LABEL passes the PR (audited)"
    exit 3
  fi
  echo "FAIL: this PR edits a bot-owned path together with ${#others[@]} other file(s), and no arm holds:"
  printf '  other: %s\n' "${others[@]}"
  cat <<'EOF'
How to clear it — pick the one that is true:
  * You need a newer sibling: land the pin bump as its own PR (sibling-pins.conf +
    Cargo.lock only, or dispatch sibling-pin-bump.yml), drop the pin from this PR,
    and declare the order: coord:downstream-of=qontinui-runner#<pin PR>.
  * This is a schemas-leads adaptation: label it
    coord:downstream-of=qontinui-schemas#<N> (schemas-pair-follow.sh form 2).
  * You edited a bundled fleet command, skill or agent: change it in
    qontinui-claude-config and let the fleet-bundle-sync PR carry it here; drop
    the copy from this PR.
  * This is a fleet-bundle carry and src-tauri/src/fleet_agents.rs is its other
    file: arm (b) admits that file only when every line its patch changes
    rewrites a SHIPPED_AGENTS entry, keeping the entry's agent and every blob it
    listed (a blob addition, or a reorder), for an agent this PR carries. The
    SHIPPED_AGENTS: line above says why it was not admitted. Land any other edit
    to that file in its own PR.
  * Genuinely neither (e.g. a pin REMOVAL that must also drop its checkout step
    from ci.yml): add the label ci:bot-owned-path-override. It is audited.
EOF
  echo "::error title=bot-owned-paths::$(wf_escape "a bot-owned path (${owned[*]}) is edited alongside other work; see the job log for how to clear it")"
  summary "**bot-owned-paths: FAIL** — bot-owned: ${owned[*]}; other files: ${#others[@]}"
  exit 1
}

# table_entry PR -> the SHIPPED_AGENTS table's entry in cmd_pr's files walk of
# PR #PR ($tmp/files.jsonl), for arm (b)'s admission. Sets TABLE_PATCH to the
# patch file to judge ($tmp/patch), or empty, and TABLE_UNPROVEN to why the
# patch cannot be proven complete, or empty. Only a `modified` entry with a
# patch passes one on; any other table entry (renamed, added, removed, changed,
# or served without a `patch`) leaves the table an ordinary file, and a line
# says how it was served. (No such line: no entry has that name, so the table
# is listed only as a rename's or a copy's old name.) A patch that cannot be
# proven complete (its change lines disagree with the entry's own counts, or a
# count is not a non-negative integer served as a JSON number) is not passed on
# either: decide never judges it, and answers UNKNOWN where the verdict turns on
# it. cmd_pr calls it directly, never in a command substitution (where errexit
# is off): its reads exit 3 themselves, and the served line goes to the log.
table_entry() {
  local pr="$1" table served="" adds dels plus minus
  TABLE_PATCH="" TABLE_UNPROVEN=""
  table="$(jq -c 'select(.t != null) | .t' "$tmp/files.jsonl")" ||
    { err "UNKNOWN: could not parse PR #$pr changed files"; exit 3; }
  # A tool failing on the entry is this job's fault, not the PR's: UNKNOWN.
  local tool_failed="UNKNOWN: a tool failed reading PR #$pr's $SHIPPED_TABLE entry"
  if [ -n "$table" ]; then
    # "patch", or how the entry was served: a status prints only as [a-z]+.
    served="$(jq -r 'if .[0] == "modified" and (.[3] | type) == "string" then "patch"
      elif .[0] == "modified" then "as modified with no patch text (GitHub omits it for a mode-only change, among others)"
      elif (.[0] | type) == "string" and (.[0] | test("\\A[a-z]+\\z")) then "as " + .[0]
      else "with an unrecognised status" end' <<<"$table")" || { err "$tool_failed"; exit 3; }
    [ "$served" = patch ] || echo "$SHIPPED_TABLE: served $served, so no patch is passed on"
  fi
  if [ "$served" = patch ]; then
    # A count that is not a JSON number (the string "1", say) reads as empty.
    adds="$(jq -r '.[1] | select(type == "number")' <<<"$table")" || { err "$tool_failed"; exit 3; }
    dels="$(jq -r '.[2] | select(type == "number")' <<<"$table")" || { err "$tool_failed"; exit 3; }
    jq -r '.[3]' <<<"$table" >"$tmp/patch" || { err "$tool_failed"; exit 3; }
    # -a: GNU grep reads a NUL as binary data and may end a line there, so the
    # text after a NUL could count as a line of its own. Lines end at LF only
    # here; a NUL is the admission's to refuse. A count of 0 is grep's exit 1.
    plus="$(grep -ac '^+' "$tmp/patch")" || [ "$?" = 1 ] || { err "$tool_failed"; exit 3; }
    minus="$(grep -ac '^-' "$tmp/patch")" || [ "$?" = 1 ] || { err "$tool_failed"; exit 3; }
    # The API's counts are printed only once they are known to be non-negative
    # integers.
    if ! [[ "$adds" =~ ^[0-9]+$ && "$dels" =~ ^[0-9]+$ ]]; then
      TABLE_UNPROVEN="the files API's line counts for $SHIPPED_TABLE are not non-negative integers, so its patch was not judged"
    elif [ "$plus" != "$adds" ] || [ "$minus" != "$dels" ]; then
      TABLE_UNPROVEN="the patch carries $plus added and $minus removed lines but the files API declares $adds and $dels, so it was not judged"
    else
      TABLE_PATCH="$tmp/patch"
    fi
  fi
}

cmd_pr() {
  [ $# -eq 2 ] || { err "usage: pr <owner/repo> <number>"; exit 2; }
  local repo="$1" pr="$2"
  [[ "$pr" =~ ^[0-9]+$ ]] || { err "PR number must be numeric: $pr"; exit 2; }
  # tmp is global, not local: errexit unwinds this function's locals before the
  # EXIT trap runs, and a trap naming a local then fails under set -u (exit 1,
  # which reads as FAIL) and leaves the directory behind. The trap runs under
  # errexit too, so an rm that failed would replace the exit code: || true.
  tmp="$(mktemp -d)" || { err "UNKNOWN: could not create a temp dir"; exit 3; }
  trap 'rm -rf -- "$tmp" || true' EXIT

  local meta author declared
  meta="$(gh api "repos/$repo/pulls/$pr")" || { err "UNKNOWN: could not read PR #$pr"; exit 3; }
  author="$(jq -r '.user.login // empty' <<<"$meta")" || { err "UNKNOWN: could not parse PR #$pr"; exit 3; }
  declared="$(jq -r '.changed_files // empty' <<<"$meta")" || { err "UNKNOWN: could not parse PR #$pr"; exit 3; }
  if [ -z "$author" ] || ! [[ "$declared" =~ ^[0-9]+$ ]]; then
    err "UNKNOWN: PR #$pr read carried no author or changed_files"
    exit 3
  fi

  # Labels read live, not from the event payload: a re-run after a label change
  # must see the label set as it is now.
  gh api --paginate "repos/$repo/issues/$pr/labels?per_page=100" --jq '.[].name' >"$tmp/labels" ||
    { err "UNKNOWN: could not read PR #$pr labels"; exit 3; }

  gh api --paginate "repos/$repo/issues/$pr/events?per_page=100" \
    --jq '.[] | select(.event == "labeled" or .event == "unlabeled") | [.event, .label.name, (.actor.login // "UNKNOWN")] | @tsv' \
    >"$tmp/events" || { err "UNKNOWN: could not read PR #$pr label history"; exit 3; }

  # ONE walk of the file list, so the names, their count and the SHIPPED_AGENTS
  # table's patch come from the same read. `changed_files` comes from the earlier
  # PR read: a head that moves between the two is caught only when the count
  # changes, and a mismatch fails safe (exit 3). One JSON object per entry:
  # n = [filename, previous_filename]; t = [status, additions, deletions, patch]
  # for src-tauri/src/fleet_agents.rs, else null.
  gh api --paginate "repos/$repo/pulls/$pr/files?per_page=100" \
    --jq '.[] | {n: [.filename, (.previous_filename // "")], t: (if .filename == "'"$SHIPPED_TABLE"'" then [.status, .additions, .deletions, .patch] else null end)} | @json' >"$tmp/files.jsonl" ||
    { err "UNKNOWN: could not read PR #$pr changed files"; exit 3; }
  # GET /pulls/{n}/files silently truncates at 3000 entries (see ci-integrity.yml).
  # KNOWN LIMIT: a PR over 3000 files is therefore always UNKNOWN, and no arm,
  # not even the override, can clear it. Split the PR.
  local seen
  # grep -c exits 1 for a count of 0; any other failure is UNKNOWN, never a count.
  seen="$(grep -c . "$tmp/files.jsonl")" || [ "$?" = 1 ] || { err "UNKNOWN: grep failed counting PR #$pr's changed files"; exit 3; }
  if [ "$seen" != "$declared" ]; then
    err "UNKNOWN: PR #$pr declares $declared changed files but the files API listed $seen (truncated, or the head moved)"
    exit 3
  fi
  # Nor is a list that names one file twice. GitHub pages this list by page
  # number and documents no snapshot across pages, so a head that moves between
  # two page reads could repeat an entry and drop another while the count agrees.
  local repeated
  repeated="$(jq -s '[.[].n[0]] | length - (unique | length)' "$tmp/files.jsonl")" ||
    { err "UNKNOWN: could not parse PR #$pr changed files"; exit 3; }
  if [ "$repeated" != 0 ]; then
    err "UNKNOWN: the files API listed one of PR #$pr's changed files more than once, so the list is not one read of the PR (the head moved?)"
    exit 3
  fi
  # The decision reads one path per line, so a name carrying LF would be split
  # into fake entries (and could satisfy arm (b)). A CR splits nothing here, but
  # the FAIL listing prints names raw and the job log may end a line at a CR,
  # so a CR could start a `::` workflow command there (wf_escape escapes it in
  # the two commands this script prints). Refuse both as UNKNOWN.
  # Names only: the patch carries LFs by construction. A CR in one of its change
  # lines fails the SHIPPED_AGENTS entry grammar; one in a context line or in a
  # hunk header's section text is unchanged text, which no verdict reads.
  # -s: one verdict over every entry (-e alone reads only the LAST output). -e
  # exits 1 for a false verdict; any other exit (a name that is not a string,
  # say) is jq's own failure, and is reported as one.
  local crlf=0
  jq -s -e 'all(.[] | .n[]; test("[\r\n]") | not)' "$tmp/files.jsonl" >/dev/null || crlf=$?
  case "$crlf" in
    0) ;;
    1) err "UNKNOWN: PR #$pr has a changed file whose name contains CR or LF"; exit 3 ;;
    *) err "UNKNOWN: could not parse PR #$pr changed files"; exit 3 ;;
  esac
  # Both names of a rename: moving a bot-owned file away is an edit to it. Each
  # path once: a copy's or a rename's old name can be another entry's name.
  jq -r '.n[] | select(. != "")' "$tmp/files.jsonl" | awk '!seen[$0]++' >"$tmp/files" ||
    { err "UNKNOWN: could not parse PR #$pr changed files"; exit 3; }

  table_entry "$pr"

  decide "$author" "$tmp/labels" "$tmp/files" "$tmp/events" "$TABLE_PATCH" "$TABLE_UNPROVEN"
}

case "${1:-}" in
  check) shift; cmd_check "$@" ;;
  pr) shift; cmd_pr "$@" ;;
  *) err "usage: $0 check <author> <labels-file> <files-file> [<events-file> [<patch-file>]] | pr <owner/repo> <number>"; exit 2 ;;
esac
