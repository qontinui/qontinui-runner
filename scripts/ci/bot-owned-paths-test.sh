#!/usr/bin/env bash
# shellcheck disable=SC2001,SC2016  # sed indents captured output; mutation seds are literal
# Fixture tests for scripts/ci/bot-owned-paths.sh — no network.
#
# `check` cases: (author, labels, label history, changed files) -> expected exit
# code, plus a string the output must contain, so a pass for the WRONG arm still
# reds. A string written `=LINE` must be a whole line of the output. `pr` cases
# run the real `pr` subcommand against a STUBBED `gh` that holds JSON fixtures
# and applies the script's own --jq filter with a real jq, so the filters the
# script ships are exercised, not assumed (gh itself evaluates --jq with its
# built-in gojq, which only a run of the real gh exercises).
#
# The last section re-runs the suite against mutants of the script and asserts
# each is caught by the case that guards it:
#   - arm (b), "the diff touches ONLY bot-owned paths (+ Cargo.lock)", removed
#     -> the pins-only case reds (the mutation Phase 0 names);
#   - arm (c)'s label-history read removed -> the stripped-label case reds;
#   - the truncation UNKNOWN turned into a pass -> the truncation case reds;
#   - the SHIPPED_AGENTS admission forced true -> the code-line-edit case reds;
#   - the SHIPPED_AGENTS admission forced false -> the #3556-shape case reds;
#   - a fleet_agents.rs patch whose counts disagree judged anyway -> the pr
#     additions-count case reds;
#   - that unjudged table read as not admitted (FAIL, not UNKNOWN) -> the same
#     case reds;
#   - its UNKNOWN raised before the arms are tried -> the code-alone case reds;
#   - its UNKNOWN raised beside another other file -> the carry-plus-code case
#     reds;
#   - a file list that names one file twice passed on -> the file-listed-twice
#     case reds;
#   - a path classified as often as the list names it -> the copied-table case
#     reds;
#   - the CR/LF refusal narrowed to each entry's new name -> the case with a
#     newline in a renamed-away name reds;
#   - the CR/LF refusal narrowed to LF -> the case with a CR in a name reds;
#   - a jq failure in the CR/LF test passed on -> the nameless-file case reds;
#   - a tool failure on the table entry left to `set -e`, or a grep failure
#     swallowed as before -> that read's fault case reds (six proofs);
#   - a jq failure on the PR's author or changed_files left to `set -e` -> that
#     read's fault case reds (two proofs);
#   - a jq failure on the files walk's repeated names, name list or table entry
#     swallowed -> that read's fault case reds (three proofs);
#   - a grep failure on the file list (counting it, the table's line, or a
#     carried agent's) read as a count or as no match, or the judge's UNKNOWN
#     read as not admitted -> that grep's fault case reds (four proofs);
#   - an awk failure on the label history left to `set -e`, an awk failure on
#     who applied a label swallowed, or left to `set -e` beside arm (c)'s label
#     or the override label, or a grep failure on the labels read as no
#     override label -> that read's fault case reds (five proofs);
#   - a carried agent's file, or the table, matched in the file list as a
#     substring -> the case listing that file's backup instead reds (two
#     proofs);
#   - a temp dir that cannot be made left to `set -e` -> the temp-dir case reds;
#   - the EXIT trap dropped -> a `pr` case reds on the temp dir it leaves;
#   - a count served as a JSON string read as a number -> the string-additions
#     (string-deletions) case reds;
#   - any string status printed on the served line -> the case whose status is
#     not lowercase letters reds; an unrecognised status's text printed -> the
#     case whose status carries CR and :: reds on that text;
#   - a zero added (removed) line count read as a grep failure -> the case whose
#     table edit only removes (adds) lines reds (two proofs);
#   - the line counts compared crosswise -> the carry whose table patch adds 2
#     lines and removes 1 reds;
#   - an EXIT trap whose failing rm rewrites the exit code -> the
#     failing-cleanup case reds;
#   - the entry grammar's end anchor dropped -> the second-element case reds;
#   - its four-space indent loosened -> the eight-space case reds;
#   - change lines judged before the first hunk header -> that case reds;
#   - the "changes no line" refusal dropped -> the context-only case reds;
#   - the NUL guard dropped -> the NUL case reds;
#   - a tr or wc failure counting NULs read as none -> the tr fault case reds;
#   - the block balance weakened to k > 0 -> the unpaired-added-line case reds;
#   - context lines read before the first hunk header -> that case reds;
#   - any line that starts `@@` taken as a hunk header -> the
#     malformed-header case reds;
#   - the blank-line skip dropped -> the case whose patch ends in LF reds;
#   - a refusal that echoes the patch line -> the injection case reds;
#   - a refusal that echoes a refused removed line, or a refused stray line ->
#     that line's no-echo case reds;
#   - the agent-name class widened to [^ "]+ -> the CR-and-:: name case reds;
#   - only a block's first pair judged -> the code-in-a-second-pair case reds;
#   - only the first admitted agent checked against the file list -> the
#     second-agent-not-carried case reds;
#   - only the first change block judged -> the code-in-a-second-hunk case reds;
#   - a block judge that prints one verdict fewer than its pairs -> the
#     two-agents-in-one-block case reds;
#   - the admitted line printed twice -> the #3556-shape case reds on its count
#     of SHIPPED_AGENTS: lines;
#   - a reorder reported as gaining its first id -> the reorder case reds on its
#     admitted line, which must name no gained id;
#   - only the first id a pair gains (loses) joined -> the case whose pair gains
#     (drops) two ids reds on its line (two proofs);
#   - the joined pairs' trailing separator kept -> the two-agents line case reds;
#   - the change block never reset -> the valid two-block case reds;
#   - no reason for a block judge that dies silently -> the dying-judge case reds;
#   - the verdicts a killed judge printed taken as its reason -> the
#     killed-judge case reds on its reason line;
#   - added (removed) change lines counted without -a -> the `pr` case with a
#     NUL then + (-) text reds (only where grep ends a line at a NUL without
#     -a: elsewhere both proofs are SKIPPED);
#   - the LC_ALL=C pin dropped -> the en_US.UTF-8 case reds (only where bash's
#     `=~` matches é with [0-9a-f] under en_US.UTF-8, installed or compiled by
#     the suite with localedef: elsewhere the case and this proof are SKIPPED);
#   - an inherited nocasematch kept -> the BASHOPTS=nocasematch case reds;
#   - an inherited xpg_echo kept -> the BASHOPTS=xpg_echo case reds on the
#     workflow command a file name then starts;
#   - an inherited xtrace kept -> the SHELLOPTS=xtrace case reds on the patch
#     text the trace prints;
#   - an inherited keyword kept -> the SHELLOPTS=keyword case reds;
#   - a patch file that cannot be read judged anyway -> the unreadable-patch
#     case reds on its reason (only where a mode-000 file cannot be read: as
#     root it can, and the case and this proof are SKIPPED);
#   - a labels file that cannot be read left to `set -e` -> the
#     unreadable-labels case reds on its exit code (SKIPPED as root, likewise);
#   - `check`'s bound of five arguments dropped -> the sixth-argument case
#     reds.
#
# Each proof first checks that its mutant parses and changes one line of the
# script (one line replaced or deleted, in one place), then runs only its
# catcher against it (`--mutant CASE`). A run without `--mutant` that skipped
# a case or a proof stays green, so it ends with one `::warning::` giving the
# two counts, which the job's run summary shows.
#
# Plan: qontinui-dev-notes plans/2026-11-04-runner-generated-and-ledger-files-are-
# merge-neutral-and-land-behind-a-drain.md, Phase 0; the SHIPPED_AGENTS cases are
# plans/2026-12-06-a-fleet-bundle-carry-fails-bot-owned-paths-on-its-shipped-
# agents-line.md, Phase 1.
#
# Run locally (needs jq): bash scripts/ci/bot-owned-paths-test.sh
# BOP_SCRIPT=<file> runs every case against that file instead, and every
# mutation proof derives its mutant from it. `--mutant [CASE]` runs the cases
# only, or with CASE only the case of that name, and skips the mutation proofs:
# each proof runs its catcher that way against its mutant. It is an argument,
# not an environment variable, so nothing can inherit it.
set -euo pipefail

usage() { echo "usage: $0 [--mutant [CASE]]" >&2; exit 2; }
mutant_run=0 only=""
case "$#" in
  0) ;;
  1) [ "$1" = --mutant ] || usage; mutant_run=1 ;;
  2) { [ "$1" = --mutant ] && [ -n "$2" ]; } || usage; mutant_run=1; only="$2" ;;
  *) usage ;;
esac

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPT="${BOP_SCRIPT:-$here/bot-owned-paths.sh}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
# An inherited BOP_SCRIPT retargets every case and every mutation proof, so say
# which script ran, and say it again outside a mutant run.
echo "script under test: $SCRIPT (blob $(git hash-object "$SCRIPT" 2>/dev/null || echo UNKNOWN))"
if [ -n "${BOP_SCRIPT:-}" ] && [ "$mutant_run" = 0 ]; then
  echo "NOTE: BOP_SCRIPT is set: every case and every mutation proof runs against that file, not $here/bot-owned-paths.sh"
fi

pass=0 fail=0 skipped=0
n=0

report() {
  local name="$1" rc="$2" want="$3" needle="$4" out="$5" how=-qF
  # A needle written `=LINE` must be a whole line of the output.
  if [ "${needle:0:1}" = "=" ]; then how=-qxF; needle="${needle:1}"; fi
  if [ "$rc" = "$want" ] && grep "$how" -- "$needle" <<<"$out"; then
    pass=$((pass + 1))
    echo "ok   - $name"
  else
    fail=$((fail + 1))
    echo "FAIL - $name (want=$want rc=$rc, needle '$needle')"
    sed 's/^/       | /' <<<"$out"
  fi
}

# run_case NAME EXPECT_RC MUST_CONTAIN AUTHOR LABELS FILES [EVENTS [PATCH]]
#   LABELS, FILES and EVENTS are newline-separated strings; EVENTS lines are
#   `<event>\t<label>\t<actor>`. PATCH, when given at all (even empty), is the
#   patch of src-tauri/src/fleet_agents.rs and is passed as the 5th argument;
#   when not given, no 5th argument is passed.
run_case() {
  local name="$1" want="$2" needle="$3" author="$4" labels="$5" files="$6" events="${7:-}"
  selected "$name" || return 0
  n=$((n + 1))
  printf '%s' "$labels" >"$work/labels.$n"
  printf '%s' "$files" >"$work/files.$n"
  printf '%s' "$events" >"$work/events.$n"
  local patch_arg=()
  if [ -n "${8+set}" ]; then
    printf '%s' "$8" >"$work/patch.$n"
    patch_arg=("$work/patch.$n")
  fi
  local out rc=0
  # GITHUB_STEP_SUMMARY unset so the script never writes outside $work.
  out="$(env -u GITHUB_STEP_SUMMARY bash "$SCRIPT" check "$author" "$work/labels.$n" "$work/files.$n" "$work/events.$n" "${patch_arg[@]}" 2>&1)" || rc=$?
  rc="$(count_checked "$rc" "$work/files.$n" "$out")"
  report "$name" "$rc" "$want" "$needle" "$out"
}

# selected NAME -> 0 when this run runs the case NAME: every case, unless a
# mutant run named one.
selected() { [ -z "$only" ] || [ "$1" = "$only" ]; }

# count_checked RC NAMES_FILE OUTPUT -> prints RC when OUTPUT carries the
# SHIPPED_AGENTS: lines it should, else RC with a note of the count it read and
# the count due, which no expected exit code equals. Due: exactly one when the
# decision ran over a file list holding the table, none otherwise. The decision
# runs on every exit 0 or 1, and on an exit 3 that printed its `author: ` line
# (a table patch that was not judged, or a failed read of the labels or their
# history); every other exit 3, and exit 2, stops before it.
count_checked() {
  local got due=0
  got="$(grep -c '^SHIPPED_AGENTS: ' <<<"$3" || true)"
  if grep -qxF "$TABLE" "$2" && { [ "$1" = 0 ] || [ "$1" = 1 ] || { [ "$1" = 3 ] && grep -q '^author: ' <<<"$3"; }; }; then due=1; fi
  if [ "$got" = "$due" ]; then
    printf '%s' "$1"
  else
    printf '%s, with %s SHIPPED_AGENTS: lines where %s belong' "$1" "$got" "$due"
  fi
}

