#!/usr/bin/env bash
#
# Tests for `lib/push-range.sh` — the base-ref cascade that decides what
# "the pushed range" means — and for the two behaviours `cargo-prepush.sh`
# builds on top of it: the src-tauri/ diff scoping, and the workspace preflight
# that declines when cargo cannot load the manifest tree.
#
# Run: bash .pre-commit-hooks/push-range-test.sh
#
# A SIBLING of gen-events-drift-attribution-test.sh rather than growth of it:
# that file's header scopes it to `lib/gen-events-attribution.sh` and its
# helpers are built around attribution state (ATTRIBUTION_STATE,
# ATTRIBUTION_BASE_REF). One test file per lib file keeps the mapping trivial.
# The throwaway-git-repo harness is COPIED from it, which is the point of
# citing it as a pattern.
#
# Everything here builds real git repos with a real `origin` under $TMPDIR.
# The diff-scope cases need NO Rust toolchain: `cargo` is replaced by a
# recording shim on PATH, so "did the gate run?" is answered by whether the
# shim was invoked rather than by paying a build. The last two cases DO need a
# real `cargo` (they assert on cargo's own manifest-load error text) and are
# SKIPPED WITH A STATED REASON when it is absent — never silently passed.
# The cases that expect a content edit to be excused need a working UTF-8 check
# (iconv, python3, python or node) and are SKIPPED the same way without one. The
# arms that need one particular tool are counted as `not run` instead.
#
# THE REGRESSION THIS FILE EXISTS FOR
#
# `cargo-prepush.sh` used to scope its diff on a bare `git rev-parse @{u}`. An
# allocated agent worktree's branch has no upstream until its first push
# completes, so the check never fired there and every worktree push — including
# TS-only ones — paid the full Rust gate. The first case below is that bug.

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib/push-range.sh
. "$SCRIPT_DIR/lib/push-range.sh"

PREPUSH="$SCRIPT_DIR/cargo-prepush.sh"

# MUST come before the first `git`. Git exports GIT_DIR (and friends) to every
# hook it runs, and those OVERRIDE `git -C` — so without this, a run from a
# real pre-push hook aims every fixture below at the REAL repository. That is
# not hypothetical: it happened to this file's sibling the first time it ran
# from a hook, and it committed its fixtures onto the branch being pushed.
# `unset` (not a subshell) so the child processes we exec below are clean too.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY \
    GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX \
    GIT_INTERNAL_SUPER_PREFIX GIT_CONFIG GIT_CONFIG_COUNT \
    GIT_CONFIG_GLOBAL GIT_CONFIG_SYSTEM GIT_NAMESPACE \
    GIT_INDEX_VERSION GIT_QUARANTINE_PATH GIT_PUSH_CERT \
    GIT_REFLOG_ACTION
# The hook reads these from the environment; a developer running the tests with
# one exported must not silently change what is under test.
unset QONTINUI_PREPUSH_SKIP QONTINUI_PREPUSH_SKIP_ALL QONTINUI_PREPUSH_STRICT
# The shared-target resolution reads these too: an exported CARGO_TARGET_DIR,
# guard override or workspace root would decide the linked-worktree cases below
# instead of the fixture.
unset CARGO_TARGET_DIR QONTINUI_PREPUSH_CARGO_GUARD QONTINUI_ROOT
# The tree-lock guard reads these; an exported lib dir, wait bound or lock
# claim would put the guard arms below under the developer's own environment.
unset QONTINUI_PREPUSH_TREE_GUARD_LIB_DIR QONTINUI_PREPUSH_TREE_LOCK_MAX_WAIT \
    CARGO_VERIFY_TREE_LOCK_HELD CARGO_VERIFY_TREE_LOCK_PROOF CARGO_BUILD_TARGET_DIR \
    CARGO_VERIFY_TREE_LOCK_MAX_WAIT CARGO_VERIFY_TREE_LOCK_MODE \
    AGENT_BUILD_STALL_SECS AGENT_BUILD_MAX_WALL_SECS
# The guard's "taking the tree lock" notice goes to /dev/tty; ~20 hook runs
# below must not write it onto the developer's terminal.
export QONTINUI_PREPUSH_NO_TTY=1
# The pushed-range resolution reads these. A developer running the tests from
# inside a real pre-commit pre-push invocation would otherwise have the RANGE
# under test decided by their own push.
unset PRE_COMMIT_FROM_REF PRE_COMMIT_TO_REF

PASS=0
FAIL=0
SKIP=0
NOT_RUN=0
WORK=""
UPSTREAM=""
SHIM_LOG=""

FIXTURE_ROOTS=()
cleanup() {
    local root
    for root in "${FIXTURE_ROOTS[@]:-}"; do
        [ -n "$root" ] || continue
        # `chmod -R` first: git makes objects read-only, which blocks `rm` on
        # some filesystems (notably a Windows checkout).
        chmod -R u+w "$root" 2>/dev/null || true
        rm -rf "$root"
    done
}
trap cleanup EXIT

check() {
    local label="$1" want="$2" got="$3"
    if [ "$want" = "$got" ]; then
        printf '  ok   %s\n' "$label"
        PASS=$((PASS + 1))
    else
        printf '  FAIL %s\n       want: %s\n       got : %s\n' "$label" "$want" "$got"
        FAIL=$((FAIL + 1))
    fi
}

pass_note() { printf '  ok   %s\n' "$1"; PASS=$((PASS + 1)); }
fail_note() { printf '  FAIL %s\n' "$1"; FAIL=$((FAIL + 1)); }

# A case this environment could not set up. Counted and reported in the summary
# rather than printed and forgotten: an arm that silently stops being exercised
# reads exactly like an arm that passes.
skip_note() { printf '  SKIP %s\n' "$1"; SKIP=$((SKIP + 1)); }
# For the arms that need one particular tool: CI's self-hosted lane refuses a
# summary holding the word SKIPPED, and of these tools it promises only node.
not_run_note() { printf '  not run %s\n' "$1"; NOT_RUN=$((NOT_RUN + 1)); }

# Does tool $1 work here as a strict UTF-8 check? This is the suite's OWN probe,
# deliberately not the hook's: a suite that asked the hook which tools exist
# would skip its cases whenever the hook's answer broke.
utf8_tool_works() {
    local -a cmd
    case "$1" in
        iconv) cmd=(iconv -f UTF-8 -t UTF-8) ;;
        python3 | python) cmd=("$1" -I -c 'import sys; sys.stdin.buffer.read().decode("utf-8")') ;;
        node) cmd=(node -e 'new TextDecoder("utf-8", { fatal: true }).decode(require("fs").readFileSync(0))') ;;
        *) return 1 ;;
    esac
    printf 'ok \xc3\xa9' | "${cmd[@]}" >/dev/null 2>&1 \
        && ! printf 'bad \xe9 x' | "${cmd[@]}" >/dev/null 2>&1
}

# The tools of the hook's list that work on this machine, space-separated.
UTF8_TOOLS=""
for _tool in iconv python3 python node; do
    if utf8_tool_works "$_tool"; then UTF8_TOOLS="$UTF8_TOOLS $_tool"; fi
done

# True when the hook has some tool to prove a content edit valid UTF-8. Without
# one it runs the gate by design, so a case expecting the excuse cannot be set
# up: it is skipped, by name.
can_excuse() {
    [ -n "$UTF8_TOOLS" ] && return 0
    skip_note "$1 (no working iconv, python3, python or node to check UTF-8 with)"
    return 1
}

# --------------------------------------------------------------------------
# Fixture: a repo with an `origin` remote whose `main` is the upstream of the
# local branch — the shape every real push has. A real clone rather than a
# faked remote-tracking ref, so `merge-base` resolves exactly as it does live.
# --------------------------------------------------------------------------
fixture() {
    local root
    # Hard-fail rather than continue: without this a failed `mktemp` leaves
    # $WORK pointing at the PREVIOUS fixture, and every later case then reports
    # a plausible-looking verdict about the wrong repo.
    if ! root="$(mktemp -d -t push-range-XXXXXX)" || [ ! -d "$root" ]; then
        printf '  FATAL could not create a fixture directory\n' >&2
        exit 1
    fi
    FIXTURE_ROOTS+=("$root")
    UPSTREAM="$root/upstream"
    WORK="$root/work"
    SHIM_LOG="$root/cargo-invocations"

    git init --quiet --initial-branch=main "$UPSTREAM"
    git -C "$UPSTREAM" config user.email t@example.com
    git -C "$UPSTREAM" config user.name t
    git -C "$UPSTREAM" config core.autocrlf false
    # Fixture commits must not run the developer machine's git hooks: a global
    # core.hooksPath would aim these throwaway repos at this repo's own
    # pre-commit install, and a hook failing on a two-line fixture would read
    # as a cascade bug.
    git -C "$UPSTREAM" config core.hooksPath "$UPSTREAM/.git/no-hooks"
    mkdir -p "$UPSTREAM/src-tauri/src" "$UPSTREAM/src" \
        "$UPSTREAM/crates/thing/src" "$UPSTREAM/src/components/app"
    # An in-repo path dependency and a build-script input: `cd src-tauri &&
    # cargo clippy` compiles the first and build.rs fatally reads the second,
    # so both are gate inputs that live OUTSIDE src-tauri/.
    printf '// dep\n' > "$UPSTREAM/crates/thing/src/lib.rs"
    printf 'export const VALID_TAB_IDS = [];\n' > "$UPSTREAM/src/components/app/tab-types.ts"
    cat > "$UPSTREAM/src-tauri/build.rs" <<'BUILDRS'
fn main() {
    const TAB_TYPES_TS: &str = "../src/components/app/tab-types.ts";
    println!("cargo:rerun-if-changed={TAB_TYPES_TS}");
}
BUILDRS
    printf '// base\n'   > "$UPSTREAM/src-tauri/src/lib.rs"
    # An include_str!-style markdown body, so a content-only edit is expressible.
    printf '# body\n'    > "$UPSTREAM/src-tauri/src/body.md"
    printf '// ui\n'     > "$UPSTREAM/src/app.ts"
    printf '[workspace]\n' > "$UPSTREAM/Cargo.toml"
    printf '# lock\n'      > "$UPSTREAM/Cargo.lock"
    # NOT `clippy.toml` / `rust-toolchain.toml` in the BASE fixture. Two arms
    # below run a REAL `cargo metadata`, and a `rust-toolchain.toml` carrying an
    # empty `[toolchain]` table makes RUSTUP refuse before cargo starts — which
    # turns the workspace-preflight arms' typed decline into an unclassified
    # failure. The arms that test those two files create them themselves.
    cat > "$UPSTREAM/src-tauri/Cargo.toml" <<'TOML'
[package]
name = "app"
[dependencies]
thing = { path = "../crates/thing" }
TOML
    git -C "$UPSTREAM" add -A >/dev/null
    git -C "$UPSTREAM" commit --quiet -m base

    # `--config` and not a post-clone `git config`: the setting has to be in
    # force for the CHECKOUT, or the tree lands with CRLF and every file then
    # reads as modified against the index.
    git clone --quiet --config core.autocrlf=false "$UPSTREAM" "$WORK"
    git -C "$WORK" config user.email t@example.com
    git -C "$WORK" config user.name t
    git -C "$WORK" config core.hooksPath "$WORK/.git/no-hooks"

    # The fixture is only a fixture if git agrees. Compared through
    # `cd … && pwd -P` on BOTH sides rather than by string: on Git Bash $WORK is
    # an MSYS path while git answers with a Windows one, and those name the
    # same directory.
    local want got toplevel
    want="$(cd "$WORK" && pwd -P)"
    toplevel="$(git -C "$WORK" rev-parse --show-toplevel 2>/dev/null || true)"
    got=""
    [ -n "$toplevel" ] && got="$(cd "$toplevel" 2>/dev/null && pwd -P)"
    if [ -z "$got" ] || [ "$want" != "$got" ]; then
        printf '  FATAL fixture escaped: git -C %s resolves to %s\n' \
            "$want" "${got:-<unresolvable>}" >&2
        printf '        A git environment variable is overriding -C. Refusing to run.\n' >&2
        exit 1
    fi

    # A recording `cargo` shim. This is what makes "did the gate run?" answerable
    # without a Rust toolchain, a schemas checkout, or a ~minute build: the hook
    # under test shells out to `cargo`, so intercepting that call is a faithful
    # observation of the decision, not a simulation of it.
    mkdir -p "$root/bin"
    #
    # Two additions serve the tree-lock guard arms and are inert elsewhere:
    # `metadata` answers with the target_directory cargo would use (the guard
    # asks cargo rather than keeping a second resolver), and when a stub
    # tree-lock library is in play (STUB_LIB_LOG) every build call records
    # whether the stub lock was HELD at that moment — the property under test,
    # observed rather than inferred from call order alone.
    cat > "$root/bin/cargo" <<'SHIM'
#!/usr/bin/env bash
printf '%s | CARGO_TARGET_DIR=%s\n' "$*" "${CARGO_TARGET_DIR:-}" >> "$CARGO_SHIM_LOG"
if [ "${1:-}" = metadata ]; then
    [ "${STUB_META_EMPTY:-0}" = 1 ] && exit 0
    if [ "${STUB_META_RC:-0}" != 0 ]; then printf '%s\n' "${STUB_META_ERR:-}" >&2; exit "$STUB_META_RC"; fi
    printf '{"packages":[],"target_directory":"%s","version":1}\n' "${CARGO_TARGET_DIR:-$PWD/target}"
    exit 0
fi
if [ -n "${STUB_LIB_LOG:-}" ]; then
    printf 'cargo %s held=%s\n' "${1:-}" "$([ -f "$STUB_HELD" ] && echo yes || echo no)" >> "$STUB_LIB_LOG"
fi
if [ "${1:-}" = clippy ]; then
    i=0
    while [ "$i" -lt "${STUB_CLIPPY_LINTS:-0}" ]; do printf 'error: indexing may panic\n --> src/lib.rs:%s:1\n' "$i"; i=$((i + 1)); done
    if [ -n "${STUB_CLIPPY_OUT:-}" ]; then printf '%s\n' "$STUB_CLIPPY_OUT"; fi
    exit "${STUB_CLIPPY_RC:-0}"
fi
exit 0
SHIM
    chmod +x "$root/bin/cargo"
    SHIM_BIN="$root/bin"
    : > "$SHIM_LOG"
}

