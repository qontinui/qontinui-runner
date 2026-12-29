#!/usr/bin/env bash
#
# Tests for how `gen-events-drift.sh` finds the repository root, and for the
# one push it does not look at.
#
# Run: bash .pre-commit-hooks/gen-events-drift-root-test.sh
#
# The commit-sourced pre-push shim (qontinui-claude-config
# scripts/install-repo-git-hooks.sh, shim v2) may run this hook from a copy of
# .pre-commit-hooks/ extracted into a private temp dir. A root derived from the
# script's own location ("$SCRIPT_DIR/..") is then the temp dir, so the hook
# looks for ../qontinui-schemas there, reports CANNOT EVALUATE and checks nothing.
#
# Each case stops at the hook's first sibling check (no qontinui-schemas beside
# the fixture), whose message names the path the hook derived — so nothing here
# needs a Rust toolchain or a schemas checkout. What is pinned is WHICH root:
#
#   * extracted copy, QONTINUI_HOOK_REPO_ROOT exported -> that root
#   * extracted copy, no export, cwd at a checkout     -> the cwd's top level
#   * in place, run by path from an unrelated cwd      -> the script's checkout
#   * an exported root that is not this repo (no src-tauri/) -> ignored
#   * in place in a LINKED worktree, with the GIT_DIR git exports to hooks
#                                                       -> that worktree
#
# A push of a plan lane's ledger stops the hook before that check, so the same
# message tells the two apart. The attribution suite is a hook at that stage as
# well and stops for the same push.

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
HOOK_DIR="$SCRIPT_DIR"

# Under a hook, GIT_DIR and friends override `git -C`; start from none of them.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_PREFIX GIT_COMMON_DIR \
      GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES \
      QONTINUI_HOOK_REPO_ROOT QONTINUI_SCHEMAS_DIR QONTINUI_GEN_EVENTS_DRIFT_STRICT \
      PRE_COMMIT PRE_COMMIT_FROM_REF PRE_COMMIT_TO_REF PRE_COMMIT_REMOTE_NAME \
      PRE_COMMIT_REMOTE_URL PRE_COMMIT_REMOTE_BRANCH PRE_COMMIT_LOCAL_BRANCH 2>/dev/null

T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT

pass=0; fail=0
ok()  { pass=$((pass+1)); echo "  PASS  $1"; }
bad() { fail=$((fail+1)); echo "  FAIL  $1"; [ -n "${2:-}" ] && printf '%s\n' "$2" | sed 's/^/        /'; }

# A fixture "checkout" with no qontinui-schemas sibling. The hook prints the
# lookup as "<root>/../qontinui-schemas", with <root> in pwd form.
mkdir -p "$T/ws/repo" "$T/elsewhere" "$T/other/root/src-tauri" "$T/bogus/root"
git -C "$T/ws/repo" init -q
git -C "$T/ws/repo" -c user.name=t -c user.email=t@example.invalid commit -q --allow-empty -m init
WS="$(cd "$T/ws" && pwd)"
OTHER="$(cd "$T/other" && pwd)"
BOGUS="$(cd "$T/bogus" && pwd)"

# The extracted copy: the whole hook directory, outside any git checkout.
mkdir -p "$T/extract"
cp -R "$HOOK_DIR" "$T/extract/hooks"
EXTRACTED="$T/extract/hooks/gen-events-drift.sh"

# The in-place copy: the hook directory inside the fixture checkout.
cp -R "$HOOK_DIR" "$T/ws/repo/.pre-commit-hooks"
INPLACE="$T/ws/repo/.pre-commit-hooks/gen-events-drift.sh"

expect_root() {  # name, expected repo root, output
  case "$3" in
    *"not found at $2/../qontinui-schemas"*) ok "$1" ;;
    *) bad "$1 (expected the sibling lookup beside $2)" "$3" ;;
  esac
}

echo "gen-events-drift root resolution"

out="$(cd "$T/ws/repo" && QONTINUI_HOOK_REPO_ROOT="$OTHER/root" bash "$EXTRACTED" </dev/null 2>&1)"
expect_root "extracted copy uses the exported QONTINUI_HOOK_REPO_ROOT" "$OTHER/root" "$out"

out="$(cd "$T/ws/repo" && bash "$EXTRACTED" </dev/null 2>&1)"
expect_root "extracted copy with no export uses the cwd's checkout" "$WS/repo" "$out"

out="$(cd "$T/elsewhere" && bash "$INPLACE" </dev/null 2>&1)"
expect_root "in-place copy run from an unrelated cwd uses its own checkout" "$WS/repo" "$out"

