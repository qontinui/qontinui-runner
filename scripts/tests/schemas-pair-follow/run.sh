#!/usr/bin/env bash
# Fixture tests for scripts/schemas-pair-follow.sh — no network.
#
# GitHub and coord responses are files under a per-case fixture root
# (SPF_FIXTURES), and every git operation runs against local repos. The cases are
# the ones plan 2026-08-31-schemas-releases-strand-consumer-cargo-locks §7.7 item 5
# requires, led by the STUCK-PAIR shape that motivates the lane: a form-2 label
# already stripped, a partner closed-unmerged with `coord:landed`, an old pin, and
# no claim.
#
# Run: bash scripts/tests/schemas-pair-follow/run.sh
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SUT="$(cd "$HERE/../.." && pwd)/schemas-pair-follow.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
fails=0
passes=0

ok() { passes=$((passes + 1)); printf 'ok   - %s\n' "$1"; }
bad() { fails=$((fails + 1)); printf 'FAIL - %s\n' "$1"; [ -n "${2:-}" ] && printf '       %s\n' "$2"; }

R=qontinui/qontinui-runner
SC=qontinui/qontinui-schemas
A=aaaaaaaaa0000000000000000000000000000000   # partner's land commit
OLD=1111111111111111111111111111111111111111  # the pin the PR branched with
NEWER=2222222222222222222222222222222222222222
K=3333333333333333333333333333333333333333    # a later schemas commit
MAIN=4444444444444444444444444444444444444444
HEAD=5555555555555555555555555555555555555555
M2=6666666666666666666666666666666666666666   # a runner-main pin already past A

fxname() { printf '%s' "$1" | sed 's#[^A-Za-z0-9._-]#_#g'; }
gh_fx() { mkdir -p "$FX/gh"; printf '%s' "$2" >"$FX/gh/$(fxname "$1")"; }
coord_fx() { # kind key status body
  mkdir -p "$FX/coord"
  local f; f="$FX/coord/$(fxname "$1:$2")"
  printf '%s' "$3" >"$f.status"
  printf '%s' "$4" >"$f"
}
conf_json() { # pin -> contents-API JSON (base64 content, as GitHub serves it)
  local text
  text="$(printf '# pins\nqontinui/ui-bridge %s\nqontinui/qontinui-schemas %s\n' "$NEWER" "$1")"
  jq -cn --arg c "$(printf '%s\n' "$text" | base64 -w0)" '{content:$c, encoding:"base64"}'
}
new_fx() { FX="$TMP/fx-$1"; rm -rf "$FX"; mkdir -p "$FX/gh" "$FX/coord"; }

# The stuck pair: runner #100 carried coord:downstream-of=qontinui-schemas#50, and
# coord stripped it after #50 fast-forward landed (CLOSED, merged_at null,
# coord:landed, land comment). Both pins are still OLD.
setup_base() {
  new_fx "$1"
  gh_fx "repos/$SC/pulls/50" '{"number":50,"state":"closed","merged_at":null,"merge_commit_sha":null,"closed_at":"2026-09-10T00:00:00Z","base":{"ref":"main"},"labels":[{"name":"coord:landed"}]}'
  gh_fx "repos/$R/pulls/100" "{\"number\":100,\"state\":\"open\",\"head\":{\"sha\":\"$HEAD\",\"ref\":\"agent/x\",\"repo\":{\"full_name\":\"$R\"}},\"base\":{\"ref\":\"main\"},\"labels\":[]}"
  gh_fx "repos/$R/issues/100/events?per_page=100" '[{"event":"labeled","label":{"name":"coord:downstream-of=qontinui-schemas#50"}},{"event":"unlabeled","actor":{"login":"qontinui-merge-orchestrator[bot]"},"label":{"name":"coord:downstream-of=qontinui-schemas#50"}}]'
  gh_fx "repos/$SC/issues/50/comments?per_page=100" '[{"user":{"login":"someone"},"body":"lgtm"},{"user":{"login":"qontinui-merge-orchestrator[bot]"},"body":"✅ **Landed on `main` by coord** as `aaaaaaaaa` (rebase fast-forward)."}]'
  gh_fx "repos/$SC/commits/aaaaaaaaa" "{\"sha\":\"$A\"}"
  gh_fx "repos/$SC/commits/main" "{\"sha\":\"$K\"}"
  gh_fx "repos/$SC/compare/$A...main" '{"status":"ahead"}'
  gh_fx "repos/$R/commits/main" "{\"sha\":\"$MAIN\"}"
  gh_fx "repos/$R/contents/.github/sibling-pins.conf?ref=$MAIN" "$(conf_json "$OLD")"
  gh_fx "repos/$R/contents/.github/sibling-pins.conf?ref=$HEAD" "$(conf_json "$OLD")"
  gh_fx "repos/$SC/compare/$A...$OLD" '{"status":"behind"}'
  gh_fx "repos/$R/issues/100/comments?per_page=100" '[]'
}

LAST=""
expect_decide() { # name action reason-prefix
  local out act rsn
  out="$(SPF_FIXTURES="$FX" SPF_KILL_SWITCH="${KILL:-}" bash "$SUT" decide 100 50 2>"$FX/stderr")"
  act="$(jq -r .action <<<"$out" 2>/dev/null)"
  rsn="$(jq -r .reason <<<"$out" 2>/dev/null)"
  LAST="$out"
  if [ "$act" = "$2" ] && [[ "$rsn" == "$3"* ]]; then
    ok "$1"
  else
    bad "$1" "want $2/$3* got action=$act reason=$rsn; stderr: $(tr '\n' ' ' <"$FX/stderr")"
  fi
}
expect_field() { # name jq-filter expected
  local got
  got="$(jq -r "$2" <<<"$LAST" 2>/dev/null)"
  [ "$got" = "$3" ] && ok "$1" || bad "$1" "$2 = '$got', want '$3'"
}

echo "# decide"

setup_base stuck
expect_decide "stuck pair (form 2 stripped, coord:landed not merged, old pin, no claim) -> FOLLOW" FOLLOW "$SC#50 landed"
expect_field "  ...pins to the land commit A" .a "$A"
expect_field "  ...mode FOLLOW" .mode FOLLOW
expect_field "  ...label no longer present" .label_present false

setup_base laterk
expect_decide "schemas main carries a later commit K -> still FOLLOW" FOLLOW ""
expect_field "  ...pin target is A, never schemas main's head K" .a "$A"

setup_base form1
gh_fx "repos/$R/issues/100/events?per_page=100" '[]'
gh_fx "repos/$SC/pulls/50" '{"number":50,"state":"closed","merged_at":null,"closed_at":"2026-09-10T00:00:00Z","base":{"ref":"main"},"labels":[{"name":"coord:landed"},{"name":"coord:upstream-of=qontinui/qontinui-runner#100"}]}'
expect_decide "form 1 on the schemas PR (owner-qualified) -> FOLLOW" FOLLOW ""

setup_base merged
gh_fx "repos/$R/issues/100/events?per_page=100" '[]'
gh_fx "repos/$R/pulls/100" "{\"number\":100,\"state\":\"open\",\"head\":{\"sha\":\"$HEAD\",\"ref\":\"agent/x\",\"repo\":{\"full_name\":\"$R\"}},\"base\":{\"ref\":\"main\"},\"labels\":[{\"name\":\"coord:downstream-of=qontinui-schemas#50\"}]}"
gh_fx "repos/$SC/pulls/50" "{\"number\":50,\"state\":\"closed\",\"merged_at\":\"2026-09-10T00:00:00Z\",\"merge_commit_sha\":\"$A\",\"closed_at\":\"2026-09-10T00:00:00Z\",\"base\":{\"ref\":\"main\"},\"labels\":[]}"
expect_decide "partner MERGED (not ff-landed), form-2 label still present -> FOLLOW" FOLLOW ""
expect_field "  ...A is merge_commit_sha" .a "$A"
expect_field "  ...label_present true (the push job removes it)" .label_present true