commit_change() {
    local path="$1" text="$2"
    mkdir -p "$WORK/$(dirname "$path")"
    printf '%s\n' "$text" >> "$WORK/$path"
    git -C "$WORK" add -A >/dev/null
    git -C "$WORK" commit --quiet -m "touch $path"
}

# Run the real hook in the fixture, with the recording shim ahead of any real
# cargo on PATH. Captures combined output; sets HOOK_RC and HOOK_OUT.
#
# `</dev/null` is load-bearing, not tidiness. The hook now reads git's pre-push
# ref list from stdin (`push_pushed_refs`), so whatever stdin the test runner
# happens to hand this script would otherwise decide the range under test —
# a terminal, an idle pipe, or a CI harness's own input. Pinning it to an empty
# stdin is what makes these cases assert the HEAD fallback specifically; the
# stdin arms below feed it deliberately instead.
run_prepush() {
    HOOK_OUT="$(cd "$WORK" && CARGO_SHIM_LOG="$SHIM_LOG" PATH="$SHIM_BIN:$PATH" \
        bash "$PREPUSH" 2>&1 </dev/null)"
    HOOK_RC=$?
}

# The same, but feeding the hook a pre-push ref list on stdin, the way git does.
# $1 is the whole stdin text.
run_prepush_with_stdin() {
    HOOK_OUT="$(cd "$WORK" && CARGO_SHIM_LOG="$SHIM_LOG" PATH="$SHIM_BIN:$PATH" \
        bash "$PREPUSH" 2>&1 <<<"$1")"
    HOOK_RC=$?
}

cargo_ran() {
    [ -s "$SHIM_LOG" ] && echo yes || echo no
}

echo "push-range / cargo-prepush diff scoping"
echo "  -- the base-ref cascade itself --"

# Fallback 1: the branch's own upstream.
fixture
check "with an upstream, that upstream is the base" "origin/main" "$(push_base_ref "$WORK")"

# Fallback 2: no upstream, but the remote publishes a default branch. Pointed at
# a non-`main` name so the resolved ref PROVES which fallback fired — with
# origin/HEAD -> origin/main the answer is the same string as fallback 3.
fixture
git -C "$WORK" update-ref refs/remotes/origin/trunk refs/remotes/origin/main
git -C "$WORK" symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/trunk
git -C "$WORK" update-ref -d refs/remotes/origin/main
git -C "$WORK" branch --unset-upstream >/dev/null 2>&1
check "with no upstream, origin/HEAD is the base" "origin/trunk" "$(push_base_ref "$WORK")"

# Fallback 3: no upstream and no published default branch.
fixture
git -C "$WORK" branch --unset-upstream >/dev/null 2>&1
# `symbolic-ref --delete`, never `update-ref -d`: the latter DEREFERENCES, so it
# would delete refs/remotes/origin/main and leave nothing for fallback 3.
git -C "$WORK" symbolic-ref --delete refs/remotes/origin/HEAD >/dev/null 2>&1
check "with neither, origin/main is the base" "origin/main" "$(push_base_ref "$WORK")"

# Nothing resolvable: returns NON-ZERO and prints nothing. The function takes no
# position on what the caller should do about it — that neutrality is what lets
# gen-events attribution fail closed while this hook fails open.
fixture
git -C "$WORK" branch --unset-upstream >/dev/null 2>&1
git -C "$WORK" remote remove origin >/dev/null 2>&1
git -C "$WORK" update-ref -d refs/remotes/origin/main >/dev/null 2>&1
git -C "$WORK" symbolic-ref --delete refs/remotes/origin/HEAD >/dev/null 2>&1
out="$(push_base_ref "$WORK")"; rc=$?
check "with no remote at all the cascade returns non-zero" "1" "$rc"
check "and prints nothing" "" "$out"

echo "  -- the Defect A regression: no upstream must not defeat diff scoping --"

# THE case. A fresh agent worktree branch: no upstream, TS-only diff. Before
# 2026-08-26 the `@{u}` lookup failed here, the skip block never evaluated, and
# the hook ran the whole Rust gate for a diff containing no Rust.
fixture
git -C "$WORK" branch --unset-upstream >/dev/null 2>&1
commit_change "src/app.ts" "// my ui change"
run_prepush
check "no upstream + no src-tauri/ change -> gate SKIPPED (exit 0)" "0" "$HOOK_RC"
check "no upstream + no src-tauri/ change -> cargo never invoked" "no" "$(cargo_ran)"
case "$HOOK_OUT" in
    *"skipping cargo gate"*) pass_note "and it says which base ref it scoped against" ;;
    *) fail_note "expected a 'skipping cargo gate' line, got: $HOOK_OUT" ;;
esac

# The other direction: a real Rust change with no upstream must still be gated.
# A scoping fix that skipped here would be worse than the bug it replaced.
fixture
git -C "$WORK" branch --unset-upstream >/dev/null 2>&1
commit_change "src-tauri/src/lib.rs" "// my rust change"
run_prepush
check "no upstream + a src-tauri/ change -> gate ATTEMPTED" "yes" "$(cargo_ran)"

echo "  -- the arms that already worked, pinned so the fix cannot regress them --"

fixture
commit_change "src/app.ts" "// ui"
run_prepush
check "upstream present + no src-tauri/ change -> gate SKIPPED" "0" "$HOOK_RC"
check "upstream present + no src-tauri/ change -> cargo never invoked" "no" "$(cargo_ran)"

fixture
commit_change "src-tauri/src/lib.rs" "// rust"
run_prepush
check "upstream present + a src-tauri/ change -> gate ATTEMPTED" "yes" "$(cargo_ran)"

# Conservative fallback preserved: when the cascade can answer nothing, RUN the
# gate. Fails OPEN by design — an unscoped gate costs latency, a wrongly skipped
# one costs the signal.
fixture
git -C "$WORK" branch --unset-upstream >/dev/null 2>&1
git -C "$WORK" remote remove origin >/dev/null 2>&1
git -C "$WORK" update-ref -d refs/remotes/origin/main >/dev/null 2>&1
git -C "$WORK" symbolic-ref --delete refs/remotes/origin/HEAD >/dev/null 2>&1
commit_change "src/app.ts" "// ui"
run_prepush
check "no resolvable base ref -> gate RUNS anyway (fail open)" "yes" "$(cargo_ran)"
case "$HOOK_OUT" in
    *"to scope the diff against"*) pass_note "and it says why it could not scope" ;;
    *) fail_note "expected a note explaining the unscoped run, got: $HOOK_OUT" ;;
esac

echo "  -- content-only markdown under src-tauri/ cannot change the gate's verdict --"

# THE case for plan 2026-09-15-runner-prepush-cargo-gate-fires-on-markdown-only-
# diffs-and-builds-a-cold-per-worktree-target: a bundled command/skill body
# edited in place. fmt and clippy cannot judge it, so paying a whole-workspace
# build for it only trains sessions to skip the gate.
fixture
commit_change "src-tauri/src/body.md" "more prose"
run_prepush
# The exit code alone cannot tell a skip from a run (the shim exits 0 either
# way); "cargo never invoked" is the assertion that decides this case.
check "modified .md only -> hook exits 0" "0" "$HOOK_RC"
if can_excuse "modified .md only -> cargo never invoked"; then
    check "modified .md only -> cargo never invoked" "no" "$(cargo_ran)"
    case "$HOOK_OUT" in
        *"only content edits to src-tauri/ markdown"*"src-tauri/src/body.md"*)
            pass_note "and it names the markdown paths it excused" ;;
        *) fail_note "expected the excused .md paths to be listed, got: $HOOK_OUT" ;;
    esac
fi

# ADDING one can break the build (a new include_str! pointing at it lands in the
# same push), so it still runs.
fixture
commit_change "src-tauri/src/new-skill.md" "# new"
run_prepush
check "added .md -> gate ATTEMPTED" "yes" "$(cargo_ran)"

# DELETING one is the compile error the filter exists to keep: include_str! of a
# missing path.
fixture
git -C "$WORK" rm --quiet src-tauri/src/body.md
git -C "$WORK" commit --quiet -m "delete body.md"
run_prepush
check "deleted .md -> gate ATTEMPTED" "yes" "$(cargo_ran)"

fixture
git -C "$WORK" mv src-tauri/src/body.md src-tauri/src/renamed.md
git -C "$WORK" commit --quiet -m "rename body.md"
run_prepush
check "renamed .md -> gate ATTEMPTED" "yes" "$(cargo_ran)"

# `include_str!` refuses a body that is not valid UTF-8, so an edit that
# re-encodes one (an editor saving Windows-1252) is NOT a harmless content edit.
fixture
printf '\xe9t\xe9\n' >> "$WORK/src-tauri/src/body.md"
git -C "$WORK" add -A >/dev/null
git -C "$WORK" commit --quiet -m "re-encode body.md as latin-1"
run_prepush
check "modified .md that is no longer valid UTF-8 -> gate ATTEMPTED" "yes" "$(cargo_ran)"

# The check must not depend on `iconv`: Git Bash on Windows may not ship it, and
# there every markdown-only push paid for the whole gate. `shadow_tools` puts a
# stub that fails ahead of the real tool on the hook's PATH, which is also what
# the Windows Store `python3` can be.
shadow_tools() {
    local tool
    for tool in "$@"; do
        printf '#!/bin/sh\nexit 127\n' > "$SHIM_BIN/$tool"
        chmod +x "$SHIM_BIN/$tool"
    done
}

# $1 names the arm; the rest are the tools to shadow. Both directions, because a
# fallback that accepts everything would pass the first alone.
check_utf8_fallback() {
    local arm="$1"
    shift
    fixture
    shadow_tools "$@"
    commit_change "src-tauri/src/body.md" "more prose"
    run_prepush
    check "$arm: modified .md -> hook exits 0" "0" "$HOOK_RC"
    check "$arm: modified .md -> cargo never invoked" "no" "$(cargo_ran)"
    case "$HOOK_OUT" in
        *"only content edits to src-tauri/ markdown"*) pass_note "$arm: and it says why" ;;
        *) fail_note "$arm: expected the excused .md to be named, got: $HOOK_OUT" ;;
    esac
    fixture
    shadow_tools "$@"
    printf '\xe9t\xe9\n' >> "$WORK/src-tauri/src/body.md"
    git -C "$WORK" add -A >/dev/null
    git -C "$WORK" commit --quiet -m "re-encode body.md as latin-1"
    run_prepush
    check "$arm: .md re-encoded as latin-1 -> gate ATTEMPTED" "yes" "$(cargo_ran)"
}

case "$UTF8_TOOLS" in
    *python* | *node*) check_utf8_fallback "without iconv" iconv ;;
    *) skip_note "without iconv (no working python3, python or node to fall back to)" ;;
esac
case "$UTF8_TOOLS" in
    *node*) check_utf8_fallback "without iconv and Python" iconv python3 python ;;
    *) skip_note "without iconv and Python (no working node to fall back to)" ;;
esac
case "$UTF8_TOOLS" in
    *python*) check_utf8_fallback "without iconv and node" iconv node ;;
    *) not_run_note "without iconv and node: no working python3 or python" ;;
esac
case "$UTF8_TOOLS " in
    *" iconv "*) check_utf8_fallback "with iconv alone" python3 python node ;;
    *) not_run_note "with iconv alone: no working iconv" ;;
esac
case "$UTF8_TOOLS " in
    *" python3 "*) check_utf8_fallback "with python3 alone" iconv python node ;;
    *) not_run_note "with python3 alone: no working python3" ;;
esac
case "$UTF8_TOOLS " in
    *" python "*) check_utf8_fallback "with python alone" iconv python3 node ;;
    *) not_run_note "with python alone: no working python" ;;
esac

# A tool that runs but accepts anything must be passed over, not trusted.
fixture
printf '#!/bin/sh\ncat\n' > "$SHIM_BIN/iconv"
chmod +x "$SHIM_BIN/iconv"
printf '\xe9t\xe9\n' >> "$WORK/src-tauri/src/body.md"
git -C "$WORK" add -A >/dev/null
git -C "$WORK" commit --quiet -m "re-encode body.md as latin-1"
run_prepush
check "an iconv that accepts anything: latin-1 .md -> gate ATTEMPTED" "yes" "$(cargo_ran)"

# With no tool at all the hook cannot tell, so it runs the gate, and says why.
fixture
shadow_tools iconv python3 python node
commit_change "src-tauri/src/body.md" "more prose"
run_prepush
check "no UTF-8 tool at all: modified .md -> gate ATTEMPTED" "yes" "$(cargo_ran)"
case "$HOOK_OUT" in
    *"NOTE: no working iconv, python3, python or node"*)
        pass_note "and it names the tools it looked for" ;;
    *) fail_note "expected the no-UTF-8-tool NOTE, got: $HOOK_OUT" ;;
