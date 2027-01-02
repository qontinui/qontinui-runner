#!/usr/bin/env bash
# Exercise the REAL run-block extracted from .github/workflows/ci-integrity.yml.
#
# The embedded python3 surface-differ is stubbed here so the SHELL decision
# logic is what is under test; surface() and digest() are unit-tested separately
# by test-surface.py, against the same live workflow. Splitting them keeps this
# free of Windows/Git-Bash process plumbing that does not exist on the ubuntu
# runner the guard actually runs on.
#
# The guard's verdict is the check run it PUBLISHES on the PR's head, not its own
# exit status: the job exits 0 once a verdict of either colour is delivered. So
# run_case reads the conclusion the stub `gh` was asked to publish.
#
# Findings format (what the stub emits, and what the shell consumes):
#   <KIND>\t<path>\t<token>      KIND = REMOVED | CHANGED | !PARSE
set -uo pipefail

# Self-contained: the run-block is extracted from the LIVE workflow each time,
# so these scenarios can never drift from the guard they are testing.
HERE="$(mktemp -d)"
trap 'rm -rf "$HERE"' EXIT
REPO_ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
WF="${REPO_ROOT}/.github/workflows/ci-integrity.yml"
BLOCK="$HERE/run-block.sh"
PASS=0; FAIL=0

# Portability: CI is ubuntu (python3, POSIX paths). A developer running this from
# Git Bash on Windows has `python`, and its Windows build cannot write a
# `/tmp/...` path — so convert both paths for the interpreter. Probe that python3
# actually RUNS: on Windows a `python3.exe` App Execution Alias sits on PATH and
# satisfies `command -v` while executing nothing.
PY=python3; "$PY" -c "" >/dev/null 2>&1 || PY=python
PYWF="$WF"; PYBLOCK="$BLOCK"
if command -v cygpath >/dev/null 2>&1; then
  PYWF="$(cygpath -w "$WF")"; PYBLOCK="$(cygpath -w "$BLOCK")"
fi

"$PY" - "$PYWF" "$PYBLOCK" <<'EXTRACT'
import sys, yaml, io
wf, out = sys.argv[1], sys.argv[2]
d = yaml.safe_load(io.open(wf, encoding="utf-8"))
io.open(out, "w", encoding="utf-8", newline=chr(10)).write(
    d["jobs"]["guard-gating-workflows"]["steps"][0]["run"])
EXTRACT

mkdir -p "$HERE/bin"

cat > "$HERE/bin/gh" <<'STUB'
#!/usr/bin/env bash
set -uo pipefail
if [ "${1:-}" = "pr" ] && [ "${2:-}" = "comment" ]; then
  echo "COMMENT_POSTED" >> "$FIXTURE/comment.log"; exit 0
fi
if [ "${1:-}" = "api" ]; then
  # The check-run calls come first: their `-f` values are free text and must not
  # be mistaken for one of the paths matched below.
  method="GET"; prev=""; jq=""; status=""; conclusion=""; path=""; name=""; head=""
  for a in "$@"; do
    case "$prev" in
      -X)   method="$a" ;;
      --jq) jq="$a" ;;
      -f)   case "$a" in
              status=*) status="${a#status=}" ;;
              conclusion=*) conclusion="${a#conclusion=}" ;;
              name=*) name="${a#name=}" ;;
              head_sha=*) head="${a#head_sha=}" ;;
            esac ;;
    esac
    case "$a" in repos/*) [ -n "$path" ] || path="$a" ;; esac
    prev="$a"
  done
  case "$method $path" in
    "POST "*/check-runs)
      [ -f "$FIXTURE/create-fails" ] && exit 1
      echo "head_sha=$head" >> "$FIXTURE/check.log"
      echo "name=$name status=$status" >> "$FIXTURE/check.log"; echo 4242; exit 0 ;;
    "PATCH "*/check-runs/4242)
      [ -f "$FIXTURE/publish-fails" ] && exit 1
      echo "name=$name status=$status conclusion=$conclusion" >> "$FIXTURE/check.log"; exit 0 ;;
    "PATCH "*/check-runs/75) [ -f "$FIXTURE/settle-fails" ] && exit 1
      echo "old 75 name=$name conclusion=$conclusion" >> "$FIXTURE/check.log"; exit 0 ;;
    "PATCH "*/check-runs/*) echo "old ${path##*/} name=$name conclusion=$conclusion" >> "$FIXTURE/check.log"; exit 0 ;;
    "GET "*/issues/*/timeline)
      # The second reading is the one `pass` makes.
      if [ -f "$FIXTURE/timeline-read" ]; then cat "$FIXTURE/base-changes-2.txt" 2>/dev/null || echo 0
      else touch "$FIXTURE/timeline-read"; echo 0; fi; exit 0 ;;
    "GET "*/commits/*/check-runs) cat "$FIXTURE/old-checks.txt" 2>/dev/null; exit 0 ;;
    # As GitHub answers: a fork's PR is listed only under the fork.
    "GET repos/qontinui/qontinui-runner/commits/"*/pulls) cat "$FIXTURE/commit-pulls.txt"; exit 0 ;;
    "GET "*/commits/*/pulls) cat "$FIXTURE/fork-pulls.txt"; exit 0 ;;
    "GET "*/issues/*/comments) cat "$FIXTURE/comments.txt" 2>/dev/null; exit 0 ;;
  esac
  n="${path##*/}"
  case "$jq" in
    length)                cat "$FIXTURE/page-lengths.txt" 2>/dev/null || grep -c "" "$FIXTURE/files.txt"; exit 0 ;;
    *cntrl*)               cat "$FIXTURE/odd-names.txt" 2>/dev/null; exit 0 ;;
    *'.base.sha, .state'*) [ -f "$FIXTURE/pr-$n.txt" ] || exit 1; cat "$FIXTURE/pr-$n.txt"; exit 0 ;;
    *'.head.sha, .base.ref'*) cat "$FIXTURE/head-now.txt"; exit 0 ;;
  esac
  for a in "$@"; do
    if [ "$a" = ".changed_files" ]; then
      if [ -f "$FIXTURE/changed_files.txt" ]; then cat "$FIXTURE/changed_files.txt"
      else grep -c "" "$FIXTURE/files.txt" 2>/dev/null || echo 0; fi
      exit 0
    fi
  done
  for a in "$@"; do
    case "$a" in
      */pulls/*/files)   cat "$FIXTURE/files.txt"  2>/dev/null; exit 0 ;;
      */issues/*/labels) cat "$FIXTURE/labels.txt" 2>/dev/null; exit 0 ;;
      */compare/*)       echo "mergebasesha";                   exit 0 ;;
      */pulls/[0-9]*)    cat "$FIXTURE/body.txt"   2>/dev/null; exit 0 ;;
    esac
  done