setup_base phantom
gh_fx "repos/$SC/issues/50/comments?per_page=100" '[]'
gh_fx "repos/$SC/commits?sha=main&until=2026-09-10T00:00:00Z&per_page=1" "[{\"sha\":\"$A\"}]"
expect_decide "coord:landed with no land comment (empty-diff land) -> A from main at closed_at -> FOLLOW" FOLLOW ""

setup_base open
gh_fx "repos/$SC/pulls/50" '{"number":50,"state":"open","merged_at":null,"base":{"ref":"main"},"labels":[]}'
expect_decide "partner still open -> SKIP" SKIP partner-not-landed

setup_base abandoned
gh_fx "repos/$SC/pulls/50" '{"number":50,"state":"closed","merged_at":null,"closed_at":"2026-09-10T00:00:00Z","base":{"ref":"main"},"labels":[]}'
expect_decide "partner closed, unlabelled, unmerged -> SKIP" SKIP partner-abandoned

setup_base offmain
gh_fx "repos/$SC/pulls/50" "{\"number\":50,\"state\":\"closed\",\"merged_at\":\"2026-09-10T00:00:00Z\",\"merge_commit_sha\":\"$A\",\"base\":{\"ref\":\"feature\"},\"labels\":[]}"
expect_decide "partner merged into a non-main base -> SKIP" SKIP partner-not-on-main

setup_base trailer
gh_fx "repos/$R/contents/.github/sibling-pins.conf?ref=$HEAD" "$(conf_json "$A")"
expect_decide "already followed (trailer commit pinned A) -> SKIP contained" SKIP contained

setup_base atmain
gh_fx "repos/$R/contents/.github/sibling-pins.conf?ref=$HEAD" "$(conf_json "$K")"
gh_fx "repos/$SC/compare/$A...$K" '{"status":"ahead"}'
expect_decide "pin already at schemas main's head -> SKIP contained" SKIP contained

setup_base handrepin
gh_fx "repos/$R/contents/.github/sibling-pins.conf?ref=$HEAD" "$(conf_json "$NEWER")"
gh_fx "repos/$SC/compare/$A...$NEWER" '{"status":"ahead"}'
expect_decide "hand re-pin already contains A (trailer squashed away) -> SKIP contained" SKIP contained

setup_base mergeonly
gh_fx "repos/$R/contents/.github/sibling-pins.conf?ref=$MAIN" "$(conf_json "$M2")"
gh_fx "repos/$SC/compare/$A...$M2" '{"status":"ahead"}'
expect_decide "PR head pin lacks A but runner main's pin contains it -> FOLLOW" FOLLOW ""
expect_field "  ...mode MERGE_ONLY" .mode MERGE_ONLY

setup_base claimbranch
coord_fx branch_name agent/x 200 '{"holder":{"machine_id":"m"},"last_release":null}'
expect_decide "live branch_name claim -> SKIP" SKIP live-claim:branch_name

setup_base claimciwait
coord_fx ci_wait "qontinui-runner#100" 200 '{"holder":{"machine_id":"m"},"last_release":null}'
expect_decide "live ci_wait claim (<repo-name>#<n>) -> SKIP" SKIP live-claim:ci_wait

setup_base claimciwaitfull
coord_fx ci_wait "qontinui/qontinui-runner#100" 200 '{"holder":{"machine_id":"m"},"last_release":null}'
expect_decide "live ci_wait claim (<owner>/<name>#<n>) -> SKIP" SKIP live-claim:ci_wait

setup_base claimrepobranch
coord_fx repo_branch "qontinui-runner:agent/x" 200 '{"holder":{"machine_id":"m"},"last_release":null}'
expect_decide "live repo_branch claim -> SKIP" SKIP live-claim:repo_branch

setup_base claim500
coord_fx branch_name agent/x 500 'oops'
expect_decide "claim read non-200 -> UNKNOWN" UNKNOWN "claim read"

setup_base claimjunk
coord_fx branch_name agent/x 200 'not json'
expect_decide "claim read unparseable -> UNKNOWN" UNKNOWN "claim read"

setup_base claim401
coord_fx ci_wait "qontinui-runner#100" 401 '{"error":"unauthorized"}'
expect_decide "claim read 401 (auth flag armed) -> UNKNOWN" UNKNOWN "claim read"
grep -q COORD_CLAIMS_READ_TOKEN "$FX/stderr" && ok "  ...names COORD_CLAIMS_READ_TOKEN" || bad "  ...names COORD_CLAIMS_READ_TOKEN" "$(cat "$FX/stderr")"

setup_base fork
gh_fx "repos/$R/pulls/100" "{\"number\":100,\"state\":\"open\",\"head\":{\"sha\":\"$HEAD\",\"ref\":\"agent/x\",\"repo\":{\"full_name\":\"someone/qontinui-runner\"}},\"labels\":[]}"
expect_decide "fork PR -> SKIP" SKIP fork-pr

setup_base nopin
gh_fx "repos/$R/contents/.github/sibling-pins.conf?ref=$MAIN" "$(jq -cn --arg c "$(printf 'qontinui/ui-bridge %s\n' "$NEWER" | base64 -w0)" '{content:$c}')"
expect_decide "runner main carries no schemas pin (before Phase 3) -> SKIP" SKIP no-pin

setup_base noconf
gh_fx "repos/$R/contents/.github/sibling-pins.conf?ref=$MAIN" "__404__"
expect_decide "runner main has no pin file at all -> SKIP" SKIP no-pin

setup_base kill
KILL=off expect_decide "kill switch SCHEMAS_PAIR_FOLLOW=off -> SKIP" SKIP kill-switch

setup_base trailing
gh_fx "repos/$R/issues/100/events?per_page=100" '[]'
gh_fx "repos/$R/pulls/100" "{\"number\":100,\"state\":\"open\",\"head\":{\"sha\":\"$HEAD\",\"ref\":\"agent/x\",\"repo\":{\"full_name\":\"$R\"}},\"base\":{\"ref\":\"main\"},\"labels\":[{\"name\":\"coord:upstream-of=qontinui-schemas#50\"}]}"
expect_decide "runner-leads (trailing) declaration -> SKIP" SKIP trailing-declaration

setup_base nodecl
gh_fx "repos/$R/issues/100/events?per_page=100" '[]'
expect_decide "no declaration pairing the two -> SKIP" SKIP no-declaration

setup_base unresolvable
gh_fx "repos/$SC/issues/50/comments?per_page=100" '[]'
gh_fx "repos/$SC/commits?sha=main&until=2026-09-10T00:00:00Z&per_page=1" '[]'
expect_decide "land commit A unresolvable -> UNKNOWN" UNKNOWN land-commit-unresolvable

setup_base notonmain
gh_fx "repos/$SC/compare/$A...main" '{"status":"diverged"}'
expect_decide "resolved A is not on schemas main -> UNKNOWN" UNKNOWN land-commit-unresolvable

setup_base prreaderr
gh_fx "repos/$R/pulls/100" "__ERR__"
expect_decide "runner PR unreadable -> UNKNOWN" UNKNOWN "read $R#100"

setup_base refused
gh_fx "repos/$R/issues/100/comments?per_page=100" "[{\"user\":{\"login\":\"github-actions[bot]\"},\"body\":\"needs a human <!-- schemas-pair-follow:refused a=$A -->\"}]"
expect_decide "already refused for this land commit -> SKIP (no re-refusal every cycle)" SKIP refused-awaiting-human

setup_base refusedother
gh_fx "repos/$R/issues/100/comments?per_page=100" "[{\"user\":{\"login\":\"github-actions[bot]\"},\"body\":\"<!-- schemas-pair-follow:refused a=$K -->\"},{\"user\":{\"login\":\"an-author\"},\"body\":\"<!-- schemas-pair-follow:refused a=$A -->\"}]"
expect_decide "refusal marker for another commit, or not posted by the bot -> still FOLLOW" FOLLOW ""

setup_base stacked
gh_fx "repos/$R/pulls/100" "{\"number\":100,\"state\":\"open\",\"head\":{\"sha\":\"$HEAD\",\"ref\":\"agent/x\",\"repo\":{\"full_name\":\"$R\"}},\"base\":{\"ref\":\"agent/parent\"},\"labels\":[]}"
expect_decide "stacked runner PR (base is not main) -> SKIP" SKIP pr-not-on-main