esac

# A non-ASCII path is quoted by git unless -z is used, and a quoted path never
# ends in .md — so without -z this edit would run the gate for nothing.
fixture
# `$'...'` so the name holds the real UTF-8 bytes of "café". Inside double
# quotes `\xc3` stays a literal backslash, which is a path separator on Git Bash.
CAFE="$WORK/src-tauri/src/"$'caf\xc3\xa9.md'
printf '# cafe\n' > "$CAFE"
git -C "$WORK" add -A >/dev/null
git -C "$WORK" commit --quiet -m "add a non-ascii body"
git -C "$WORK" push --quiet origin HEAD:refs/heads/with-cafe >/dev/null 2>&1
git -C "$WORK" update-ref refs/remotes/origin/main HEAD
printf 'more\n' >> "$CAFE"
git -C "$WORK" add -A >/dev/null
git -C "$WORK" commit --quiet -m "edit the non-ascii body"
# Guard against a vacuous pass: the range must actually contain the edit.
check "non-ASCII fixture -> the pushed range holds exactly the edited path" \
    "src-tauri/src/"$'caf\xc3\xa9.md' \
    "$(git -C "$WORK" -c core.quotepath=false diff --name-only origin/main..HEAD)"
run_prepush
if can_excuse "modified non-ASCII .md path -> cargo never invoked"; then
    check "modified non-ASCII .md path -> cargo never invoked" "no" "$(cargo_ran)"
fi

# A markdown edit must not excuse the Rust change riding beside it.
fixture
commit_change "src-tauri/src/body.md" "more prose"
commit_change "src-tauri/src/lib.rs" "// rust"
run_prepush
check "modified .md + modified .rs -> gate ATTEMPTED" "yes" "$(cargo_ran)"

echo "  -- a linked worktree borrows the shared target instead of building cold --"

# A linked worktree of the fixture, plus a stub cargo-guard.sh that answers the
# resolve-only question the way the real one does. The stub records that it was
# asked, so "did the hook consult the guard?" is observable.
worktree_fixture() {
    fixture
    WT="$(dirname "$WORK")/wt"
    git -C "$WORK" worktree add --quiet -b wt-branch "$WT" >/dev/null 2>&1
    git -C "$WT" config user.email t@example.com
    git -C "$WT" config user.name t
    printf '// wt rust change\n' >> "$WT/src-tauri/src/lib.rs"
    git -C "$WT" add -A >/dev/null
    git -C "$WT" commit --quiet -m "rust change in a linked worktree"
    SHARED_TARGET="$(dirname "$WORK")/shared-target"
    GUARD_LOG="$(dirname "$WORK")/guard-invocations"
    STUB_GUARD="$(dirname "$WORK")/cargo-guard-stub.sh"
    cat > "$STUB_GUARD" <<STUB
#!/usr/bin/env bash
printf '%s RESOLVE_ONLY=%s\n' "\$*" "\${CARGO_GUARD_RESOLVE_ONLY:-}" >> "$GUARD_LOG"
exit_code="\${STUB_GUARD_EXIT:-0}"
[ "\$exit_code" = "0" ] || exit "\$exit_code"
printf 'RUNNER_ROOT=%s\n' "\$PWD"
printf 'TARGET_DIR=%s\n' "$SHARED_TARGET"
STUB
    : > "$GUARD_LOG"
}

run_prepush_in_wt() {
    HOOK_OUT="$(cd "$WT" && CARGO_SHIM_LOG="$SHIM_LOG" PATH="$SHIM_BIN:$PATH" "$@" \
        bash "$PREPUSH" 2>&1 </dev/null)"
    HOOK_RC=$?
}

# Every cargo call the hook made, reduced to the CARGO_TARGET_DIR it saw.
shim_targets() {
    sed -n 's/.* | CARGO_TARGET_DIR=//p' "$SHIM_LOG" | sort -u | tr '\n' ' ' | sed 's/ $//'
}

worktree_fixture
run_prepush_in_wt env QONTINUI_PREPUSH_CARGO_GUARD="$STUB_GUARD"
check "linked worktree + guard -> the gate still runs (exit 0)" "0" "$HOOK_RC"
check "linked worktree + guard -> the guard is asked in resolve-only mode" \
    "check RESOLVE_ONLY=1" "$(cat "$GUARD_LOG")"
# The metadata preflight runs before the resolution and needs no target, so it
# is excluded; fmt and clippy are what build.
check "linked worktree + guard -> fmt and clippy build into the shared target" \
    "$SHARED_TARGET" "$(grep -v '^metadata' "$SHIM_LOG" | sed -n 's/.* | CARGO_TARGET_DIR=//p' | sort -u)"
case "$HOOK_OUT" in
    *"reusing the shared target CARGO_TARGET_DIR=$SHARED_TARGET"*)
        pass_note "and it names the shared target it borrowed" ;;
    *) fail_note "expected the borrowed target to be named, got: $HOOK_OUT" ;;
esac

worktree_fixture
run_prepush_in_wt env QONTINUI_PREPUSH_CARGO_GUARD="$STUB_GUARD" CARGO_TARGET_DIR=/caller/chose/this
check "linked worktree + caller CARGO_TARGET_DIR -> the guard is NOT asked" "" "$(cat "$GUARD_LOG")"
check "linked worktree + caller CARGO_TARGET_DIR -> the caller's value is used" \
    "/caller/chose/this" "$(shim_targets)"

worktree_fixture
run_prepush_in_wt env QONTINUI_PREPUSH_CARGO_GUARD="$STUB_GUARD" STUB_GUARD_EXIT=2
check "linked worktree + guard refuses -> the gate still runs, never fails the push" "0" "$HOOK_RC"
check "linked worktree + guard refuses -> cargo still ran" "yes" "$(cargo_ran)"
check "linked worktree + guard refuses -> no CARGO_TARGET_DIR is invented" "" "$(shim_targets)"
case "$HOOK_OUT" in
    *"could not resolve a target"*) pass_note "and it says the shared target could not be resolved" ;;
    *) fail_note "expected a one-line note about the unresolved target, got: $HOOK_OUT" ;;
esac

worktree_fixture
run_prepush_in_wt env QONTINUI_PREPUSH_CARGO_GUARD="$(dirname "$WORK")/no-such-guard.sh"
check "linked worktree + no guard anywhere -> cargo still ran" "yes" "$(cargo_ran)"
check "linked worktree + no guard anywhere -> today's behaviour (no CARGO_TARGET_DIR)" "" "$(shim_targets)"
case "$HOOK_OUT" in
    *"no cargo-guard.sh to resolve the shared target"*) pass_note "and it says no guard was found" ;;
    *) fail_note "expected a note that no guard was found, got: $HOOK_OUT" ;;
esac

# Lookup candidate 3: no override and no QONTINUI_ROOT, so the guard is found
# beside the PRIMARY checkout, the way a workspace root lays repos out.
worktree_fixture
mkdir -p "$(dirname "$WORK")/qontinui-claude-config/scripts"
cp "$STUB_GUARD" "$(dirname "$WORK")/qontinui-claude-config/scripts/cargo-guard.sh"
run_prepush_in_wt env
check "linked worktree + guard beside the primary checkout -> it is found and asked" \
    "check RESOLVE_ONLY=1" "$(cat "$GUARD_LOG")"
check "linked worktree + guard beside the primary checkout -> fmt and clippy use its target" \
    "$SHARED_TARGET" "$(grep -v '^metadata' "$SHIM_LOG" | sed -n 's/.* | CARGO_TARGET_DIR=//p' | sort -u)"

# Lookup candidate 2: QONTINUI_ROOT names the workspace root.
worktree_fixture
mkdir -p "$(dirname "$WORK")/elsewhere/qontinui-claude-config/scripts"
cp "$STUB_GUARD" "$(dirname "$WORK")/elsewhere/qontinui-claude-config/scripts/cargo-guard.sh"
run_prepush_in_wt env QONTINUI_ROOT="$(dirname "$WORK")/elsewhere"
check "linked worktree + guard under QONTINUI_ROOT -> it is found and asked" \
    "check RESOLVE_ONLY=1" "$(cat "$GUARD_LOG")"

# A guard that answers 0 but names no target must not invent one.
worktree_fixture
printf '#!/usr/bin/env bash\nprintf "RUNNER_ROOT=%%s\\n" "$PWD"\n' > "$STUB_GUARD"
run_prepush_in_wt env QONTINUI_PREPUSH_CARGO_GUARD="$STUB_GUARD"
check "linked worktree + guard prints no TARGET_DIR -> cargo still ran" "yes" "$(cargo_ran)"
check "linked worktree + guard prints no TARGET_DIR -> no CARGO_TARGET_DIR" "" "$(shim_targets)"
case "$HOOK_OUT" in
    *"printed no TARGET_DIR"*) pass_note "and it says the guard named no target" ;;
    *) fail_note "expected a note that no TARGET_DIR was printed, got: $HOOK_OUT" ;;
esac

# Through a REAL `git push`, so git's own hook environment (GIT_DIR pointing at
# <primary>/.git/worktrees/<name>) is what the worktree detection sees. Every
# other case calls the hook directly with that environment unset.
worktree_fixture
HOOKS="$(dirname "$WORK")/hooks"
mkdir -p "$HOOKS"
cat > "$HOOKS/pre-push" <<HOOK
#!/usr/bin/env bash
exec bash "$PREPUSH"
HOOK
chmod +x "$HOOKS/pre-push"
git -C "$WORK" config core.hooksPath "$HOOKS"
HOOK_OUT="$(cd "$WT" && CARGO_SHIM_LOG="$SHIM_LOG" PATH="$SHIM_BIN:$PATH" \
    QONTINUI_PREPUSH_CARGO_GUARD="$STUB_GUARD" git push origin wt-branch 2>&1)"
HOOK_RC=$?
check "real git push from a linked worktree -> the push succeeds" "0" "$HOOK_RC"
check "real git push from a linked worktree -> fmt and clippy use the shared target" \
    "$SHARED_TARGET" "$(grep -v '^metadata' "$SHIM_LOG" | sed -n 's/.* | CARGO_TARGET_DIR=//p' | sort -u)"

# The primary checkout already builds into its own warm target; leave it alone.
worktree_fixture
: > "$SHIM_LOG"
HOOK_OUT="$(cd "$WORK" && commit_change "src-tauri/src/lib.rs" "// primary rust" && \
    CARGO_SHIM_LOG="$SHIM_LOG" PATH="$SHIM_BIN:$PATH" QONTINUI_PREPUSH_CARGO_GUARD="$STUB_GUARD" \
    bash "$PREPUSH" 2>&1)"
check "primary checkout -> cargo ran" "yes" "$(cargo_ran)"
check "primary checkout -> the guard is NOT asked" "" "$(cat "$GUARD_LOG")"
check "primary checkout -> no CARGO_TARGET_DIR is set" "" "$(shim_targets)"

echo "  -- clippy builds under the shared target's tree lock, or not at all --"

# coord finding 7b603cde: a shared target last built from a PEER worktree serves
# that peer's units as Fresh, and on 2026-10-29 this hook's clippy reported a
# false `error[E0432]` from one. The fix wraps the build in the tree lock and
# freshness ledger of qontinui-claude-config's lib/cargo-tree-freshness.sh.
#
# A STUB library stands in for it here (QONTINUI_PREPUSH_TREE_GUARD_LIB_DIR), so
# the suite stays toolchain- and ccfg-free. Each stub call appends to one log,
# and the cargo shim appends `cargo <sub> held=<yes|no>` to the SAME log, so
# "clippy ran while the lock was held, after the refresh" is one ordered read.
# shared-target-test.sh pins the REAL library's contract.
stub_lib_fixture() {
    STUB_LIB="$(dirname "$WORK")/stub-tree-lib"
    STUB_LIB_LOG="$(dirname "$WORK")/stub-tree-lib.log"
    STUB_HELD="$(dirname "$WORK")/stub-tree-lib.held"
    mkdir -p "$STUB_LIB"
    printf 'tree_identity_line() { echo stub; }\n' > "$STUB_LIB/tree-identity.sh"
    cat > "$STUB_LIB/cargo-tree-freshness.sh" <<'STUBLIB'
ctf_lock_acquire() {
    printf 'acquire %s %s\n' "$1" "${CARGO_VERIFY_TREE_LOCK_MAX_WAIT:-unset}" >> "$STUB_LIB_LOG"
    local rc="${STUB_ACQUIRE_RC:-0}"
    [ "$rc" = 0 ] && : > "$STUB_HELD"
    return "$rc"
}
ctf_refresh() { printf 'refresh %s\n' "$2" >> "$STUB_LIB_LOG"; return "${STUB_REFRESH_RC:-0}"; }
ctf_lock_release() {
    if [ -f "$STUB_HELD" ]; then printf 'release\n' >> "$STUB_LIB_LOG"; fi
    rm -f "$STUB_HELD"
}
STUBLIB
    : > "$STUB_LIB_LOG"
    rm -f "$STUB_HELD"
}

# The stub log, one line per event, joined with `;` so a whole sequence is one
# comparable string. A LITERAL target in the `acquire` line is asserted where the
# arm knows it; arms that do not normalise it away.
lib_seq() { tr '\n' ';' < "$STUB_LIB_LOG" | sed 's/;$//'; }
lib_seq_no_target() {
    sed -e 's/^acquire .* \([0-9a-z]*\)$/acquire <t> \1/' -e 's/^refresh .*/refresh <t>/' "$STUB_LIB_LOG" \
        | tr '\n' ';' | sed 's/;$//'
}