fi
exit 0
STUB
chmod +x "$HERE/bin/gh"

# Stands in for the embedded python3 surface-differ: emits the canned findings
# for this scenario and drains stdin (the heredoc'd script).
# The guard waits between retries of a failed call; the scenarios do not.
printf '#!/usr/bin/env bash\nexit 0\n' > "$HERE/bin/sleep"; chmod +x "$HERE/bin/sleep"

cat > "$HERE/bin/python3" <<'STUB'
#!/usr/bin/env bash
cat > /dev/null 2>/dev/null || true
cat "$FIXTURE/findings.tsv" 2>/dev/null
exit 0
STUB
chmod +x "$HERE/bin/python3"

# want: 0 = `success` published, 1 = `failure` published. Two more for a guard that
# could not deliver: `none` = no check was created, `pending` = created and never
# completed. Those two must also fail the JOB; the first two must not.
run_case () {
  local name="$1" want="$2" want_comment="$3" want_text="${4:-}" forbid_text="${5:-}"
  local want_rc=0 want_check got_check check="name=${CASE_CHECK-Guard gating workflows from self-edits}"
  rm -f "$FIXTURE/comment.log" "$FIXTURE/check.log"
  case "$want" in
    0) want_check="$check status=completed conclusion=success" ;;
    1) want_check="$check status=completed conclusion=failure" ;;
    pending) want_check="$check status=in_progress"; want_rc=1 ;;
    revoked) want_check="old 77 name= conclusion=failure"; want_rc=1 ;;
    none) want_check=""; want_rc=1 ;;
  esac
  export RUNNER_TEMP="$FIXTURE/tmp"; mkdir -p "$RUNNER_TEMP"
  export GITHUB_STEP_SUMMARY="$FIXTURE/summary.md"; : > "$GITHUB_STEP_SUMMARY"
  export REPO="qontinui/qontinui-runner" GH_TOKEN=x RUN_URL="https://example.invalid/run/1"
  export HEAD_SHA="${CASE_HEAD-$HEAD}" HEAD_REPO="${CASE_HEAD_REPO-qontinui/qontinui-runner}"
  export DEFAULT_BRANCH=main
  local out rc ok=1 why=""
  out="$(PATH="$HERE/bin:$PATH" bash "$BLOCK" 2>&1)"; rc=$?
  [ "$rc" -eq "$want_rc" ] || { ok=0; why="job rc=$rc want=$want_rc"; }
  got_check="$(tail -n 1 "$FIXTURE/check.log" 2>/dev/null)"
  [ "$got_check" = "$want_check" ] || { ok=0; why="$why; check '$got_check' want '$want_check'"; }
  # Whatever was created went to the PR's head.
  if [ -n "$want_check" ] && [ "$want" != revoked ] && ! grep -qxF "head_sha=$HEAD_SHA" "$FIXTURE/check.log"; then
    ok=0; why="$why; the check is on the wrong sha"
  fi
  if [ "$want_comment" = "yes" ]; then
    [ -f "$FIXTURE/comment.log" ] || { ok=0; why="$why; no notification posted"; }
  else
    [ -f "$FIXTURE/comment.log" ] && { ok=0; why="$why; unexpected notification"; }
  fi
  # Search stdout AND the notification: the pass path writes its detail into the
  # summary/comment body rather than the job log.
  out="${out}
$(cat "$GITHUB_STEP_SUMMARY" 2>/dev/null)"
  if [ -n "$want_text" ] && ! grep -qF -- "$want_text" <<< "$out"; then
    ok=0; why="$why; missing text '$want_text'"
  fi
  if [ -n "$forbid_text" ] && grep -qF -- "$forbid_text" <<< "$out"; then
    ok=0; why="$why; forbidden text '$forbid_text' present"
  fi
  if [ "$ok" -eq 1 ]; then
    echo "  PASS  $name"; PASS=$((PASS+1))
  else
    echo "  FAIL  $name -- $why"; FAIL=$((FAIL+1))
    printf '%s\n' "$out" | sed 's/^/        | /' | head -16
  fi
}

