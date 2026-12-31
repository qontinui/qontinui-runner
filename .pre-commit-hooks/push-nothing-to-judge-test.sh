#!/usr/bin/env bash
#
# Tests for `push_sends_nothing_to_judge` (lib/push-range.sh), asked by the five hooks
# of the pre-push stage: which pushes pass the WHOLE stage without a build, and which
# are judged as before.
#
# Run: bash .pre-commit-hooks/push-nothing-to-judge-test.sh
#
# Each case is a real `git push` to a throwaway remote, through this repo's own hook
# scripts and its own .pre-commit-config.yaml, under both kinds of hook:
#   * the pre-commit framework, installed with `pre-commit install`. Skipped with a
#     stated reason where no Python can import it;
#   * a shim like the one that qontinui-claude-config's install-repo-git-hooks.sh
#     writes: every pre-push script gets its own copy of git's whole list, no
#     arguments, QONTINUI_HOOK_REMOTE_NAME, and no `files:` filter.
# `cargo`, the untimed-subprocess checker and the cases of the attribution suite (100 s)
# are stand-ins that record that they ran.

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CONFIG="$SCRIPT_DIR/../.pre-commit-config.yaml"
# shellcheck source=lib/pre-commit-python.sh
. "$SCRIPT_DIR/lib/pre-commit-python.sh"

# Git exports GIT_DIR and friends to every hook it runs; they override `git -C` and
# would aim the fixtures at the real repository. Same list as push-range-test.sh.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY \
    GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX \
    GIT_INTERNAL_SUPER_PREFIX GIT_CONFIG GIT_CONFIG_COUNT \
    GIT_CONFIG_SYSTEM GIT_NAMESPACE GIT_INDEX_VERSION GIT_QUARANTINE_PATH \
    GIT_PUSH_CERT GIT_REFLOG_ACTION
unset PRE_COMMIT PRE_COMMIT_HOME PRE_COMMIT_FROM_REF PRE_COMMIT_TO_REF \
    PRE_COMMIT_REMOTE_BRANCH PRE_COMMIT_REMOTE_NAME PRE_COMMIT_LOCAL_BRANCH \
    PRE_COMMIT_REMOTE_URL SKIP QONTINUI_HOOK_REMOTE_NAME QONTINUI_HOOK_REPO_ROOT \
    QONTINUI_PREPUSH_ALLOW_STASH QONTINUI_PREPUSH_STASH_STORE QONTINUI_PREPUSH_SKIP \
    QONTINUI_PREPUSH_SKIP_ALL QONTINUI_PREPUSH_STRICT QONTINUI_GEN_EVENTS_DRIFT_STRICT \
    GEN_EVENTS_STAGE_HINT CARGO_TARGET_DIR QONTINUI_PREPUSH_CARGO_GUARD QONTINUI_ROOT \
    QONTINUI_PREPUSH_TREE_GUARD_LIB_DIR
export QONTINUI_PREPUSH_NO_TTY=1
# A global core.hooksPath makes pre-commit refuse to install, and git skip its hook.
export GIT_CONFIG_GLOBAL=/dev/null