out="$(cd "$T/ws/repo" && QONTINUI_HOOK_REPO_ROOT="$BOGUS/root" bash "$EXTRACTED" </dev/null 2>&1)"
expect_root "an exported root without src-tauri/ is ignored for the cwd's checkout" "$WS/repo" "$out"

# A linked worktree: git exports an absolute GIT_DIR (and no GIT_WORK_TREE) to
# its hooks, which makes a naive `git -C <hooks dir> rev-parse --show-toplevel`
# answer the hooks dir itself.
git -C "$T/ws/repo" worktree add -q --detach "$T/ws/wt" 2>/dev/null
cp -R "$HOOK_DIR" "$T/ws/wt/.pre-commit-hooks"
WT_GIT_DIR="$(git -C "$T/ws/wt" rev-parse --absolute-git-dir)"
out="$(cd "$T/ws/wt" && GIT_DIR="$WT_GIT_DIR" bash "$T/ws/wt/.pre-commit-hooks/gen-events-drift.sh" </dev/null 2>&1)"
expect_root "in place in a linked worktree under the hook's GIT_DIR uses that worktree" "$WS/wt" "$out"

echo "a push of a plan lane's ledger"

SHA="$(git -C "$T/ws/repo" rev-parse HEAD)"
ZERO="0000000000000000000000000000000000000000"
LEDGER_LINE="$SHA $SHA refs/lanes/auto-1/ledger $ZERO"
BRANCH_LINE="refs/heads/topic $SHA refs/heads/topic $ZERO"
SUITE="$T/ws/repo/.pre-commit-hooks/gen-events-drift-attribution-test.sh"

expect_end() {  # name, expected "<where> <rc>", rc, output
  local where=elsewhere
  case "$4" in
    *"not found at"*) where=lookup ;;
    *"this push sends only plan-lane records, "*": refs/lanes/auto-1/ledger. Nothing "*) where=stopped ;;
    *"pre-commit names one ref of this push, refs/lanes/auto-1/ledger, "*". Nothing "*) where=stopped-for-one ;;
  esac
  if [ "$where $3" = "$2" ]; then ok "$1"; else bad "$1 (expected $2, got $where $3)" "$4"; fi
}

# STRICT turns every "cannot evaluate" into exit 1. This is not one of them.
out="$(cd "$T/ws/repo" && QONTINUI_GEN_EVENTS_DRIFT_STRICT=1 bash "$INPLACE" <<<"$LEDGER_LINE" 2>&1)"
expect_end "a ledger on git's stdin stops the hook, also under STRICT" "stopped 0" "$?" "$out"

out="$(cd "$T/ws/repo" && QONTINUI_GEN_EVENTS_DRIFT_STRICT=1 PRE_COMMIT_REMOTE_NAME=origin \
  PRE_COMMIT_REMOTE_BRANCH=refs/lanes/auto-1/ledger bash "$INPLACE" </dev/null 2>&1)"
expect_end "a ledger named by pre-commit stops the hook, also under STRICT" "stopped-for-one 0" "$?" "$out"

out="$(cd "$T/ws/repo" && QONTINUI_GEN_EVENTS_DRIFT_STRICT=1 bash "$INPLACE" <<<"$BRANCH_LINE" 2>&1)"
expect_end "a branch on git's stdin does not" "lookup 1" "$?" "$out"

out="$(cd "$T/ws/repo" && QONTINUI_GEN_EVENTS_DRIFT_STRICT=1 bash "$INPLACE" <<<"$LEDGER_LINE
$BRANCH_LINE" 2>&1)"
expect_end "a ledger beside a branch does not" "lookup 1" "$?" "$out"

out="$(cd "$T/ws/repo" && timeout -k 5 60 bash "$SUITE" <<<"$LEDGER_LINE" 2>&1)"
expect_end "the attribution suite, run as a hook, stops for a ledger" "stopped 0" "$?" "$out"

# Its first line is enough to see that it runs its cases, and then it is stopped.
# A pipe into `head` does not stop it where SIGPIPE is ignored, as on CI's runner.
(cd "$T/ws/repo" && TMPDIR="$T" exec timeout -k 5 60 bash "$SUITE" <<<"$BRANCH_LINE" >"$T/suite.out" 2>&1) &
suite=$!
until [ -s "$T/suite.out" ] || ! kill -0 "$suite" 2>/dev/null; do sleep 0.1; done
kill "$suite" 2>/dev/null
wait "$suite" 2>/dev/null
out="$(head -n 1 "$T/suite.out")"
if [ "$out" = "gen-events-drift attribution" ]; then
  ok "and runs its cases for a branch"
else
  bad "and runs its cases for a branch" "$out"
fi

echo "gen-events-drift-root: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