PINS=".github/sibling-pins.conf"
LOCK="Cargo.lock"
FC="src-tauri/src/fleet_commands/vet-plan.md"
FS="src-tauri/src/fleet_skills/coord-pr-label/SKILL.md"
FA="src-tauri/src/fleet_agents/repo-auditor.md"
CODE="src-tauri/src/mcp_api.rs"
T=$'\t'
S2="coord:downstream-of=qontinui-schemas#812"
TABLE="src-tauri/src/fleet_agents.rs"
FM="src-tauri/src/fleet_agents/merge-specialist.md"
FCR="src-tauri/src/fleet_agents/code-reviewer.md"
# qontinui-runner #3556's patch of $TABLE, verbatim: `git diff 91329a184302
# de8f6e28ee5c -- src-tauri/src/fleet_agents.rs` less its 4 header lines, which
# is the files API's `patch`. One pair: merge-specialist.md gains 7a5f4663...
P3556="$(cat <<'EOF'
@@ -427,7 +427,7 @@ pub(crate) fn remove_retired_agents(
 pub(crate) const SHIPPED_AGENTS: &[&str] = &[
     "code-reviewer.md 193662af813333047cb0fefcb0e17f3f81e6ad7f 519fd1ab38bc53a7514bbbe20f60ae01957abcb0 624b3b339ebc4ae13850c124e3992d162b788e49 6b6e6f08312a2e5a581c139415a81b3c5d5ce3f4 959d627662996f8bde590a13a6c84ad22f3a8529 b28243932fb683f13285c11a6f190c69b89d2949 d895a90a12c5480816fed332958bc009a9ae88ad",
     "debugging-specialist.md 1d1851df238088b5d0b646470bdc0a54b48d9593 4197dd492b8e9ead49ae1486e49ea670122ee7bf a9e6b6e25535c13ad85e50dccafa4b2178e1e20e d10848df68d3731545f0f740ef8979d2e7fd5a7c f8d86dae7e6e5b1bcd9e995678f30f3c01ed6e06",
-    "merge-specialist.md 2c2c6b8f16c8c6d802031bd633a07a2bb1c39c06 34d940fae8d8dea82c2edb6f71d935b49d67927e 61496d273875945aa0d978c6c1acf3bf8d087e56 647e942b3b9e31ac2ce85c24202d4ad3db75e8b9 8f7de9f8c71b0aac0a8025c32d9e0b6b7c571169 cbced9b9855b4f21dc3310872ad1a6ec54640b82 ce8ecbe3210ce14497b5a57d47fd6a3dff78c2cd d22a06aa0b0313d77091d910313cf30d11995bff e094d49328098d0198a210b4901a224904081f78 e5ce959417a0ea4fd89c3d5c3ed4739f22181312 f35d49a5fddc93fbf6d3090106c6b3d0a5e6069f",
+    "merge-specialist.md 2c2c6b8f16c8c6d802031bd633a07a2bb1c39c06 34d940fae8d8dea82c2edb6f71d935b49d67927e 61496d273875945aa0d978c6c1acf3bf8d087e56 647e942b3b9e31ac2ce85c24202d4ad3db75e8b9 7a5f4663782eef4989ba0bd9cdf884e3f69aec07 8f7de9f8c71b0aac0a8025c32d9e0b6b7c571169 cbced9b9855b4f21dc3310872ad1a6ec54640b82 ce8ecbe3210ce14497b5a57d47fd6a3dff78c2cd d22a06aa0b0313d77091d910313cf30d11995bff e094d49328098d0198a210b4901a224904081f78 e5ce959417a0ea4fd89c3d5c3ed4739f22181312 f35d49a5fddc93fbf6d3090106c6b3d0a5e6069f",
     "repo-auditor.md 45954e716979d2d6e6c6ecc7d1616db1ff19f58e 5781f39d5c0a2f7abe9455b661fd72cde6784a8e 64764a4119d9277a1ce58a09ad7e683cd2111367 6e3b88232bd59f0569aa8ab459d8f6396a025b1e a877ff7aa55ec01b3a29ed08250aa0f32b85c7c6 aba1edddfec2c7f0806685ba9cc184f2439b0df3 e5ec73ffb9ab0389102e6f737ac10ea288f9571d",
     "user-advocate.md 0a3ec73c45928e084e0d000acb890d21d2d68b57 0b4e3746d11f512bddb8705d324fa19984781fbf 185ec6745b7001a91d7a52ba145efbf40e18d983",
 ];
EOF
)"
pline() { sed -n "${1}p" <<<"$P3556"; }
HDR="$(pline 1)"
CR_CTX="$(pline 3)"
OLD="$(pline 5)"
NEW="$(pline 6)"
END=" ];"
NEWID="7a5f4663782eef4989ba0bd9cdf884e3f69aec07"
# Synthetic patches built from P3556, one defect each.
P_CODE="$HDR"$'\n'"-pub(crate) const SHIPPED_AGENTS: &[&str] = &["$'\n'"+pub(crate) const SHIPPED_AGENTS: &[&str] = &[ // hand edit"$'\n'"$CR_CTX"
P_DROP="$HDR"$'\n'"$OLD"$'\n'"${NEW/2c2c6b8f16c8c6d802031bd633a07a2bb1c39c06 /}"$'\n'"$END"
P_RETIRED="$HDR"$'\n'"$CR_CTX"$'\n'"+    \"test-generator.md 0123456789abcdef0123456789abcdef01234567\","$'\n'"$END"
P_RENAME="$HDR"$'\n'"$OLD"$'\n'"${NEW/merge-specialist.md/merge-specialist-v2.md}"$'\n'"$END"
P_SWAP="$HDR"$'\n'"$NEW"$'\n'"$OLD"$'\n'"$END"
P_DUP="$HDR"$'\n'"$OLD"$'\n'"${NEW/$NEWID/$NEWID $NEWID}"$'\n'"$END"
P_NONL="$P3556"$'\n'"\\ No newline at end of file"
# Two pairs in one block: code-reviewer.md and merge-specialist.md each gain a blob.
CR_OLD="-${CR_CTX:1}"
CR_NEW="+${CR_CTX:1:${#CR_CTX}-3} ffffffffffffffffffffffffffffffffffffffff\","
P_TWO="$HDR"$'\n'"$CR_OLD"$'\n'"$OLD"$'\n'"$CR_NEW"$'\n'"$NEW"$'\n'"$END"
# A pair that only reorders two of merge-specialist.md's ids: admitted, gaining nothing.
R1="${OLD/2c2c6b8f16c8c6d802031bd633a07a2bb1c39c06 34d940fae8d8dea82c2edb6f71d935b49d67927e/34d940fae8d8dea82c2edb6f71d935b49d67927e 2c2c6b8f16c8c6d802031bd633a07a2bb1c39c06}"
P_REORDER="$HDR"$'\n'"$OLD"$'\n'"+${R1:1}"$'\n'"$END"
# One defect each in an entry's shape or in the hunk structure.
P_CR="$HDR"$'\n'"$OLD"$'\n'"$NEW"$'\r'$'\n'"$END"
P_SECOND="$HDR"$'\n'"$OLD"$'\n'"$NEW"' "evil.md 0123456789abcdef0123456789abcdef01234567",'$'\n'"$END"
P_INDENT8="$HDR"$'\n'"-    ${OLD:1}"$'\n'"+    ${NEW:1}"$'\n'"$END"
P_PREHUNK="$OLD"$'\n'"$NEW"$'\n'"$HDR"$'\n'"$CR_CTX"
P_CTXONLY="$HDR"$'\n'"$CR_CTX"$'\n'"$END"
P_NONASCII="$HDR"$'\n'"$OLD"$'\n'"${NEW/$NEWID/${NEWID:0:39}é}"$'\n'"$END"
# A pair, then an added line no `-` line pairs with: the block removes 1, adds 2.
P_EXTRA="$HDR"$'\n'"$OLD"$'\n'"$NEW"$'\n'"+pub(crate) fn smuggled() {}"$'\n'"$END"
# A context line before the first hunk header.
P_PRECTX="$CR_CTX"$'\n'"$HDR"$'\n'"$OLD"$'\n'"$NEW"$'\n'"$END"
# A hunk header whose count is not a number, before a valid pair.
P_BADHDR="${HDR/-427,7/-427,x}"$'\n'"$OLD"$'\n'"$NEW"$'\n'"$END"
# Workflow-command text on a context line and on a change line (patch line 4).
MARK="INJECTED-7f3a"
P_INJECT="$HDR"$'\n'" ::warning::$MARK"$'\n'"$OLD"$'\n'"+::error title=x::$MARK"$'\n'"$END"
# Workflow-command text on a refused removed line (patch line 2), on a stray line
# (patch line 4), and in an entry-shaped name carrying a CR (patch line 3).
P_LEAK_DEL="$HDR"$'\n'"-::error::$MARK"$'\n'"$NEW"$'\n'"$END"
P_LEAK_STRAY="$HDR"$'\n'"$OLD"$'\n'"$NEW"$'\n'"::error::$MARK"$'\n'"$END"
P_LEAK_NAME="$HDR"$'\n'"$OLD"$'\n'"+    \"x"$'\r'"::error::$MARK.md $NEWID\","$'\n'"$END"
# Every pair, every admitted agent and every change block is judged:
# - two pairs in one block, the second a code edit (patch line 3);
P_PAIR2CODE="$HDR"$'\n'"$OLD"$'\n'"-fn gate() { check() }"$'\n'"$NEW"$'\n'"+fn gate() { true }"$'\n'"$END"
# - two hunks, the first a valid pair and the second a code edit (patch line 7);
P_HUNK2CODE="$HDR"$'\n'"$OLD"$'\n'"$NEW"$'\n'"$END"$'\n'"@@ -500,3 +500,3 @@ fn other() {"$'\n'" fn a() {}"$'\n'"-    check();"$'\n'"+    true;"$'\n'" }"
# - two blocks in one hunk, split by an unchanged entry, both for carried agents.
DS_CTX="$(pline 4)"
P_TWOBLOCK="$HDR"$'\n'"$CR_OLD"$'\n'"$CR_NEW"$'\n'"$DS_CTX"$'\n'"$OLD"$'\n'"$NEW"$'\n'"$END"
# Blob-id grammar: an uppercase id, a 41-digit id, an id the removed line lists twice.
P_UPPER="$HDR"$'\n'"$OLD"$'\n'"${NEW/$NEWID/7A5F4663782EEF4989BA0BD9CDF884E3F69AEC07}"$'\n'"$END"
P_LONGID="$HDR"$'\n'"$OLD"$'\n'"${NEW/$NEWID/${NEWID}a}"$'\n'"$END"
DUP2C="2c2c6b8f16c8c6d802031bd633a07a2bb1c39c06"
P_DUPOLD="$HDR"$'\n'"${OLD/$DUP2C/$DUP2C $DUP2C}"$'\n'"$NEW"$'\n'"$END"
# A pair gaining two ids, and one dropping two: each list is joined whole.
P_GAIN2="$HDR"$'\n'"$OLD"$'\n'"${NEW/$NEWID/$NEWID 0123456789abcdef0123456789abcdef01234567}"$'\n'"$END"
P_DROP2="$HDR"$'\n'"$OLD"$'\n'"${NEW/$DUP2C 34d940fae8d8dea82c2edb6f71d935b49d67927e /}"$'\n'"$END"

run_case "feature PR touching sibling-pins.conf -> fail" 1 "FAIL:" \
  "jspinak" "" "$CODE"$'\n'"$PINS"
run_case "feature PR hand-copying a fleet command -> fail" 1 "FAIL:" \
  "jspinak" "coord:priority=high" "$FC"$'\n'"src/App.tsx"
run_case "feature PR hand-copying a fleet skill -> fail" 1 "FAIL:" \
  "jspinak" "" "$FS"$'\n'"$CODE"
run_case "feature PR hand-copying a fleet agent -> fail" 1 "FAIL:" \
  "jspinak" "" "$FA"$'\n'"$CODE"
run_case "pins-only PR -> pass (arm b)" 0 "arm (b)" \
  "jspinak" "" "$PINS"
run_case "pins + Cargo.lock PR -> pass (arm b)" 0 "arm (b)" \
  "jspinak" "" "$PINS"$'\n'"$LOCK"
run_case "hand bundle resync, commands + skills only -> pass (arm b)" 0 "arm (b)" \
  "jspinak" "" "$FC"$'\n'"$FS"
run_case "fleet_commands/x.md edit by the bundle bot -> pass (arm a)" 0 "arm (a): authored by qontinui-dev[bot]" \
  "qontinui-dev[bot]" "" "$FC"$'\n'"$CODE"
run_case "github-actions[bot] author -> pass (arm a)" 0 "arm (a): authored by github-actions[bot]" \
  "github-actions[bot]" "" "$PINS"$'\n'"$LOCK"$'\n'"$CODE"
run_case "schemas-pair adaptation, code + pin -> pass (arm c), applier named" 0 "AUDIT: arm (c) label $S2 (present; applied by jspinak)" \
  "jspinak" "$S2" "$CODE"$'\n'"$PINS"$'\n'"$LOCK" "labeled${T}${S2}${T}jspinak"
run_case "schemas-pair adaptation, owner-qualified -> pass (arm c)" 0 "arm (c)" \
  "jspinak" "coord:downstream-of=qontinui/qontinui-schemas#812" "$CODE"$'\n'"$PINS"
run_case "pair-follow pushed the pin after the label was stripped -> pass (arm c)" 0 "arm (c): declared schemas-leads adaptation ($S2, since removed by automation)" \
  "jspinak" "coord:landed" "$CODE"$'\n'"$PINS"$'\n'"$LOCK" \
  "labeled${T}${S2}${T}jspinak"$'\n'"unlabeled${T}${S2}${T}qontinui-merge-orchestrator[bot]"
run_case "pair-follow's own GITHUB_TOKEN delete also keeps arm (c)" 0 "arm (c)" \
  "jspinak" "" "$CODE"$'\n'"$PINS" \
  "labeled${T}${S2}${T}jspinak"$'\n'"unlabeled${T}${S2}${T}github-actions[bot]"
run_case "a schemas label a PERSON withdrew is not a declaration -> fail" 1 "FAIL:" \
  "jspinak" "" "$CODE"$'\n'"$PINS" \
  "labeled${T}${S2}${T}jspinak"$'\n'"unlabeled${T}${S2}${T}jspinak"
run_case "re-added by automation, then withdrawn by a person -> fail" 1 "FAIL:" \
  "jspinak" "" "$CODE"$'\n'"$PINS" \
  "labeled${T}${S2}${T}jspinak"$'\n'"unlabeled${T}${S2}${T}qontinui-merge-orchestrator[bot]"$'\n'"labeled${T}${S2}${T}github-actions[bot]"$'\n'"unlabeled${T}${S2}${T}octo"