HEAD="1111111111111111111111111111111111111111"
BASE="2222222222222222222222222222222222222222"
OTHER="3333333333333333333333333333333333333333"
new_fixture () {
  FIXTURE="$HERE/fx"; rm -rf "$FIXTURE"; mkdir -p "$FIXTURE"
  export FIXTURE
  : > "$FIXTURE/labels.txt"; : > "$FIXTURE/body.txt"; : > "$FIXTURE/findings.tsv"
  # PR 1 is open and its head is the triggering run's sha.
  echo 1 > "$FIXTURE/commit-pulls.txt"; : > "$FIXTURE/fork-pulls.txt"
  echo "$HEAD $BASE open main" > "$FIXTURE/pr-1.txt"
  echo "$HEAD main" > "$FIXTURE/head-now.txt"
}

TAB="$(printf '\t')"
finding () { printf '%s%s%s%s%s\n' "$1" "$TAB" "$2" "$TAB" "$3" >> "$FIXTURE/findings.tsv"; }

echo "ci-integrity guard — shell decision logic"
echo ""

# --- scope -------------------------------------------------------------------
new_fixture
printf 'README.md\nsrc/main.rs\n' > "$FIXTURE/files.txt"
run_case "A no .github change -> green, no notification" 0 no "No gating workflow modified"

# The scope is whole DIRECTORIES, not a hand-maintained allowlist. A workflow that
# was never on the old list is guarded from the moment it exists — the allowlist
# failed open for exactly these, which is how secret-scan.yml went unguarded.
new_fixture
printf '.github/workflows/stacked-pr-fastlane.yml\n' > "$FIXTURE/files.txt"
run_case "B a workflow off the OLD allowlist is now guarded" 1 no "without declaring it"

new_fixture
printf '.github/actions/some-new-action/action.yml\n' > "$FIXTURE/files.txt"
run_case "C a brand-new composite action is guarded" 1 no "without declaring it"

# An exact path, end to end through the shell. test-surface.py section 7 compares
# the scope filter's arms with WHOLE_FILE_GATES; this proves the arm that is
# there actually lets the path through. The findings are stubbed like every other
# scenario, so the token is asserted as the shell handles it, not as it is derived.
new_fixture
printf 'scripts/check_untimed_subprocess.py\n' > "$FIXTURE/files.txt"
run_case "S1 the exact gating script alone is guarded" 1 no "without declaring it"

new_fixture
printf 'scripts/check_untimed_subprocess.py\n' > "$FIXTURE/files.txt"
finding CHANGED scripts/check_untimed_subprocess.py check_untimed_subprocess#file
printf 'ci:gate-change=declared\n' > "$FIXTURE/labels.txt"
printf 'Gate-Change: check_untimed_subprocess#file\n' > "$FIXTURE/body.txt"
run_case "S2 naming it does not excuse the weak label" 1 no "--add-label 'ci:gate-change=alters-a-gate'"

new_fixture
printf 'scripts/check_untimed_subprocess.py\n' > "$FIXTURE/files.txt"
finding CHANGED scripts/check_untimed_subprocess.py check_untimed_subprocess#file
printf 'ci:gate-change=alters-a-gate\n' > "$FIXTURE/labels.txt"
printf 'Gate-Change: check_untimed_subprocess#file\n' > "$FIXTURE/body.txt"
run_case "S3 ...and passes once it is declared and named" 0 yes "check_untimed_subprocess#file"

# Matched exactly: a neighbour of the gating script is not a gate.
new_fixture
printf 'scripts/check_untimed_subprocess.py.bak\nscripts/check_untimed_subprocess_helper.py\n' > "$FIXTURE/files.txt"
run_case "S4 a lookalike of the exact path is not a hit" 0 no "No gating workflow modified"

# --- additive path -----------------------------------------------------------
new_fixture
printf '.github/workflows/ci.yml\n' > "$FIXTURE/files.txt"
run_case "D additive change, undeclared -> RED" 1 no "without declaring it"

printf 'ci:gate-change=declared\n' > "$FIXTURE/labels.txt"
run_case "E additive change, declared -> green + notification" 0 yes "purely additive"

# --- the undeclared remedy must be the one that will actually pass ------------
# qontinui-runner#2485: an undeclared PR altering a composite action's `runs:`
# was told to apply `declared`. That remedy can only produce a second red.
new_fixture
printf '.github/workflows/ci.yml\n' > "$FIXTURE/files.txt"
run_case "D1 undeclared + additive -> remedy is the weak label" 1 no \
  "--add-label 'ci:gate-change=declared'" "alters-a-gate"

finding CHANGED ".github/workflows/ci.yml" "ci#security"
run_case "D2 undeclared + altered -> remedy is the strong label" 1 no \
  "--add-label 'ci:gate-change=alters-a-gate'" "--add-label 'ci:gate-change=declared'"