setup_base withdrawn
gh_fx "repos/$R/issues/100/events?per_page=100" '[{"event":"labeled","label":{"name":"coord:downstream-of=qontinui-schemas#50"}},{"event":"unlabeled","actor":{"login":"an-author"},"label":{"name":"coord:downstream-of=qontinui-schemas#50"}}]'
expect_decide "label withdrawn by the author (not a coord strip) -> SKIP" SKIP no-declaration

# TRANSIENT (finding ed052f9c): a read that ran out of retries on a 5xx /
# timeout / 429 is TRANSIENT, not UNKNOWN — GitHub did not answer. __TRN__ is
# gh_get's post-retry transient outcome; the retry loop itself is exercised
# against a stubbed `gh` further down.
setup_base trnevents
gh_fx "repos/$R/issues/100/events?per_page=100" "__TRN__"
expect_decide "events read transient after retries -> TRANSIENT (not UNKNOWN)" TRANSIENT "GitHub transient: read $R#100 events"

setup_base trncompare
gh_fx "repos/$SC/compare/$A...$OLD" "__TRN__"
expect_decide "compare transient (through contains' rc 3) -> TRANSIENT" TRANSIENT "GitHub transient:"

setup_base trnland
gh_fx "repos/$SC/issues/50/comments?per_page=100" "__TRN__"
expect_decide "land-comment read transient (through land_commit) -> TRANSIENT" TRANSIENT "GitHub transient: land-commit-unresolvable"

setup_base trnmain
gh_fx "repos/$R/commits/main" "__TRN__"
expect_decide "runner main read transient (piped read) -> TRANSIENT" TRANSIENT "GitHub transient:"

setup_base trnconf
gh_fx "repos/$R/contents/.github/sibling-pins.conf?ref=$HEAD" "__TRN__"
expect_decide "PR head conf read transient (rc through conf_at) -> TRANSIENT" TRANSIENT "GitHub transient:"

# A genuine UNKNOWN stays UNKNOWN: every read succeeded, the state is undecidable.
setup_base unkcompare
gh_fx "repos/$SC/compare/$A...$OLD" '{"status":"weird"}'
expect_decide "compare answered an unrecognised status (reads succeeded) -> still UNKNOWN" UNKNOWN "containment"

echo "# scan"
new_fx scan
gh_fx "repos/$R/pulls?state=open&per_page=100&page=1" '[{"number":100,"created_at":"2026-09-01T00:00:00Z","labels":[]},{"number":101,"created_at":"2026-09-05T00:00:00Z","labels":[{"name":"coord:downstream-of=qontinui/qontinui-schemas#60"}]},{"number":102,"created_at":"2026-09-06T00:00:00Z","labels":[]},{"number":103,"created_at":"2026-09-06T00:00:00Z","labels":[]}]'
gh_fx "repos/$R/issues/100/events?per_page=100" '[]'
gh_fx "repos/$R/issues/101/events?per_page=100" '[]'
gh_fx "repos/$R/issues/102/events?per_page=100" '[{"event":"unlabeled","actor":{"login":"qontinui-merge-orchestrator[bot]"},"label":{"name":"coord:downstream-of=qontinui-schemas#70"}}]'
gh_fx "repos/$R/issues/103/events?per_page=100" '[{"event":"unlabeled","actor":{"login":"an-author"},"label":{"name":"coord:downstream-of=qontinui-schemas#80"}}]'
gh_fx "repos/$SC/pulls?state=closed&sort=updated&direction=desc&per_page=100&page=1" '[{"number":52,"updated_at":"2026-09-11T00:00:00Z","labels":[{"name":"coord:upstream-of=qontinui-runner#999"}]},{"number":50,"updated_at":"2026-09-10T00:00:00Z","labels":[{"name":"coord:landed"},{"name":"coord:upstream-of=qontinui-runner#100"}]},{"number":51,"updated_at":"2026-08-01T00:00:00Z","labels":[{"name":"coord:upstream-of=qontinui-runner#100"}]}]'
got="$(SPF_FIXTURES="$FX" bash "$SUT" scan 2>"$FX/stderr" | tr '\n' ';')"
[ "$got" = "100 50;101 60;102 70;" ] && ok "scan: form 1 in window + form 2 labelled + form 2 stripped by coord; non-open, pre-window and author-withdrawn excluded" || bad "scan candidates" "got '$got'; stderr: $(cat "$FX/stderr")"
got="$(SPF_FIXTURES="$FX" SPF_KILL_SWITCH=off bash "$SUT" scan 2>/dev/null | tr '\n' ';')"
[ -z "$got" ] && ok "scan: kill switch -> no candidates" || bad "scan kill switch" "got '$got'"
gh_fx "repos/$R/pulls?state=open&per_page=100&page=1" "__ERR__"
rc=0; SPF_FIXTURES="$FX" bash "$SUT" scan >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 3 ] && ok "scan: unreadable PR list (non-transient) fails red, exit 3" || bad "scan: unreadable PR list must exit 3" "rc=$rc"
gh_fx "repos/$R/pulls?state=open&per_page=100&page=1" "__TRN__"
rc=0; SPF_FIXTURES="$FX" bash "$SUT" scan >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 75 ] && ok "scan: PR list transient after retries -> exit 75 (TRANSIENT)" || bad "scan: transient PR list must exit 75" "rc=$rc"
gh_fx "repos/$R/pulls?state=open&per_page=100&page=1" '[{"number":100,"created_at":"2026-09-01T00:00:00Z","labels":[]}]'
gh_fx "repos/$R/issues/100/events?per_page=100" "__TRN__"
rc=0; SPF_FIXTURES="$FX" bash "$SUT" scan >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 75 ] && ok "scan: per-PR events transient (inside the piped group) -> exit 75" || bad "scan: transient events must exit 75" "rc=$rc"

# A page of open PRs BIGGER THAN MAX_ARG_STRLEN (128 KiB). The accumulator used
# `jq --argjson c "$chunk"`, which hands the page to execve as ONE argument —
# and Linux caps a single argument at 128 KiB no matter how much ARG_MAX room is
# left. The real listing was 636 KB for 30 open PRs, so the scheduled lane died
# with `jq: Argument list too long` (exit 126) on every run from
# 2026-09-14T17:19Z. The fixtures were all a few hundred bytes, which is exactly
# why 85 passing tests said nothing about it.
#
# The padding is a field jq never reads, so the ONLY thing this case can fail on
# is the size. It must stay well over 128 KiB, and the page must stay UNDER 100
# entries so the loop does not ask for a page 2 this fixture root has no answer
# for: 99 PRs x ~1.6 KB ~= 160 KB.
new_fx bigscan
{
  printf '['
  for i in $(seq 1 99); do
    [ "$i" -gt 1 ] && printf ','
    printf '{"number":%d,"created_at":"2026-09-01T00:00:00Z","labels":[],"_pad":"%s"}' \
      "$((1000 + i))" "$(printf 'x%.0s' $(seq 1 1600))"
  done
  printf ']'
} >"$FX/gh/$(fxname "repos/$R/pulls?state=open&per_page=100&page=1")"
bytes="$(wc -c <"$FX/gh/$(fxname "repos/$R/pulls?state=open&per_page=100&page=1")")"
[ "$bytes" -gt 131072 ] || bad "bigscan fixture is only $bytes bytes — under MAX_ARG_STRLEN, so it cannot reproduce the defect"
for i in $(seq 1001 1099); do
  gh_fx "repos/$R/issues/$i/events?per_page=100" '[]'
done
gh_fx "repos/$SC/pulls?state=closed&sort=updated&direction=desc&per_page=100&page=1" '[{"number":50,"updated_at":"2026-09-10T00:00:00Z","labels":[{"name":"coord:upstream-of=qontinui-runner#1001"}]}]'
if got="$(SPF_FIXTURES="$FX" bash "$SUT" scan 2>"$FX/stderr")"; then
  [ "$got" = "1001 50" ] \
    && ok "scan: a ${bytes}-byte page (> MAX_ARG_STRLEN) still accumulates" \
    || bad "scan: big page produced the wrong candidates" "got '$got'"