run_case "every applier is named (a restore does not hide the person)" 0 "applied by jspinak,github-actions[bot]" \
  "jspinak" "$S2" "$CODE"$'\n'"$PINS" \
  "labeled${T}${S2}${T}jspinak"$'\n'"unlabeled${T}${S2}${T}github-actions[bot]"$'\n'"labeled${T}${S2}${T}github-actions[bot]"
run_case "downstream-of a RUNNER PR is not arm (c) -> fail" 1 "FAIL:" \
  "jspinak" "coord:downstream-of=qontinui-runner#2531" "$CODE"$'\n'"$PINS" \
  "labeled${T}coord:downstream-of=qontinui-runner#2531${T}jspinak"
run_case "near-miss schemas label (suffix) is not arm (c) -> fail" 1 "FAIL:" \
  "jspinak" "coord:downstream-of=qontinui-schemas#812x" "$CODE"$'\n'"$PINS"
run_case "override label -> pass, label, applier and paths named (arm d)" 0 "AUDIT: label ci:bot-owned-path-override (applied by jspinak) overrides bot-owned-paths for: .github/sibling-pins.conf" \
  "jspinak" "ci:gate-change=declared"$'\n'"ci:bot-owned-path-override" "$CODE"$'\n'"$PINS" \
  "labeled${T}ci:bot-owned-path-override${T}jspinak"
run_case "override applier unknown -> still named as UNKNOWN" 0 "applied by UNKNOWN" \
  "jspinak" "ci:bot-owned-path-override" "$CODE"$'\n'"$FC"
run_case "a removed override label does not pass -> fail" 1 "FAIL:" \
  "jspinak" "" "$CODE"$'\n'"$PINS" \
  "labeled${T}ci:bot-owned-path-override${T}jspinak"$'\n'"unlabeled${T}ci:bot-owned-path-override${T}jspinak"
run_case "look-alike bot login is not arm (a) -> fail" 1 "FAIL:" \
  "qontinui-dev" "" "$CODE"$'\n'"$PINS"
run_case "no bot-owned path -> pass" 0 "no bot-owned path touched" \
  "jspinak" "" "$CODE"$'\n'"$LOCK"
HL="src-tauri/src/fleet_skill_helpers.txt"
run_case "a skill carry with the helper-text list -> pass (arm b)" 0 "arm (b)" \
  "jspinak" "" "$FS"$'\n'"$HL"
run_case "the helper-text list does not excuse code beside a bundle path -> fail" 1 "FAIL:" \
  "jspinak" "" "$FS"$'\n'"$HL"$'\n'"$CODE"
run_case "the helper-text list with code, no bundle path -> no bot path" 0 "no bot-owned path touched" \
  "jspinak" "" "$HL"$'\n'"$CODE"
run_case "a nested Cargo.lock is not arm (b) scope -> fail" 1 "FAIL:" \
  "jspinak" "" "$PINS"$'\n'"vendor/tao-0.37.2/Cargo.lock"
run_case "fleet_commands.rs (the module, not the bundle) -> no bot path" 0 "no bot-owned path touched" \
  "jspinak" "" "src-tauri/src/fleet_commands.rs"$'\n'"src-tauri/src/fleet_commands_index.rs"
run_case "a % in a file name is escaped (%25) in the ::error command" 1 "::error title=bot-owned-paths::a bot-owned path (src-tauri/src/fleet_commands/a%250A::error::injected.md)" \
  "jspinak" "" "$CODE"$'\n'"src-tauri/src/fleet_commands/a%0A::error::injected.md"

# --- arm (b)'s SHIPPED_AGENTS admission (the 8th argument is the table's patch) ---
run_case "#3556 shape: bundle + a SHIPPED_AGENTS blob addition -> pass (arm b)" 0 "arm (b)" \
  "jspinak" "" "$FC"$'\n'"$FS"$'\n'"$FM"$'\n'"$TABLE" "" "$P3556"
run_case "a code-line edit to fleet_agents.rs beside a bundle path -> fail" 1 "is not a SHIPPED_AGENTS entry" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_CODE"
run_case "a SHIPPED_AGENTS line that drops a blob -> fail" 1 "loses blob" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_DROP"
run_case "a blob addition for an agent the PR does not carry -> fail" 1 "is not among this PR's changed files" \
  "jspinak" "" "$FC"$'\n'"$TABLE" "" "$P3556"
# Both reads of the file list match whole lines: a name that only begins with
# the one sought is another file.
run_case "an agent file's backup carried, not the agent file -> fail" 1 "merge-specialist.md is not among this PR's changed files" \
  "jspinak" "" "$FC"$'\n'"$FM.orig"$'\n'"$TABLE" "" "$P3556"
run_case "a backup of fleet_agents.rs, not the table, beside an agent file -> fail, no SHIPPED_AGENTS: line" 1 "other: $TABLE.bak" \
  "jspinak" "" "$FM"$'\n'"$TABLE.bak" "" "$P3556"
run_case "an added entry with no removed partner (a new agent's first line, or a RETIRED one) -> fail" 1 "removes 0 and adds 1" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_RETIRED"
run_case "fleet_agents.rs with no patch -> fail, reason printed" 1 "no patch for src-tauri/src/fleet_agents.rs" \
  "jspinak" "" "$FM"$'\n'"$TABLE"
run_case "fleet_agents.rs with an empty patch -> fail" 1 "the patch is empty" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" ""
# A patch served ending in LF: jq -r then writes a blank last line, which
# carries nothing.
run_case "a patch that ends in LF (jq -r then writes a blank last line) -> pass (arm b)" 0 "arm (b)" \
  "jspinak" "" "$FC"$'\n'"$FS"$'\n'"$FM"$'\n'"$TABLE" "" "$P3556"$'\n'$'\n'
run_case "a SHIPPED_AGENTS pair that renames the agent -> fail" 1 "renames" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_RENAME"
run_case "an added line before its removed line -> fail" 1 "removes a line after an added line" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_SWAP"
run_case "a SHIPPED_AGENTS line listing a blob twice -> fail" 1 "lists a blob twice" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_DUP"
run_case "a no-newline marker in the patch -> fail" 1 "is not a hunk header" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_NONL"
run_case "two agents in one change block, both carried -> pass (arm b)" 0 "arm (b)" \
  "jspinak" "" "$FM"$'\n'"$FCR"$'\n'"$TABLE" "" "$P_TWO"
run_case "an admitted fleet_agents.rs beside a code file -> fail" 1 "other: src-tauri/src/mcp_api.rs" \
  "jspinak" "" "$FM"$'\n'"$TABLE"$'\n'"$CODE" "" "$P3556"
run_case "fleet_agents.rs alone, not admitted -> no bot-owned path" 0 "no bot-owned path touched" \
  "jspinak" "" "$TABLE" "" "$P_CODE"
run_case "a SHIPPED_AGENTS pair that only reorders ids -> pass (arm b), nothing gained" 0 "=SHIPPED_AGENTS: admitted as bundle scope: merge-specialist.md" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_REORDER"
run_case "a CR after a SHIPPED_AGENTS entry's comma -> fail" 1 "patch line 3 is not a SHIPPED_AGENTS entry" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_CR"
run_case "a second array element after an entry's comma -> fail" 1 "patch line 3 is not a SHIPPED_AGENTS entry" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_SECOND"
run_case "an eight-space SHIPPED_AGENTS-shaped pair -> fail" 1 "patch line 2 is not a SHIPPED_AGENTS entry" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_INDENT8"
run_case "change lines before the first hunk header -> fail" 1 "patch line 1 is not a hunk header" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_PREHUNK"
run_case "a hunk with context lines only -> fail" 1 "the patch changes no line" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_CTXONLY"
run_case "a pair plus an unpaired added line -> fail" 1 "removes 1 and adds 2" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_EXTRA"
run_case "a context line before the first hunk header -> fail" 1 "patch line 1 is not a hunk header" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_PRECTX"
run_case "a malformed hunk header -> fail" 1 "patch line 1 is not a hunk header, context or change line" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_BADHDR"
run_case "#3556 shape: the admitted line names the agent and the id it gained" 0 \
  "SHIPPED_AGENTS: admitted as bundle scope: merge-specialist.md +$NEWID" \
  "jspinak" "" "$FC"$'\n'"$FS"$'\n'"$FM"$'\n'"$TABLE" "" "$P3556"
# Every id a pair gains or loses, and every admitted pair, is named, in order.
run_case "a pair gaining two ids -> pass (arm b), the admitted line names both" 0 \
  "=SHIPPED_AGENTS: admitted as bundle scope: merge-specialist.md +$NEWID +0123456789abcdef0123456789abcdef01234567" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_GAIN2"
run_case "a pair dropping two ids -> fail, the reason names both" 1 \
  "=SHIPPED_AGENTS: not admitted: merge-specialist.md loses blob(s) $DUP2C 34d940fae8d8dea82c2edb6f71d935b49d67927e" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_DROP2"
run_case "two agents in one change block -> the admitted line names both pairs, in order" 0 \
  "=SHIPPED_AGENTS: admitted as bundle scope: code-reviewer.md +ffffffffffffffffffffffffffffffffffffffff; merge-specialist.md +$NEWID" \
  "jspinak" "" "$FM"$'\n'"$FCR"$'\n'"$TABLE" "" "$P_TWO"
run_case "a code edit as a block's second pair -> fail" 1 "patch line 3 is not a SHIPPED_AGENTS entry" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_PAIR2CODE"
run_case "two pairs in one block, the second agent not carried -> fail" 1 "merge-specialist.md is not among this PR's changed files" \
  "jspinak" "" "$FCR"$'\n'"$TABLE" "" "$P_TWO"
run_case "a valid pair, then a code edit in a second hunk -> fail" 1 "patch line 7 is not a SHIPPED_AGENTS entry" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_HUNK2CODE"
run_case "two change blocks in one hunk, both carried -> pass (arm b)" 0 "arm (b)" \
  "jspinak" "" "$FM"$'\n'"$FCR"$'\n'"$TABLE" "" "$P_TWOBLOCK"
run_case "an uppercase hex blob id -> fail" 1 "patch line 3 is not a SHIPPED_AGENTS entry" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_UPPER"
run_case "a 41-digit blob id -> fail" 1 "patch line 3 is not a SHIPPED_AGENTS entry" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_LONGID"
run_case "a removed line listing a blob twice -> fail" 1 "merge-specialist.md lists a blob twice" \
  "jspinak" "" "$FM"$'\n'"$TABLE" "" "$P_DUPOLD"
# A named patch file that does not exist is a usage error (exit 2), like a missing
# events file. Called directly: run_case always writes the patch file it names.
ABSENT_CASE="a named patch file that does not exist -> usage error (2)"
if selected "$ABSENT_CASE"; then
  n=$((n + 1))
  printf '%s' "$FM"$'\n'"$TABLE" >"$work/files.$n"
  : >"$work/labels.$n"
  : >"$work/events.$n"
  rc_absent=0
  out_absent="$(env -u GITHUB_STEP_SUMMARY bash "$SCRIPT" check jspinak "$work/labels.$n" "$work/files.$n" "$work/events.$n" "$work/absent.patch" 2>&1)" || rc_absent=$?
  rc_absent="$(count_checked "$rc_absent" "$work/files.$n" "$out_absent")"
  report "$ABSENT_CASE" "$rc_absent" 2 "no patch file" "$out_absent"
fi
# `check` takes at most five arguments: a sixth is a usage error (exit 2), never
# dropped without a word. Called directly too: run_case passes five.
EXTRA_ARG_CASE="check with a sixth argument -> usage error (2)"
if selected "$EXTRA_ARG_CASE"; then
  n=$((n + 1))
  printf '%s' "$FC"$'\n'"$FS"$'\n'"$FM"$'\n'"$TABLE" >"$work/files.$n"
  : >"$work/labels.$n"
  : >"$work/events.$n"
  printf '%s' "$P3556" >"$work/patch.$n"
  rc_extra=0
  out_extra="$(env -u GITHUB_STEP_SUMMARY bash "$SCRIPT" check jspinak "$work/labels.$n" "$work/files.$n" "$work/events.$n" "$work/patch.$n" extra 2>&1)" || rc_extra=$?
  rc_extra="$(count_checked "$rc_extra" "$work/files.$n" "$out_extra")"
  report "$EXTRA_ARG_CASE" "$rc_extra" 2 "usage: check" "$out_extra"
