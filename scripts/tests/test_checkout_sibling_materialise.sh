#!/usr/bin/env bash
# Regression test for the `materialise` step of
# .github/actions/checkout-sibling/action.yml: the fetch is authenticated
# through git's environment, retried, and leaves no credential behind.
# No network: `git fetch` is stubbed and serves a local repository.
#
# WHY. The step used to fetch once, anonymously, and a 401 from GitHub reddened
# a job before it compiled anything (runner run 53198072220 attempt 1, 2027-01-01).
#
# The step's `run: |` body is EXTRACTED from the action at run time, so a
# renamed or re-indented step fails this test instead of passing it vacuously.
# Set CHECKOUT_SIBLING_ACTION_UNDER_TEST to run against another copy.
#
# Run locally:
#   bash scripts/tests/test_checkout_sibling_materialise.sh

set -euo pipefail

tests_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$tests_dir/../.." && pwd)"
action="${CHECKOUT_SIBLING_ACTION_UNDER_TEST:-$repo_root/.github/actions/checkout-sibling/action.yml}"
[ -f "$action" ] || { echo "::error::cannot find $action"; exit 1; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_CONFIG_COUNT

block="$work/materialise.yml"
awk '
  $0 == "    - id: materialise" { on = 1; print; next }
  on && /^    [^ ]/ { exit }
  on { print }
' "$action" | tr -d '\r' > "$block"
step="$work/materialise.sh"
awk 'on { sub(/^        /, ""); print } $0 == "      run: |" { on = 1 }' "$block" > "$step"
if ! grep -q 'FETCH_HEAD' "$step"; then
  echo "::error::extracted no usable materialise step from $action — was the step renamed or re-indented?"
  exit 1
fi

failures=0
passes=0
pass() { printf '  PASS  %s\n' "$1"; passes=$((passes + 1)); }
fail() { printf '  FAIL  %s\n' "$1"; failures=$((failures + 1)); }
check() { local name="$1"; shift; if "$@"; then pass "$name"; else fail "$name"; fi; }

# --- The sibling the stub serves ----------------------------------------------
REAL_GIT="$(type -P git)"
SRC="$work/src"
export REAL_GIT SRC
"$REAL_GIT" init -q "$SRC"
"$REAL_GIT" -C "$SRC" -c user.name=t -c user.email=t@example.invalid -c commit.gpgsign=false \
  commit -q --allow-empty -m sibling
WANT="$("$REAL_GIT" -C "$SRC" rev-parse HEAD)"

# The stub fails the first $FAIL_FIRST attempts of `git -C <checkout> fetch`,
# then fetches from the local repository. Every attempt records its argv and
# the config git reads in that checkout, never the calling repository's (in CI
# actions/checkout leaves a credential there). Other git calls are the real one.
git() {
  case " $* " in
    *' fetch '*) : ;;
    *) "$REAL_GIT" "$@"; return ;;
  esac
  local n
  n=$(($(cat "$CASE/attempts") + 1))
  echo "$n" > "$CASE/attempts"
  printf '%s\n' "$*" >> "$CASE/argv"
  printf 'prompt=%s\n' "${GIT_TERMINAL_PROMPT:-unset}" >> "$CASE/prompt"
  "$REAL_GIT" -C "$2" config --get-all http.https://github.com/.extraheader >> "$CASE/header" || true
  if [ "$n" -le "$FAIL_FIRST" ]; then
    echo "fatal: could not read Username for 'https://github.com'" >&2
    return 128
  fi
  "$REAL_GIT" -C "$2" fetch -q "$SRC" HEAD
}
sleep() { echo "$1" >> "$CASE/sleeps"; }
export -f git sleep

# run_case <name> <failing attempts> <token> <sha>; sets CASE, OUT and RC.
run_case() {
  export CASE="$work/case-$1" FAIL_FIRST="$2"
  mkdir -p "$CASE"
  echo 0 > "$CASE/attempts"
  : > "$CASE/argv"; : > "$CASE/header"; : > "$CASE/prompt"; : > "$CASE/sleeps"
  RC=0
  OUT="$(GH_TOKEN="$3" SHA="$4" REF=main SIBLING_REPO=qontinui/qontinui-schemas \
    TARGET_PATH="$CASE/dest" bash "$step" 2>&1)" || RC=$?
}
attempts_are() { [ "$(cat "$CASE/attempts")" = "$1" ]; }
at_want() { [ "$("$REAL_GIT" -C "$CASE/dest" rev-parse HEAD 2>/dev/null)" = "$WANT" ]; }
no_credential_left() {
  ! grep -rqF -e "$TOKEN" -e "$BASIC" "$CASE/argv" "$CASE/dest/.git/config"
}
out_has() { case "$OUT" in *"$1"*) return 0 ;; *) return 1 ;; esac; }

TOKEN=ghs_fixture_token_long_enough_that_base64_wraps_its_output_at_seventy_six_columns
BASIC="$(printf 'x-access-token:%s' "$TOKEN" | base64 | tr -d '\r\n')"

check "the step is given the job's token" grep -qF 'GH_TOKEN: ${{ github.token }}' "$block"

run_case authenticated 0 "$TOKEN" "$WANT"
check "authenticated: succeeds" [ "$RC" -eq 0 ]
check "authenticated: one attempt" attempts_are 1
check "authenticated: the sibling is at the asked SHA" at_want
check "authenticated: git reads the credential" [ "$(cat "$CASE/header")" = "AUTHORIZATION: basic $BASIC" ]
check "authenticated: git never prompts" [ "$(cat "$CASE/prompt")" = "prompt=0" ]
check "authenticated: no credential on argv or in the checkout" no_credential_left

export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=test.kept GIT_CONFIG_VALUE_0=yes
run_case config-present 0 "$TOKEN" "$WANT"
unset GIT_CONFIG_COUNT GIT_CONFIG_KEY_0 GIT_CONFIG_VALUE_0
check "config already in the environment: credential added beside it" \
  [ "$(cat "$CASE/header")" = "AUTHORIZATION: basic $BASIC" ]

run_case two-refusals 2 "$TOKEN" "$WANT"
check "two refusals: succeeds" [ "$RC" -eq 0 ]
check "two refusals: three attempts" attempts_are 3
check "two refusals: waits between attempts" [ "$(wc -l < "$CASE/sleeps")" -eq 2 ]
check "two refusals: the sibling is at the asked SHA" at_want

run_case all-refused 99 "$TOKEN" "$WANT"
check "always refused: fails" [ "$RC" -ne 0 ]
check "always refused: stops after three attempts" attempts_are 3
check "always refused: says so" out_has "::error::Could not fetch qontinui/qontinui-schemas"

run_case no-token 0 "" "$WANT"
check "no token: still fetches" [ "$RC" -eq 0 ]
check "no token: sends no credential" [ ! -s "$CASE/header" ]

run_case wrong-tree 0 "$TOKEN" 0000000000000000000000000000000000000001
check "a substituted tree is still refused" [ "$RC" -ne 0 ]
check "a substituted tree is named" out_has "refusing a substituted tree"

echo
echo "$passes passed, $failures failed"
[ "$failures" -eq 0 ]