else
  bad "scan: a ${bytes}-byte page must not blow the argv limit" "stderr: $(tr '\n' ' ' <"$FX/stderr")"
fi

echo "# compute + push (local git)"

# git_setup NAME VARIANT
#   plain     : agent/x adds feature.txt; main adds a src.txt line; both pins OLD
#   pinmoved  : main ALSO moved the schemas pin (to NEWER) and the ui-bridge pin after agent/x branched
#   conflict  : agent/x and main edit the same src.txt line differently
#   mainpin   : main's pin is already M2, which contains A
git_setup() {
  G="$TMP/git-$1"
  rm -rf "$G"
  mkdir -p "$G"
  local w="$G/work"
  git init -q -b main "$w"
  git -C "$w" config user.email t@t
  git -C "$w" config user.name t
  mkdir -p "$w/.github"
  printf '# pins\nqontinui/ui-bridge %s\nqontinui/qontinui-schemas %s\n' "$NEWER" "$OLD" >"$w/.github/sibling-pins.conf"
  printf 'version = 4\n\n[[package]]\nname = "qontinui-types"\nversion = "1.9.0"\n\n[[package]]\nname = "serde"\nversion = "1.0.0"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\nchecksum = "abc"\n' >"$w/Cargo.lock"
  printf 'line one\n' >"$w/src.txt"
  git -C "$w" add -A && git -C "$w" commit -qm base
  git -C "$w" checkout -q -b agent/x
  if [ "$2" = conflict ]; then printf 'branch edit\n' >"$w/src.txt"; else printf 'feature\n' >"$w/feature.txt"; fi
  git -C "$w" add -A && git -C "$w" commit -qm feature
  GHEAD="$(git -C "$w" rev-parse HEAD)"
  git -C "$w" checkout -q main
  case "$2" in
    conflict) printf 'main edit\n' >"$w/src.txt" ;;
    pinmoved) printf 'line two\n' >>"$w/src.txt"
      printf '# pins\nqontinui/ui-bridge %s\nqontinui/qontinui-schemas %s\n' "$K" "$NEWER" >"$w/.github/sibling-pins.conf" ;;
    mainpin) printf '# pins\nqontinui/ui-bridge %s\nqontinui/qontinui-schemas %s\n' "$NEWER" "$M2" >"$w/.github/sibling-pins.conf" ;;
    *) printf 'line two\n' >>"$w/src.txt" ;;
  esac
  git -C "$w" add -A && git -C "$w" commit -qm "main moves"
  GMAIN="$(git -C "$w" rev-parse HEAD)"
  git init -q --bare "$G/remote.git"
  git -C "$G/remote.git" config uploadpack.allowAnySHA1InWant true
  git -C "$G/remote.git" symbolic-ref HEAD refs/heads/main
  git -C "$w" push -q "$G/remote.git" main agent/x
  git clone -q "$G/remote.git" "$G/compute"
  git -C "$G/compute" checkout -q --detach "$GHEAD"
  jq -n --arg a "$A" --arg h "$GHEAD" --arg m "$GMAIN" \
    '{pr:100, partner:50, action:"FOLLOW", a:$a, head_sha:$h, main_sha:$m, head_ref:"agent/x", mode:"FOLLOW", label_present:false}' >"$G/decide.json"
  new_fx "git-$1"
  gh_fx "repos/$SC/compare/$A...$OLD" '{"status":"behind"}'
  gh_fx "repos/$SC/compare/$A...$NEWER" '{"status":"behind"}'
  gh_fx "repos/$SC/compare/$A...$M2" '{"status":"ahead"}'
  gh_fx "repos/$R/issues/100/comments?per_page=100" '[]'
  gh_fx "repos/$R/pulls/100" "{\"number\":100,\"state\":\"open\",\"head\":{\"sha\":\"$GHEAD\",\"ref\":\"agent/x\",\"repo\":{\"full_name\":\"$R\"}},\"base\":{\"ref\":\"main\"},\"labels\":[]}"
}
spf_git() { SPF_FIXTURES="$FX" SPF_LOCK_CMD="${LOCK_CMD:-sed -i 's/^version = \"1.9.0\"$/version = \"2.0.0\"/' Cargo.lock}" SPF_FETCH_URL="file://$G/remote.git" SPF_PUSH_URL="file://$G/remote.git" SPF_FETCH_FILTER="" bash "$SUT" "$@"; }
remote_tip() { git -C "$G/remote.git" rev-parse refs/heads/agent/x; }

# FOLLOW, end to end.
git_setup follow plain
mp="$(spf_git merge-and-pin "$G/compute" "$G/decide.json" 2>"$FX/stderr")"
grep -qx "MODE=FOLLOW" <<<"$mp" && ok "merge-and-pin: stale pin -> MODE=FOLLOW" || bad "merge-and-pin FOLLOW" "$mp $(cat "$FX/stderr")"
lc="$(spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW 2>"$FX/stderr")" && ok "lock-and-commit FOLLOW" || bad "lock-and-commit FOLLOW" "$(cat "$FX/stderr")"
pr="$(spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>"$FX/stderr")"
case "$pr" in RESULT=PUSHED*) ok "push: verified bundle pushed with lease" ;; *) bad "push FOLLOW" "$pr $(cat "$FX/stderr")" ;; esac
tip="$(remote_tip)"
[ "$(git -C "$G/remote.git" show "$tip:.github/sibling-pins.conf" | awk '$1=="qontinui/qontinui-schemas"{print $2}')" = "$A" ] && ok "  ...remote branch now pins A" || bad "  ...remote pin"
git -C "$G/remote.git" show "$tip:Cargo.lock" | grep -qx 'version = "2.0.0"' && ok "  ...Cargo.lock moved in the same commit" || bad "  ...lock"
git -C "$G/remote.git" log -1 --format=%B "$tip" | grep -qx "Schemas-Pair-Follow: $SC#50" && ok "  ...pin commit carries the provenance trailer" || bad "  ...trailer"
[ "$(git -C "$G/remote.git" rev-list --parents -n 1 "$tip^" | wc -w)" -eq 3 ] && ok "  ...main was merged first" || bad "  ...merge commit"
grep -q "^POST repos/$R/issues/100/comments" "$FX/writes.log" 2>/dev/null && ok "  ...one explanatory comment" || bad "  ...comment"

# Idempotence at the script level: a second decide sees the pushed pin as contained.
setup_base idem
gh_fx "repos/$R/contents/.github/sibling-pins.conf?ref=$HEAD" "$(conf_json "$A")"
expect_decide "re-run after the push -> SKIP contained (no re-push)" SKIP contained

# main's pin moved since the PR branched: the merge takes main's line, the pin commit rewrites it, and a rebase onto main is clean.
git_setup pinmoved pinmoved
mp="$(spf_git merge-and-pin "$G/compute" "$G/decide.json" 2>"$FX/stderr")"
grep -qx "MODE=FOLLOW" <<<"$mp" && ok "pin moved on main -> merge then FOLLOW" || bad "pinmoved merge-and-pin" "$mp $(cat "$FX/stderr")"
spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW >/dev/null 2>"$FX/stderr" || bad "pinmoved lock-and-commit" "$(cat "$FX/stderr")"
pr="$(spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>"$FX/stderr")"
case "$pr" in RESULT=PUSHED*) ok "  ...pushed" ;; *) bad "pinmoved push" "$pr $(cat "$FX/stderr")" ;; esac
git clone -q "$G/remote.git" "$G/rebase" && git -C "$G/rebase" config user.email t@t && git -C "$G/rebase" config user.name t
git -C "$G/rebase" checkout -q agent/x
if git -C "$G/rebase" rebase -q origin/main >/dev/null 2>&1; then ok "  ...the followed branch rebases cleanly onto main"; else bad "  ...rebase onto main conflicts"; fi
[ "$(awk '$1=="qontinui/ui-bridge"{print $2}' "$G/rebase/.github/sibling-pins.conf")" = "$K" ] && ok "  ...main's other pin moves survive" || bad "  ...ui-bridge pin lost"