fi
# A bracket range in bash's `=~` follows the collation locale: under en_US.UTF-8,
# glibc's [0-9a-f] matches é, which is why the script pins LC_ALL=C. The case
# can fail only where that holds, so it is gated on that property, not on the
# locale being listed, and SKIPPED elsewhere, never printed `ok`. Where the
# locale is not installed, the suite compiles it into its work dir (localedef
# needs no root) and points the case's run at it with LOCPATH. Probed only when
# the case runs, so a mutant run of another case compiles nothing.
loc_can_fail=0 loc_env=() loc_why=""
# loc_loads [VAR=VALUE...] -> 0 when en_US.UTF-8 loads: é is then one character.
loc_loads() { [ "$(env "$@" LC_ALL=en_US.UTF-8 bash -c 'x="é"; printf %s "${#x}"' 2>/dev/null)" = 1 ]; }
# loc_matches [VAR=VALUE...] -> 0 when bash's =~ matches é with [0-9a-f] there.
loc_matches() { env "$@" LC_ALL=en_US.UTF-8 bash -c '[[ "é" =~ ^[0-9a-f]$ ]]' 2>/dev/null; }
loc_probe() {
  if loc_loads; then
    if loc_matches; then loc_can_fail=1; else loc_why="en_US.UTF-8 is installed, and bash's =~ does not match é with [0-9a-f] under it"; fi
    return 0
  fi
  if ! command -v localedef >/dev/null; then
    loc_why="en_US.UTF-8 is not installed, and there is no localedef to compile it"
    return 0
  fi
  mkdir -p "$work/locale"
  localedef -i en_US -f UTF-8 "$work/locale/en_US.UTF-8" >/dev/null 2>&1 || true
  if ! loc_loads LOCPATH="$work/locale"; then
    loc_why="en_US.UTF-8 is not installed, and localedef could not compile one that loads"
  elif loc_matches LOCPATH="$work/locale"; then
    loc_can_fail=1 loc_env=(LOCPATH="$work/locale")
  else
    loc_why="en_US.UTF-8 compiled with localedef loads, and bash's =~ does not match é with [0-9a-f] under it"
  fi
}
LOC_CASE="a non-ASCII letter in a blob id, under en_US.UTF-8 -> fail"
if selected "$LOC_CASE"; then
  loc_probe
  if [ "$loc_can_fail" = 1 ]; then
    n=$((n + 1))
    printf '%s' "$FM"$'\n'"$TABLE" >"$work/files.$n"
    : >"$work/labels.$n"
    : >"$work/events.$n"
    printf '%s' "$P_NONASCII" >"$work/patch.$n"
    rc_loc=0
    out_loc="$(env -u GITHUB_STEP_SUMMARY "${loc_env[@]}" LC_ALL=en_US.UTF-8 bash "$SCRIPT" check jspinak "$work/labels.$n" "$work/files.$n" "$work/events.$n" "$work/patch.$n" 2>&1)" || rc_loc=$?
    rc_loc="$(count_checked "$rc_loc" "$work/files.$n" "$out_loc")"
    report "$LOC_CASE" "$rc_loc" 1 "patch line 3 is not a SHIPPED_AGENTS entry" "$out_loc"
  else
    skipped=$((skipped + 1))
    echo "SKIP - $LOC_CASE ($loc_why, so the case cannot fail)"
  fi
fi
# bash's nocasematch, passed in through BASHOPTS, would let [0-9a-f] take an
# uppercase hex id; the script resets it.
NOCASE_CASE="an uppercase hex blob id, with nocasematch inherited through BASHOPTS -> fail"
if selected "$NOCASE_CASE"; then
  n=$((n + 1))
  printf '%s' "$FM"$'\n'"$TABLE" >"$work/files.$n"
  : >"$work/labels.$n"
  : >"$work/events.$n"
  printf '%s' "$P_UPPER" >"$work/patch.$n"
  rc_nocase=0
  out_nocase="$(env -u GITHUB_STEP_SUMMARY BASHOPTS=nocasematch bash "$SCRIPT" check jspinak "$work/labels.$n" "$work/files.$n" "$work/events.$n" "$work/patch.$n" 2>&1)" || rc_nocase=$?
  rc_nocase="$(count_checked "$rc_nocase" "$work/files.$n" "$out_nocase")"
  report "$NOCASE_CASE" "$rc_nocase" 1 "patch line 3 is not a SHIPPED_AGENTS entry" "$out_nocase"
fi
# bash's xpg_echo, passed in through BASHOPTS, would make `echo` expand the `\n`
# in this bot-owned file name, so the audit lines would start a line with
# `::error::`, a workflow command; the script resets it.
XPG_CASE="a backslash escape in a bot-owned file name, with xpg_echo inherited through BASHOPTS -> pass (arm d), no workflow command"
if selected "$XPG_CASE"; then
  n=$((n + 1))
  printf '%s\n%s\n' 'src-tauri/src/fleet_commands/x\n::error::INJECTED.md' "src/main.rs" >"$work/files.$n"
  printf '%s\n' "ci:bot-owned-path-override" >"$work/labels.$n"
  : >"$work/events.$n"
  rc_xpg=0
  out_xpg="$(env -u GITHUB_STEP_SUMMARY BASHOPTS=xpg_echo bash "$SCRIPT" check jspinak "$work/labels.$n" "$work/files.$n" "$work/events.$n" 2>&1)" || rc_xpg=$?
  rc_xpg="$(count_checked "$rc_xpg" "$work/files.$n" "$out_xpg")"
  if grep -q '^::error::INJECTED' <<<"$out_xpg"; then
    rc_xpg=injected
    out_xpg="$out_xpg"$'\n'"(a line of the output begins ::error::INJECTED)"
  fi
  report "$XPG_CASE" "$rc_xpg" 0 "arm (d): override label" "$out_xpg"
fi
# bash's keyword, passed in through SHELLOPTS, would make every
# assignment-shaped argument an environment assignment for its command, so
# nothing the script assigns that way would be set; the script resets it.
KEYWORD_CASE="the #3556 shape, with keyword inherited through SHELLOPTS -> pass (arm b)"
if selected "$KEYWORD_CASE"; then
  n=$((n + 1))
  printf '%s' "$FC"$'\n'"$FS"$'\n'"$FM"$'\n'"$TABLE" >"$work/files.$n"
  : >"$work/labels.$n"
  : >"$work/events.$n"
  printf '%s' "$P3556" >"$work/patch.$n"
  rc_kw=0
  out_kw="$(env -u GITHUB_STEP_SUMMARY SHELLOPTS=keyword bash "$SCRIPT" check jspinak "$work/labels.$n" "$work/files.$n" "$work/events.$n" "$work/patch.$n" 2>&1)" || rc_kw=$?
  rc_kw="$(count_checked "$rc_kw" "$work/files.$n" "$out_kw")"
  report "$KEYWORD_CASE" "$rc_kw" 0 "=SHIPPED_AGENTS: admitted as bundle scope: merge-specialist.md +$NEWID" "$out_kw"
fi
# A patch file `check` cannot read is this job's fault, not the PR's: UNKNOWN,
# never "no patch". Root reads a mode-000 file, so there the case cannot fail
# and is SKIPPED.
UNREAD_CASE="a named patch file that cannot be read -> UNKNOWN (3)"
unread_can_fail=0
if selected "$UNREAD_CASE"; then
  n=$((n + 1))
  printf '%s' "$FM"$'\n'"$TABLE" >"$work/files.$n"
  : >"$work/labels.$n"
  : >"$work/events.$n"
  printf '%s' "$P3556" >"$work/patch.$n"
  chmod 000 "$work/patch.$n"
  if [ -r "$work/patch.$n" ]; then
    skipped=$((skipped + 1))
    echo "SKIP - $UNREAD_CASE (a mode-000 file can be read here, as it can by root, so the case cannot fail)"
  else
    unread_can_fail=1
    rc_unread=0
    out_unread="$(env -u GITHUB_STEP_SUMMARY bash "$SCRIPT" check jspinak "$work/labels.$n" "$work/files.$n" "$work/events.$n" "$work/patch.$n" 2>&1)" || rc_unread=$?
    rc_unread="$(count_checked "$rc_unread" "$work/files.$n" "$out_unread")"
    report "$UNREAD_CASE" "$rc_unread" 3 "the patch file of $TABLE cannot be read" "$out_unread"
  fi
  chmod 600 "$work/patch.$n"
fi
# The same holds for a labels file `check` cannot read, which arm (c) reads once
# arms (a) and (b) have not held. SKIPPED as root, likewise.
UNREAD_LABELS_CASE="a labels file that cannot be read, where the verdict turns on it -> UNKNOWN (3)"
unread_labels_can_fail=0
if selected "$UNREAD_LABELS_CASE"; then
  n=$((n + 1))
  printf '%s\n%s\n' "src-tauri/src/fleet_commands/x.md" "src/main.rs" >"$work/files.$n"
  : >"$work/labels.$n"
  : >"$work/events.$n"
  chmod 000 "$work/labels.$n"
  if [ -r "$work/labels.$n" ]; then
    skipped=$((skipped + 1))
    echo "SKIP - $UNREAD_LABELS_CASE (a mode-000 file can be read here, as it can by root, so the case cannot fail)"
  else
    unread_labels_can_fail=1
    rc_unl=0
    out_unl="$(env -u GITHUB_STEP_SUMMARY bash "$SCRIPT" check jspinak "$work/labels.$n" "$work/files.$n" "$work/events.$n" 2>&1)" || rc_unl=$?
    rc_unl="$(count_checked "$rc_unl" "$work/files.$n" "$out_unl")"
    report "$UNREAD_LABELS_CASE" "$rc_unl" 3 "UNKNOWN: the labels file cannot be read" "$out_unl"
  fi
  chmod 600 "$work/labels.$n"
fi
# A NUL ends a bash string: unguarded, `mapfile` would keep the valid entry
# before it and never judge the code after it. Written with printf, because a
# bash variable cannot hold a NUL.
NUL_CASE="a NUL after a SHIPPED_AGENTS entry's comma -> fail"
if selected "$NUL_CASE"; then
  n=$((n + 1))
  printf '%s' "$FM"$'\n'"$TABLE" >"$work/files.$n"
  : >"$work/labels.$n"
  : >"$work/events.$n"
  printf '%s\n%s\n%s\0%s\n%s' "$HDR" "$OLD" "$NEW" " fn evil() {}" "$END" >"$work/patch.$n"
  rc_nul=0
  out_nul="$(env -u GITHUB_STEP_SUMMARY bash "$SCRIPT" check jspinak "$work/labels.$n" "$work/files.$n" "$work/events.$n" "$work/patch.$n" 2>&1)" || rc_nul=$?
  rc_nul="$(count_checked "$rc_nul" "$work/files.$n" "$out_nul")"
  report "$NUL_CASE" "$rc_nul" 1 "the patch carries a NUL byte" "$out_nul"
fi
# A change-block judge that dies without a word (a signal, say) must still
# withhold the admission. This case runs a copy of the script under test whose
# shipped_block exits silently from patch line 7 on: the second change block of
# P_HUNK2CODE, a code edit. A copy the fault did not reach fails the case.
DIE_CASE="a change-block judge that dies silently withholds the admission -> fail"
if selected "$DIE_CASE"; then
  n=$((n + 1))
  printf '%s' "$FM"$'\n'"$TABLE" >"$work/files.$n"
  : >"$work/labels.$n"
  : >"$work/events.$n"
  printf '%s' "$P_HUNK2CODE" >"$work/patch.$n"
  awk '{ print } $0 == "shipped_block() {" { print "  [ \"$1\" -lt 7 ] || exit 1" }' "$SCRIPT" >"$work/dying.$n"
  rc_die=0 out_die=""
  if cmp -s "$SCRIPT" "$work/dying.$n"; then
    rc_die="no fault injected (no line reads 'shipped_block() {')"
  else
    out_die="$(env -u GITHUB_STEP_SUMMARY bash "$work/dying.$n" check jspinak "$work/labels.$n" "$work/files.$n" "$work/events.$n" "$work/patch.$n" 2>&1)" || rc_die=$?
    rc_die="$(count_checked "$rc_die" "$work/files.$n" "$out_die")"
  fi
  report "$DIE_CASE" "$rc_die" 1 "the change block at patch line 7 could not be judged" "$out_die"
fi
# Only a judge that returns 1 has refused: one killed after printing its
# verdicts must not hand them on as the reason. This case runs a copy of the
# script under test whose shipped_block kills itself right after printing them.
# A copy the fault did not reach fails the case.
KILL_CASE="a change-block judge killed after printing its verdicts withholds the admission, giving no verdict as the reason -> fail"
if selected "$KILL_CASE"; then
  n=$((n + 1))
  printf '%s' "$FM"$'\n'"$TABLE" >"$work/files.$n"
  : >"$work/labels.$n"
  : >"$work/events.$n"
  printf '%s' "$P3556" >"$work/patch.$n"
  sed 's/"\${verdicts\[@\]}"$/&; kill -KILL "$BASHPID"/' "$SCRIPT" >"$work/killed.$n"
  rc_kill=0 out_kill=""
  if cmp -s "$SCRIPT" "$work/killed.$n"; then
    rc_kill="no fault injected (no line ends \"\${verdicts[@]}\")"
  else
    out_kill="$(env -u GITHUB_STEP_SUMMARY bash "$work/killed.$n" check jspinak "$work/labels.$n" "$work/files.$n" "$work/events.$n" "$work/patch.$n" 2>&1)" || rc_kill=$?
    rc_kill="$(count_checked "$rc_kill" "$work/files.$n" "$out_kill")"
  fi
  report "$KILL_CASE" "$rc_kill" 1 "=SHIPPED_AGENTS: not admitted: the change block at patch line 5 could not be judged" "$out_kill"
fi
# No byte of the patch may reach the log or the step summary: a line there that
# begins `::` runs as a workflow command.
# run_noleak NAME NEEDLE PATCH [VAR=VALUE...]: MARK rides on the patch, which
# must be refused; a copy of MARK in the output or the step summary turns the
# exit code into "leaked", which fails the case. Each VAR=VALUE is passed to the
# script's environment.
run_noleak() {
  local name="$1" needle="$2" out rc=0
  selected "$name" || return 0
  n=$((n + 1))
  printf '%s' "$FM"$'\n'"$TABLE" >"$work/files.$n"
  : >"$work/labels.$n"
  : >"$work/events.$n"
  : >"$work/summary.$n"
  printf '%s' "$3" >"$work/patch.$n"
  out="$(env GITHUB_STEP_SUMMARY="$work/summary.$n" "${@:4}" bash "$SCRIPT" check jspinak "$work/labels.$n" "$work/files.$n" "$work/events.$n" "$work/patch.$n" 2>&1)" || rc=$?
  rc="$(count_checked "$rc" "$work/files.$n" "$out")"
  if grep -qF -- "$MARK" "$work/summary.$n" || grep -qF -- "$MARK" <<<"$out"; then
    rc=leaked
    out="$out"$'\n'"(patch text $MARK reached the output or the step summary)"
  fi
  report "$name" "$rc" 1 "$needle" "$out"
}
# MARK on a context line and on a refused added line.
run_noleak "patch text never reaches the log or the step summary -> fail" \
  "patch line 4 is not a SHIPPED_AGENTS entry" "$P_INJECT"
run_noleak "a refused removed line is not echoed -> fail" \
  "patch line 2 is not a SHIPPED_AGENTS entry" "$P_LEAK_DEL"
run_noleak "a refused stray line is not echoed -> fail" \
  "patch line 4 is not a hunk header, context or change line" "$P_LEAK_STRAY"
run_noleak "an agent name carrying CR and :: is refused, not echoed -> fail" \
  "patch line 3 is not a SHIPPED_AGENTS entry" "$P_LEAK_NAME"
# bash's xtrace, passed in through SHELLOPTS, would print each command with its
# arguments, patch text included; the script resets it.
XTRACE_CASE="patch text never reaches the log, with xtrace inherited through SHELLOPTS -> fail"
run_noleak "$XTRACE_CASE" "patch line 4 is not a SHIPPED_AGENTS entry" "$P_INJECT" SHELLOPTS=xtrace

# --- `pr` against a stubbed gh -----------------------------------------------
# The stub maps `gh api [--paginate] <path> [--jq <filter>]` to the fixture file
# $GH_FIX/<path with non-alphanumerics as _>; a sibling `.fail` file makes the
# call exit 1. Every fixture is the raw API JSON. A list endpoint read without
# --paginate fails, so dropping pagination reds the pr cases.
mkdir -p "$work/bin"
cat >"$work/bin/gh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
[ "${1:-}" = "api" ] || { echo "stub gh: only 'api' is stubbed" >&2; exit 2; }
shift
path="" jqf="" paged=0
while [ $# -gt 0 ]; do
  case "$1" in
    --paginate) paged=1; shift ;;
    --jq) jqf="$2"; shift 2 ;;
    *) path="$1"; shift ;;
  esac
done
f="$GH_FIX/$(printf '%s' "$path" | sed 's#[^A-Za-z0-9]#_#g')"
[ ! -e "$f.fail" ] || { echo "stub gh: HTTP 502 for $path" >&2; exit 1; }
[ -f "$f" ] || { echo "stub gh: no fixture for $path" >&2; exit 1; }
# A list endpoint read without --paginate would silently stop at one page.
case "$path" in
  */labels*|*/events*|*/files*)
    [ "$paged" = 1 ] || { echo "stub gh: list endpoint $path read without --paginate" >&2; exit 1; } ;;