run_case "D3 undeclared + altered -> remedy names the body line" 1 no \
  "Gate-Change: ci#security"

finding REMOVED ".github/workflows/ci.yml" "ci#seam-gate"
run_case "D4 undeclared + removal -> remedy names Gate-Removal" 1 no \
  "Gate-Removal: ci#seam-gate"

new_fixture
printf '.github/workflows/ci.yml\n' > "$FIXTURE/files.txt"
printf 'ci:gate-change=declared\n' > "$FIXTURE/labels.txt"
finding CHANGED ".github/workflows/ci.yml" "ci#security"
printf 'Gate-Change: ci#security\n' > "$FIXTURE/body.txt"
run_case "D5 following the printed body line without the strong label stays RED" 1 no \
  "alters an existing gate"

new_fixture
printf '.github/workflows/ci.yml\n' > "$FIXTURE/files.txt"
printf 'ci:gate-change=declared\n' > "$FIXTURE/labels.txt"

# --- altered-surface path ----------------------------------------------------
finding CHANGED ".github/workflows/ci.yml" "ci#security"
run_case "F surface ALTERED, only the weak label -> RED" 1 no "alters an existing gate"

printf 'ci:gate-change=alters-a-gate\n' > "$FIXTURE/labels.txt"
printf 'A PR body that declares nothing.\n' > "$FIXTURE/body.txt"
run_case "G surface ALTERED, strong label but body silent -> RED" 1 no "Gate-Change: ci#security"

printf 'Reworked the security job.\n\nGate-Change: ci#security\n' > "$FIXTURE/body.txt"
run_case "H surface ALTERED, label + body names it -> green" 0 yes "ci#security"

# A REMOVAL needs the Gate-Removal directive; the Gate-Change line must not do.
new_fixture
printf '.github/workflows/ci.yml\n' > "$FIXTURE/files.txt"
finding REMOVED ".github/workflows/ci.yml" "ci#security"
printf 'ci:gate-change=alters-a-gate\n' > "$FIXTURE/labels.txt"
printf 'Gate-Change: ci#security\n' > "$FIXTURE/body.txt"
run_case "I a REMOVAL is not satisfied by a Gate-Change line" 1 no "Gate-Removal: ci#security"

printf 'Gate-Removal: ci#security\n' > "$FIXTURE/body.txt"
run_case "J a REMOVAL named with Gate-Removal -> green" 0 yes "REMOVED"

# Workflow-level triggers are part of the surface — this is the self-disable
# path (point ci-integrity's own `on:` at a trigger that never completes).
new_fixture
printf '.github/workflows/ci-integrity.yml\n' > "$FIXTURE/files.txt"
finding CHANGED ".github/workflows/ci-integrity.yml" "ci-integrity#workflow"
printf 'ci:gate-change=declared\n' > "$FIXTURE/labels.txt"
run_case "K guard disabling ITSELF via on: is caught, not self-declarable" 1 no "alters an existing gate"

printf 'ci:gate-change=alters-a-gate\n' > "$FIXTURE/labels.txt"
printf 'Gate-Change: ci-integrity#workflow\n' > "$FIXTURE/body.txt"
run_case "L ...and passes only once explicitly named" 0 yes "ci-integrity#workflow"

# --- multiple findings -------------------------------------------------------
new_fixture
printf '.github/workflows/ci.yml\n' > "$FIXTURE/files.txt"
finding CHANGED ".github/workflows/ci.yml" "ci#security"
finding REMOVED ".github/workflows/ci.yml" "ci#seam-gate"
printf 'ci:gate-change=alters-a-gate\n' > "$FIXTURE/labels.txt"
printf 'Gate-Change: ci#security\n' > "$FIXTURE/body.txt"
run_case "M two findings, only one named -> RED" 1 no "Gate-Removal: ci#seam-gate"

printf 'Gate-Change: ci#security\nGate-Removal: ci#seam-gate\n' > "$FIXTURE/body.txt"
run_case "N two findings, both named -> green" 0 yes "ci#seam-gate"

# --- unparseable -------------------------------------------------------------
new_fixture
printf '.github/workflows/ci.yml\n' > "$FIXTURE/files.txt"
finding '!PARSE' ".github/workflows/ci.yml" "-"
printf 'ci:gate-change=alters-a-gate\n' > "$FIXTURE/labels.txt"
printf 'Gate-Change: anything\n' > "$FIXTURE/body.txt"
run_case "O unparseable gate -> RED even when fully declared" 1 no "Could not parse"

# --- rename ------------------------------------------------------------------
new_fixture
printf '.github/workflows/ci-old.yml\n.github/workflows/ci.yml\n' > "$FIXTURE/files.txt"
printf 'ci:gate-change=declared\n' > "$FIXTURE/labels.txt"
run_case "P rename reported via previous_filename is still a hit" 0 yes "ci.yml"

# ---------------------------------------------------------------------------
# Adversarial cases. Each of these made the guard GREEN in an earlier revision,
# so each is a regression test for a real bypass rather than a hypothetical.
# ---------------------------------------------------------------------------