# Merge conflict: refuse, nothing committed.
git_setup conflict conflict
mp="$(spf_git merge-and-pin "$G/compute" "$G/decide.json" 2>"$FX/stderr")"
grep -qx "REASON=merge-conflict" <<<"$mp" && ok "merge of main conflicts -> SKIP merge-conflict" || bad "conflict" "$mp $(cat "$FX/stderr")"
[ "$(git -C "$G/compute" rev-parse HEAD)" = "$GHEAD" ] && [ -z "$(git -C "$G/compute" status --porcelain)" ] && ok "  ...worktree left clean at the head" || bad "  ...worktree not clean"

# main's pin already contains A: merge-only.
git_setup mergeonly mainpin
mp="$(spf_git merge-and-pin "$G/compute" "$G/decide.json" 2>"$FX/stderr")"
grep -qx "MODE=MERGE_ONLY" <<<"$mp" && ok "main's pin contains A -> MODE=MERGE_ONLY" || bad "merge-only" "$mp $(cat "$FX/stderr")"
spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" MERGE_ONLY >/dev/null 2>"$FX/stderr" || bad "merge-only lock-and-commit" "$(cat "$FX/stderr")"
pr="$(spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>"$FX/stderr")"
case "$pr" in RESULT=PUSHED*) ok "  ...merge commit alone pushed" ;; *) bad "merge-only push" "$pr $(cat "$FX/stderr")" ;; esac

# Head moved before the push: ABORT, remote untouched.
git_setup moved plain
spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>&1
spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW >/dev/null 2>&1
gh_fx "repos/$R/pulls/100" "{\"number\":100,\"state\":\"open\",\"head\":{\"sha\":\"$HEAD\",\"ref\":\"agent/x\",\"repo\":{\"full_name\":\"$R\"}},\"base\":{\"ref\":\"main\"},\"labels\":[]}"
before="$(remote_tip)"
pr="$(spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>"$FX/stderr")"
case "$pr" in RESULT=ABORT\ head-moved*) ok "head moved before push -> ABORT" ;; *) bad "head moved" "$pr $(cat "$FX/stderr")" ;; esac
[ "$(remote_tip)" = "$before" ] && ok "  ...nothing pushed" || bad "  ...remote moved"

# The lease: the API still shows the old head but the branch actually moved -> refused, not clobbered.
git_setup lease plain
spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>&1
spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW >/dev/null 2>&1
git -C "$G/work" checkout -q agent/x && printf 'author pushed\n' >"$G/work/author.txt" && git -C "$G/work" add -A && git -C "$G/work" commit -qm author && git -C "$G/work" push -q "$G/remote.git" agent/x
authored="$(remote_tip)"
pr="$(spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>"$FX/stderr")"
case "$pr" in RESULT=ABORT\ lease-rejected*) ok "branch moved under a stale API read -> lease rejects -> ABORT" ;; *) bad "lease" "$pr $(cat "$FX/stderr")" ;; esac
[ "$(remote_tip)" = "$authored" ] && ok "  ...the author's commit survives" || bad "  ...author commit clobbered"

# A still-present form-2 label is removed before the push.
git_setup label plain
spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>&1
spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW >/dev/null 2>&1
gh_fx "repos/$R/pulls/100" "{\"number\":100,\"state\":\"open\",\"head\":{\"sha\":\"$GHEAD\",\"ref\":\"agent/x\",\"repo\":{\"full_name\":\"$R\"}},\"base\":{\"ref\":\"main\"},\"labels\":[{\"name\":\"coord:downstream-of=qontinui-schemas#50\"},{\"name\":\"unrelated\"}]}"
pr="$(spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>"$FX/stderr")"
grep -q "^DELETE repos/$R/issues/100/labels/coord%3Adownstream-of%3Dqontinui-schemas%2350" "$FX/writes.log" 2>/dev/null && ok "form-2 label still present -> removed before the push" || bad "label removal" "$(cat "$FX/writes.log" 2>/dev/null) $pr"
grep -q "labels/unrelated" "$FX/writes.log" 2>/dev/null && bad "  ...an unrelated label was removed" || ok "  ...unrelated labels untouched"

# A bundle touching anything beyond the conf and Cargo.lock is refused by the push job.
git_setup scope plain
spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>&1
spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW >/dev/null 2>&1
printf 'smuggled\n' >>"$G/compute/feature.txt"
git -C "$G/compute" -c user.email=t@t -c user.name=t commit -qam "Schemas-Pair-Follow: $SC#50"
git -C "$G/compute" bundle create -q "$G/out/pair-follow.bundle" "$GHEAD..HEAD" 2>/dev/null || git -C "$G/compute" bundle create "$G/out/pair-follow.bundle" "$GHEAD..HEAD" >/dev/null 2>&1
jq --arg n "$(git -C "$G/compute" rev-parse HEAD)" '.new_sha = $n' "$G/out/meta.json" >"$G/out/m2" && mv "$G/out/m2" "$G/out/meta.json"
before="$(remote_tip)"
if spf_git push "$G/decide.json" "$G/out" "$G/verify" >/dev/null 2>"$FX/stderr"; then bad "extra file in the patch must be refused"; else grep -q patch-scope "$FX/stderr" && ok "patch touching a file beyond the conf and Cargo.lock -> refused" || bad "scope refusal reason" "$(cat "$FX/stderr")"; fi
[ "$(remote_tip)" = "$before" ] && ok "  ...nothing pushed" || bad "  ...remote moved"

# A forged merge commit (not git's own merge of head and main) is refused.
git_setup forged plain
spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>&1
spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW >/dev/null 2>&1
git -C "$G/compute" checkout -q --detach "$GHEAD"
printf 'evil\n' >"$G/compute/evil.txt" && git -C "$G/compute" add evil.txt
tree="$(git -C "$G/compute" write-tree)"
fm="$(git -C "$G/compute" -c user.email=t@t -c user.name=t commit-tree "$tree" -p "$GHEAD" -p "$GMAIN" -m merge)"
git -C "$G/compute" reset -q --hard "$fm"
printf '# pins\nqontinui/ui-bridge %s\nqontinui/qontinui-schemas %s\n' "$NEWER" "$A" >"$G/compute/.github/sibling-pins.conf"
git -C "$G/compute" -c user.email=t@t -c user.name=t commit -qam "pin" -m "Schemas-Pair-Follow: $SC#50"
git -C "$G/compute" bundle create -q "$G/out/pair-follow.bundle" "$GHEAD..HEAD" 2>/dev/null || git -C "$G/compute" bundle create "$G/out/pair-follow.bundle" "$GHEAD..HEAD" >/dev/null 2>&1
jq --arg n "$(git -C "$G/compute" rev-parse HEAD)" '.new_sha = $n' "$G/out/meta.json" >"$G/out/m2" && mv "$G/out/m2" "$G/out/meta.json"
if spf_git push "$G/decide.json" "$G/out" "$G/verify" >/dev/null 2>"$FX/stderr"; then bad "forged merge commit must be refused"; else grep -q "not git's merge" "$FX/stderr" && ok "forged merge commit (extra file hidden in the merge) -> refused" || bad "forged merge reason" "$(cat "$FX/stderr")"; fi

# The artifact is untrusted: a forged meta.json cannot redirect the push.
git_setup forgedmeta plain
spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>&1
spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW >/dev/null 2>&1
jq '. + {pr: 999, head_ref: "main", head_sha: "'"$GMAIN"'", main_sha: "'"$GHEAD"'", mode: "MERGE_ONLY"}' "$G/out/meta.json" >"$G/out/m2" && mv "$G/out/m2" "$G/out/meta.json"
mainbefore="$(git -C "$G/remote.git" rev-parse refs/heads/main)"
pr="$(spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>"$FX/stderr")"
case "$pr" in RESULT=PUSHED*) ok "forged artifact meta (pr/head_ref/head/main/mode) is ignored; targets come from the plan item" ;; *) bad "forged meta" "$pr $(cat "$FX/stderr")" ;; esac
[ "$(git -C "$G/remote.git" rev-parse refs/heads/main)" = "$mainbefore" ] && ok "  ...runner main untouched" || bad "  ...main moved"