run_guarded_in_wt() {
    run_prepush_in_wt env QONTINUI_PREPUSH_TREE_GUARD_LIB_DIR="$STUB_LIB" \
        STUB_LIB_LOG="$STUB_LIB_LOG" STUB_HELD="$STUB_HELD" "$@"
}

# (a) linked worktree + a caller-set CARGO_TARGET_DIR: the incident's branch.
worktree_fixture; stub_lib_fixture
run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this
check "(a) caller CARGO_TARGET_DIR -> fmt unlocked, then acquire, refresh, clippy UNDER the lock, release" \
    "cargo fmt held=no;acquire /caller/chose/this 300;refresh /caller/chose/this;cargo clippy held=yes;release" \
    "$(lib_seq)"
check "(a) caller CARGO_TARGET_DIR -> the push is not blocked" "0" "$HOOK_RC"
case "$HOOK_OUT" in
    *"building under the tree lock on /caller/chose/this"*) pass_note "(a) and it names the target it locked" ;;
    *) fail_note "(a) expected the locked target to be named, got: $HOOK_OUT" ;;
esac

# (b) linked worktree + the guard-resolved shared target.
worktree_fixture; stub_lib_fixture
run_guarded_in_wt QONTINUI_PREPUSH_CARGO_GUARD="$STUB_GUARD"
check "(b) guard-resolved shared target -> the same guarded order, on THAT target" \
    "cargo fmt held=no;acquire $SHARED_TARGET 300;refresh $SHARED_TARGET;cargo clippy held=yes;release" \
    "$(lib_seq)"

# (c) the primary checkout is guarded too: its own target/ is shared with every
# writer that builds there, and the primary's tree can be the stale one.
worktree_fixture; stub_lib_fixture
HOOK_OUT="$(cd "$WORK" && commit_change "src-tauri/src/lib.rs" "// primary rust" && \
    CARGO_SHIM_LOG="$SHIM_LOG" PATH="$SHIM_BIN:$PATH" QONTINUI_PREPUSH_TREE_GUARD_LIB_DIR="$STUB_LIB" \
    STUB_LIB_LOG="$STUB_LIB_LOG" STUB_HELD="$STUB_HELD" bash "$PREPUSH" 2>&1 </dev/null)"
HOOK_RC=$?
check "(c) primary checkout -> guarded too" \
    "cargo fmt held=no;acquire <t> 300;refresh <t>;cargo clippy held=yes;release" "$(lib_seq_no_target)"
# The shim answers `metadata` with `$PWD/target`, so this also pins WHERE cargo
# is asked: from src-tauri/, where clippy runs and where cargo starts its
# `.cargo/config.toml` lookup — not from the repo root.
case "$(sed -n 's/^acquire \(.*\) [0-9]*$/\1/p' "$STUB_LIB_LOG")" in
    */src-tauri/target) pass_note "(c) and the locked target is the one cargo reports from src-tauri/" ;;
    *) fail_note "(c) expected cargo to be asked from src-tauri/, got: $(cat "$STUB_LIB_LOG")" ;;
esac

# (d) every way the guard cannot be taken: clippy is NOT run, the push is not
# blocked, the reason is named, and STRICT turns it into a refusal.
guard_refusal_arm() {
    local label="$1" want_reason="$2"; shift 2
    worktree_fixture; stub_lib_fixture
    run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this "$@"
    check "(d) $label -> clippy is NOT run unguarded" "no" \
        "$(grep -q '^cargo clippy' "$STUB_LIB_LOG" && echo yes || echo no)"
    check "(d) $label -> the push is not blocked" "0" "$HOOK_RC"
    case "$HOOK_OUT" in
        *"CANNOT RUN CLIPPY GUARDED"*"$want_reason"*"CI still gates clippy"*)
            pass_note "(d) $label -> it names the reason and the residual coverage" ;;
        *) fail_note "(d) $label -> expected CANNOT RUN CLIPPY GUARDED / $want_reason / CI still gates clippy, got: $HOOK_OUT" ;;
    esac
    check "(d) $label -> no lock is left held" "no" "$([ -f "$STUB_HELD" ] && echo yes || echo no)"
    worktree_fixture; stub_lib_fixture
    run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this QONTINUI_PREPUSH_STRICT=1 "$@"
    check "(d) $label + QONTINUI_PREPUSH_STRICT=1 -> the push is refused" "1" "$HOOK_RC"
}
guard_refusal_arm "lock wait timed out (acquire rc 1)" "timed out" STUB_ACQUIRE_RC=1
guard_refusal_arm "lock unavailable (acquire rc 2)" "could not be taken" STUB_ACQUIRE_RC=2
guard_refusal_arm "lock claim unproven (acquire rc 3)" "does not prove" STUB_ACQUIRE_RC=3
guard_refusal_arm "touch failed (refresh rc 1)" "could not be touched" STUB_REFRESH_RC=1
guard_refusal_arm "cargo names no target (metadata empty)" "could not say which target" STUB_META_EMPTY=1

# The wait bound is the hook's own (a push is interactive), and overridable.
worktree_fixture; stub_lib_fixture
run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this QONTINUI_PREPUSH_TREE_LOCK_MAX_WAIT=5
check "QONTINUI_PREPUSH_TREE_LOCK_MAX_WAIT bounds the lock wait" \
    "acquire /caller/chose/this 5" "$(grep '^acquire' "$STUB_LIB_LOG")"

# (e) no tree-lock library on this machine: build as before, and say so.
worktree_fixture; stub_lib_fixture
run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this \
    QONTINUI_PREPUSH_TREE_GUARD_LIB_DIR="$(dirname "$WORK")/no-such-lib"
check "(e) no library -> clippy still runs" "yes" \
    "$(grep -q '^clippy' "$SHIM_LOG" && echo yes || echo no)"
check "(e) no library -> the push is not blocked" "0" "$HOOK_RC"
case "$HOOK_OUT" in
    *"this build is UNGUARDED"*) pass_note "(e) and a NOTE says the build is unguarded" ;;
    *) fail_note "(e) expected an UNGUARDED note, got: $HOOK_OUT" ;;
esac
# A library that loads but lacks a function is a stale ccfg: unguarded, not a crash.
worktree_fixture; stub_lib_fixture
printf ': no functions here\n' > "$STUB_LIB/tree-identity.sh"
run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this
check "(e) library missing a function -> clippy still runs, unlocked" "cargo fmt held=no;cargo clippy held=no" "$(lib_seq)"
case "$HOOK_OUT" in
    *"defines no tree_identity_line"*) pass_note "(e) and the NOTE names the missing function" ;;
    *) fail_note "(e) expected a NOTE naming tree_identity_line, got: $HOOK_OUT" ;;
esac

# (f) a fmt-only push takes no lock.
worktree_fixture; stub_lib_fixture
run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this QONTINUI_PREPUSH_SKIP=1
check "(f) QONTINUI_PREPUSH_SKIP=1 -> no lock is taken" "cargo fmt held=no" "$(lib_seq)"

# (g) the lock is released even when clippy fails.
worktree_fixture; stub_lib_fixture
run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this STUB_CLIPPY_RC=101 \
    STUB_CLIPPY_OUT="error: this lint is denied
 --> src/lib.rs:4:6