# A body naming ONE item must not authorise a DIFFERENT one whose token it
# happens to contain. Unanchored `grep -F`, "ci#test-integration" also satisfied
# a job called "ci#test".
new_fixture
printf '.github/workflows/ci.yml\n' > "$FIXTURE/files.txt"
finding REMOVED ".github/workflows/ci.yml" "ci#test"
finding REMOVED ".github/workflows/ci.yml" "ci#test-integration"
printf 'ci:gate-change=alters-a-gate\n' > "$FIXTURE/labels.txt"
printf 'Gate-Removal: ci#test-integration\n' > "$FIXTURE/body.txt"
run_case "X1 prefix collision does not authorise the shorter token" 1 no "Gate-Removal: ci#test"

# The declaration has to be VISIBLE. Hiding it in an HTML comment defeats the
# durable-record property the whole design rests on.
new_fixture
printf '.github/workflows/ci.yml\n' > "$FIXTURE/files.txt"
finding REMOVED ".github/workflows/ci.yml" "ci#security"
printf 'ci:gate-change=alters-a-gate\n' > "$FIXTURE/labels.txt"
printf 'Nothing to see here.\n<!-- Gate-Removal: ci#security -->\n' > "$FIXTURE/body.txt"
run_case "X2 declaration hidden in an HTML comment does not count" 1 no "Gate-Removal: ci#security"

# Pasting the guard's own failure output must not satisfy it — the error text
# prints the required lines verbatim, indented.
printf 'CI said:\n  Gate-Removal: ci#security\n' > "$FIXTURE/body.txt"
run_case "X3 pasting the guard error output does not count" 1 no "Gate-Removal: ci#security"

# ...and the real thing still passes, so X1-X3 are not just "always red".
printf 'Gate-Removal: ci#security\n' > "$FIXTURE/body.txt"
run_case "X4 a plain, visible declaration line still passes" 0 yes "REMOVED"

# A large PR must not hide a gate edit. `printf | grep -q` returned 141 via
# SIGPIPE under `set -o pipefail` once CHANGED exceeded the pipe buffer, and the
# guard reported the repo intact. Measured: 500 files rc 0, 1500 files rc 141.
new_fixture
{ printf '.github/workflows/ci.yml\n'
  for i in $(seq 1 2000); do
    printf 'some/reasonably/long/vendored/path/number-%s/file-%s.generated.rs\n' "$i" "$i"
  done
} > "$FIXTURE/files.txt"
run_case "X5 a 2000-file PR cannot hide a gate edit" 1 no "without declaring it"

# A DECOY path must not erase a real gating file from the scan. The dedup test
# was an unanchored substring match, so `.github/actions/x/.github/workflows/
# ci.yml` (collected first, since `.github/actions/...` sorts earlier) swallowed
# the real `.github/workflows/ci.yml`, which was then never scanned at all --
# a total bypass reported as "purely additive".
new_fixture
printf '.github/actions/x/.github/workflows/ci.yml
.github/workflows/ci.yml
' > "$FIXTURE/files.txt"
printf 'ci:gate-change=declared
' > "$FIXTURE/labels.txt"
run_case "X6 a decoy path does not erase the real gating file" 0 yes "  - .github/workflows/ci.yml"

# GitHub caps /pulls/{n}/files at 3000 and truncates SILENTLY, which is the same
# "open a big PR" bypass in a different disguise. Scanning a prefix must be a
# hard error, not a pass.
new_fixture
printf '.github/workflows/ci.yml
' > "$FIXTURE/files.txt"
printf '4000
' > "$FIXTURE/changed_files.txt"
printf 'ci:gate-change=declared
' > "$FIXTURE/labels.txt"
run_case "X7 a truncated file list is a hard error, not a pass" 1 no "cannot certify anything"

# A gating file that uses a YAML merge key at head cannot be certified: the
# merge key is not documented as supported by Actions, and it is refused
# because the guard's parser (PyYAML) resolves it, so a merge-key rewrite
# digests as unchanged while the gate may stop running. Declaring it must not
# help -- there is nothing trustworthy to declare against. (Anchors and aliases
# are certified normally: Actions resolves them as PyYAML does.)
new_fixture
printf '.github/workflows/ci.yml
' > "$FIXTURE/files.txt"
finding '!MERGE' ".github/workflows/ci.yml" "-"
printf 'ci:gate-change=alters-a-gate
' > "$FIXTURE/labels.txt"
printf 'Gate-Change: anything
' > "$FIXTURE/body.txt"
run_case "X8 merge-key gating file -> RED even when fully declared" 1 no "uses a YAML merge key"

# A gating file whose aliases expand past the guard's node budget is refused by
# name: digesting it would walk every alias in full (exponential in the nesting).
new_fixture
printf '.github/workflows/ci.yml
' > "$FIXTURE/files.txt"
finding '!ALIASBOMB' ".github/workflows/ci.yml" "-"
printf 'ci:gate-change=alters-a-gate
' > "$FIXTURE/labels.txt"
printf 'Gate-Change: anything
' > "$FIXTURE/body.txt"
run_case "X8b alias-bomb gating file -> RED even when fully declared" 1 no "expand past the guard's budget"