# A bundle that does not descend from the trusted head (built on main) is refused.
git_setup offhead plain
git -C "$G/compute" checkout -q --detach "$GMAIN"
printf '# pins\nqontinui/ui-bridge %s\nqontinui/qontinui-schemas %s\n' "$NEWER" "$A" >"$G/compute/.github/sibling-pins.conf"
git -C "$G/compute" -c user.email=t@t -c user.name=t commit -qam pin -m "Schemas-Pair-Follow: $SC#50"
mkdir -p "$G/out" && git -C "$G/compute" bundle create -q "$G/out/pair-follow.bundle" "$GMAIN..HEAD" 2>/dev/null || git -C "$G/compute" bundle create "$G/out/pair-follow.bundle" "$GMAIN..HEAD" >/dev/null 2>&1
jq -n --arg n "$(git -C "$G/compute" rev-parse HEAD)" '{new_sha:$n}' >"$G/out/meta.json"
if spf_git push "$G/decide.json" "$G/out" "$G/verify" >/dev/null 2>"$FX/stderr"; then bad "bundle not descending from the trusted head must be refused"; else grep -q patch-scope "$FX/stderr" && ok "bundle not descending from the trusted head -> refused" || bad "offhead reason" "$(cat "$FX/stderr")"; fi

# A pin commit that pins anything other than exactly A is refused.
git_setup wrongpin plain
LOCK_CMD="printf '# pins\nqontinui/ui-bridge %s\nqontinui/qontinui-schemas %s\n' $NEWER $K > .github/sibling-pins.conf" spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>&1
LOCK_CMD="printf '# pins\nqontinui/ui-bridge %s\nqontinui/qontinui-schemas %s\n' $NEWER $K > .github/sibling-pins.conf" spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW >/dev/null 2>&1
if spf_git push "$G/decide.json" "$G/out" "$G/verify" >/dev/null 2>"$FX/stderr"; then bad "a pin other than A must be refused"; else grep -q "exactly $A" "$FX/stderr" && ok "pin commit setting a pin other than A -> refused" || bad "wrong pin reason" "$(cat "$FX/stderr")"; fi

# A Cargo.lock change to a registry entry is refused.
git_setup reglock plain
spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>&1
LOCK_CMD="sed -i 's/^checksum = \"abc\"$/checksum = \"evil\"/' Cargo.lock" spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW >/dev/null 2>&1
before="$(remote_tip)"
pr="$(spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>"$FX/stderr")"; rc=$?
[ "$rc" -eq 0 ] && [ "$pr" = "RESULT=REFUSED lock-registry-change" ] && [ "$(remote_tip)" = "$before" ] && ok "Cargo.lock registry entry changed -> REFUSED (named, not red), nothing pushed" || bad "reglock" "rc=$rc $pr $(cat "$FX/stderr")"
grep -c "schemas-pair-follow:refused a=$A" "$FX/writes.log" 2>/dev/null | grep -qx 1 && ok "  ...the PR is told once, with the marker decide honours" || bad "  ...refusal comment" "$(cat "$FX/writes.log" 2>/dev/null)"
gh_fx "repos/$R/issues/100/comments?per_page=100" "[{\"user\":{\"login\":\"github-actions[bot]\"},\"body\":\"x <!-- schemas-pair-follow:refused a=$A -->\"}]"
spf_git push "$G/decide.json" "$G/out" "$G/verify" >/dev/null 2>&1
[ "$(grep -c "schemas-pair-follow:refused a=$A" "$FX/writes.log")" -eq 1 ] && ok "  ...a second refusal does not comment again" || bad "  ...duplicate refusal comment"

# The PR changed since the plan (closed, retargeted, ref changed) -> ABORT.
for variant in closed retarget; do
  git_setup "pr$variant" plain
  spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>&1
  spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW >/dev/null 2>&1
  if [ "$variant" = closed ]; then st=closed; base=main; else st=open; base=agent/parent; fi
  gh_fx "repos/$R/pulls/100" "{\"number\":100,\"state\":\"$st\",\"head\":{\"sha\":\"$GHEAD\",\"ref\":\"agent/x\",\"repo\":{\"full_name\":\"$R\"}},\"base\":{\"ref\":\"$base\"},\"labels\":[]}"
  before="$(remote_tip)"
  pr="$(spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>"$FX/stderr")"
  [ "$pr" = "RESULT=ABORT pr-changed" ] && [ "$(remote_tip)" = "$before" ] && ok "PR $variant since the plan -> ABORT, nothing pushed" || bad "pr $variant" "$pr $(cat "$FX/stderr")"
done

# A claim taken between plan and push -> ABORT at push time.
git_setup claimatpush plain
spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>&1
spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW >/dev/null 2>&1
coord_fx repo_branch "qontinui-runner:agent/x" 200 '{"holder":{"machine_id":"m"},"last_release":null}'
before="$(remote_tip)"
pr="$(spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>"$FX/stderr")"
[ "$pr" = "RESULT=ABORT live-claim:repo_branch" ] && [ "$(remote_tip)" = "$before" ] && ok "claim taken after the plan -> ABORT at push, nothing pushed" || bad "claim at push" "$pr $(cat "$FX/stderr")"
coord_fx branch_name agent/x 503 'down'
pr="$(spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>"$FX/stderr")"; rc=$?
[ "$rc" -ne 0 ] && ok "claim re-read unknown at push -> red" || bad "claim unknown at push" "$pr"

# An unsafe head ref in the plan item is refused before anything else.
git_setup badref plain
jq '.head_ref = "-delete:main"' "$G/decide.json" >"$G/d2" && mv "$G/d2" "$G/decide.json"
mkdir -p "$G/out" && jq -n --arg n "$GHEAD" '{new_sha:$n}' >"$G/out/meta.json"
if spf_git push "$G/decide.json" "$G/out" "$G/verify" >/dev/null 2>"$FX/stderr"; then bad "unsafe head ref must be refused"; else grep -q "not a safe branch name" "$FX/stderr" && ok "unsafe head ref in the plan item -> refused" || bad "badref reason" "$(cat "$FX/stderr")"; fi

# Lease rejected after the label was removed -> the label is put back.
git_setup restore plain
spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>&1
spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW >/dev/null 2>&1
gh_fx "repos/$R/pulls/100" "{\"number\":100,\"state\":\"open\",\"head\":{\"sha\":\"$GHEAD\",\"ref\":\"agent/x\",\"repo\":{\"full_name\":\"$R\"}},\"base\":{\"ref\":\"main\"},\"labels\":[{\"name\":\"coord:downstream-of=qontinui-schemas#50\"}]}"
git -C "$G/work" checkout -q agent/x && printf 'author\n' >"$G/work/a2.txt" && git -C "$G/work" add -A && git -C "$G/work" commit -qm author2 && git -C "$G/work" push -q "$G/remote.git" agent/x
pr="$(spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>"$FX/stderr")"
[ "$pr" = "RESULT=ABORT lease-rejected" ] && ok "lease rejected with the label removed -> ABORT" || bad "restore abort" "$pr $(cat "$FX/stderr")"
grep -q "^POST repos/$R/issues/100/labels -f labels\[\]=coord:downstream-of=qontinui-schemas#50" "$FX/writes.log" 2>/dev/null && ok "  ...the removed label is restored" || bad "  ...label not restored" "$(cat "$FX/writes.log" 2>/dev/null)"

# Kill switch re-checked at push time; no PAT on an https remote fails red.
git_setup pushkill plain
spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>&1
spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW >/dev/null 2>&1
pr="$(SPF_KILL_SWITCH=off spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>/dev/null)"
[ "$pr" = "RESULT=SKIP kill-switch" ] && ok "push: kill switch re-checked -> SKIP" || bad "push kill switch" "$pr"
if SPF_FIXTURES="$FX" SPF_FETCH_URL="file://$G/remote.git" SPF_FETCH_FILTER="" SPF_PUSH_TOKEN="" bash "$SUT" push "$G/decide.json" "$G/out" "$G/verify" >/dev/null 2>"$FX/stderr"; then
  bad "push without a PAT to GitHub must fail red"