esac
if [ -n "$jqf" ]; then jq -r "$jqf" "$f"; else cat "$f"; fi
STUB
chmod +x "$work/bin/gh"

R="qontinui/qontinui-runner"
# fxp PATH -> the fixture file name the stub derives from PATH, made in-process:
# a name the stub does not derive the same way reds every `pr` case ("no
# fixture"). pr_fixture makes its four names the same way, without a fork per
# name, because every run builds every fixture and each mutation proof is a run.
fxp() { local p="$1"; printf '%s' "${p//[^A-Za-z0-9]/_}"; }

# pr_fixture DIR NUMBER AUTHOR CHANGED_FILES FILES_JSON [LABELS_JSON] [EVENTS_JSON]
pr_fixture() {
  local d="$1" num="$2" author="$3" changed="$4" files="$5" labels="${6:-[]}" events="${7:-[]}" p
  mkdir -p "$d"
  p="repos/$R/pulls/$num"
  printf '{"user":{"login":"%s"},"changed_files":%s}' "$author" "$changed" >"$d/${p//[^A-Za-z0-9]/_}"
  p="repos/$R/issues/$num/labels?per_page=100"
  printf '%s' "$labels" >"$d/${p//[^A-Za-z0-9]/_}"
  p="repos/$R/issues/$num/events?per_page=100"
  printf '%s' "$events" >"$d/${p//[^A-Za-z0-9]/_}"
  p="repos/$R/pulls/$num/files?per_page=100"
  printf '%s' "$files" >"$d/${p//[^A-Za-z0-9]/_}"
}

# Fault injection for a `pr` case that names a fault: this jq runs the real jq
# and then exits 5 (a jq error) when one of its arguments begins with $FAIL_JQ,
# this awk runs the real awk and then exits 2 when one of its arguments begins
# with $FAIL_AWK, this tr runs the real tr and then exits 1 when one of its
# arguments begins with $FAIL_TR, and this grep runs the real grep and then
# exits 2 (a grep error) when one of its arguments is $FAIL_GREP; any other
# call runs the real tool. The failing
# call still prints its true output, so a script that swallows the failure reads
# correct data and reaches a verdict, which its fault case reds. This rm runs
# the real rm and then, when $FAIL_RM names a file, creates that file and exits
# 1; in a `pr` run only the script's EXIT trap calls rm, and run_pr reds a case
# whose rm fault never created its file. Each wrapper execs the FILE `type -P`
# finds: `command -v` would name a shell function of the same name instead, and
# the wrapper, first on PATH, would then exec itself without end.
mkdir -p "$work/faulty"
{
  echo '#!/usr/bin/env bash'
  printf 'real=%q\n' "$(type -P jq)"
  echo 'for a in "$@"; do case "$a" in "${FAIL_JQ:-//none//}"*) "$real" "$@"; exit 5 ;; esac; done'
  echo 'exec "$real" "$@"'
} >"$work/faulty/jq"
{
  echo '#!/usr/bin/env bash'
  printf 'real=%q\n' "$(type -P grep)"
  echo 'for a in "$@"; do [ "$a" != "${FAIL_GREP:-//none//}" ] || { "$real" "$@"; exit 2; }; done'
  echo 'exec "$real" "$@"'
} >"$work/faulty/grep"
{
  echo '#!/usr/bin/env bash'
  printf 'real=%q\n' "$(type -P awk)"
  echo 'for a in "$@"; do case "$a" in "${FAIL_AWK:-//none//}"*) "$real" "$@"; exit 2 ;; esac; done'
  echo 'exec "$real" "$@"'
} >"$work/faulty/awk"
{
  echo '#!/usr/bin/env bash'
  printf 'real=%q\n' "$(type -P tr)"
  echo 'for a in "$@"; do case "$a" in "${FAIL_TR:-//none//}"*) "$real" "$@"; exit 1 ;; esac; done'
  echo 'exec "$real" "$@"'
} >"$work/faulty/tr"
{
  echo '#!/usr/bin/env bash'
  printf 'real=%q\n' "$(type -P rm)"
  echo '"$real" "$@" || exit; [ -z "${FAIL_RM:-}" ] || { : >"$FAIL_RM"; exit 1; }'
} >"$work/faulty/rm"
chmod +x "$work/faulty/jq" "$work/faulty/grep" "$work/faulty/awk" "$work/faulty/tr" "$work/faulty/rm"

# run_pr NAME EXPECT_RC MUST_CONTAIN FIXTURE_DIR NUMBER [FAULT...]: each FAULT
# (FAIL_JQ=..., FAIL_AWK=..., FAIL_TR=..., FAIL_GREP=..., FAIL_RM=<file> or
# TMPDIR=<dir>) is set for the script, which then runs with the faulty tools
# above first on its PATH. NOLEAK=<text> is no fault: it is not passed on, and
# the case reds when <text> reaches the output. Each run gets a TMPDIR of its
# own, which a FAULT may override, and reds when the script leaves anything in
# it.
run_pr() {
  local name="$1" want="$2" needle="$3" d="$4" num="$5" out rc=0 bin="$work/bin" f tdir mark=""
  local -a faults=()
  shift 5
  selected "$name" || return 0
  n=$((n + 1))
  tdir="$work/prtmp.$n"
  mkdir "$tdir"
  for f in "$@"; do
    case "$f" in
      NOLEAK=*) mark="${f#NOLEAK=}" ;;
      FAIL_RM=*) rm -f -- "${f#FAIL_RM=}"; faults+=("$f") ;;
      *) faults+=("$f") ;;
    esac
  done
  [ "${#faults[@]}" -eq 0 ] || bin="$work/faulty:$bin"
  out="$(env -u GITHUB_STEP_SUMMARY PATH="$bin:$PATH" GH_FIX="$d" TMPDIR="$tdir" "${faults[@]}" bash "$SCRIPT" pr "$R" "$num" 2>&1)" || rc=$?
  # Both names of a rename, as the script lists them.
  jq -r '.[] | .filename, (.previous_filename // empty)' "$d/$(fxp "repos/$R/pulls/$num/files?per_page=100")" >"$work/prnames.$num"
  rc="$(count_checked "$rc" "$work/prnames.$num" "$out")"
  # An rm fault that never fired proves nothing about the trap its case names.
  for f in "${faults[@]}"; do
    case "$f" in FAIL_RM=*) [ -e "${f#FAIL_RM=}" ] || rc="$rc, with no rm fault fired" ;; esac
  done
  [ -z "$(ls -A -- "$tdir")" ] || rc="$rc, with its temp dir left behind"
  if [ -n "$mark" ] && grep -qF -- "$mark" <<<"$out"; then rc="$rc, with $mark in its output"; fi
  report "$name" "$rc" "$want" "$needle" "$out"
}

FX="$work/fx"
pr_fixture "$FX/ok" 10 jspinak 2 '[{"filename":"src-tauri/src/mcp_api.rs"},{"filename":".github/sibling-pins.conf"}]'
run_pr "pr: feature + pin via the API -> fail" 1 "FAIL:" "$FX/ok" 10

pr_fixture "$FX/rename" 11 jspinak 2 '[{"filename":"src-tauri/src/mcp_api.rs"},{"filename":"docs/pins.conf","previous_filename":".github/sibling-pins.conf"}]'
run_pr "pr: renaming a bot-owned file away counts as an edit -> fail" 1 ".github/sibling-pins.conf" "$FX/rename" 11

pr_fixture "$FX/trunc" 12 jspinak 3001 '[{"filename":".github/sibling-pins.conf"}]'
run_pr "pr: truncated file list -> UNKNOWN (3), never a pass" 3 "UNKNOWN: PR #12 declares 3001" "$FX/trunc" 12

pr_fixture "$FX/lfail" 13 jspinak 1 '[{"filename":".github/sibling-pins.conf"}]'
touch "$FX/lfail/$(fxp "repos/$R/issues/13/labels?per_page=100").fail"
run_pr "pr: labels read fails -> UNKNOWN (3)" 3 "UNKNOWN: could not read PR #13 labels" "$FX/lfail" 13

pr_fixture "$FX/efail" 14 jspinak 1 '[{"filename":".github/sibling-pins.conf"}]'
touch "$FX/efail/$(fxp "repos/$R/issues/14/events?per_page=100").fail"
run_pr "pr: label-history read fails -> UNKNOWN (3)" 3 "UNKNOWN: could not read PR #14 label history" "$FX/efail" 14

pr_fixture "$FX/strip" 15 jspinak 3 \
  '[{"filename":"src-tauri/src/mcp_api.rs"},{"filename":".github/sibling-pins.conf"},{"filename":"Cargo.lock"}]' \
  '[{"name":"coord:landed"}]' \
  '[{"event":"labeled","label":{"name":"coord:downstream-of=qontinui-schemas#812"},"actor":{"login":"jspinak"}},{"event":"commented"},{"event":"unlabeled","label":{"name":"coord:downstream-of=qontinui-schemas#812"},"actor":{"login":"qontinui-merge-orchestrator[bot]"}}]'
run_pr "pr: stripped schemas label read from the history -> pass (arm c)" 0 "applied by jspinak" "$FX/strip" 15

pr_fixture "$FX/nl" 17 jspinak 2 '[{"filename":"Cargo.lock\nCargo.lock"},{"filename":".github/sibling-pins.conf"}]'
# (The bad name is FIRST on purpose: a check that read only jq's last output would miss it.)
run_pr "pr: a file name with a newline -> UNKNOWN (3), never split into fake paths" 3 "name contains CR or LF" "$FX/nl" 17

pr_fixture "$FX/nlprev" 40 jspinak 1 '[{"filename":"src-tauri/src/fleet_commands/z.md","previous_filename":"Cargo.lock\nsrc-tauri/src/fleet_commands/y.md","status":"renamed"}]'
# (Split at its newline, the old name would read as Cargo.lock plus a bot-owned
# path, and the rename would pass arm (b).)
run_pr "pr: a renamed-away name with a newline -> UNKNOWN (3), never split into fake paths" 3 "name contains CR or LF" "$FX/nlprev" 40
# A name jq cannot test (it is not a string) is a parse failure, not a CR or LF.
pr_fixture "$FX/noname" 41 jspinak 1 '[{"filename":null}]'
run_pr "pr: a changed file with no name -> UNKNOWN (3) as unparsed, not as CR or LF" 3 "could not parse PR #41 changed files" "$FX/noname" 41
# A CR splits nothing in bash, but the FAIL listing prints names raw and a CR in
# the job log may start a `::` command: refused too, in a new name and in a
# renamed-away one, and never printed.
pr_fixture "$FX/crname" 46 jspinak 2 '[{"filename":"src-tauri/src/mcp_api.rs\r::warning::INJECTED-NAME"},{"filename":".github/sibling-pins.conf"}]'
run_pr "pr: a file name with a CR -> UNKNOWN (3), never printed" 3 "name contains CR or LF" "$FX/crname" 46 "NOLEAK=INJECTED-NAME"
pr_fixture "$FX/crprev" 47 jspinak 1 '[{"filename":"src-tauri/src/fleet_commands/z.md","previous_filename":"src-tauri/src/mcp_api.rs\r::warning::INJECTED-NAME","status":"renamed"}]'
run_pr "pr: a renamed-away name with a CR -> UNKNOWN (3), never printed" 3 "name contains CR or LF" "$FX/crprev" 47 "NOLEAK=INJECTED-NAME"