# A gating file with a plain scalar YAML 1.1 (this check) and YAML 1.2 (Actions)
# read differently -- e.g. the trigger key respelled `yes:` -- is refused by
# name: it can digest as unchanged while Actions never triggers it.
new_fixture
printf '.github/workflows/ci.yml
' > "$FIXTURE/files.txt"
finding '!YAML11' ".github/workflows/ci.yml" "-"
printf 'ci:gate-change=alters-a-gate
' > "$FIXTURE/labels.txt"
printf 'Gate-Change: anything
' > "$FIXTURE/body.txt"
run_case "X8c YAML 1.1 respelling -> RED even when fully declared" 1 no "YAML 1.1 and 1.2 read differently"

# two keys of one mapping build equal (last-wins; on/True == 1): refused by name.
new_fixture
printf '.github/workflows/ci.yml
' > "$FIXTURE/files.txt"
finding '!DUPKEY' ".github/workflows/ci.yml" "-"
printf 'ci:gate-change=alters-a-gate
' > "$FIXTURE/labels.txt"
printf 'Gate-Change: anything
' > "$FIXTURE/body.txt"
run_case "X8d duplicate key -> RED even when fully declared" 1 no "two keys in one mapping that read as equal"

# a gating file is not valid UTF-8 (a lossy decode could read two files as one): refused by name.
new_fixture
printf '.github/workflows/ci.yml
' > "$FIXTURE/files.txt"
finding '!UTF8' ".github/workflows/ci.yml" "head"
printf 'ci:gate-change=alters-a-gate
' > "$FIXTURE/labels.txt"
printf 'Gate-Change: anything
' > "$FIXTURE/body.txt"
run_case "X8e invalid UTF-8 -> RED even when fully declared, naming the side" 1 no ".github/workflows/ci.yml (at the PR head)"

# An unreadable file count must FAIL, not skip the truncation guard. `set -e`
# does not fire for a failing command in an `if` CONDITION, so a non-numeric
# count made `[ "" -lt N ]` error and execution simply continued past the
# check -- disabling it exactly when the API is misbehaving.
new_fixture
printf '.github/workflows/ci.yml
' > "$FIXTURE/files.txt"
printf 'null
' > "$FIXTURE/changed_files.txt"
printf 'ci:gate-change=declared
' > "$FIXTURE/labels.txt"
run_case "X9 an unreadable file count is a hard error, not a skip" 1 no "certifies nothing"

# --- which PR, and delivering the verdict -------------------------------------
#
# The judge starts from another run's event and has to find its PR. Every way that
# can go wrong must end in a red or a pending check, never in a pass.
scoped () {
  new_fixture
  printf 'README.md\n' > "$FIXTURE/files.txt"
}
scoped; : > "$FIXTURE/commit-pulls.txt"; echo 1 > "$FIXTURE/fork-pulls.txt"
CASE_HEAD_REPO="someone/qontinui-runner" run_case "R1 a fork PR is found through the fork" 0 no "Judging PR 1"

scoped; : > "$FIXTURE/commit-pulls.txt"
run_case "R2 no PR at this sha -> RED" 1 no "Need exactly one pull request"

scoped; echo "$OTHER $BASE open main" > "$FIXTURE/pr-1.txt"
run_case "R3 the PR has moved to another head -> RED" 1 no "Need exactly one pull request"

scoped; printf '1\n2\n' > "$FIXTURE/commit-pulls.txt"; echo "$HEAD $BASE open main" > "$FIXTURE/pr-2.txt"
run_case "R4 two open PRs on one head -> RED" 1 no "Several: close all but one"

scoped; echo 2 > "$FIXTURE/fork-pulls.txt"; echo "$HEAD $BASE open main" > "$FIXTURE/pr-2.txt"
CASE_HEAD_REPO="someone/qontinui-runner" run_case "R4b a fork PR on the head of a PR from here -> RED" 1 no "Several: close all but one"

scoped; printf '1\n2\n' > "$FIXTURE/commit-pulls.txt"; echo "$HEAD $BASE closed main" > "$FIXTURE/pr-2.txt"
run_case "R5 a closed PR on the same head does not get in the way" 0 no "Judging PR 1"

scoped; rm "$FIXTURE/pr-1.txt"
run_case "R6 the PR cannot be read -> RED" 1 no ""

scoped; echo 'x;exit' > "$FIXTURE/commit-pulls.txt"
run_case "R7 a PR number that is not a number -> RED" 1 no "Not a pull request number"

scoped; CASE_HEAD_REPO="" run_case "R7b the head repository is gone -> RED" 1 no "The head repository is gone"

scoped; echo "$OTHER main" > "$FIXTURE/head-now.txt"
run_case "R8 the head moved while it was judged -> RED" 1 no "head or base moved while it was judged"

scoped; echo "$HEAD release" > "$FIXTURE/head-now.txt"
run_case "R8b the base moved while it was judged -> RED" 1 no "head or base moved while it was judged"

# A pass against a feature branch must not read as one against main: the feature
# branch may already carry the weakened gate, so its diff shows nothing.
scoped; echo "$HEAD $BASE open feature" > "$FIXTURE/pr-1.txt"; echo "$HEAD feature" > "$FIXTURE/head-now.txt"
CASE_CHECK="Guard gating workflows from self-edits (stacked)" \
  run_case "R8c a stacked PR is answered under another name" 0 no "into feature"

scoped; echo 2 > "$FIXTURE/base-changes-2.txt"
run_case "R8b2 the base moved away and back while it was judged -> RED" 1 no "head or base moved while it was judged"