else
  grep -q CLORINDE_AUTOCOMMIT_TOKEN "$FX/stderr" && ok "push: no PAT for an https remote -> red, naming CLORINDE_AUTOCOMMIT_TOKEN" || bad "no-PAT message" "$(cat "$FX/stderr")"
fi

echo "# compute + push: TRANSIENT is a named no-op, never a failed leg"
# merge-and-pin: the containment compare runs out of retries -> MODE=TRANSIENT, exit 0.
git_setup trncompute plain
gh_fx "repos/$SC/compare/$A...$OLD" '__TRN__'
mp="$(spf_git merge-and-pin "$G/compute" "$G/decide.json" 2>"$FX/stderr")"; rc=$?
[ "$rc" -eq 0 ] && grep -qx "MODE=TRANSIENT" <<<"$mp" && ok "merge-and-pin: transient compare -> MODE=TRANSIENT (exit 0, not a failed leg)" || bad "merge-and-pin transient" "rc=$rc $mp $(cat "$FX/stderr")"
grep -q '^MODE=FOLLOW\|^MODE=MERGE_ONLY' <<<"$mp" && bad "  ...a later step would run on TRANSIENT" || ok "  ...no FOLLOW / MERGE_ONLY, so no lock, commit or bundle follows"
git -C "$G/compute" checkout -q --detach "$GHEAD"
mp="$(GITHUB_ACTIONS=true spf_git merge-and-pin "$G/compute" "$G/decide.json" 2>"$FX/stderr")"
grep -q '::warning::TRANSIENT' "$FX/stderr" && ! grep -q '::warning::' <<<"$mp" && ok "  ...the warning goes to stderr, never into the MODE= stdout the workflow appends to GITHUB_OUTPUT" || bad "  ...warning stream" "$mp / $(cat "$FX/stderr")"
# A real containment UNKNOWN still fails the leg.
git_setup unkcompute plain
gh_fx "repos/$SC/compare/$A...$OLD" '__ERR__'
if spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>"$FX/stderr"; then bad "a non-transient compare failure must still fail merge-and-pin"; elif grep -q "containment unknown" "$FX/stderr"; then ok "merge-and-pin: non-transient compare failure -> still red"; else bad "merge-and-pin red for another reason" "$(cat "$FX/stderr")"; fi

# push: the PR re-read runs out of retries -> RESULT=TRANSIENT, nothing written or pushed.
git_setup trnreread plain
spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>&1
spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW >/dev/null 2>&1
gh_fx "repos/$R/pulls/100" '__TRN__'
before="$(remote_tip)"
pr="$(spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>"$FX/stderr")"; rc=$?
[ "$rc" -eq 0 ] && [ "$pr" = "RESULT=TRANSIENT pr-re-read" ] && [ "$(remote_tip)" = "$before" ] && [ ! -s "$FX/writes.log" ] && ok "push: transient PR re-read -> RESULT=TRANSIENT, nothing written, nothing pushed" || bad "push re-read transient" "rc=$rc $pr $(cat "$FX/stderr") $(cat "$FX/writes.log" 2>/dev/null)"
gh_fx "repos/$R/pulls/100" '__ERR__'
if spf_git push "$G/decide.json" "$G/out" "$G/verify" >/dev/null 2>"$FX/stderr"; then bad "a non-transient re-read failure must still fail the push leg"; elif grep -q "re-read .* failed" "$FX/stderr"; then ok "  ...a non-transient re-read failure is still red"; else bad "push re-read red for another reason" "$(cat "$FX/stderr")"; fi

# push: the pushed tip's containment compare runs out of retries (merge-only: tip pin M2).
git_setup trntip mainpin
spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>&1
spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" MERGE_ONLY >/dev/null 2>&1
gh_fx "repos/$SC/compare/$A...$M2" '__TRN__'
# A form-2 label is present, so a write would show up as a label DELETE in writes.log.
gh_fx "repos/$R/pulls/100" "{\"number\":100,\"state\":\"open\",\"head\":{\"sha\":\"$GHEAD\",\"ref\":\"agent/x\",\"repo\":{\"full_name\":\"$R\"}},\"base\":{\"ref\":\"main\"},\"labels\":[{\"name\":\"coord:downstream-of=qontinui-schemas#50\"}]}"
before="$(remote_tip)"
pr="$(spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>"$FX/stderr")"; rc=$?
[ "$rc" -eq 0 ] && [ "$pr" = "RESULT=TRANSIENT containment-read" ] && [ "$(remote_tip)" = "$before" ] && [ ! -s "$FX/writes.log" ] && ok "push: transient tip containment read -> RESULT=TRANSIENT, label kept, nothing pushed" || bad "push tip transient" "rc=$rc $pr $(cat "$FX/stderr")"
gh_fx "repos/$SC/compare/$A...$M2" '__ERR__'
if spf_git push "$G/decide.json" "$G/out" "$G/verify" >/dev/null 2>"$FX/stderr"; then bad "a non-transient tip containment failure must still fail the push leg"; elif grep -q "does not contain" "$FX/stderr"; then ok "  ...a non-transient tip containment failure is still red"; else bad "push tip red for another reason" "$(cat "$FX/stderr")"; fi

# push: the refusal path's comment read runs out of retries -> TRANSIENT, no comment.
git_setup trnrefuse plain
spf_git merge-and-pin "$G/compute" "$G/decide.json" >/dev/null 2>&1
LOCK_CMD="sed -i 's/^checksum = \"abc\"$/checksum = \"evil\"/' Cargo.lock" spf_git lock-and-commit "$G/compute" "$G/decide.json" "$G/out" FOLLOW >/dev/null 2>&1
gh_fx "repos/$R/issues/100/comments?per_page=100" '__TRN__'
pr="$(spf_git push "$G/decide.json" "$G/out" "$G/verify" 2>"$FX/stderr")"; rc=$?
[ "$rc" -eq 0 ] && [ "$pr" = "RESULT=TRANSIENT refusal-comment-read" ] && ! grep -q "schemas-pair-follow:refused" "$FX/writes.log" 2>/dev/null && ok "push: transient refusal-comment read -> RESULT=TRANSIENT, no comment posted (the next tick tells it once)" || bad "refusal transient" "rc=$rc $pr $(cat "$FX/stderr")"
gh_fx "repos/$R/issues/100/comments?per_page=100" '__ERR__'
if spf_git push "$G/decide.json" "$G/out" "$G/verify" >/dev/null 2>"$FX/stderr"; then bad "a non-transient refusal-comment read failure must still fail the push leg"; elif grep -q "comments failed" "$FX/stderr"; then ok "  ...a non-transient refusal-comment read failure is still red"; else bad "refusal read red for another reason" "$(cat "$FX/stderr")"; fi

echo "# gh retry (stubbed gh on PATH, the real gh_get path — no SPF_FIXTURES)"
# The stub answers each `gh api <path>` from $STUB/<fxname path>.seq: line N is
# the Nth call's outcome — ok (print .body), 502, 503, 429, rl403 (a secondary
# rate-limit 403), timeout, 404 or 422. Calls are logged to $STUB/calls.log.
STUB="$TMP/ghstub"
mkdir -p "$STUB/bin"
cat >"$STUB/bin/gh" <<'GH'
#!/usr/bin/env bash
[ "$1" = api ] || { echo "stub gh: only 'api' is stubbed" >&2; exit 2; }
p="$2"
f="$STUB_DIR/$(printf '%s' "$p" | sed 's#[^A-Za-z0-9._-]#_#g')"
echo "$p" >>"$STUB_DIR/calls.log"
n=$(( $(cat "$f.n" 2>/dev/null || echo 0) + 1 )); echo "$n" >"$f.n"
o="$(sed -n "${n}p" "$f.seq" 2>/dev/null)"; [ -n "$o" ] || o="$(tail -n1 "$f.seq" 2>/dev/null)"
case "$o" in
  ok) cat "$f.body"; exit 0 ;;
  502) echo "gh: Server Error (HTTP 502)" >&2 ;;
  503) echo "gh: Service Unavailable (HTTP 503)" >&2 ;;
  429) echo "gh: Too Many Requests (HTTP 429)" >&2 ;;
  rl403) echo "gh: You have exceeded a secondary rate limit. (HTTP 403)" >&2 ;;
  pri403) echo "gh: API rate limit exceeded for installation ID 1. (HTTP 403)" >&2 ;;
  pri429) echo "gh: API rate limit exceeded for installation ID 1. (HTTP 429)" >&2 ;;
  timeout) echo "Get \"https://api.github.com/$p\": net/http: TLS handshake timeout" >&2 ;;
  404) echo "gh: Not Found (HTTP 404)" >&2 ;;
  422) echo "gh: Validation Failed (HTTP 422)" >&2 ;;
  *) echo "stub gh: no outcome for $p" >&2 ;;