error: could not compile \`app\` (lib) due to 1 previous error"
check "(g) clippy fails -> the push is refused" "1" "$HOOK_RC"
check "(g) clippy fails -> the lock is still released" \
    "cargo fmt held=no;acquire /caller/chose/this 300;refresh /caller/chose/this;cargo clippy held=yes;release" \
    "$(lib_seq)"
case "$HOOK_OUT" in
    *"clippy lint fired"*) pass_note "(g) and an uncoded error: line keeps the lint wording" ;;
    *) fail_note "(g) expected the lint wording for an uncoded error:, got: $HOOK_OUT" ;;
esac

# (h) a rustc error CODE is a compile error, not "a lint fired" — the wording
# that sent the 2026-10-29 push looking for a lint that did not exist.
worktree_fixture; stub_lib_fixture
run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this STUB_CLIPPY_RC=101 \
    STUB_CLIPPY_OUT="error[E0432]: unresolved import \`qontinui_runner_win32::process_tree\`"
case "$HOOK_OUT" in
    *"a compile error (or deny-tier lint)"*) pass_note "(h) error[E0432] -> reported as a compile error" ;;
    *) fail_note "(h) expected compile-error wording, got: $HOOK_OUT" ;;
esac
case "$HOOK_OUT" in
    *"clippy lint fired"*) fail_note "(h) error[E0432] must not be reported as a lint" ;;
    *) pass_note "(h) and not as a lint" ;;
esac
case "$HOOK_OUT" in
    *"This target is UNGUARDED"*) fail_note "(h) a guarded build must not carry the unguarded hint" ;;
    *) pass_note "(h) and a GUARDED build carries no unguarded hint" ;;
esac
# ...but it still names the residual: builds that skip the lock (cargo-guard.sh
# until qontinui-claude-config#1823) can leave a peer's units behind.
case "$HOOK_OUT" in
    *"builds that skip the tree lock"*"private CARGO_TARGET_DIR"*)
        pass_note "(h) and a GUARDED compile error still names the lock-skipping residual" ;;
    *) fail_note "(h) expected the guarded residual hint, got: $HOOK_OUT" ;;
esac
worktree_fixture; stub_lib_fixture
run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this STUB_CLIPPY_RC=101 \
    QONTINUI_PREPUSH_TREE_GUARD_LIB_DIR="$(dirname "$WORK")/no-such-lib" \
    STUB_CLIPPY_OUT="error[E0432]: unresolved import \`qontinui_runner_win32::process_tree\`"
case "$HOOK_OUT" in
    *"This target is UNGUARDED"*"private CARGO_TARGET_DIR"*)
        pass_note "(h) an UNGUARDED compile error says a peer's stale build may be the cause" ;;
    *) fail_note "(h) expected the unguarded hint, got: $HOOK_OUT" ;;
esac

echo "  -- the guarded clippy runs under the holder deadline (abs_run) --"

# plan 2026-10-18-a-live-sessions-stalled-cargo-verify-holds-the-tree-lock-with-
# no-deadline, Phase 1b. A clippy blocked on cargo's own target lock held the
# tree lock with no bound (33 min measured, 2026-11-05). A stub
# agent-build-scope.sh in the stub lib dir records `abs_run stall=… wall=…` into
# the SAME ordered log, then runs the build — or returns STUB_ABS_RC without it.
# shared-target-test.sh pins the library half (bounds, overrides, the verdict).
stub_abs_fixture() {
    cat > "$STUB_LIB/agent-build-scope.sh" <<'STUBABS'
abs_run() {
    printf 'abs_run stall=%s wall=%s %s\n' "${AGENT_BUILD_STALL_SECS:-unset}" \
        "${AGENT_BUILD_MAX_WALL_SECS:-unset}" "$*" >> "$STUB_LIB_LOG"
    if [ -n "${STUB_ABS_RC:-}" ]; then echo "partial clippy output"; return "$STUB_ABS_RC"; fi
    "$@"
}
# The deadline's verdict for this hook: present whenever the stub "stopped"
# the build with 124 (abs_run returns 124 only with a verdict on file).
abog_deadline_check() {
    [ "${STUB_ABS_RC:-}" = 124 ] && [ "$1" != 0 ] || return 1
    ABOG_STOPPED_BY=stall
}
STUBABS
}

# (i) clippy, and only clippy, goes through abs_run with the hook's bounds,
# inside the lock.
worktree_fixture; stub_lib_fixture; stub_abs_fixture
run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this
check "(i) clippy runs through abs_run (stall 600, wall 2700) under the lock" \
    "cargo fmt held=no;acquire /caller/chose/this 300;refresh /caller/chose/this;abs_run stall=600 wall=2700 cargo clippy;cargo clippy held=yes;release" \
    "$(lib_seq)"
check "(i) and the push passes" "0" "$HOOK_RC"
case "$HOOK_OUT" in
    *UNBOUNDED*) fail_note "(i) a loaded abs_run must not print the UNBOUNDED note" ;;
    *) pass_note "(i) and no UNBOUNDED note" ;;
esac

# (j) the caller's bounds win.
worktree_fixture; stub_lib_fixture; stub_abs_fixture
run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this AGENT_BUILD_STALL_SECS=30 AGENT_BUILD_MAX_WALL_SECS=90
check "(j) AGENT_BUILD_STALL_SECS / AGENT_BUILD_MAX_WALL_SECS override the hook's bounds" \
    "abs_run stall=30 wall=90 cargo clippy" "$(grep '^abs_run' "$STUB_LIB_LOG")"

# (k) a deadline stop (exit 124) is the tree-lock-timeout decline: not a lint,
# not blocking, the lock released.
worktree_fixture; stub_lib_fixture; stub_abs_fixture
run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this STUB_ABS_RC=124
check "(k) deadline stop (124) -> the push is not blocked" "0" "$HOOK_RC"
case "$HOOK_OUT" in
    *"CANNOT RUN CLIPPY GUARDED"*"holder deadline"*"CI still gates clippy"*"LATENCY, NOT COVERAGE"*"Not blocking the push"*)
        pass_note "(k) and it is reported as CANNOT RUN CLIPPY GUARDED / holder deadline / LATENCY, NOT COVERAGE" ;;
    *) fail_note "(k) expected the guarded-decline wording naming the holder deadline, got: $HOOK_OUT" ;;
esac
case "$HOOK_OUT" in
    *"[pre-push] FAIL"*) fail_note "(k) a deadline stop must not be classified as a clippy FAIL" ;;
    *) pass_note "(k) and it is not classified as a clippy FAIL" ;;
esac
check "(k) and the lock is released" \
    "cargo fmt held=no;acquire /caller/chose/this 300;refresh /caller/chose/this;abs_run stall=600 wall=2700 cargo clippy;release" \
    "$(lib_seq)"

# (l) STRICT turns it into a refusal, as it does a lock timeout.
worktree_fixture; stub_lib_fixture; stub_abs_fixture
run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this STUB_ABS_RC=124 QONTINUI_PREPUSH_STRICT=1
check "(l) deadline stop + QONTINUI_PREPUSH_STRICT=1 -> the push is refused" "1" "$HOOK_RC"
case "$HOOK_OUT" in
    *"holder deadline"*"QONTINUI_PREPUSH_STRICT=1 — treating this as a failure"*)
        pass_note "(l) and it names the strict switch" ;;
    *) fail_note "(l) expected the strict refusal wording, got: $HOOK_OUT" ;;
esac
check "(l) and the lock is still released" "no" "$([ -f "$STUB_HELD" ] && echo yes || echo no)"

# (m) an ordinary clippy failure through abs_run is still classified as before.
worktree_fixture; stub_lib_fixture; stub_abs_fixture
run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this STUB_CLIPPY_RC=101 \
    STUB_CLIPPY_OUT="error: this lint is denied
 --> src/lib.rs:4:6
error: could not compile \`app\` (lib) due to 1 previous error"
check "(m) a real clippy failure through abs_run -> still refused" "1" "$HOOK_RC"
case "$HOOK_OUT" in
    *"clippy lint fired"*) pass_note "(m) and still reported as a lint" ;;
    *) fail_note "(m) expected the lint wording, got: $HOOK_OUT" ;;
esac

# (n) no agent-build-scope.sh in the lib dir: clippy runs raw, as before, and
# ONE NOTE says it is unbounded.
worktree_fixture; stub_lib_fixture
run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this
check "(n) no abs_run -> clippy runs raw under the lock" \
    "cargo fmt held=no;acquire /caller/chose/this 300;refresh /caller/chose/this;cargo clippy held=yes;release" \
    "$(lib_seq)"
check "(n) and the push passes" "0" "$HOOK_RC"
check "(n) and ONE NOTE says the build is UNBOUNDED" "1" \
    "$(printf '%s\n' "$HOOK_OUT" | grep -c 'this build is UNBOUNDED')"

echo "  -- Defect B: decline honestly when cargo cannot load the workspace --"

# These two assert on cargo's OWN manifest-load error text, so they need a real
# cargo — but no Rust toolchain beyond it and no compilation: `cargo metadata`
# fails before it resolves anything.
broken_workspace_fixture() {
    fixture
    git -C "$WORK" branch --unset-upstream >/dev/null 2>&1
    git -C "$WORK" remote remove origin >/dev/null 2>&1
    git -C "$WORK" update-ref -d refs/remotes/origin/main >/dev/null 2>&1
    git -C "$WORK" symbolic-ref --delete refs/remotes/origin/HEAD >/dev/null 2>&1
    cat > "$WORK/Cargo.toml" <<'TOML'
[workspace]
members = ["src-tauri"]
resolver = "2"
TOML
    mkdir -p "$WORK/src-tauri/src"
    cat > "$WORK/src-tauri/Cargo.toml" <<'TOML'
[package]
name = "fixture-app"
version = "0.0.0"
edition = "2021"

[dependencies]
# The defect, reproduced: a path dependency on a FILESYSTEM SIBLING repo that
# is not present in this bundle. Exactly the shape of
# `qontinui-types = { path = "../../qontinui-schemas/rust" }`.
qontinui-types = { path = "../../qontinui-schemas-absent/rust" }
TOML
    printf 'fn main() {}\n' > "$WORK/src-tauri/src/main.rs"
    git -C "$WORK" add -A >/dev/null
    git -C "$WORK" commit --quiet -m "a workspace with an unresolvable path dep"
}

# Run WITHOUT the shim: the real cargo is the thing under test here.
run_prepush_real_cargo() {
    HOOK_OUT="$(cd "$WORK" && bash "$PREPUSH" 2>&1)"
    HOOK_RC=$?
}

if ! command -v cargo >/dev/null 2>&1; then
    skip_note "unresolvable path dep declines: no 'cargo' on PATH, and this arm asserts on cargo's own manifest-load error text"
    skip_note "QONTINUI_PREPUSH_STRICT=1 turns the decline into a failure: same reason"
else
    broken_workspace_fixture
    run_prepush_real_cargo
    check "an unresolvable path dep DECLINES rather than blocking (exit 0)" "0" "$HOOK_RC"
    case "$HOOK_OUT" in
        *"CANNOT RUN THE CARGO GATE"*) pass_note "the decline is [pre-push]-framed and typed" ;;
        *) fail_note "expected a typed decline, got: $HOOK_OUT" ;;
    esac
    case "$HOOK_OUT" in
        *"MANIFEST-LOAD failure"*) pass_note "it names the cause (manifest load, not a lint)" ;;
        *) fail_note "the decline must name the cause" ;;
    esac
    case "$HOOK_OUT" in
        *"qontinui-schemas"*) pass_note "it names the remedy (materialize the sibling checkout)" ;;
        *) fail_note "the decline must name the remedy" ;;
    esac
    case "$HOOK_OUT" in
        *"QONTINUI_PREPUSH_STRICT=1"*) pass_note "it names the strict switch" ;;
        *) fail_note "the decline must name QONTINUI_PREPUSH_STRICT=1" ;;
    esac
    # The one place this message must NOT copy its gen-events-drift template:
    # CI genuinely runs `cargo fmt -- --check` and `cargo clippy` in the required
    # context, so declining here costs latency, NOT coverage. Telling a developer
    # they are unprotected when they are not is its own defect.
    case "$HOOK_OUT" in
        *"CI STILL GATES BOTH HALVES"*) pass_note "it states the TRUE coverage conclusion (CI still gates both halves)" ;;
        *) fail_note "the decline must say CI still gates both halves" ;;
    esac
    # And it must not have died on a raw cargo dump under `set -e`.
    case "$HOOK_OUT" in
        *"[pre-push]"*) pass_note "output is framed, not a bare cargo dump" ;;
        *) fail_note "output is not [pre-push]-framed: $HOOK_OUT" ;;
    esac

    broken_workspace_fixture
    HOOK_OUT="$(cd "$WORK" && QONTINUI_PREPUSH_STRICT=1 bash "$PREPUSH" 2>&1)"
    HOOK_RC=$?
    check "QONTINUI_PREPUSH_STRICT=1 turns the decline into a hard failure" "1" "$HOOK_RC"
    case "$HOOK_OUT" in
        *"QONTINUI_PREPUSH_STRICT=1 — treating this as a failure"*)
            pass_note "and it says the strict switch is what blocked" ;;
        *) fail_note "strict mode must say why it blocked" ;;
    esac
fi

echo "  -- the pushed range is what git says it is, not whatever HEAD points at --"

# THE regression this section exists for. `main` is checked out; a DIFFERENT
# branch carrying a Rust change is pushed. Scoped against HEAD the range is
# empty, so the gate reports a clean skip and an unlinted commit goes out —
# reproduced end-to-end on 2026-09-17 before the fix.
#
# `commit_change` commits on the current branch, so these build the feature
# branch and then return to main.
feature_branch_fixture() {
    fixture
    git -C "$WORK" checkout --quiet -b feature
    commit_change "$1" "$2"
    FEATURE_SHA="$(git -C "$WORK" rev-parse feature)"
    git -C "$WORK" checkout --quiet main
    # Guard against a vacuous pass: main really must carry none of it.
    MAIN_RANGE="$(git -C "$WORK" diff --name-only origin/main..main -- src-tauri/)"
}

# git's own protocol line: <local ref> <local sha> <remote ref> <remote sha>.
pushed_line() { printf '%s %s %s %s\n' "refs/heads/$1" "$2" "refs/heads/$1" "${3:-$ZERO_SHA}"; }
ZERO_SHA="0000000000000000000000000000000000000000"

feature_branch_fixture "src-tauri/src/lib.rs" "// rust on the branch being pushed"
check "fixture is honest -> HEAD (main) carries no src-tauri/ change" "" "$MAIN_RANGE"
run_prepush_with_stdin "$(pushed_line feature "$FEATURE_SHA")"
check "stdin names a non-checked-out branch with Rust -> gate ATTEMPTED" "yes" "$(cargo_ran)"

# The inverse, which is what proves the range came from stdin rather than from
# HEAD: the PUSHED branch is TS-only while HEAD carries Rust. A fix that merely
# widened the scope would run the gate here.
fixture
git -C "$WORK" checkout --quiet -b ts-only
commit_change "src/app.ts" "// ui only"
TS_SHA="$(git -C "$WORK" rev-parse ts-only)"
git -C "$WORK" checkout --quiet main
commit_change "src-tauri/src/lib.rs" "// rust that is NOT being pushed"
run_prepush_with_stdin "$(pushed_line ts-only "$TS_SHA")"
check "stdin names a TS-only branch while HEAD carries Rust -> gate SKIPPED" "no" "$(cargo_ran)"
check "and the hook exits 0" "0" "$HOOK_RC"

# pre-commit consumes git's stdin and re-exposes it as these two. Same answer.
feature_branch_fixture "src-tauri/src/lib.rs" "// rust on the branch being pushed"
HOOK_OUT="$(cd "$WORK" && CARGO_SHIM_LOG="$SHIM_LOG" PATH="$SHIM_BIN:$PATH" \
    PRE_COMMIT_TO_REF="$FEATURE_SHA" PRE_COMMIT_FROM_REF="$(git -C "$WORK" rev-parse origin/main)" \
    bash "$PREPUSH" 2>&1 </dev/null)"
check "PRE_COMMIT_TO_REF names the pushed branch -> gate ATTEMPTED" "yes" "$(cargo_ran)"

# The remote already has the ref: its sha is exactly the base, so only the new
# commits count. Here the Rust change is ALREADY on the remote and the pushed
# commit is TS-only — a HEAD-and-merge-base scope would re-gate the old commit.
fixture
commit_change "src-tauri/src/lib.rs" "// rust already pushed"
git -C "$WORK" push --quiet origin main >/dev/null 2>&1
REMOTE_SHA="$(git -C "$WORK" rev-parse HEAD)"
commit_change "src/app.ts" "// new ui commit"
run_prepush_with_stdin "$(pushed_line main "$(git -C "$WORK" rev-parse HEAD)" "$REMOTE_SHA")"
check "a non-zero remote sha is the base -> already-pushed Rust does not re-gate" "no" "$(cargo_ran)"

# A multi-ref push (`git push --all`): the verdict is over the UNION, so one
# Rust-bearing ref gates the whole push.
fixture
git -C "$WORK" checkout --quiet -b ts-branch
commit_change "src/app.ts" "// ui"
TS_SHA="$(git -C "$WORK" rev-parse HEAD)"
git -C "$WORK" checkout --quiet -b rust-branch
commit_change "src-tauri/src/lib.rs" "// rust"
RUST_SHA="$(git -C "$WORK" rev-parse HEAD)"
git -C "$WORK" checkout --quiet main
run_prepush_with_stdin "$(pushed_line ts-branch "$TS_SHA")
$(pushed_line rust-branch "$RUST_SHA")"
check "multi-ref push, one ref carries Rust -> gate ATTEMPTED" "yes" "$(cargo_ran)"

# A deletion carries no commits, so it must be DISCARDED — leaving no pushed
# ref information at all, which sends the hook to the HEAD fallback.
#
# HEAD here is deliberately TS-only, which is what makes this case tell the two
# behaviours apart. Keeping the all-zero line instead would put an unresolvable
# sha into the range list, the whole resolution would report incomplete, and
# the hook would fail OPEN and run the gate. Both readings are safe, so an
# arm whose HEAD carried Rust would pass either way and assert nothing.
fixture
commit_change "src/app.ts" "// ui only"
run_prepush_with_stdin "$(printf 'refs/heads/gone %s refs/heads/gone %s\n' "$ZERO_SHA" "$ZERO_SHA")"
check "a deletion-only push is discarded and falls back to HEAD -> gate SKIPPED" \
    "no" "$(cargo_ran)"

# ...and a deletion riding ALONGSIDE a real ref must not suppress that ref.
fixture
git -C "$WORK" checkout --quiet -b rust-branch
commit_change "src-tauri/src/lib.rs" "// rust"
RUST_SHA="$(git -C "$WORK" rev-parse HEAD)"
git -C "$WORK" checkout --quiet main
run_prepush_with_stdin "$(printf 'refs/heads/gone %s refs/heads/gone %s\n' "$ZERO_SHA" "$ZERO_SHA")
$(pushed_line rust-branch "$RUST_SHA")"
check "a deletion beside a real ref -> the real ref still decides -> gate ATTEMPTED" \
    "yes" "$(cargo_ran)"

# Anything that is not a ref list is not GUESSED at — but neither is it
# silently discarded. HEAD here is TS-only, so a hook that fell back to HEAD
# would skip; the gate running is what proves the unreadable input was treated
# as "I cannot see the whole push" rather than as "there is no push info".
fixture
commit_change "src/app.ts" "// ui"
run_prepush_with_stdin "this is not a ref list
neither is this one"
check "wholly unreadable stdin -> gate RUNS (fail open), not a HEAD fallback" \
    "yes" "$(cargo_ran)"

# THE case the round-2 review reproduced. One well-formed ref beside one
# malformed one: the surviving line is a strict SUBSET of the push, so scoping
# on it is a false skip. Here the dropped line is the Rust-bearing ref and the
# survivor is TS-only — the shape that made the old code print a clean skip.
fixture
git -C "$WORK" checkout --quiet -b rusty
commit_change "src-tauri/src/lib.rs" "// rust on the dropped ref"
RUSTY_SHA="$(git -C "$WORK" rev-parse HEAD)"
git -C "$WORK" checkout --quiet main
commit_change "src/app.ts" "// ui on the surviving ref"
run_prepush_with_stdin "refs/heads/rusty $RUSTY_SHA refs/heads/rusty
$(pushed_line main "$(git -C "$WORK" rev-parse HEAD)")"
check "a malformed ref beside a good one -> gate RUNS, never scoped to the survivor" \
    "yes" "$(cargo_ran)"

# End to end through git itself, pushing by SHA to a ref name that is not the
# checked-out branch — the `git push origin <sha>:refs/heads/x` spelling the
# plan named. git supplies stdin; nothing here fabricates it.
feature_branch_fixture "src-tauri/src/lib.rs" "// rust pushed by sha"
HOOKS="$(dirname "$WORK")/sha-push-hooks"
mkdir -p "$HOOKS"
cat > "$HOOKS/pre-push" <<HOOK
#!/usr/bin/env bash
exec bash "$PREPUSH"
HOOK
chmod +x "$HOOKS/pre-push"
git -C "$WORK" config core.hooksPath "$HOOKS"
HOOK_OUT="$(cd "$WORK" && CARGO_SHIM_LOG="$SHIM_LOG" PATH="$SHIM_BIN:$PATH" \
    git push origin "$FEATURE_SHA":refs/heads/topic 2>&1)"
HOOK_RC=$?
check "real 'git push origin <sha>:refs/heads/topic' -> the push succeeds" "0" "$HOOK_RC"
check "real 'git push origin <sha>:refs/heads/topic' -> gate ATTEMPTED" "yes" "$(cargo_ran)"

# The UTF-8 probe has to read the blob at the PUSHED TIP. Here the pushed branch
# MODIFIES a markdown body that HEAD (main) has deleted, so `HEAD:<path>` does
# not resolve at all — and a `cat-file` that fails reads as "not valid UTF-8"
# and gates for a reason that has nothing to do with the push.
fixture
git -C "$WORK" checkout --quiet -b mdbranch
commit_change "src-tauri/src/body.md" "more prose"
MD_SHA="$(git -C "$WORK" rev-parse HEAD)"
git -C "$WORK" checkout --quiet main
git -C "$WORK" rm --quiet src-tauri/src/body.md
git -C "$WORK" commit --quiet -m "delete body.md on main"
check "fixture is honest -> HEAD does not carry the path" \
    "" "$(git -C "$WORK" cat-file blob HEAD:src-tauri/src/body.md 2>/dev/null; echo -n '')"
run_prepush_with_stdin "$(pushed_line mdbranch "$MD_SHA")"
if can_excuse "a modified .md is read at the pushed tip, not at HEAD -> gate SKIPPED"; then
    check "a modified .md is read at the pushed tip, not at HEAD -> gate SKIPPED" "no" "$(cargo_ran)"
fi

# A ref list that STALLS mid-stream must read as incomplete, not as the whole
# push. If the dropped ref is the Rust-bearing one and a surviving ref is
# TS-only, a "complete" verdict over the union is a false skip.
#
# Two bugs hid here in a row, both of which LOOKED fixed: `$?` after `done` is
# the loop BODY's status, and `$?` inside `if ! read` is the NEGATION's. This
# arm is what distinguishes a real fix from either.
fixture
STALL_OUT="$(cd "$WORK" && bash -c '
    . "'"$SCRIPT_DIR"'/lib/push-range.sh"
    out="$(push_pushed_refs)"; rc=$?
    printf "rc=%s lines=%s" "$rc" "$(printf "%s\n" "$out" | grep -c .)"
  ' < <(printf "refs/heads/a %s refs/heads/a %s\n" "$(printf '1%.0s' $(seq 40))" "$ZERO_SHA"
        sleep 4
        printf "refs/heads/b %s refs/heads/b %s\n" "$(printf '2%.0s' $(seq 40))" "$ZERO_SHA"))"
check "a ref list that stalls mid-stream reads as INCOMPLETE" "rc=2 lines=1" "$STALL_OUT"

# ...and it has to reach the HOOK. The library returning a typed 2 is worth
# nothing if the caller maps it onto the same fallback as "no ref info at all":
# that converts "I could not read the whole push" into "measure HEAD instead",
# which is the exact false skip this file exists to abolish. HEAD is TS-only
# here, so a hook that fell back to HEAD would skip.
fixture
git -C "$WORK" checkout --quiet -b stalled-rust
commit_change "src-tauri/src/lib.rs" "// rust on the stalled ref"
STALLED_SHA="$(git -C "$WORK" rev-parse HEAD)"
git -C "$WORK" checkout --quiet main
commit_change "src/app.ts" "// ui on HEAD"
HOOK_OUT="$(cd "$WORK" && CARGO_SHIM_LOG="$SHIM_LOG" PATH="$SHIM_BIN:$PATH" \
    bash "$PREPUSH" 2>&1 < <(pushed_line stalled-rust "$STALLED_SHA"; sleep 4))"
check "a stalled ref list makes the HOOK run the gate, not fall back to HEAD" \
    "yes" "$(cargo_ran)"

# ...while a complete multi-ref list on the same code path is complete.
WHOLE_OUT="$(cd "$WORK" && bash -c '
    . "'"$SCRIPT_DIR"'/lib/push-range.sh"
    out="$(push_pushed_refs)"; rc=$?
    printf "rc=%s lines=%s" "$rc" "$(printf "%s\n" "$out" | grep -c .)"
  ' <<REFS
refs/heads/a $(printf '1%.0s' $(seq 40)) refs/heads/a $ZERO_SHA
refs/heads/b $(printf '2%.0s' $(seq 40)) refs/heads/b $ZERO_SHA
REFS
)"
check "a complete multi-ref list reads as COMPLETE" "rc=0 lines=2" "$WHOLE_OUT"

echo "  -- everything the gate COMPILES is in scope, not just src-tauri/ --"

# THE live false skip this section exists for. `cd src-tauri && cargo clippy`
# compiles the in-repo path dependencies, so a push touching only one of them
# breaks the gate's own build — and the old `-- src-tauri/` pathspec skipped it
# with "no src-tauri/ changes". `git log` holds a real instance:
# `2372b5de5 style(spec-check): apply cargo fmt to the crate`.
fixture
commit_change "crates/thing/src/lib.rs" "// changed the path dep"
run_prepush
check "a change to an in-repo path DEPENDENCY -> gate ATTEMPTED" "yes" "$(cargo_ran)"

# build.rs reads this file and is, in its own words, "deliberately FATAL on
# failure": a rename or a reshape is a hard build failure, not a lint.
fixture
git -C "$WORK" mv src/components/app/tab-types.ts src/components/app/tabs.ts
git -C "$WORK" commit --quiet -m "rename the build-script input"
run_prepush
check "renaming a build.rs input -> gate ATTEMPTED" "yes" "$(cargo_ran)"

# The build configuration decides what the gate's verdict even is: which
# clippy, which lint levels, which profile, which dependency versions.
for f in Cargo.toml Cargo.lock clippy.toml rust-toolchain.toml; do
    fixture
    commit_change "$f" "# touched"
    run_prepush
    check "a change to $f -> gate ATTEMPTED" "yes" "$(cargo_ran)"
done

# ...and the scope must still be the crate's INPUTS, not the whole repo: a
# TS-only push that touches none of them still skips. Without this the section
# above would be satisfied by simply gating everything.
fixture
commit_change "src/app.ts" "// ui only"
run_prepush
check "a TS change touching no gate input -> gate SKIPPED" "no" "$(cargo_ran)"

# A `.md` that is in scope because it sits inside a path-dep CRATE is not an
# embed, so the content excuse must not reach it. The excuse is keyed on the
# embed set; `*.md` alone would excuse any markdown the widened scope pulls in.
fixture
printf '# readme\n' > "$WORK/crates/thing/README.md"
git -C "$WORK" add -A >/dev/null
git -C "$WORK" commit --quiet -m "add a readme in the path dep"
git -C "$WORK" push --quiet origin HEAD:refs/heads/mdbase >/dev/null 2>&1
git -C "$WORK" update-ref refs/remotes/origin/main HEAD
commit_change "crates/thing/README.md" "more prose"
run_prepush
check "a MODIFIED .md inside a path-dep crate is not excused -> gate ATTEMPTED" \
    "yes" "$(cargo_ran)"

# ...while the same edit to a markdown body under src-tauri/ still is.
fixture
commit_change "src-tauri/src/body.md" "more prose"
run_prepush
if can_excuse "a MODIFIED .md under src-tauri/ is still excused -> gate SKIPPED"; then
    check "a MODIFIED .md under src-tauri/ is still excused -> gate SKIPPED" \
        "no" "$(cargo_ran)"
fi

# A path-dep .rs is a first-class Rust input, so a MODIFICATION gates even
# though a modified embed of the same status would be excused. The excuse is
# keyed on the embed set, not on "outside src-tauri/".
fixture
printf '// still valid utf-8\n' >> "$WORK/crates/thing/src/lib.rs"
git -C "$WORK" add -A >/dev/null
git -C "$WORK" commit --quiet -m "edit the path dep"
run_prepush
check "a MODIFIED path-dep source is not excused as content -> gate ATTEMPTED" \
    "yes" "$(cargo_ran)"

echo "  -- the skip switches still short-circuit everything above --"

# Both halves of each switch, because an opt-in tested only in its ON state
# says nothing about the arm that actually runs on every push.
fixture
commit_change "src-tauri/src/lib.rs" "// rust"
HOOK_OUT="$(cd "$WORK" && CARGO_SHIM_LOG="$SHIM_LOG" PATH="$SHIM_BIN:$PATH" \
    QONTINUI_PREPUSH_SKIP_ALL=1 bash "$PREPUSH" 2>&1 </dev/null)"
HOOK_RC=$?
check "QONTINUI_PREPUSH_SKIP_ALL=1 -> exit 0" "0" "$HOOK_RC"
check "QONTINUI_PREPUSH_SKIP_ALL=1 -> cargo never invoked" "no" "$(cargo_ran)"

fixture
commit_change "src-tauri/src/lib.rs" "// rust"
run_prepush
check "QONTINUI_PREPUSH_SKIP_ALL unset -> the same diff DOES run cargo" "yes" "$(cargo_ran)"

fixture
commit_change "src-tauri/src/lib.rs" "// rust"
HOOK_OUT="$(cd "$WORK" && CARGO_SHIM_LOG="$SHIM_LOG" PATH="$SHIM_BIN:$PATH" \
    QONTINUI_PREPUSH_SKIP=1 bash "$PREPUSH" 2>&1 </dev/null)"
HOOK_RC=$?
check "QONTINUI_PREPUSH_SKIP=1 -> exit 0" "0" "$HOOK_RC"
# The shim records each invocation's argv, so the two halves are separable.
# Only the subcommand is compared: fmt names its packages
# (`fmt -p qontinui-runner -p runner-repo-tests`).
# Spelled as ONE comparison of the actual subcommand list: an `&& echo x ||
# echo x` pair reads like an assertion and cannot fail.
check "QONTINUI_PREPUSH_SKIP=1 -> fmt ran and clippy did not" \
    "fmt" \
    "$(sed 's/ |.*//; s/ .*//' "$SHIM_LOG" | grep -E '^(fmt|clippy)$' | sort -u | tr '\n' ' ' | sed 's/ $//')"