PASS=0 FAIL=0 SKIPPED=0
TMP="$(mktemp -d -t push-nothing-XXXXXX)" || exit 1
trap 'chmod -R u+w "$TMP" 2>/dev/null; rm -rf "$TMP"' EXIT
ok()  { PASS=$((PASS + 1)); printf '  ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL + 1)); printf '  FAIL %s\n' "$1"; printf '%s\n' "${2:-}" | sed 's/^/         /'; }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1" "want: $2"$'\n'"got:  $3"$'\n'"${4:-}"; fi; }

echo "the config: what runs at push time"

# The hooks that come from another repository would run over files of the checkout.
REMOTE_HOOKS="$(awk '/^  - repo:/ {on = ($3 != "local")} on' "$CONFIG")"
check "each hook from another repository is declared for the commit stage only" \
    "$(grep -c '^      - id:' <<< "$REMOTE_HOOKS")" \
    "$(grep -c '^        stages: \[pre-commit\]$' <<< "$REMOTE_HOOKS")"
# "<id> <script>" of each local hook that runs at push time.
STAGE="$(awk '
    function flush() { if (id != "" && (st == "" || st ~ /pre-push/)) print id, script; id = "" }
    /^  - repo:/ {flush(); on = ($3 == "local")}
    !on {next}
    /^      - id:/ {flush(); id = $3; st = ""; script = ""}
    /^        entry: bash / {script = $3}
    /^        stages:/ {st = $0}
    END {flush()}' "$CONFIG")"
check "and the push stage is the five scripts that ask" \
    "prepush-stash-guard gen-events-drift gen-events-attribution-test cargo-prepush untimed-subprocess" \
    "$(awk '{printf "%s%s", s, $1; s = " "}' <<< "$STAGE")"

G() { git -C "$WORK" "$@"; }
sha() { G rev-parse "$1"; }
commit() { # <path> <text> -> a new commit on the checked-out branch
    mkdir -p "$WORK/$(dirname "$1")"
    printf '%s\n' "$2" >> "$WORK/$1"
    G add -A && G commit --quiet --no-verify -m "touch $1"
}
row() { # <parent or ""> -> a ledger commit
    local tree
    tree="$(printf '100644 blob %s\tledger.tsv\n' \
        "$(printf 'row after %s\n' "$1" | G hash-object -w --stdin)" | G mktree)"
    G commit-tree "$tree" ${1:+-p "$1"} -m "lane ledger"
}

# A clone whose branch `lane/auto-1/1` has, on the remote too, one commit more than
# main, with files that start every hook of the stage. $1: framework | shim
fixture() {
    KIND="$1"
    ROOT="$(mktemp -d "$TMP/f.XXXXXX")"
    WORK="$ROOT/work" REMOTE="$ROOT/remote.git" LOG="$ROOT/ran.log"
    git init --quiet --bare --initial-branch=main "$REMOTE"
    git init --quiet --initial-branch=main "$WORK"
    G config user.email t@example.invalid; G config user.name test; G config core.autocrlf false
    G remote add origin "$REMOTE"
    mkdir -p "$WORK/src-tauri/src" "$WORK/scripts" "$ROOT/bin"
    cp -R "$SCRIPT_DIR" "$WORK/.pre-commit-hooks"
    # Behind its question the attribution suite only says that it went on.
    SUITE=gen-events-drift-attribution-test.sh
    awk '{print} /^if LANE_NOTE=/ {q = 1} q && /^fi$/ {print "echo suite >> \"$RAN_LOG\"; exit 0"; q = 0}' \
        "$SCRIPT_DIR/$SUITE" > "$WORK/.pre-commit-hooks/$SUITE"
    grep -q '^echo suite' "$WORK/.pre-commit-hooks/$SUITE" || { echo "  FATAL $SUITE asks no question" >&2; exit 1; }
    awk '/^  - repo:/ {off = ($3 != "local")} !off' "$CONFIG" > "$WORK/.pre-commit-config.yaml"
    printf 'fn a() {}\n' > "$WORK/src-tauri/src/lib.rs"
    printf '{}\n' > "$WORK/data.json"
    printf '[package]\nname = "app"\n' > "$WORK/src-tauri/Cargo.toml"
    printf 'import os\nopen(os.environ["RAN_LOG"], "a").write("scan\\n")\n' \
        > "$WORK/scripts/check_untimed_subprocess.py"
    cat > "$ROOT/bin/cargo" <<'SHIM'
#!/usr/bin/env bash
echo cargo >> "$RAN_LOG"
[ "${1:-}" != metadata ] || printf '{"packages":[],"target_directory":"%s","version":1}\n' "$PWD/target"
SHIM
    chmod +x "$ROOT/bin/cargo"
    G add -A; G commit --quiet -m base
    G push --quiet origin main
    G checkout --quiet -b lane/auto-1/1
    BASE="$(sha HEAD)"
    printf '\n# pushed\n' >> "$WORK/.pre-commit-hooks/lib/push-range.sh"
    printf '\n[dependencies]\n' >> "$WORK/src-tauri/Cargo.toml"
    commit src-tauri/src/schema_export.rs 'fn pushed() {}'
    PUSHED="$(sha HEAD)"
    G push --quiet origin lane/auto-1/1
    G fetch --quiet origin
    if [ "$KIND" = framework ]; then
        (cd "$WORK" && PRE_COMMIT_HOME="$ROOT/store" "$PY" -m pre_commit install --hook-type pre-push) >/dev/null 2>&1
    else
        {
            printf '#!/usr/bin/env bash\nunset QONTINUI_HOOK_REMOTE_NAME; list="$(mktemp)"; cat > "$list"; rc=0\n'
            printf 'case "${1:-}" in ""|[!A-Za-z0-9]*|*[!A-Za-z0-9._-]*) ;; *) export QONTINUI_HOOK_REMOTE_NAME="$1" ;; esac\n'
            printf 'export QONTINUI_HOOK_REPO_ROOT="$(git rev-parse --show-toplevel)"\n'
            while read -r id script; do
                printf 'case ",${SKIP:-}," in *,%s,*) ;; *) bash -- %s < "$list" || rc=1 ;; esac\n' "$id" "$script"
            done <<< "$STAGE"
            printf 'rm -f "$list"; exit "$rc"\n'
        } > "$WORK/.git/hooks/pre-push"
        chmod +x "$WORK/.git/hooks/pre-push"
    fi
    [ -x "$WORK/.git/hooks/pre-push" ] || { echo "  FATAL no $KIND hook was installed" >&2; exit 1; }
}
push() { # <arguments of git push>; sets RC, OUT and RAN
    : > "$LOG"
    OUT="$(cd "$WORK" && RAN_LOG="$LOG" PATH="$ROOT/bin:$PATH" PRE_COMMIT_HOME="$ROOT/store" \
        SKIP="${SKIP_IDS:-}" git push "$@" 2>&1 </dev/null)"
    RC=$?
    RAN="$(sort -u "$LOG" | tr '\n' ' ')"
}
there() { git -C "$REMOTE" rev-parse -q --verify "$1" || echo absent; }

# The whole stage, no build, no scan, and the remote has it.
passes() { # <label> <remote ref> <what it holds afterwards> <git push arguments>
    local label="$1" ref="$2" want="$3"; shift 3
    SKIP_IDS="" push "$@"
    check "$KIND: $label -> passes, nothing is built or scanned" "0 [] $want" "$RC [$RAN] $(there "$ref")" "$OUT"
    # The framework's files: filters and its own reading of the list may start no hook.
    [ "$KIND" = framework ] || check "$KIND:   and each of the four hooks says why" 4 \
        "$(grep -c "$WHY" <<< "$OUT")" "$OUT"
}
# Judged: the two hooks with stand-ins ran. The other two would need a schemas checkout
# and minutes; they ask the same function. $BY: which of them the push starts, where
# the way a kind of hook reads the push leaves one out.
judged() { # <label> <git push arguments>
    local label="$1"; shift
    SKIP_IDS=gen-events-drift,gen-events-attribution-test push "$@"
    check "$KIND: $label -> judged" "${BY:-cargo scan }" "$RAN" "$OUT"
}
RECORDS="only plan-lane records" HELD="brings no commit that main and the lanes of origin lack" DELETES="only deletes"

cases() {
    echo
    echo "$1: pushes that bring nothing to judge"
    fixture "$1"
    R1="$(row "")"
    WHY="$RECORDS" passes "a ledger's first row" refs/lanes/auto-1/ledger "$R1" origin "$R1:refs/lanes/auto-1/ledger"
    printf 'fn unsaved( {\n' >> "$WORK/src-tauri/src/lib.rs"
    R2="$(row "$R1")"
    WHY="$RECORDS" passes "a ledger's next row, from a worktree with unsaved edits" \
        refs/lanes/auto-1/ledger "$R2" origin "$R2:refs/lanes/auto-1/ledger"
    check "$KIND:   and the edits are still there" "fn unsaved( {" "$(tail -n 1 "$WORK/src-tauri/src/lib.rs")"
    WHY="$HELD" passes "a new branch at a commit that only another lane's branch holds" \
        refs/heads/lane/auto-5/1 "$PUSHED" origin "$PUSHED:refs/heads/lane/auto-5/1"
    G push --quiet --no-verify origin :refs/heads/lane/auto-5/1

    # What evict does: save the unfinished work, set the branch back.
    printf '{"half": \n' > "$WORK/data.json"
    commit src-tauri/src/lib.rs 'fn more( {'
    SAVED="$(sha HEAD)"
    WHY="$RECORDS" passes "unfinished work with a half-written JSON file, saved under refs/lanes/" \
        refs/lanes/auto-1/evict/x "$SAVED" origin "$SAVED:refs/lanes/auto-1/evict/x"
    printf 'fn still_here( {\n' >> "$WORK/src-tauri/src/lib.rs"
    WHY="$HELD" passes "the branch set back, unfinished work still in the worktree" \
        refs/heads/lane/auto-1/1 "$BASE" --force origin "$BASE:refs/heads/lane/auto-1/1"
    MAIN="$(G commit-tree "$PUSHED^{tree}" -p "$BASE" -m landed)"
    G push --quiet --no-verify origin "$MAIN:refs/heads/main"
    WHY="$HELD" passes "a new branch at a commit that only main holds" \
        refs/heads/lane/auto-2/1 "$MAIN" origin "$MAIN:refs/heads/lane/auto-2/1"
    # An evict on another machine fetches by commit id, and refs/remotes/ stays behind.
    G push --quiet --no-verify --force origin "$SAVED:refs/heads/lane/auto-1/1"
    G update-ref refs/remotes/origin/lane/auto-1/1 "$BASE"
    WHY="$HELD" passes "the branch set back, from a clone that knows its tip only from the push" \
        refs/heads/lane/auto-1/1 "$PUSHED" --force origin "$PUSHED:refs/heads/lane/auto-1/1"
    # A branch that was written anew no longer holds the commit; the tool notes it at `cut`.
    G push --quiet --no-verify --force origin "$R1:refs/heads/lane/auto-1/1"
    G update-ref refs/remotes/origin/lanes/auto-1/cut "$PUSHED"
    WHY="$HELD" passes "the branch set back to a commit that the tool noted" \
        refs/heads/lane/auto-1/1 "$PUSHED" --force origin "$PUSHED:refs/heads/lane/auto-1/1"
    WHY="$DELETES" passes "a push that only deletes a branch" \
        refs/heads/lane/auto-2/1 absent origin --delete lane/auto-2/1
    G push --quiet --no-verify origin "$BASE:refs/heads/gone"
    WHY="$RECORDS" passes "a ledger's row beside a deletion" \
        refs/lanes/auto-9/ledger "$R1" origin "$R1:refs/lanes/auto-9/ledger" :refs/heads/gone

    echo
    echo "$1: pushes that are judged as before"
    fixture "$1"
    commit src-tauri/src/lib.rs 'fn new() {}'
    NEW="$(sha HEAD)"
    printf 'fn unsaved() {}\n' >> "$WORK/src-tauri/src/lib.rs"
    if [ "$KIND" = framework ]; then
        SKIP_IDS=gen-events-drift,gen-events-attribution-test push origin "$NEW:refs/heads/lane/auto-1/1"
        check "$KIND: new commits from a worktree with unsaved edits -> refused by the stash guard" \
            "1 [] $PUSHED yes" "$RC [$RAN] $(there refs/heads/lane/auto-1/1) $(grep -q 'REFUSED' <<< "$OUT" && echo yes)" "$OUT"
    fi
    G checkout --quiet -- .
    judged "a commit that the remote has only under refs/lanes/, not fetched" origin "$NEW:refs/heads/topic-a"
    # As `lane.sh close` does it: saved under refs/lanes/, fetched, then pushed to the
    # lane's branch, which exists. (For a NEW branch pre-commit asks its own question,
    # without our exceptions, and starts no hook.)
    G push --quiet --no-verify origin :refs/heads/topic-a
    for SAVE in resolved/1 evict/run/1 later-kind/1 evict/run/cut; do
        G fetch --quiet --prune origin
        G push --quiet --no-verify origin "$NEW:refs/lanes/auto-1/$SAVE"
        G fetch --quiet origin "+refs/lanes/auto-1/$SAVE:refs/remotes/origin/lanes/auto-1/$SAVE"
        judged "a commit that the remote has only under refs/lanes/auto-1/$SAVE, fetched" --dry-run origin "$NEW:refs/heads/lane/auto-1/1"
    done
    G fetch --quiet --prune origin
    judged "a branch with new commits" --dry-run origin "$NEW:refs/heads/lane/auto-1/1"
    judged "new commits sent to refs/agent/" --dry-run origin "$NEW:refs/agent/m-a"
    judged "one branch deleted, new commits to another" --dry-run origin :refs/heads/main "$NEW:refs/heads/topic-c"
    # Unfinished work that was saved on a branch, with hooks skipped.
    for SAVE in lane-evict/run/1 wip/x; do
        G push --quiet --no-verify origin "$NEW:refs/heads/$SAVE"
        G fetch --quiet origin
        judged "a commit that the remote has only on the branch $SAVE" --dry-run origin "$NEW:refs/heads/lane/auto-1/1"
        G push --quiet --no-verify origin ":refs/heads/$SAVE"
    done
    judged "a commit of a lane's branch sent to main" --dry-run origin "$PUSHED:refs/heads/main"
    # pre-commit names the first ref only, and that one brings nothing.
    G branch --quiet lane/auto-3/1 "$PUSHED"; G branch --quiet zzz "$NEW"
    G push --quiet --no-verify origin "$BASE:refs/heads/lane/auto-3/1"
    judged "a branch that brings nothing before one with new commits, by name" --dry-run origin lane/auto-3/1 zzz
    # pre-commit lists the files of `from...to`, and a branch set back has none there: only
    # the hook with `always_run` starts.
    [ "$KIND" = shim ] || local BY="cargo "
    judged "a branch set back over a URL, which names no remote" --dry-run --force "$REMOTE" "$BASE:refs/heads/lane/auto-1/1"
    # Nothing under refs/remotes/origin/ says what the remote has, and a new branch neither.
    G for-each-ref --format='delete %(refname)' refs/remotes/origin | G update-ref --stdin --no-deref
    BY="cargo scan " judged "a new branch, from a clone that knows nothing of the remote" --dry-run origin "$BASE:refs/heads/lane/auto-4/1"
}

only_shim() {
    echo
    echo "shim: more than one ref, and lists that say little"
    fixture shim
    commit src-tauri/src/lib.rs 'fn new() {}'
    NEW="$(sha HEAD)" R1="$(row "")"
    judged "a ledger beside a branch with new commits" --dry-run origin "$R1:refs/lanes/auto-1/ledger" "$NEW:refs/heads/topic"
    judged "a branch set back beside one with new commits" --dry-run --force origin "$BASE:refs/heads/lane/auto-1/1" "$NEW:refs/heads/topic"
    # The cargo gate asks for the range by itself, and it is empty here.
    BY="scan " judged "a commit of main sent to refs/agent/" --dry-run origin "$BASE:refs/agent/m-b"
    BY="scan " judged "a tag at a commit of main" --dry-run origin "$BASE:refs/tags/v1"
    WHY="beside plan-lane records" passes "a branch set back beside a ledger" refs/heads/lane/auto-1/1 "$BASE" \
        --force origin "$BASE:refs/heads/lane/auto-1/1" "$R1:refs/lanes/auto-1/ledger"

    # By hand, and with the empty list that `git push --mirror` can send. HEAD has new Rust.
    ask() { (cd "$WORK" && . .pre-commit-hooks/lib/push-range.sh && push_sends_nothing_to_judge; printf '%s [%s]' "$?" "$PUSH_PASS_NOTE"); }
    ZERO="$(printf '0%.0s' $(seq 40))"
    check "an empty list is not taken for deletions" "1 []" "$(QONTINUI_HOOK_REMOTE_NAME=origin ask </dev/null)"
    check "a deletion before a line that is cut off is judged" "1 []" \
        "$(printf '(delete) %s refs/heads/x %s\nrefs/heads/y %s' "$ZERO" "$BASE" "$NEW" | QONTINUI_HOOK_REMOTE_NAME=origin ask)"
    check "a deletion beside a malformed line is judged" "1 []" \
        "$(printf '(delete) %s refs/heads/x %s\nnonsense\n' "$ZERO" "$BASE" | QONTINUI_HOOK_REMOTE_NAME=origin ask)"
    check "a tip that is not in this clone is judged" "1 []" \
        "$(printf 'x %s refs/heads/x %s\n' "$(printf '1%.0s' $(seq 40))" "$ZERO" | QONTINUI_HOOK_REMOTE_NAME=origin ask)"
    check "without the remote's name a branch is judged" "1 []" \
        "$(printf 'x %s refs/heads/x %s\n' "$BASE" "$ZERO" | ask)"
    : > "$LOG"
    OUT="$(cd "$WORK" && RAN_LOG="$LOG" PATH="$ROOT/bin:$PATH" bash .pre-commit-hooks/cargo-prepush.sh 2>&1 </dev/null)"
    check "a run without any information about refs still measures HEAD" "cargo" "$(sort -u "$LOG")" "$OUT"
}

# The two kinds do not depend on each other, so they run side by side.
( cases shim; only_shim; printf 'counts %s %s\n' "$PASS" "$FAIL" ) > "$TMP/shim.out" 2>&1 &
if PY="$(pre_commit_python)"; then
    ( PASS=0 FAIL=0; cases framework; printf 'counts %s %s\n' "$PASS" "$FAIL" ) > "$TMP/framework.out" 2>&1
else
    SKIPPED=1
    printf '\n  skip the framework cases — no Python here can import pre_commit\ncounts 0 0\n' > "$TMP/framework.out"
fi
wait
PASS=0 FAIL=0
for part in shim framework; do
    grep -v '^counts ' "$TMP/$part.out"
    read -r _ p f <<< "$(grep '^counts ' "$TMP/$part.out")"
    # No count: that half stopped before its end.
    [ -n "${f:-}" ] || { bad "the $part half ran to its end"; p=0 f=0; }
    PASS=$((PASS + p)) FAIL=$((FAIL + f))
done
echo
printf 'passed: %d  failed: %d  skipped: %d\n' "$PASS" "$FAIL" "$SKIPPED"
[ "$FAIL" -eq 0 ]