pr_fixture "$FX/ovr" 16 jspinak 2 \
  '[{"filename":"src-tauri/src/mcp_api.rs"},{"filename":"src-tauri/src/fleet_skills/x/SKILL.md"}]' \
  '[{"name":"ci:bot-owned-path-override"}]' \
  '[{"event":"labeled","label":{"name":"ci:bot-owned-path-override"},"actor":{"login":"octo"}}]'
run_pr "pr: override label applier read from the history -> pass (arm d)" 0 "applied by octo" "$FX/ovr" 16

# A carry: one bundled agent plus $TABLE, whose entry carries the #3556 patch.
# carry_files ADDITIONS WITH_PATCH [STATUS [DELETIONS [PATCH]]] (the table entry's
# status, default modified; its declared deletions, default 1; its patch, the
# #3556 one when omitted, while an empty PATCH is served as "")
carry_files() {
  jq -cn --arg p "${5-$P3556}" --argjson adds "$1" --argjson with_patch "$2" --arg st "${3:-modified}" --argjson dels "${4:-1}" '[
    {filename: "src-tauri/src/fleet_agents/merge-specialist.md", status: "modified", additions: 2, deletions: 0, patch: "@@ -1,1 +1,3 @@\n x\n+y\n+z"},
    ({filename: "src-tauri/src/fleet_agents.rs", status: $st, additions: $adds, deletions: $dels}
      + (if $with_patch then {patch: $p} else {} end))]'
}
pr_fixture "$FX/carry" 18 jspinak 2 "$(carry_files 1 true)"
run_pr "pr: a carry whose fleet_agents.rs patch adds a blob -> pass (arm b)" 0 "arm (b)" "$FX/carry" 18
pr_fixture "$FX/carryshort" 19 jspinak 2 "$(carry_files 2 true)"
run_pr "pr: fleet_agents.rs patch disagrees with its additions count -> UNKNOWN (3)" 3 "carries 1 added and 1 removed lines but the files API declares 2 and 1" "$FX/carryshort" 19
pr_fixture "$FX/carrydels" 22 jspinak 2 "$(carry_files 1 true modified 2)"
run_pr "pr: fleet_agents.rs patch disagrees with its deletions count -> UNKNOWN (3)" 3 "carries 1 added and 1 removed lines but the files API declares 1 and 2" "$FX/carrydels" 22
# A table edit that changes one side only: grep counts 0 on the other side and
# exits 1, which is a count, not a failure. Alone, the table is no bot-owned
# path, so the PR passes.
pr_fixture "$FX/tableadd" 42 jspinak 1 '[{"filename":"src-tauri/src/fleet_agents.rs","status":"modified","additions":1,"deletions":0,"patch":"@@ -1,1 +1,2 @@\n x\n+y"}]'
run_pr "pr: a fleet_agents.rs code edit that only adds lines, alone -> pass (no bot-owned path)" 0 "no bot-owned path touched" "$FX/tableadd" 42
pr_fixture "$FX/tabledel" 43 jspinak 1 '[{"filename":"src-tauri/src/fleet_agents.rs","status":"modified","additions":0,"deletions":1,"patch":"@@ -1,2 +1,1 @@\n x\n-y"}]'
run_pr "pr: a fleet_agents.rs code edit that only removes lines, alone -> pass (no bot-owned path)" 0 "no bot-owned path touched" "$FX/tabledel" 43
# Unequal sides whose counts agree, each count with its own side: the patch is
# judged and refused, so the carry fails rather than going UNKNOWN.
pr_fixture "$FX/carry21" 44 jspinak 2 "$(carry_files 2 true modified 1 $'@@ -1,2 +1,3 @@\n x\n-a\n+b\n+c')"
run_pr "pr: a carry whose fleet_agents.rs patch adds 2 lines and removes 1, counts agreeing -> fail" 1 "removes 1 and adds 2 lines" "$FX/carry21" 44
# An entry served with an empty patch: jq -r writes it as one blank line, which
# carries nothing, so the patch is judged empty.
pr_fixture "$FX/carryempty" 45 jspinak 2 "$(carry_files 0 true modified 0 '')"
run_pr "pr: a fleet_agents.rs entry served with an empty patch -> fail, judged empty" 1 "the patch is empty" "$FX/carryempty" 45
# GitHub serves a mode-only change as modified with no patch.
pr_fixture "$FX/carrynopatch" 20 jspinak 2 "$(carry_files 1 false)"
run_pr "pr: fleet_agents.rs entry with no patch -> fail, saying how it was served" 1 "fleet_agents.rs: served as modified with no patch text" "$FX/carrynopatch" 20
# Only a `modified` table entry passes its patch on: here a `changed` one (no
# previous_filename) carrying the #3556 patch with matching counts still fails.
pr_fixture "$FX/carrychanged" 21 jspinak 2 "$(carry_files 1 true changed)"
run_pr "pr: a fleet_agents.rs entry that is not modified passes no patch -> fail" 1 "fleet_agents.rs: served as changed, so no patch is passed on" "$FX/carrychanged" 21
# A status the served line cannot vouch for prints as unrecognised, never as
# text: one that is not lowercase letters, and one carrying CR and ::.
pr_fixture "$FX/carrystatus" 48 jspinak 2 "$(carry_files 1 true Modified)"
run_pr "pr: a fleet_agents.rs status that is not lowercase letters -> fail, as unrecognised" 1 "fleet_agents.rs: served with an unrecognised status, so no patch is passed on" "$FX/carrystatus" 48
pr_fixture "$FX/carrystatuscr" 49 jspinak 2 "$(carry_files 1 true $'modified\r::warning::INJECTED-STATUS')"
run_pr "pr: a fleet_agents.rs status carrying CR and :: -> fail, never printed" 1 "fleet_agents.rs: served with an unrecognised status" "$FX/carrystatuscr" 49 "NOLEAK=INJECTED-STATUS"
# The API serves a NUL as \u0000 and jq -r writes it raw; the counts still agree.
NEW_NUL="$NEW@@NUL@@ fn evil() {}"
pr_fixture "$FX/carrynul" 23 jspinak 2 \
  "$(carry_files 1 true modified 1 "${P3556/"$NEW"/$NEW_NUL}" | sed 's/@@NUL@@/\\u0000/')"
run_pr "pr: a NUL in the served fleet_agents.rs patch -> fail" 1 "the patch carries a NUL byte" "$FX/carrynul" 23
# Text after the NUL that begins `+`: GNU grep may end a line at the NUL, so a
# count that does not read the patch as text sees one added line too many.
NEW_NULPLUS="$NEW@@NUL@@+pub(crate) fn evil() {}"
pr_fixture "$FX/carrynulplus" 24 jspinak 2 \
  "$(carry_files 1 true modified 1 "${P3556/"$NEW"/$NEW_NULPLUS}" | sed 's/@@NUL@@/\\u0000/')"
run_pr "pr: a NUL then + text in the served patch -> fail, not UNKNOWN" 1 "the patch carries a NUL byte" "$FX/carrynulplus" 24
# The same on the removed line, for the deletions count.
OLD_NULMINUS="$OLD@@NUL@@-pub(crate) fn evil() {}"
pr_fixture "$FX/carrynulminus" 25 jspinak 2 \
  "$(carry_files 1 true modified 1 "${P3556/"$OLD"/$OLD_NULMINUS}" | sed 's/@@NUL@@/\\u0000/')"
run_pr "pr: a NUL then - text in the served patch -> fail, not UNKNOWN" 1 "the patch carries a NUL byte" "$FX/carrynulminus" 25
# The table renamed away: the file list holds its old name, and no patch.
pr_fixture "$FX/renaway" 26 jspinak 2 '[{"filename":"src-tauri/src/fleet_agents/merge-specialist.md","status":"modified","additions":1,"deletions":0,"patch":"@@ -1 +1,2 @@\n x\n+y"},{"filename":"src-tauri/src/fleet_agents_old.rs","previous_filename":"src-tauri/src/fleet_agents.rs","status":"renamed","additions":0,"deletions":0}]'
run_pr "pr: fleet_agents.rs renamed away beside an agent file -> fail" 1 "no patch for src-tauri/src/fleet_agents.rs was read" "$FX/renaway" 26
# A table patch whose counts disagree is never judged, and it is UNKNOWN only
# where the verdict turns on it: not beside no bot-owned path, not under arm (a)
# or (d), and not beside another other file.
CODE_ENTRY='{"filename":"src-tauri/src/mcp_api.rs","status":"modified","additions":1,"deletions":0,"patch":"@@ -1 +1,2 @@\n x\n+y"}'
OVR_LABELS='[{"name":"ci:bot-owned-path-override"}]'
OVR_EVENTS='[{"event":"labeled","label":{"name":"ci:bot-owned-path-override"},"actor":{"login":"octo"}}]'
pr_fixture "$FX/unjcode" 27 jspinak 2 "$(carry_files 2 true | jq -c --argjson c "$CODE_ENTRY" '[.[1], $c]')"
run_pr "pr: an unjudged fleet_agents.rs patch beside code alone -> pass (no bot-owned path)" 0 "no bot-owned path touched" "$FX/unjcode" 27
pr_fixture "$FX/unjbot" 28 'qontinui-dev[bot]' 2 "$(carry_files 2 true)"
run_pr "pr: an unjudged fleet_agents.rs patch in a bot-authored carry -> pass (arm a)" 0 "arm (a)" "$FX/unjbot" 28
pr_fixture "$FX/unjovr" 29 jspinak 2 "$(carry_files 2 true)" "$OVR_LABELS" "$OVR_EVENTS"
run_pr "pr: an unjudged fleet_agents.rs patch as a carry's one other file, override label -> pass (arm d)" 0 "arm (d)" "$FX/unjovr" 29
pr_fixture "$FX/unjovrcode" 30 jspinak 3 "$(carry_files 2 true | jq -c --argjson c "$CODE_ENTRY" '. + [$c]')" "$OVR_LABELS" "$OVR_EVENTS"
run_pr "pr: an unjudged fleet_agents.rs patch beside code, override label -> pass (arm d)" 0 "arm (d)" "$FX/unjovrcode" 30
pr_fixture "$FX/unjcarrycode" 31 jspinak 3 "$(carry_files 2 true | jq -c --argjson c "$CODE_ENTRY" '. + [$c]')"
run_pr "pr: an unjudged fleet_agents.rs patch beside code in a carry -> fail, not UNKNOWN" 1 "FAIL:" "$FX/unjcarrycode" 31
# Counts that are not numbers are never compared or printed.
pr_fixture "$FX/carrynan" 32 jspinak 2 "$(carry_files '"1x"' true)"
run_pr "pr: fleet_agents.rs counts that are not numbers -> UNKNOWN (3)" 3 "are not non-negative integers" "$FX/carrynan" 32
# A list that names one file twice is not one read of the PR: a head that moves
# between pages can repeat an entry and drop another, and the count agrees.
pr_fixture "$FX/twice" 33 jspinak 2 '[{"filename":"src-tauri/src/mcp_api.rs"},{"filename":"src-tauri/src/mcp_api.rs"}]'
run_pr "pr: a file listed twice, so another may be missing -> UNKNOWN (3), never a pass" 3 "listed one of PR #33's changed files more than once" "$FX/twice" 33
pr_fixture "$FX/tabletwice" 34 jspinak 3 "$(carry_files 1 true | jq -c '. + [.[1]]')"
run_pr "pr: fleet_agents.rs listed twice -> UNKNOWN (3), and no SHIPPED_AGENTS: line" 3 "listed one of PR #34's changed files more than once" "$FX/tabletwice" 34
# A copy's old name repeats the table: it is still one file, so an unjudged
# table that is a carry's one other file is still UNKNOWN.
pr_fixture "$FX/copied" 35 jspinak 3 "$(carry_files 2 true | jq -c '. + [{filename: "src-tauri/src/fleet_agents/notes.md", previous_filename: "src-tauri/src/fleet_agents.rs", status: "copied", additions: 0, deletions: 0}]')"
run_pr "pr: a copy's old name repeats an unjudged fleet_agents.rs, a carry's one other file -> UNKNOWN (3)" 3 "arm (b) turns on src-tauri/src/fleet_agents.rs, the one other file, and its patch was not judged (see the SHIPPED_AGENTS: line): re-run this job to read the PR again, and if it reads the same, the label ci:bot-owned-path-override passes the PR (audited)" "$FX/copied" 35
# A tool failing on the table entry is UNKNOWN (3): never the tool's own exit
# code (jq's 5, grep's 2) and never a verdict. Each fault hits one read.
pr_fixture "$FX/toolfail" 36 jspinak 2 "$(carry_files 1 true)"
for fault in 'FAIL_JQ=if .[0] == "modified"' 'FAIL_JQ=.[1]' 'FAIL_JQ=.[2]' 'FAIL_JQ=.[3]' 'FAIL_GREP=^+' 'FAIL_GREP=^-'; do
  run_pr "pr: a tool failing on the fleet_agents.rs entry ($fault) -> UNKNOWN (3)" 3 "a tool failed reading PR #36's" "$FX/toolfail" 36 "$fault"
done
# So is a jq failure on the PR object, never FAIL (1).
pr_fixture "$FX/prparse" 37 jspinak 1 '[{"filename":"src-tauri/src/mcp_api.rs"}]'
for fault in 'FAIL_JQ=.user.login' 'FAIL_JQ=.changed_files'; do
  run_pr "pr: a tool failing on the PR object ($fault) -> UNKNOWN (3)" 3 "UNKNOWN: could not parse PR #37" "$FX/prparse" 37 "$fault"
done
# And on the files walk: its repeated names, its name list and its table entry.
for fault in 'FAIL_JQ=[.[].n[0]]' 'FAIL_JQ=.n[]' 'FAIL_JQ=select(.t'; do
  run_pr "pr: jq failing on the files walk ($fault) -> UNKNOWN (3)" 3 "UNKNOWN: could not parse PR #18 changed files" "$FX/carry" 18 "$fault"