case "$HOOK_OUT" in
    *"skipping clippy (fmt above still ran)"*) pass_note "and it says clippy was the half skipped" ;;
    *) fail_note "expected the clippy-only skip note, got: $HOOK_OUT" ;;
esac

echo "  -- embedded files OUTSIDE src-tauri/ are in scope --"

# `include_str!` resolves relative to the .rs file that names it, so the crate
# compiles in files the `src-tauri/` pathspec cannot see. Give the fixture one.
embed_fixture() {
    fixture
    mkdir -p "$WORK/examples" "$WORK/specs/pages" "$WORK/docs"
    printf 'print("hi")\n' > "$WORK/examples/setup.py"
    printf '# page\n'       > "$WORK/specs/pages/home.md"
    printf '# unrelated\n'  > "$WORK/docs/not-embedded.md"
    cat > "$WORK/src-tauri/src/embed.rs" <<'RS'
const SETUP: &str = include_str!("../../examples/setup.py");
static PAGES: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/../specs/pages");
RS
    git -C "$WORK" add -A >/dev/null
    git -C "$WORK" commit --quiet -m "add outside-tree embeds"
    git -C "$WORK" push --quiet origin HEAD:refs/heads/embedbase >/dev/null 2>&1
    git -C "$WORK" update-ref refs/remotes/origin/main HEAD
}

embed_fixture
git -C "$WORK" rm --quiet examples/setup.py
git -C "$WORK" commit --quiet -m "delete an embedded file"
run_prepush
check "deleting an embedded file outside src-tauri/ -> gate ATTEMPTED" "yes" "$(cargo_ran)"

embed_fixture
git -C "$WORK" mv examples/setup.py examples/renamed.py
git -C "$WORK" commit --quiet -m "rename an embedded file"
run_prepush
check "renaming an embedded file outside src-tauri/ -> gate ATTEMPTED" "yes" "$(cargo_ran)"