# What earlier judgements left on this head, and what must become of it. A check
# left red or unfinished under the other name would hold the PR for good.
G="Guard gating workflows from self-edits"
settled () { # settled <name> <expected lines about earlier checks>
  if [ "$(grep '^old ' "$FIXTURE/check.log")" = "$2" ]; then echo "  PASS  $1"; PASS=$((PASS+1))
  else echo "  FAIL  $1:"; grep '^old ' "$FIXTURE/check.log"; FAIL=$((FAIL+1)); fi
}
scoped; printf '%s\t%s\t%s\n' 71 failure "$G (stacked)" 72 none "$G (stacked)" 73 failure "$G" 74 none "$G" 75 success "$G" 4242 none "$G" > "$FIXTURE/old-checks.txt"
run_case "R8f a retargeted PR is judged for main" 0 no "into main"
settled "R8f ...its stacked checks no longer count, a dead plain one is closed red" \
  "old 71 name=$G (stacked) conclusion=neutral
old 72 name=$G (stacked) conclusion=neutral
old 74 name=$G conclusion=failure"

scoped; echo "$HEAD $BASE open feature" > "$FIXTURE/pr-1.txt"; echo "$HEAD feature" > "$FIXTURE/head-now.txt"
printf '%s\t%s\t%s\n' 71 failure "$G (stacked)" 72 none "$G (stacked)" 73 failure "$G" 74 none "$G" 75 success "$G" 4242 none "$G" > "$FIXTURE/old-checks.txt"
CASE_CHECK="$G (stacked)" run_case "R8g a stacked PR is judged again after an error" 0 no "into feature"
settled "R8g ...every plain check moves to the stacked name as red, the green before the reds on top of it" \
  "old 75 name=$G (stacked) conclusion=failure
old 72 name=$G (stacked) conclusion=failure
old 73 name=$G (stacked) conclusion=failure
old 74 name=$G (stacked) conclusion=failure"

scoped; echo "$HEAD $BASE open feature" > "$FIXTURE/pr-1.txt"; echo "$HEAD feature" > "$FIXTURE/head-now.txt"
printf '%s\t%s\t%s\n' 73 failure "$G" 75 success "$G" > "$FIXTURE/old-checks.txt"; : > "$FIXTURE/settle-fails"
CASE_CHECK="$G (stacked)" run_case "R8h an earlier plain green cannot be moved -> RED" 1 no "earlier check 75 could not be settled"
settled "R8h ...and the red on top of it stays" ""

# GitHub cuts the list at 3000 files, and a newline in a name must not hide it.
scoped; echo 3001 > "$FIXTURE/changed_files.txt"; echo 3000 > "$FIXTURE/page-lengths.txt"
for i in $(seq 1 3001); do echo "docs/$i"; done > "$FIXTURE/files.txt"
run_case "R8d a cut list is counted by entry, not by line -> RED" 1 no "cannot certify anything"

scoped; printf '"docs/a\\nb"\n' > "$FIXTURE/odd-names.txt"
run_case "R8e a control character in a file name -> RED" 1 no "contains a control character"

scoped; CASE_HEAD="main" run_case "R9 the run names no commit sha -> no check, job red" none no "names no commit sha"

scoped; : > "$FIXTURE/create-fails"
run_case "R10 the check cannot be created -> no check, job red" none no "Could not create the check run"

scoped; : > "$FIXTURE/create-fails"; echo 77 > "$FIXTURE/old-checks.txt"
run_case "R10b ...and an earlier green on this head is revoked" revoked no "Could not create the check run"

scoped; : > "$FIXTURE/publish-fails"
run_case "R11 the verdict cannot be published -> pending, job red" pending no "stays in_progress"

# A label or body edit re-judges the same head, so the record is posted once.
new_fixture
printf '.github/workflows/ci.yml\n' > "$FIXTURE/files.txt"
printf 'ci:gate-change=declared\n' > "$FIXTURE/labels.txt"
run_case "R12a the first judgement posts the record" 0 yes "purely additive"
printf '<!-- ci-integrity %s -->\n' "$(sha256sum < "$FIXTURE/summary.md" | cut -d' ' -f1)" > "$FIXTURE/comments.txt"
run_case "R12b a second one with the same record does not repeat it" 0 no "purely additive"
printf '<!-- ci-integrity %s -->\n' "$(printf x | sha256sum | cut -d' ' -f1)" > "$FIXTURE/comments.txt"
run_case "R12c ...and one with a different record does post" 0 yes "purely additive"

printf '  - .github/workflows/<!-- ci-integrity %s -->.yml\n' "$(sha256sum < "$FIXTURE/summary.md" | cut -d' ' -f1)" > "$FIXTURE/comments.txt"
run_case "R12d a file name that contains the marker does not suppress the record" 0 yes "purely additive"