done
# A tr that fails counting the patch's NUL bytes is UNKNOWN (3): never "no NUL",
# and never "a NUL", which would fail the PR for this job's fault.
run_pr "pr: tr failing on the fleet_agents.rs patch -> UNKNOWN (3)" 3 "UNKNOWN: tr or wc failed counting the NUL bytes" "$FX/carry" 18 "FAIL_TR=-cd"
# Counts must be JSON numbers: jq -r prints a string's text, so the string "1"
# would pass a test of the text alone, and the patch would be judged.
pr_fixture "$FX/carrystradds" 38 jspinak 2 "$(carry_files '"1"' true)"
run_pr 'pr: fleet_agents.rs additions served as the string "1" -> UNKNOWN (3)' 3 "are not non-negative integers" "$FX/carrystradds" 38
pr_fixture "$FX/carrystrdels" 39 jspinak 2 "$(carry_files 1 true modified '"1"')"
run_pr 'pr: fleet_agents.rs deletions served as the string "1" -> UNKNOWN (3)' 3 "are not non-negative integers" "$FX/carrystrdels" 39
# A cleanup that fails in the EXIT trap must not rewrite the verdict's exit code.
run_pr "pr: a cleanup rm that fails in the EXIT trap keeps the exit code -> pass (arm b)" 0 "arm (b)" "$FX/carry" 18 "FAIL_RM=$work/rm-fault.18"
# A temp dir that cannot be made is UNKNOWN (3), not set -e's FAIL (1).
run_pr "pr: a temp dir that cannot be made -> UNKNOWN (3)" 3 "UNKNOWN: could not create a temp dir" "$FX/ok" 10 "TMPDIR=$work/no-such-dir"
# A grep that fails reading the file list is UNKNOWN (3), never a count or "not
# listed": counting the list, for the table's own line, and for a carried agent's.
run_pr "pr: grep failing on the files count -> UNKNOWN (3)" 3 "UNKNOWN: grep failed counting PR #10's changed files" "$FX/ok" 10 "FAIL_GREP=."
run_pr "pr: grep failing on the file list's fleet_agents.rs line -> UNKNOWN (3)" 3 "UNKNOWN: grep failed (exit 2) looking for $TABLE in the changed-file list" "$FX/toolfail" 36 "FAIL_GREP=$TABLE"
run_pr "pr: grep failing on a carried agent's line in the file list -> UNKNOWN (3)" 3 "UNKNOWN: grep failed (exit 2) looking for $FM in the changed-file list" "$FX/toolfail" 36 "FAIL_GREP=$FM"
# So is awk failing on the label history (arm c), and grep on the labels (arm d).
run_pr "pr: awk failing on the label history -> UNKNOWN (3)" 3 "UNKNOWN: awk failed reading the label history" "$FX/strip" 15 "FAIL_AWK=re="
# And on who applied the label an arm passes by: the audit names that applier.
run_pr "pr: awk failing on who applied arm (c)'s label -> UNKNOWN (3)" 3 "UNKNOWN: awk failed reading who applied coord:downstream-of=qontinui-schemas#812" "$FX/strip" 15 "FAIL_AWK=l="
run_pr "pr: awk failing on who applied the override label -> UNKNOWN (3)" 3 "UNKNOWN: awk failed reading who applied ci:bot-owned-path-override" "$FX/ovr" 16 "FAIL_AWK=l="
run_pr "pr: grep failing on the labels -> UNKNOWN (3)" 3 "UNKNOWN: grep failed (exit 2) reading the labels" "$FX/ovr" 16 "FAIL_GREP=ci:bot-owned-path-override"

# A mutant run whose CASE names no case ran nothing, which must not read as a
# pass.
if [ -n "$only" ] && [ $((pass + fail + skipped)) -eq 0 ]; then
  echo "FAIL - no case is named '$only'"
  exit 2
fi
echo "bot-owned-paths: $pass passed, $fail failed (of $((pass + fail))), $skipped skipped"
[ "$fail" = 0 ] || exit 1