# A content edit that stays valid UTF-8 cannot change what compiles, so it is
# excused for the same reason a modified .md under src-tauri/ is.
embed_fixture
commit_change "examples/setup.py" "print('more')"
run_prepush
if can_excuse "editing an embedded file (valid UTF-8) -> gate SKIPPED"; then
    check "editing an embedded file (valid UTF-8) -> gate SKIPPED" "no" "$(cargo_ran)"
fi

# ...but re-encoding it is a compile error for include_str!, exactly as under
# src-tauri/.
embed_fixture
printf '\xe9t\xe9\n' >> "$WORK/examples/setup.py"
git -C "$WORK" add -A >/dev/null
git -C "$WORK" commit --quiet -m "re-encode the embedded file as latin-1"
run_prepush
check "re-encoding an embedded file to invalid UTF-8 -> gate ATTEMPTED" "yes" "$(cargo_ran)"

# The scope must widen to the EMBEDDED files, not to the whole repo. A deleted
# file nothing embeds still skips.
embed_fixture
git -C "$WORK" rm --quiet docs/not-embedded.md
git -C "$WORK" commit --quiet -m "delete a file nothing embeds"
run_prepush
check "deleting a NON-embedded file outside src-tauri/ -> gate SKIPPED" "no" "$(cargo_ran)"

# include_dir! embeds a TREE, so a new file appearing under it changes what
# compiles even though the directory path itself did not change.
embed_fixture
printf '# about\n' > "$WORK/specs/pages/about.md"
git -C "$WORK" add -A >/dev/null
git -C "$WORK" commit --quiet -m "add a page under the embedded directory"
run_prepush
check "adding a file under an include_dir! tree -> gate ATTEMPTED" "yes" "$(cargo_ran)"

# An embed spelling the deriver cannot read (a raw string) makes the input set
# UNKNOWN. UNKNOWN must run the gate, never skip it: deleting the file that
# raw-string embed names is a compile error the scoped diff cannot see.
embed_fixture
printf 'const RAW: &str = include_str!(r"../../docs/raw.md");\n' >> "$WORK/src-tauri/src/embed.rs"
printf '# raw\n' > "$WORK/docs/raw.md"
git -C "$WORK" add -A >/dev/null
git -C "$WORK" commit --quiet -m "add an embed spelling the deriver cannot read"
git -C "$WORK" update-ref refs/remotes/origin/main HEAD
git -C "$WORK" rm --quiet docs/raw.md
git -C "$WORK" commit --quiet -m "delete the raw-string embed target"
run_prepush
check "unreadable embed spelling (UNKNOWN input set) -> gate ATTEMPTED" "yes" "$(cargo_ran)"
case "$HOOK_OUT" in
    *"could not tell which files outside src-tauri/"*) pass_note "and it names the UNKNOWN as the reason" ;;
    *) fail_note "expected the UNKNOWN-input-set note, got: $HOOK_OUT" ;;
esac

echo "  -- a failed run is classified by the tool's own lines, not by quoted source --"

# coord finding 4258536f: a denied `string_slice` lint was reported as "the
# build ran out of memory. Nothing is wrong with your code". That log was not
# kept. What these cases pin is the mechanism that reproduces it: the classifier
# searched the whole log for words, and rustc quotes the pushed code into it.
# The outputs below are written to the shapes cargo 1.95, rustc and the linkers
# print; they are samples, not captures. One fixture serves every arm: the hook
# changes nothing in it.
worktree_fixture; stub_lib_fixture

OOM_TEXT="ran out of memory"
CLEAR_TEXT="was not fully checked"
BOTH_TEXT="ALSO holds other errors"
LINT_TEXT="clippy lint fired"
TOOL_TEXT="could not run at all"
UNKNOWN_TEXT="no specific cause"
MISSING_TEXT="CANNOT RUN THE CARGO GATE"

LINT_LINE='error: indexing into a string may panic if the index is within a UTF-8 character
  --> src/lib.rs:4:6'
FAILED_LINE='error: could not compile `app` (lib) due to 1 previous error'
KILLED_RUSTC='error: could not compile `app` (lib)

Caused by:
  process didn'"'"'t exit successfully: `rustc --crate-name app src/lib.rs` (signal: 9, SIGKILL: kill)'

# expect <label> <text>... : HOOK_OUT holds every text; a text prefixed with
# `!` must be absent. The messages wrap, so newlines and indents are folded.
expect() {
    local label="$1" want flat; shift
    flat="$(printf '%s' "$HOOK_OUT" | tr -s ' \n' '  ')"
    for want in "$@"; do
        case "$want" in
            !*) case "$flat" in *"${want#!}"*) fail_note "$label: must not say '${want#!}'"; return ;; esac ;;
            *)  case "$flat" in *"$want"*) ;; *) fail_note "$label: expected '$want'"; return ;; esac ;;
        esac
    done
    pass_note "$label"
}
clippy_says() {
    run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this STUB_CLIPPY_RC="$1" STUB_CLIPPY_OUT="$2"
}
metadata_says() {
    run_guarded_in_wt CARGO_TARGET_DIR=/caller/chose/this STUB_META_RC="$1" STUB_META_ERR="$2"
}

QUOTED_LINT="$LINT_LINE
   |
3  |     // the child was Killed: out of memory, SIGKILL, 0xc0000409
4  |     &s[1..]  // no such file or directory, command not found, E0786
   |      ^^^^^^
   |
$FAILED_LINE"
clippy_says 101 "$QUOTED_LINT"
expect "a denied lint beside quoted failure words -> a lint" "$LINT_TEXT" "!$OOM_TEXT" "!$TOOL_TEXT" "!corrupt build cache"
check "a denied lint beside quoted failure words -> refused" "1" "$HOOK_RC"

# A suggestion prints its old and new text with a line number and no `|`.
clippy_says 101 "$LINT_LINE
help: change this to
   |