esac
exit 1
GH
chmod +x "$STUB/bin/gh"
stub_reset() { rm -f "$STUB"/*.seq "$STUB"/*.body "$STUB"/*.n "$STUB/calls.log"; }
stub() { # path "outcome outcome ..." [body]
  local f; f="$STUB/$(fxname "$1")"
  tr ' ' '\n' <<<"$2" >"$f.seq"
  [ -n "${3:-}" ] && printf '%s' "$3" >"$f.body"
  return 0
}
calls_to() { grep -cxF "$1" "$STUB/calls.log" 2>/dev/null || true; }
stub_decide() { # name action reason-prefix
  local out act rsn
  out="$(PATH="$STUB/bin:$PATH" STUB_DIR="$STUB" SPF_GH_BACKOFF_SECS=0 bash "$SUT" decide 100 50 2>"$STUB/stderr")"
  act="$(jq -r .action <<<"$out" 2>/dev/null)"; rsn="$(jq -r .reason <<<"$out" 2>/dev/null)"
  if [ "$act" = "$2" ] && [[ "$rsn" == "$3"* ]]; then ok "$1"; else bad "$1" "want $2/$3* got action=$act reason=$rsn; stderr: $(tr '\n' ' ' <"$STUB/stderr")"; fi
}
EV="repos/$R/issues/100/events?per_page=100"
# No label on either side, so decide's FOURTH read is the events read: an empty
# event list ends it as SKIP no-declaration with no claim or coord read.
stub_base() {
  stub_reset
  stub "repos/$SC/pulls/50" ok '{"number":50,"state":"closed","merged_at":null,"base":{"ref":"main"},"labels":[{"name":"coord:landed"}]}'
  stub "repos/$R/pulls/100" ok '{"number":100,"state":"open","base":{"ref":"main"},"labels":[]}'
}

stub_base; stub "$EV" "502 ok" '[]'
stub_decide "one 502 then success -> retried, decided normally (SKIP no-declaration)" SKIP no-declaration
[ "$(calls_to "$EV")" = 2 ] && ok "  ...events read called exactly twice" || bad "  ...events read call count" "$(calls_to "$EV")"

stub_base; stub "$EV" "timeout 429 ok" '[]'
stub_decide "timeout, then 429, then success -> decided normally" SKIP no-declaration

stub_base; stub "$EV" "rl403 ok" '[]'
stub_decide "secondary-rate-limit 403 then success -> retried" SKIP no-declaration

stub_base; stub "$EV" "502 503 502 ok" '[]'
stub_decide "5xx on all 3 attempts -> TRANSIENT (not UNKNOWN)" TRANSIENT "GitHub transient: read $R#100 events"
[ "$(calls_to "$EV")" = 3 ] && ok "  ...bounded at SPF_GH_ATTEMPTS=3 (no 4th call)" || bad "  ...attempt bound" "calls=$(calls_to "$EV")"
grep -q 'failed TRANSIENTLY after 3 attempt' "$STUB/stderr" && ok "  ...the log names the exhausted retries" || bad "  ...exhausted-retry log line" "$(cat "$STUB/stderr")"

stub_base; stub "$EV" "pri403 ok" '[]'
stub_decide "primary rate-limit 403 is not retried -> UNKNOWN (red)" UNKNOWN "read $R#100 events"
[ "$(calls_to "$EV")" = 1 ] && ok "  ...primary 403 called once" || bad "  ...primary 403 retried" "calls=$(calls_to "$EV")"

stub_base; stub "$EV" "pri429 ok" '[]'
stub_decide "primary rate limit served as 429 is not retried -> UNKNOWN (red)" UNKNOWN "read $R#100 events"

stub_base; stub "$EV" "422 ok" '[]'
stub_decide "422 is never retried -> UNKNOWN (red)" UNKNOWN "read $R#100 events"
[ "$(calls_to "$EV")" = 1 ] && ok "  ...422 called once" || bad "  ...422 retried" "calls=$(calls_to "$EV")"

stub_base; stub "repos/$R/pulls/100" "404"
stub_decide "404 is never retried -> UNKNOWN (red)" UNKNOWN "read $R#100"
[ "$(calls_to "repos/$R/pulls/100")" = 1 ] && ok "  ...404 called once" || bad "  ...404 retried" "calls=$(calls_to "repos/$R/pulls/100")"

stub_reset
stub "repos/$R/pulls?state=open&per_page=100&page=1" "502 502 502"
rc=0; PATH="$STUB/bin:$PATH" STUB_DIR="$STUB" SPF_GH_BACKOFF_SECS=0 bash "$SUT" scan >/dev/null 2>"$STUB/stderr" || rc=$?
[ "$rc" -eq 75 ] && ok "scan: PR list 502 x3 -> exit 75 TRANSIENT" || bad "scan transient exit" "rc=$rc; $(cat "$STUB/stderr")"
stub_reset
stub "repos/$R/pulls?state=open&per_page=100&page=1" "502 ok" '[]'
rc=0; PATH="$STUB/bin:$PATH" STUB_DIR="$STUB" SPF_GH_BACKOFF_SECS=0 bash "$SUT" scan >/dev/null 2>"$STUB/stderr" || rc=$?
[ "$rc" -eq 0 ] && ok "scan: PR list 502 then ok -> exit 0" || bad "scan retry-then-ok" "rc=$rc; $(cat "$STUB/stderr")"

echo "# verdict job (the workflow's own step script)"
VERDICT="$TMP/verdict.sh"
python3 -c 'import yaml' 2>/dev/null || { bad "verdict tests need python3 with PyYAML (pip install pyyaml)"; printf '\n%d passed, %d failed\n' "$passes" "$fails"; exit 1; }
python3 - "$HERE/../../../.github/workflows/schemas-pair-follow.yml" "$VERDICT" <<'PY'
import sys, yaml
wf = yaml.safe_load(open(sys.argv[1]))
open(sys.argv[2], 'w').write(wf['jobs']['verdict']['steps'][0]['run'])
PY
verdict() { # name want-rc want-grep PLAN UNKNOWNS TRANSIENTS SCAN_TRANSIENT [COMPUTE]
  local out rc=0
  out="$(PLAN="$4" UNKNOWNS="$5" TRANSIENTS="$6" SCAN_TRANSIENT="$7" COMPUTE="${8:-skipped}" PUSH=skipped GITHUB_STEP_SUMMARY="$TMP/summary.md" bash "$VERDICT" 2>&1)" || rc=$?
  if [ "$rc" = "$2" ] && grep -q -- "$3" <<<"$out"; then ok "$1"; else bad "$1" "rc=$rc want $2; out: $(tr '\n' ' ' <<<"$out")"; fi
}
verdict "all clear -> green" 0 "plan=success" success 0 0 false
verdict "one TRANSIENT decide -> green with a warning" 0 "::warning::TRANSIENT — 1 candidate" success 0 1 false
verdict "scan TRANSIENT -> green with a warning naming that nothing was decided" 0 "NO candidate was decided" success 0 0 true
verdict "an UNKNOWN beside a TRANSIENT -> still red" 1 "decided UNKNOWN" success 1 1 false
verdict "plan failed -> red" 1 "plan did not succeed" failure "" "" ""
verdict "TRANSIENT does not mask a failed compute leg -> red" 1 "compute or push leg failed" success 0 1 false failure

printf '\n%d passed, %d failed\n' "$passes" "$fails"
[ "$fails" -eq 0 ]