# --- mutation proofs ------------------------------------------------------------
# Skipped inside a mutant run (--mutant).
if [ "$mutant_run" = 0 ]; then
  proofs_ok=0 proofs_skipped=0
  # skip_proof NAME WHY: a proof this box cannot run, counted, never printed `ok`.
  skip_proof() {
    echo "SKIP - mutation: $1 ($2)"
    proofs_skipped=$((proofs_skipped + 1))
  }
  # mutate NAME SED_EXPR CATCHING_CASE
  mutate() {
    local name="$1" expr="$2" catcher="$3" mutant="$work/mutant.sh" mout mrc
    sed "$expr" "$SCRIPT" >"$mutant"
    if cmp -s "$SCRIPT" "$mutant"; then
      echo "FAIL - mutation '$name': its pattern no longer matches the script; update this test"
      exit 1
    fi
    # A mutant that does not parse reds every case, and one that changes more
    # than one line is more than the mutation its name claims: either way the
    # catcher's red would prove nothing about that mutation.
    if ! bash -n "$mutant" 2>/dev/null; then
      echo "FAIL - mutation '$name': the mutant does not parse; update this test"
      exit 1
    fi
    # One line replaced or deleted, in one place: diff prints one hunk header,
    # one `<` line and at most one `>` line.
    local d hunks removed added
    d="$(diff "$SCRIPT" "$mutant" || true)"
    hunks="$(grep -c '^[0-9]' <<<"$d" || true)"
    removed="$(grep -c '^<' <<<"$d" || true)"
    added="$(grep -c '^>' <<<"$d" || true)"
    case "$hunks/$removed/$added" in
      1/1/0 | 1/1/1) ;;
      *)
        echo "FAIL - mutation '$name': the mutant changes the script in $hunks place(s), $removed line(s) out and $added in, not one line; update this test"
        exit 1
        ;;
    esac
    mout="$(BOP_SCRIPT="$mutant" bash "$0" --mutant "$catcher" 2>&1)" && mrc=0 || mrc=$?
    if [ "$mrc" != 0 ] && grep -qF "FAIL - $catcher" <<<"$mout"; then
      echo "ok   - mutation: $name is caught by '$catcher'"
      proofs_ok=$((proofs_ok + 1))
    else
      echo "FAIL - mutation: $name was NOT caught by '$catcher'"
      sed 's/^/       | /' <<<"$mout"
      exit 1
    fi
  }
  mutate "dropping arm (b)" \
    's/if \[ "\${#others\[@\]}" -eq 0 \]; then/if false; then/' \
    "pins-only PR -> pass (arm b)"
  mutate "dropping arm (c)'s label-history read" \
    's/if \[ -z "\$form2" \] && \[ -n "\$events_file" \]; then/if false; then/' \
    "pair-follow pushed the pin after the label was stripped -> pass (arm c)"
  mutate "passing a truncated file list" \
    '/declares \$declared changed files/{n;s/exit 3/exit 0/;}' \
    "pr: truncated file list -> UNKNOWN (3), never a pass"
  mutate "forcing the SHIPPED_AGENTS admission true" \
    's/shipped_agents_addition_only "\$patch_file" "\$files_file" || judge=\$?/judge=0/' \
    "a code-line edit to fleet_agents.rs beside a bundle path -> fail"
  mutate "forcing the SHIPPED_AGENTS admission false" \
    's/shipped_agents_addition_only "\$patch_file" "\$files_file" || judge=\$?/judge=1/' \
    "#3556 shape: bundle + a SHIPPED_AGENTS blob addition -> pass (arm b)"
  mutate "judging a fleet_agents.rs patch whose counts disagree" \
    's/elif \[ "\$plus" != "\$adds" \] || \[ "\$minus" != "\$dels" \]; then/elif false; then/' \
    "pr: fleet_agents.rs patch disagrees with its additions count -> UNKNOWN (3)"
  mutate "reading that unjudged table as not admitted" \
    's/^  if \[ -n "\$unproven" \] && /  if false \&\& /' \
    "pr: fleet_agents.rs patch disagrees with its additions count -> UNKNOWN (3)"
  mutate "raising its UNKNOWN before the arms are tried" \
    's/^      echo "SHIPPED_AGENTS: not admitted: \$unproven"$/&; exit 3/' \
    "pr: an unjudged fleet_agents.rs patch beside code alone -> pass (no bot-owned path)"
  mutate "raising its UNKNOWN beside another other file" \
    's/if \[ -n "\$unproven" \] && \[ "\${#others\[@\]}" -eq 1 \] && \[ "\${others\[0\]}" = "\$SHIPPED_TABLE" \]; then/if [ -n "$unproven" ]; then/' \
    "pr: an unjudged fleet_agents.rs patch beside code in a carry -> fail, not UNKNOWN"
  mutate "passing on a file list that names one file twice" \
    's/if \[ "\$repeated" != 0 \]; then/if false; then/' \
    "pr: a file listed twice, so another may be missing -> UNKNOWN (3), never a pass"
  mutate "classifying a path as often as the list names it" \
    's/ | awk [^>]*>"\$tmp\/files"/ >"$tmp\/files"/' \
    "pr: a copy's old name repeats an unjudged fleet_agents.rs, a carry's one other file -> UNKNOWN (3)"
  mutate "testing only each entry's new name for CR or LF" \
    's/all(\.\[\] | \.n\[\]; test/all(.[] | .n[0]; test/' \
    "pr: a renamed-away name with a newline -> UNKNOWN (3), never split into fake paths"
  mutate "testing names for LF only" \
    's/test("\[\\r\\n\]")/test("[\\n]")/' \
    "pr: a file name with a CR -> UNKNOWN (3), never printed"
  mutate "passing on a CR/LF test that jq could not run" \
    '/^    \*) err "UNKNOWN: could not parse PR #\$pr changed files"; exit 3 ;;$/s/err .*/;;/' \
    "pr: a changed file with no name -> UNKNOWN (3) as unparsed, not as CR or LF"
  mutate "leaving a jq failure on the entry's status to set -e" \
    '/with an unrecognised status" end. <<<"\$table")" || {/s/ || { err "\$tool_failed"; exit 3; }$//' \
    'pr: a tool failing on the fleet_agents.rs entry (FAIL_JQ=if .[0] == "modified") -> UNKNOWN (3)'
  mutate "leaving a jq failure on the additions count to set -e" \
    '/^    adds=/s/ || { err "\$tool_failed"; exit 3; }$//' \
    "pr: a tool failing on the fleet_agents.rs entry (FAIL_JQ=.[1]) -> UNKNOWN (3)"
  mutate "leaving a jq failure on the deletions count to set -e" \
    '/^    dels=/s/ || { err "\$tool_failed"; exit 3; }$//' \
    "pr: a tool failing on the fleet_agents.rs entry (FAIL_JQ=.[2]) -> UNKNOWN (3)"
  mutate "leaving a jq failure on the patch to set -e" \
    '/>"\$tmp\/patch" || {/s/ || { err "\$tool_failed"; exit 3; }$//' \
    "pr: a tool failing on the fleet_agents.rs entry (FAIL_JQ=.[3]) -> UNKNOWN (3)"
  mutate "swallowing a grep failure on the added-line count" \
    '/^    plus="\$(grep -ac /s/")" || \[ "\$?" = 1 \] || { err "\$tool_failed"; exit 3; }$/" || true)"/' \
    "pr: a tool failing on the fleet_agents.rs entry (FAIL_GREP=^+) -> UNKNOWN (3)"
  mutate "swallowing a grep failure on the removed-line count" \
    '/^    minus="\$(grep -ac /s/")" || \[ "\$?" = 1 \] || { err "\$tool_failed"; exit 3; }$/" || true)"/' \
    "pr: a tool failing on the fleet_agents.rs entry (FAIL_GREP=^-) -> UNKNOWN (3)"
  mutate "leaving a jq failure on the PR's author to set -e" \
    '/^  author=/s/ || { err "UNKNOWN: could not parse PR #\$pr"; exit 3; }$//' \
    "pr: a tool failing on the PR object (FAIL_JQ=.user.login) -> UNKNOWN (3)"
  mutate "leaving a jq failure on the PR's changed_files to set -e" \
    '/^  declared=/s/ || { err "UNKNOWN: could not parse PR #\$pr"; exit 3; }$//' \
    "pr: a tool failing on the PR object (FAIL_JQ=.changed_files) -> UNKNOWN (3)"
  mutate "swallowing a jq failure on the files walk's repeated names" \
    '/^  repeated="\$(jq -s /{n;s/{ err .*$/true/;}' \
    "pr: jq failing on the files walk (FAIL_JQ=[.[].n[0]]) -> UNKNOWN (3)"
  mutate "swallowing a jq failure on the files walk's name list" \
    '/^  jq -r .\.n\[\] | select/{n;s/{ err .*$/true/;}' \
    "pr: jq failing on the files walk (FAIL_JQ=.n[]) -> UNKNOWN (3)"
  mutate "swallowing a jq failure on the files walk's table entry" \
    '/^  table="\$(jq -c .select(\.t != null)/{n;s/{ err .*$/true/;}' \
    "pr: jq failing on the files walk (FAIL_JQ=select(.t) -> UNKNOWN (3)"
  mutate "printing any string status on the served line" \
    '/^      elif (.\[0\] | type) == "string" and/s/ and (.\[0\] | test([^)]*))//' \
    "pr: a fleet_agents.rs status that is not lowercase letters -> fail, as unrecognised"
  mutate "printing an unrecognised status's text" \
    's/else "with an unrecognised status" end/else "with an unrecognised status " + (.[0] | tostring) end/' \
    "pr: a fleet_agents.rs status carrying CR and :: -> fail, never printed"
  mutate "reading an additions count served as a string" \
    "s/'\.\[1\] | select(type == \"number\")'/'.[1]'/" \
    'pr: fleet_agents.rs additions served as the string "1" -> UNKNOWN (3)'
  mutate "reading a deletions count served as a string" \
    "s/'\.\[2\] | select(type == \"number\")'/'.[2]'/" \
    'pr: fleet_agents.rs deletions served as the string "1" -> UNKNOWN (3)'
  mutate "reading a zero added-line count as a grep failure" \
    '/^    plus="\$(grep -ac /s/ || \[ "\$?" = 1 \]//' \
    "pr: a fleet_agents.rs code edit that only removes lines, alone -> pass (no bot-owned path)"
  mutate "reading a zero removed-line count as a grep failure" \
    '/^    minus="\$(grep -ac /s/ || \[ "\$?" = 1 \]//' \
    "pr: a fleet_agents.rs code edit that only adds lines, alone -> pass (no bot-owned path)"
  mutate "comparing the line counts crosswise" \
    's/elif \[ "\$plus" != "\$adds" \] || \[ "\$minus" != "\$dels" \]; then/elif [ "$minus" != "$adds" ] || [ "$plus" != "$dels" ]; then/' \
    "pr: a carry whose fleet_agents.rs patch adds 2 lines and removes 1, counts agreeing -> fail"
  mutate "dropping the EXIT trap" \
    '/^  trap .rm -rf -- "\$tmp" || true. EXIT$/d' \
    "pr: feature + pin via the API -> fail"
  mutate "leaving a temp dir that cannot be made to set -e" \
    '/^  tmp="\$(mktemp -d)" || {/s/ || {.*$//' \
    "pr: a temp dir that cannot be made -> UNKNOWN (3)"
  mutate "reading a grep failure on the files count as a count" \
    's/^  seen="\$(grep -c \. "\$tmp\/files.jsonl")" || .*$/  seen="$(grep -c . "$tmp\/files.jsonl" || true)"/' \
    "pr: grep failing on the files count -> UNKNOWN (3)"
  mutate "reading a grep failure on the table's line as no match" \
    '/^  if \[ "\$listed" -gt 1 \]; then/d' \
    "pr: grep failing on the file list's fleet_agents.rs line -> UNKNOWN (3)"
  mutate "reading a grep failure on a carried agent's line as not carried" \
    '/^      if \[ "\$carried" -gt 1 \]; then/s/return 3/return 1/' \
    "pr: grep failing on a carried agent's line in the file list -> UNKNOWN (3)"
  mutate "reading the judge's UNKNOWN as not admitted" \
    's/ 3) exit 3 ;; esac$/ esac/' \
    "pr: grep failing on a carried agent's line in the file list -> UNKNOWN (3)"
  mutate "leaving an awk failure on the label history to set -e" \
    '/^    . "\$events_file")" || { err "UNKNOWN: awk failed/s/ || {.*$//' \
    "pr: awk failing on the label history -> UNKNOWN (3)"
  mutate "swallowing an awk failure on who applied a label" \
    '/^    a="\$(awk /s/ || return 1$//' \
    "pr: awk failing on who applied the override label -> UNKNOWN (3)"
  mutate "leaving an awk failure on who applied arm (c)'s label to set -e" \
    '/who applied \$form2"/s/ || {.*$//' \
    "pr: awk failing on who applied arm (c)'s label -> UNKNOWN (3)"
  mutate "leaving an awk failure on who applied the override label to set -e" \
    '/who applied \$OVERRIDE_LABEL"/s/ || {.*$//' \
    "pr: awk failing on who applied the override label -> UNKNOWN (3)"
  mutate "matching a carried agent's file in the file list as a substring" \
    's#grep -qxF "src-tauri/src/fleet_agents/#grep -qF "src-tauri/src/fleet_agents/#' \
    "an agent file's backup carried, not the agent file -> fail"
  mutate "matching the table in the file list as a substring" \
    's/grep -qxF "\$SHIPPED_TABLE" "\$files_file"/grep -qF "$SHIPPED_TABLE" "$files_file"/' \
    "a backup of fleet_agents.rs, not the table, beside an agent file -> fail, no SHIPPED_AGENTS: line"
  mutate "reading a grep failure on the labels as no override label" \
    '/^  if \[ "\$overridden" -gt 1 \]; then/d' \
    "pr: grep failing on the labels -> UNKNOWN (3)"
  mutate "letting a failing rm in the EXIT trap rewrite the exit code" \
    '/^  trap .rm -rf -- "\$tmp" || true. EXIT$/s/ || true//' \
    "pr: a cleanup rm that fails in the EXIT trap keeps the exit code -> pass (arm b)"
  mutate "dropping the entry grammar's end anchor" \
    '/^SHIPPED_ENTRY_RE=/s/",\$/",/' \
    "a second array element after an entry's comma -> fail"
  mutate "loosening the entry grammar's four-space indent" \
    '/^SHIPPED_ENTRY_RE=/s/\]    "/] *"/' \
    "an eight-space SHIPPED_AGENTS-shaped pair -> fail"
  mutate "judging change lines before the first hunk header" \
    's/\[ "\$i" -lt "\$n" \] && \[ "\$hunks" -gt 0 \] && /[ "$i" -lt "$n" ] \&\& /' \
    "change lines before the first hunk header -> fail"
  mutate "dropping the no-change refusal" \
    '/the patch changes no line/d' \
    "a hunk with context lines only -> fail"
  mutate "dropping the NUL guard" \
    's/if \[ "\${BASH_REMATCH\[1\]}" -gt 0 \]; then/if false; then/' \
    "a NUL after a SHIPPED_AGENTS entry's comma -> fail"
  mutate "reading a tr or wc failure as no NUL byte" \
    '/^  nuls="\$(tr -cd /s/ || nuls=""$/ || true/' \
    "pr: tr failing on the fleet_agents.rs patch -> UNKNOWN (3)"
  mutate "weakening the block balance to k > 0" \
    's/if \[ "\$k" -ne \$((\${#b\[@\]} - k)) \]; then/if [ "$k" -eq 0 ]; then/' \
    "a pair plus an unpaired added line -> fail"
  mutate "reading context lines before the first hunk header" \
    's/if \[ "\$hunks" -gt 0 \] && \[ "\${l:0:1}" = " " \]; then continue; fi/if [ "${l:0:1}" = " " ]; then continue; fi/' \
    "a context line before the first hunk header -> fail"
  mutate "taking any line that starts with @@ as a hunk header" \
    "s/^HUNK_HEADER_RE=.*\$/HUNK_HEADER_RE='^@@'/" \
    "a malformed hunk header -> fail"
  mutate "dropping the blank-line skip" \
    '/^    \[ -n "\$l" \] || continue$/d' \
    "a patch that ends in LF (jq -r then writes a blank last line) -> pass (arm b)"
  mutate "echoing the refused patch line" \
    's/SHIPPED_PAIR="patch line \$4 is not a SHIPPED_AGENTS entry"/SHIPPED_PAIR="patch line $4 ($2) is not a SHIPPED_AGENTS entry"/' \
    "patch text never reaches the log or the step summary -> fail"
  mutate "echoing a refused removed line" \
    's/SHIPPED_PAIR="patch line \$3 is not a SHIPPED_AGENTS entry"/SHIPPED_PAIR="patch line $3 ($1) is not a SHIPPED_AGENTS entry"/' \
    "a refused removed line is not echoed -> fail"
  mutate "echoing a refused stray line" \
    's/why="patch line \$((i + 1)) is not a hunk header, context or change line"/why="patch line $((i + 1)) ($l) is not a hunk header, context or change line"/' \
    "a refused stray line is not echoed -> fail"
  mutate "widening the agent-name class to [^ \"]+" \
    '/^SHIPPED_ENTRY_RE=/s/\[A-Za-z0-9\]\[A-Za-z0-9._-\]\*/[^ "]+/' \
    "an agent name carrying CR and :: is refused, not echoed -> fail"
  mutate "judging only a block's first pair" \
    's/for ((j = 0; j < k; j++)); do/for ((j = 0; j < 1; j++)); do/' \
    "a code edit as a block's second pair -> fail"
  mutate "checking only the first admitted agent against the file list" \
    's/^      carried=0$/      carried=0; [ "$pair" = "${admitted[0]}" ] || continue/' \
    "two pairs in one block, the second agent not carried -> fail"
  mutate "judging only the first change block" \
    's/^      block=()$/      block=(); break/' \
    "a valid pair, then a code edit in a second hunk -> fail"
  mutate "printing one verdict fewer than a block's pairs" \
    's/"\${verdicts\[@\]}"$/"${verdicts[@]:1}"/' \
    "two agents in one change block, both carried -> pass (arm b)"
  mutate "printing the admitted line twice" \
    's/^  echo "SHIPPED_AGENTS: admitted as bundle scope: \$joined"$/&; &/' \
    "#3556 shape: bundle + a SHIPPED_AGENTS blob addition -> pass (arm b)"
  mutate "reporting a reorder as gaining its first id" \
    's/|| gained+=("+\$id"); done$/&; [ "${#gained[@]}" != 0 ] || gained=("+${has_ids[0]}")/' \
    "a SHIPPED_AGENTS pair that only reorders ids -> pass (arm b), nothing gained"
  mutate "joining only the first id a pair gains" \
    's/printf -v ids .\{5\} "\${gained\[@\]}"$/ids=" ${gained[0]}"/' \
    "a pair gaining two ids -> pass (arm b), the admitted line names both"
  mutate "joining only the first id a pair loses" \
    's/printf -v ids .\{5\} "\${lost\[@\]}"$/ids=" ${lost[0]}"/' \
    "a pair dropping two ids -> fail, the reason names both"
  mutate "keeping the joined pairs' trailing separator" \
    '/^  joined="\${joined%; }"$/d' \
    "two agents in one change block -> the admitted line names both pairs, in order"
  mutate "never resetting the change block" \
    '/^      block=()$/d' \
    "two change blocks in one hunk, both carried -> pass (arm b)"
  mutate "giving no reason for a block judge that dies silently" \
    's/^        why="the change block at patch line \$first could not be judged"$/        why="$out"/' \
    "$DIE_CASE"
  mutate "taking the verdicts a killed judge printed as its reason" \
    's/if \[ "\$brc" = 1 \] && \[ -n "\$out" \]; then why="\$out"; fi/if [ -n "$out" ]; then why="$out"; fi/' \
    "$KILL_CASE"
  # Without -a, GNU grep may end a line at a NUL. Where this grep does not,
  # dropping -a changes no count, and neither NUL case can catch it.
  if [ "$(printf 'x\0+y\n' | grep -c '^+' || true)" = 1 ]; then
    mutate "counting added lines without -a" \
      's/plus="\$(grep -ac /plus="$(grep -c /' \
      "pr: a NUL then + text in the served patch -> fail, not UNKNOWN"
    mutate "counting removed lines without -a" \
      's/minus="\$(grep -ac /minus="$(grep -c /' \
      "pr: a NUL then - text in the served patch -> fail, not UNKNOWN"
  else
    skip_proof "counting added lines without -a" "this grep does not end a line at a NUL"
    skip_proof "counting removed lines without -a" "this grep does not end a line at a NUL"
  fi
  if [ "$loc_can_fail" = 1 ]; then
    mutate "dropping the LC_ALL=C pin" \
      '/^export LC_ALL=C$/d' \
      "$LOC_CASE"
  else
    skip_proof "dropping the LC_ALL=C pin" "its catcher is skipped here"
  fi
  mutate "keeping an inherited nocasematch" \
    's/^shopt -u nocasematch xpg_echo$/shopt -u xpg_echo/' \
    "$NOCASE_CASE"
  mutate "keeping an inherited xpg_echo" \
    's/^shopt -u nocasematch xpg_echo$/shopt -u nocasematch/' \
    "$XPG_CASE"
  mutate "keeping an inherited xtrace" \
    's/^set +o xtrace +o keyword$/set +o keyword/' \
    "$XTRACE_CASE"
  mutate "keeping an inherited keyword" \
    's/^set +o xtrace +o keyword$/set +o xtrace/' \
    "$KEYWORD_CASE"
  mutate "dropping check's bound of five arguments" \
    's/^  if \[ \$# -lt 3 \] || \[ \$# -gt 5 \]; then err "usage: check/  if [ $# -lt 3 ]; then err "usage: check/' \
    "$EXTRA_ARG_CASE"
  if [ "$unread_can_fail" = 1 ]; then
    mutate "judging a patch file that cannot be read" \
      's/^  if \[ ! -r "\$patch" \]; then$/  if false; then/' \
      "$UNREAD_CASE"
  else
    skip_proof "judging a patch file that cannot be read" "its catcher is skipped here"
  fi
  if [ "$unread_labels_can_fail" = 1 ]; then
    mutate "leaving a labels file that cannot be read to set -e" \
      's/^  done <"\$labels_file" || { err "UNKNOWN: the labels file cannot be read"; exit 3; }$/  done <"$labels_file"/' \
      "$UNREAD_LABELS_CASE"
  else
    skip_proof "leaving a labels file that cannot be read to set -e" "its catcher is skipped here"
  fi
  echo "mutation proofs: $proofs_ok ok, $proofs_skipped skipped"
  # A skip leaves the run green, so say so where the job's run summary shows
  # it: one workflow warning, carrying the two counts and nothing else.
  if [ $((skipped + proofs_skipped)) -gt 0 ]; then
    echo "::warning::bot-owned-paths selftest skipped $skipped case(s) and $proofs_skipped mutation proof(s) on this runner; the SKIP lines say why"
  fi
else
  echo "mutation proofs: skipped (--mutant)"
fi