4 -     format!(\"command not found: {}\", id) // line 12: 999 Killed
104 +     format!(\"command not found: {id}\") // line 12: 999 Killed
5 ~     run(\"command not found\"); // line 12: 999 Killed
   |
$FAILED_LINE"
expect "failure words in a suggestion's old and new text -> a lint" "$LINT_TEXT" "!$OOM_TEXT" "!$TOOL_TEXT"

# Far longer than a pipe holds, so an answer that depends on two processes
# finishing in order comes out wrong here.
STUB_CLIPPY_LINTS=20000 clippy_says 101 "$FAILED_LINE"
expect "20000 denied lints -> a lint" "$LINT_TEXT" "!$UNKNOWN_TEXT"
STUB_CLIPPY_LINTS=20000 clippy_says 101 "$KILLED_RUSTC"
expect "20000 denied lints beside a kill -> both named" "$OOM_TEXT" "$BOTH_TEXT" "!$CLEAR_TEXT"

clippy_says 101 "error: expected \`;\`, found \`}\`
 --> src/lib.rs:4:6
$FAILED_LINE"
expect "a syntax error -> the arm that allows for one" "$LINT_TEXT, or the code does not parse"

esc=$'\033'
clippy_says 101 "${esc}[0m${esc}[1m${esc}[38;5;9merror${esc}[0m${esc}[1m: indexing into a string may panic${esc}[0m
  ${esc}[1m${esc}[94m--> ${esc}[0msrc/lib.rs:3:6
${esc}[1m3${esc}[0m ${esc}[1m|${esc}[0m // Killed: out of memory
${esc}[1m${esc}[91merror${esc}[0m: could not compile \`app\` (lib) due to 1 previous error"
expect "the same in colour -> a lint" "$LINT_TEXT" "!$OOM_TEXT"

clippy_says 101 "error: couldn't read \`src/gone.md\`: No such file or directory (os error 2)
 --> src/lib.rs:1:23
$FAILED_LINE"
expect "a missing include_str! file -> a compile error, not a toolchain problem" \
    "a compile error" "!$TOOL_TEXT" "!$OOM_TEXT"

# Each of these is a killed or starved build, and nothing else.
oom_arm() {
    clippy_says "$2" "$3"
    expect "$1 -> out of memory, and nothing else" "$OOM_TEXT" "$CLEAR_TEXT" "!$BOTH_TEXT" "!$LINT_TEXT"
}
oom_arm "an allocation failure" 101 'memory allocation of 1048576 bytes failed
error: could not compile `app` (lib)'
oom_arm "a SIGKILLed rustc" 101 "$KILLED_RUSTC"
oom_arm "a SIGKILLed rustc, in colour" 101 "${esc}[1m${esc}[91merror${esc}[0m: could not compile \`app\` (lib)

Caused by:
  process didn't exit successfully: \`rustc\` (signal: 9, SIGKILL: kill)${esc}[0m"
oom_arm "a SIGKILLed rustc probe" 101 "error: process didn't exit successfully: \`rustc -vV\` (signal: 9, SIGKILL: kill)"
oom_arm "a Windows 0xc0000409, with CRs" 101 $'error: could not compile `app` (lib)\r\n\r\nCaused by:\r\n  process didn\'t exit successfully: `rustc` (exit code: 0xc0000409, STATUS_STACK_BUFFER_OVERRUN)\r'
oom_arm "LLVM out of memory" 101 'rustc-LLVM ERROR: out of memory
error: could not compile `app` (lib)'
oom_arm "a killed linker" 101 'error: linking with `cc` failed: exit status: 1
  |
  = note:  "cc" "-m64" "main.o"
  = note: collect2: fatal error: ld terminated with signal 9 [Killed]
          compilation terminated.

error: could not compile `app` (build script) due to 1 previous error'
oom_arm "gcc killed in a build script" 101 'error: failed to run custom build command for `native v0.1.0`

Caused by:
  process didn'"'"'t exit successfully: `build-script-build` (exit status: 1)
  --- stderr
  gcc: fatal error: Killed signal terminated program cc1
  compilation terminated.'
oom_arm "an allocation failure in a build script" 101 'error: failed to run custom build command for `native v0.1.0`

Caused by:
  process didn'"'"'t exit successfully: `build-script-build` (signal: 6, SIGABRT: process abort signal)
  --- stderr
  memory allocation of 1048576 bytes failed'
oom_arm "a killed linker driver" 101 'error: linking with `cc` failed: signal: 9 (SIGKILL)
  |
  = note:  "cc" "-m64" "main.o"

error: could not compile `app` (build script) due to 1 previous error'
oom_arm "no memory to start the linker" 101 'error: could not exec the linker `cc`
  |
  = note: Cannot allocate memory (os error 12)

error: could not compile `app` (build script) due to 1 previous error'
oom_arm "no memory to start rustc" 101 'error: could not compile `app` (lib)

Caused by:
  could not execute process `rustc --crate-name app` (never executed)

Caused by:
  Cannot allocate memory (os error 12)'
link_oom() {
    oom_arm "$1" 101 "error: linking with \`cc\` failed: exit code: 1
  |
  = note: $2

error: could not compile \`app\` (build script) due to 1 previous error"
}
link_oom "link.exe out of memory" 'LINK : fatal error LNK1102: out of memory'
link_oom "ld out of memory" '/usr/bin/ld: out of memory allocating 4096 bytes after a total of 8192 bytes'
link_oom "clang's linker killed" 'clang: error: unable to execute command: Killed'
oom_arm "a shell reporting a killed child" 101 'cargo-wrapper.sh: line 12: 48213 Killed                  cargo clippy'
oom_arm "a numbered script reporting one" 101 '  01-gen.sh: line 3: 48213 Killed                  protoc x.proto'
oom_arm "exit 137 with no text" 137 ''
oom_arm "LLVM out of memory in a linker note" 101 'error: linking with `cc` failed: exit status: 1
  |
  = note: LLVM ERROR: out of memory

error: could not compile `app` (build script) due to 1 previous error'
oom_arm "cc-rs reporting a killed compiler" 101 'error: failed to run custom build command for `native v0.1.0`

Caused by:
  process didn'"'"'t exit successfully: `build-script-build` (exit status: 1)
  --- stderr
  error occurred in cc-rs: command did not execute successfully (status code signal: 9 (SIGKILL)): "cc" "-c" "x.c"'
oom_arm "make reporting a killed compiler" 101 'error: failed to run custom build command for `native v0.1.0`

Caused by:
  process didn'"'"'t exit successfully: `build-script-build` (exit status: 1)
  --- stderr
  make[1]: *** [Makefile:12: x.o] Killed'
oom_arm "no memory to ask rustc its version" 101 'error: could not execute process `rustc -vV` (never executed)

Caused by:
  Cannot allocate memory (os error 12)'
oom_arm "a SIGKILLed target probe" 101 'error: failed to run `rustc` to learn about target-specific information

Caused by:
  process didn'"'"'t exit successfully: `rustc - --crate-name ___` (signal: 9, SIGKILL: kill)'
oom_arm "no memory for a temp dir" 101 'error: couldn'"'"'t create a temp dir: Cannot allocate memory (os error 12) at path "/t/debug/deps/rmetaAbC"
'"$FAILED_LINE"
oom_arm "a kill beside a corrupt cache" 101 'error[E0786]: found invalid metadata files for crate `serde`
'"$KILLED_RUSTC"
oom_arm "a kill beside summary lines only" 101 "error: aborting due to 1 previous error
error: build failed
$KILLED_RUSTC"

clippy_says 101 "$LINT_LINE
$FAILED_LINE
$KILLED_RUSTC"
expect "out of memory beside a real error -> both named" "$OOM_TEXT" "$BOTH_TEXT" "!$CLEAR_TEXT"
clippy_says 101 "error[E0601]: \`main\` function not found in crate \`app\`
$FAILED_LINE
$KILLED_RUSTC"
expect "out of memory beside an error code with no place -> both named" "$OOM_TEXT" "$BOTH_TEXT" "!$CLEAR_TEXT"

# build.rs checks the pushed code by panicking.
BUILD_PANIC='error: failed to run custom build command for `app v1.0.0 (/w/src-tauri)`

Caused by:
  process didn'"'"'t exit successfully: `/t/build-script-build` (exit status: 101)
  --- stderr
  bash: line 1: git: command not found
  thread '"'"'main'"'"' (123) panicked at src-tauri/build.rs:263:13:
  duplicate tab id "runs"'
clippy_says 101 "$BUILD_PANIC
$KILLED_RUSTC"
expect "out of memory beside a build script's panic -> both named" "$OOM_TEXT" "$BOTH_TEXT" "!$CLEAR_TEXT"
clippy_says 101 "$BUILD_PANIC"
expect "a build script's panic after a missing tool -> not a toolchain problem" "$UNKNOWN_TEXT" "!$TOOL_TEXT" "!$LINT_TEXT"
clippy_says 101 "error: the compiler unexpectedly panicked
  thread 'rustc' panicked at compiler/x.rs:1:1:
$KILLED_RUSTC"
expect "rustc's own panic beside a kill -> only the kill is named" "$OOM_TEXT" "$CLEAR_TEXT"
clippy_says 101 'error: failed to run custom build command for `app v1.0.0 (/w/src-tauri)`

Caused by:
  process didn'"'"'t exit successfully: `/t/build-script-build` (exit status: 1)
  --- stdout
  unknown field `foo`, expected one of `app`, `build`
'"$KILLED_RUSTC"
expect "a kill beside a build script that rejected the code in its own words -> never cleared" \
    "$OOM_TEXT" "$CLEAR_TEXT" "!Nothing is wrong"
NESTED='error: failed to run custom build command for `nc v0.1.0`

Caused by:
  process didn'"'"'t exit successfully: `/t/build-script-build` (exit status: 1)
  --- stderr'
clippy_says 101 "$NESTED
  warning: unused variable: \`x\`
   --> src/lib.rs:1:17
  memory allocation of 4096 bytes failed"
expect "a warning from cargo inside a build script -> not an error" "$OOM_TEXT" "$CLEAR_TEXT" "!$BOTH_TEXT"
clippy_says 101 "$NESTED
  warning: unused variable: \`x\`
   --> src/lib.rs:1:17
  error: this is denied
   --> src/lib.rs:2:1
  memory allocation of 4096 bytes failed"
expect "an error from cargo inside a build script -> both named" "$OOM_TEXT" "$BOTH_TEXT"
clippy_says 101 "$NESTED
  error[E0601]: \`main\` function not found in crate \`x\`
  memory allocation of 4096 bytes failed"
expect "an error code with no place from cargo inside a build script -> both named" "$OOM_TEXT" "$BOTH_TEXT"
clippy_says 101 "$NESTED
  error[E0786]: found invalid metadata files for crate \`x\`
   --> src/lib.rs:1:5
  memory allocation of 4096 bytes failed"
expect "a corrupt cache inside a build script -> not an error about the code" "$OOM_TEXT" "$CLEAR_TEXT" "!$BOTH_TEXT"
clippy_says 101 "$LINT_LINE
$FAILED_LINE
error: linker \`cc\` not found"
expect "a missing linker beside a denied lint -> both named" "a build tool is missing or could not be started" "$BOTH_TEXT" "!$TOOL_TEXT" "!NOT a lint failure"
clippy_says 101 "error: linking with \`cc\` failed: exit status: 1
warning: unused variable
 --> src/lib.rs:1:5
$KILLED_RUSTC"
expect "a warning's place after another error -> not that error's" "$OOM_TEXT" "$CLEAR_TEXT"

clippy_says 101 'error[E0786]: found invalid metadata files for crate `serde`
 --> src/lib.rs:1:5
  |
  = note: invalid metadata version found: /t/libserde.rmeta

error: could not compile `app` (lib) due to 1 previous error'
expect "a truncated .rmeta -> a corrupt cache" "corrupt build cache" "!$LINT_TEXT"
clippy_says 101 "$LINT_LINE
$FAILED_LINE
error[E0786]: found invalid metadata files for crate \`serde\`
error: could not compile \`b\` (lib) due to 1 previous error"
expect "a corrupt cache beside a denied lint -> both named" "corrupt build cache" "$BOTH_TEXT" "!NOT a lint failure"
clippy_says 101 "error: cannot load a crate
  = note: failed to mmap file 'libserde.rmeta'
$FAILED_LINE"
expect "an .rmeta that will not map -> a corrupt cache" "corrupt build cache" "!$LINT_TEXT"

for lost in "couldn't create a temp dir: No such file or directory (os error 2) at path \"/t/rmetaAbC\"" \
            'failed to write `/t/x.d`: No space left on device (os error 28)' \
            'could not write output to /t/x.o: No such file or directory' \
            'error writing dependencies to `/t/a.d`: No such file or directory (os error 2)' \
            'failed to build archive at `/t/libapp.rlib`: No space left on device (os error 28)' \
            'failed to find or create the directory specified by `--out-dir`: Permission denied (os error 13)' \
            'a message no list has heard of'; do
    clippy_says 101 "error: $lost
$FAILED_LINE"
    expect "a target that cannot be written (${lost%%:*}) -> the honest unknown, not a lint" "$UNKNOWN_TEXT" "!$LINT_TEXT"
done
clippy_says 101 'error: the lock file /w/Cargo.lock needs to be updated but --locked was passed'
expect "an error of cargo's own -> the honest unknown, not a lint" "$UNKNOWN_TEXT" "!$LINT_TEXT"

clippy_says 101 'error: linker `cc` not found
  |
  = note: No such file or directory (os error 2)

error: could not compile `app` (build script) due to 1 previous error'
expect "a missing linker -> a toolchain problem" "$TOOL_TEXT" "!$LINT_TEXT"
clippy_says 101 'error: could not compile `app` (lib)

Caused by:
  could not execute process `rustc --crate-name app` (never executed)

Caused by:
  No such file or directory (os error 2)'
expect "a rustc that is not there -> a toolchain problem" "$TOOL_TEXT" "!$LINT_TEXT" "!$OOM_TEXT"
clippy_says 127 ''
expect "exit 127 -> a toolchain problem" "$TOOL_TEXT"
clippy_says 101 "error: 'cargo-clippy' is not installed for the toolchain 'stable'."
expect "clippy not installed -> a toolchain problem" "$TOOL_TEXT"
clippy_says 101 'error: no such command: `clippy`'
expect "cargo without clippy -> a toolchain problem" "$TOOL_TEXT"
clippy_says 101 '  01-gen.sh: line 3: protoc: command not found'
expect "a shell that cannot find a tool -> a toolchain problem" "$TOOL_TEXT"
clippy_says 101 "warning: native@0.1.0: git: command not found, using the vendored revision
  build.sh: line 3: git: command not found
$LINT_LINE
$FAILED_LINE"
expect "a tool a build script did without, beside a denied lint -> a lint" "$LINT_TEXT" "!$TOOL_TEXT"
clippy_says 101 "error: command not found: line 4: 999 Killed
 --> src/lib.rs:4:1
$FAILED_LINE"
expect "failure words in a compile_error! message -> not a kill, not a toolchain problem" "$LINT_TEXT" "!$TOOL_TEXT" "!$OOM_TEXT"

clippy_says 101 'error: could not compile `app` (lib)

Caused by:
  process didn'"'"'t exit successfully: `rustc` (signal: 11, SIGSEGV: invalid memory reference)'
expect "a rustc that died of another signal -> the honest unknown" "$UNKNOWN_TEXT" "!$LINT_TEXT" "!$OOM_TEXT"
clippy_says 101 'error: linking with `cc` failed: exit status: 1
  |
  = note: undefined reference to `foo`

error: could not compile `app` (build script) due to 1 previous error'
expect "a failed link -> the honest unknown, not a lint" "$UNKNOWN_TEXT" "!$LINT_TEXT"

clippy_says 101 "error: extern location for serde does not exist: /t/libserde.rmeta
 --> src/lib.rs:1:5
$FAILED_LINE"
expect "a missing dependency artifact -> the honest unknown, not a lint" "$UNKNOWN_TEXT" "!$LINT_TEXT"

# The same words through `cargo metadata`, whose first arm lets the push
# THROUGH: a manifest that is present and wrong must never reach it.
metadata_says 101 'memory allocation of 4096 bytes failed'
expect "cargo metadata starved -> out of memory" "$OOM_TEXT" "$CLEAR_TEXT"
check "cargo metadata starved -> refused" "1" "$HOOK_RC"
metadata_says 137 ''
expect "cargo metadata killed with no text -> out of memory" "$OOM_TEXT" "$CLEAR_TEXT"
metadata_says 101 'error: invalid basic string, expected `"`
 --> Cargo.toml:5:8
memory allocation of 4096 bytes failed'
expect "cargo metadata starved beside a real error -> both named" "$OOM_TEXT" "$BOTH_TEXT" "!$CLEAR_TEXT"

metadata_says 101 'error: failed to parse manifest at `/w/a/Cargo.toml`
memory allocation of 4096 bytes failed'
expect "cargo metadata starved beside a manifest that does not parse -> both named" "$OOM_TEXT" "$BOTH_TEXT"
metadata_says 101 'error: failed to load manifest for workspace member `/w/a`

Caused by:
  failed to read `/w/a/Cargo.toml`
  stream did not contain valid UTF-8

Caused by:
  No such file or directory (os error 2)'
expect "a manifest read that failed otherwise, then an unrelated ENOENT -> not called missing" "$UNKNOWN_TEXT" "!$MISSING_TEXT"
metadata_says 101 'error: failed to load manifest for workspace member `/w/a`

Caused by:
  failed to read `/w/a/Cargo.toml`

Caused by:
  stream did not contain valid UTF-8

  No such file or directory (os error 2)'
expect "an ENOENT outside the manifest's own cause -> not called missing" "$UNKNOWN_TEXT" "!$MISSING_TEXT"
metadata_says 127 ''
expect "cargo metadata that is not there -> a toolchain problem" "$TOOL_TEXT" "!$MISSING_TEXT"
check "cargo metadata that is not there -> refused" "1" "$HOOK_RC"

metadata_says 101 'error: failed to load manifest for workspace member `/w/a`
referenced by workspace at `/w/Cargo.toml`

Caused by:
  failed to load manifest for dependency `thing`

Caused by:
  failed to read `/w/nope/Cargo.toml`

Caused by:
  No such file or directory (os error 2)'
expect "a missing sibling manifest -> declined as before" "$MISSING_TEXT"
check "a missing sibling manifest -> the push goes through" "0" "$HOOK_RC"
metadata_says 101 $'error: failed to load manifest for workspace member `C:\\w\\a`\r\n\r\nCaused by:\r\n  failed to read `C:\\w\\nope\\Cargo.toml`\r\n\r\nCaused by:\r\n  The system cannot find the path specified. (os error 3)\r'
expect "a missing sibling manifest on Windows -> declined as before" "$MISSING_TEXT"

metadata_says 101 'error: failed to load manifest for workspace member `/w/a`

Caused by:
  failed to read `/w/a/Cargo.toml`

Caused by:
  Permission denied (os error 13)'
expect "an unreadable manifest -> not called missing" "$UNKNOWN_TEXT" "!$MISSING_TEXT"

# A sibling checkout that is there but incomplete used to be let through. cargo
# says the same of a broken manifest in the pushed code, so it is refused.
metadata_says 101 'error: failed to load manifest for workspace member `/w/a`

Caused by:
  failed to load manifest for dependency `thing`

Caused by:
  failed to parse manifest at `/w/thing/Cargo.toml`

Caused by:
  no targets specified in the manifest
  either src/lib.rs, src/main.rs, a [lib] section, or [[bin]] section must be present'
expect "an incomplete sibling checkout -> not called missing" "$UNKNOWN_TEXT" "!$MISSING_TEXT"
check "an incomplete sibling checkout -> refused" "1" "$HOOK_RC"

metadata_says 101 'error: invalid basic string, expected `"`
 --> a/Cargo.toml:4:37
  |
4 | description = "Killed: out of memory
  |                                     ^
error: failed to load manifest for workspace member `/w/a`
referenced by workspace at `/w/Cargo.toml`'
expect "a syntax error in a member manifest -> neither missing nor out of memory" \
    "$UNKNOWN_TEXT" "!$MISSING_TEXT" "!$OOM_TEXT"
check "a syntax error in a member manifest -> refused" "1" "$HOOK_RC"

metadata_says 101 'error: invalid basic string, expected `"`
 --> Cargo.toml:3:27
  |
3 | x = "Killed: out of memory
  |                           ^'
expect "a syntax error in the root manifest -> neither missing nor out of memory" \
    "$UNKNOWN_TEXT" "!$MISSING_TEXT" "!$OOM_TEXT"
check "a syntax error in the root manifest -> refused" "1" "$HOOK_RC"

echo
NOT_RUN_TEXT=""
[ "$NOT_RUN" -eq 0 ] || NOT_RUN_TEXT=", $NOT_RUN not run (tool missing, named above)"
if [ "$SKIP" -gt 0 ]; then
    printf '%d passed, %d failed, %d SKIPPED (arms not exercised in this environment)%s\n' \
        "$PASS" "$FAIL" "$SKIP" "$NOT_RUN_TEXT"
else
    printf '%d passed, %d failed%s\n' "$PASS" "$FAIL" "$NOT_RUN_TEXT"
fi
[ "$FAIL" -eq 0 ]