# --- the guard's own blind-spot list ----------------------------------------
#
# NON_GATING is the one way a path in the scope filter can be made INVISIBLE to
# this guard, and the workflow states the invariant itself: "Every entry needs a
# justification, because anything listed here is invisible to this guard. Empty
# is the correct default: a file earns a place only once someone can say why
# weakening it could not affect a merge." Nothing enforced that, so an entry
# could be added in
# an ordinary workflow edit and silently un-gate a file -- the same fail-open
# shape the hand-kept GATING allowlist was deleted for, rebuilt from the other
# side. Read from the LIVE run-block, so it cannot drift from the shipped guard.
#
# A RATCHET, not a prohibition. If an entry is genuinely earned, add it AND
# update this assertion in the same commit, and say in the commit message why
# weakening that path cannot affect a merge -- which is exactly the
# justification the workflow already demands and had no way to collect.
#
# Deliberately NOT a run_case: it is a static assertion about the shipped guard,
# not a scenario, so it needs no fixture and calls no new_fixture. Do not "fix"
# that by routing it through run_case.
#
# TWO NAMES, because they are two different claims. N1a says the emptiness was
# MEASURABLE; N1 says it is EMPTY. An unmeasurable input fails N1a and never
# reaches N1 -- it must not print as though the emptiness claim itself had been
# tested and failed. The firing condition here is "not empty", so a silently
# zero count from an unreadable run-block would PASS, i.e. an UNKNOWN rendering
# as the safe answer, which is the one thing a check like this must never do.
#
# SCOPE, stated so the PASS line is not read for more than it measures: this
# looks at the NON_GATING heredoc and nothing else. The marker check below
# catches that heredoc being RENAMED. It cannot catch a SECOND exclusion
# mechanism being added elsewhere in the run block, and it equally cannot catch
# the FIRST one being narrowed -- tightening the `case "${f}" in
# .github/workflows/*|.github/actions/*)` scope filter to a subdirectory would
# un-watch paths with NON_GATING still empty and this still green. That half is
# test-surface.py section 7's, which pins the directories the filter must take and
# rejects any arm that can drop a path before the default.
NON_GATING_AWK='/^read -r -d .. NON_GATING <</{f=1;next} /^NONGATING$/{f=0} f'
if [ ! -s "$BLOCK" ]; then
  echo "  FAIL  N1a NON_GATING is measurable -- the run-block did not extract, so nothing was measured"; FAIL=$((FAIL+1))
elif ! grep -q "^read -r -d .. NON_GATING <<" "$BLOCK" || ! grep -qx "NONGATING" "$BLOCK"; then
  echo "  FAIL  N1a NON_GATING is measurable -- the heredoc markers were not found in the shipped guard; this assertion needs updating to wherever the blind-spot list now lives"; FAIL=$((FAIL+1))
elif ! awk "$NON_GATING_AWK" "$BLOCK" >"$HERE/non-gating.txt" 2>/dev/null; then
  # PROBE THAT THE EXTRACTOR RAN, do not infer it from its output. awk appears
  # nowhere else in this file, so a missing or erroring awk would go unnoticed
  # here and its empty output would read as "the list is empty" -- the exact
  # UNKNOWN-as-safe-answer this assertion exists to refuse. Same reason the PY
  # probe near the top of this file checks that python3 genuinely RUNS rather
  # than merely resolving on PATH.
  echo "  FAIL  N1a NON_GATING is measurable -- the awk extraction did not run, so its empty output says nothing about the list"; FAIL=$((FAIL+1))
else
  # Counted and VALIDATED before either verdict is printed, so N1a is emitted
  # exactly once. Validating the count the way the guard itself validates its
  # file count (and this file asserts at X9) also stops a non-integer leaking a
  # bare "integer expression expected" from `[` instead of a diagnostic in this
  # file's own voice. It fails closed either way; this makes it say why.
  NON_GATING_ENTRIES="$(grep -c '[^[:space:]]' "$HERE/non-gating.txt" || true)"
  case "$NON_GATING_ENTRIES" in
    ''|*[!0-9]*)
      echo "  FAIL  N1a NON_GATING is measurable -- the entry count was not a number ('$NON_GATING_ENTRIES'), so nothing was compared"; FAIL=$((FAIL+1)) ;;
    *)
      echo "  PASS  N1a NON_GATING is measurable"; PASS=$((PASS+1))
      if [ "$NON_GATING_ENTRIES" -eq 0 ]; then
        echo "  PASS  N1 the NON_GATING heredoc is empty"; PASS=$((PASS+1))
      else
        echo "  FAIL  N1 the NON_GATING heredoc is empty -- found $NON_GATING_ENTRIES entr(y|ies); each is a path this guard no longer sees:"; FAIL=$((FAIL+1))
        # No pipe: the guard under test bans piping into a consumer that can
        # exit early ("NO PIPE into `grep -q` anywhere in this job, deliberately"),
        # and this block refuses to infer anything from unprobed output, so it
        # should not model the shape it argues against. awk slices in-process.
        # Skip blank lines, so the listing and the "... and N more" arithmetic
        # agree with the count above whenever a blank line sits between entries.
        # (`NF` and the count's `[^[:space:]]` are not the same predicate -- awk's
        # default FS ignores CR/VT/FF -- but the extractor writes this file with
        # \n line endings from PyYAML-normalised scalars, so none can occur.)
        awk 'NF && ++n<=16 {print "        | " $0}' "$HERE/non-gating.txt"
        [ "$NON_GATING_ENTRIES" -gt 16 ] && echo "        | ... and $((NON_GATING_ENTRIES - 16)) more (listing capped at 16)"
      fi ;;
  esac
fi

echo ""
echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
