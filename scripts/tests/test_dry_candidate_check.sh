#!/usr/bin/env bash
# Tests for scripts/dry-candidate-check.sh against throwaway git repos, a fake
# cargo, a fake cargo-guard and fake test binaries. No network, no compile.
#
# Pins that each verdict comes only from its own evidence — above all that a
# box fault reads `unknown`, never `predicted_red` — and that the script never
# force-checks-out over a checkout it did not make.
#
# Plan 2026-12-06-runner-merge-candidates-are-admitted-with-no-dry-check-of-
# their-rebased-tip-so-its-catch-rate-is-unmeasured, Phase 1.
#
# Run locally: bash scripts/tests/test_dry_candidate_check.sh
set -euo pipefail

script="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/dry-candidate-check.sh"
bash -n "$script"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
export GIT_CONFIG_GLOBAL="$work/gitconfig" GIT_CONFIG_NOSYSTEM=1
git config --global user.email t@example.invalid
git config --global user.name t
git config --global init.defaultBranch main
git config --global core.autocrlf false

failures=0 cases=0
check() { # check <name> <expected> <actual>
  cases=$((cases + 1))
  if [ "$2" = "$3" ]; then printf '  PASS  %s\n' "$1"; else
    printf '  FAIL  %s\n    expected: %s\n    actual:   %s\n' "$1" "$2" "$3"
    failures=$((failures + 1))
  fi
}

# ── remotes: acme/sib and acme/runner, the latter pinning the former ────────
mkdir -p "$work/remotes/acme" "$work/box" "$work/bin" "$work/src"
git init -q "$work/src/sib"
echo one >"$work/src/sib/f"; git -C "$work/src/sib" add .; git -C "$work/src/sib" commit -qm one
sib_sha="$(git -C "$work/src/sib" rev-parse HEAD)"
git clone -q --bare "$work/src/sib" "$work/remotes/acme/sib.git"
r="$work/src/runner"
git init -q "$r"
mkdir -p "$r/.github" "$r/.qontinui" "$r/src-tauri"
printf '# comment\n\nacme/sib   %s\n' "$sib_sha" >"$r/.github/sibling-pins.conf"
cat >"$r/.qontinui/tree-invariant-tests.toml" <<'TOML'
[[test]]
target = "demo-guard"
test = "a::census_holds"
class = "census"
source = "x"

[[test]]
target = "demo-guard"
test = "old::moved_since"
class = "census"
source = "x"

[[test]]
target = "demo-guard"
test = "a::deleted_since"
class = "census"
source = "x"
TOML
echo ok >"$r/src-tauri/state"
commit() { git -C "$r" add -A; git -C "$r" commit -qm "$1"; git -C "$r" rev-parse HEAD; }
good="$(commit good)"
sed -i "s/$sib_sha/$(printf '0%.0s' {1..40})/" "$r/.github/sibling-pins.conf"
badpin="$(commit badpin)"
git clone -q --bare "$r" "$work/remotes/acme/runner.git"
wt="$work/box/runner"

# ── fakes, steered by FAKE_* variables ──────────────────────────────────────
cat >"$work/bin/cargo" <<'SH'
#!/usr/bin/env bash
[ -z "${FAKE_DAEMON:-}" ] || sleep 60 >/dev/null 2>&1 &
case "$*" in *--locked*) if [ "${FAKE_LOCK:-}" = drift ]; then
  echo "error: the lock file /x/Cargo.lock needs to be updated but --locked was passed" >&2; exit 101; fi ;; esac
echo '{"workspace_members":["r"],"packages":[{"id":"r","name":"qontinui-runner","targets":[{"name":"qontinui-pr","kind":["bin"]}]}]}'
SH
cat >"$work/guard.sh" <<'SH'
#!/usr/bin/env bash
echo "$*" >"$FAKE_DIR/guard.args"
echo "${QONTINUI_RUNNER_ROOT:-} ${CARGO_TARGET_DIR:-unset}" >"$FAKE_DIR/guard.env"
[ -z "${FAKE_DAEMON:-}" ] || sleep 60 >/dev/null 2>&1 &
box="$(cygpath -m "$FAKE_DIR/box" 2>/dev/null || (cd "$FAKE_DIR/box" && pwd -P))"
E0425='error[E0425]: cannot find value `x`'
case "${FAKE_BUILD:-ok}" in
  ok) echo "{\"reason\":\"compiler-artifact\",\"profile\":{\"test\":true},\"executable\":\"$FAKE_DIR/demo_guard-0a1b\"}" ;;
  code) printf '%s\n --> src-tauri/src/a.rs:1:2\nerror: could not compile `q`\n' "$E0425" >&2; exit 101 ;;
  sibcode) printf '%s\n  --> %s/sib/src/a.rs:1:2\n' "$E0425" "$box" >&2; exit 101 ;;
  registry) printf '%s\n  --> %s/.cargo/registry/src/dep/a.rs:1:2\n' "$E0425" "$box" >&2; exit 101 ;;
  generated) printf '%s\n  --> %s/target-dry/debug/build/dep-1/out/g.rs:1:2\n' "$E0425" "$box" >&2; exit 101 ;;
  nostd) printf 'error[E0463]: can'"'"'t find crate for `std`\n\nerror: cannot find macro `println` in this scope\n --> src-tauri/src/a.rs:2:5\n' >&2; exit 101 ;;
  macro) printf 'error: /t/libserde_derive.so: failed to map segment from shared object\n --> src-tauri/src/a.rs:1:2\n' >&2; exit 101 ;;
  linker) printf 'error: linking with `link.exe` failed\nerror: could not compile `q`\n' >&2; exit 101 ;;
  script) printf 'warning: unused\n --> src-tauri/src/a.rs:1:2\nerror: failed to run custom build command for `postgresql_embedded`\n\nCaused by:\n  --- stderr\n  --> src-tauri/src/a.rs:1:2\n' >&2; exit 101 ;;
  noexec) printf 'error: could not exec the linker `cc`\n  = note: Cannot allocate memory\n\nwarning: unused\n --> src-tauri/src/a.rs:1:2\n' >&2; exit 101 ;;
  corrupt) printf 'error[E0786]: found invalid metadata files for crate `q`\n --> src-tauri/src/a.rs:1:2\n' >&2; exit 101 ;;
  oom) printf 'rustc-LLVM ERROR: out of memory\nerror: could not compile `q`\n' >&2; exit 101 ;;
  busy) exit 75 ;;
  slow) sleep 30 ;;
esac
SH
cat >"$work/demo_guard-0a1b" <<'SH'
#!/usr/bin/env bash
if [ "$1" = --list ]; then
  [ "${FAKE_RUN:-ok}" != noload ] || { echo "cannot open shared object file" >&2; exit 127; }
  printf 'a::census_holds: test\nnew::moved_since: test\na::unlisted: test\n'
  [ -z "${FAKE_TWIN:-}" ] || echo 'other::moved_since: test'
  exit 0
fi
shift
printf '%s\n' "$@" >"$FAKE_DIR/ran.args"
[ "${COORD_HTTP_URL:-}" = http://poison.invalid ] && [ -z "${QONTINUI_SECRET_PROBE:-}" ] || { echo "env leaked"; exit 9; }
[ "${FAKE_RUN:-ok}" = crash ] && { echo "stack overflow"; exit 134; }
echo "test new::moved_since ... ok"
if [ "${FAKE_RUN:-ok}" = red ]; then
  printf 'test a::census_holds ... FAILED\n\nfailures:\n\nfailures:\n    a::census_holds\n\ntest result: FAILED.\n'; exit 101
fi
echo "test a::census_holds ... ok"
SH
chmod +x "$work/bin/cargo" "$work/guard.sh" "$work/demo_guard-0a1b"
export PATH="$work/bin:$PATH" FAKE_DIR="$work" QONTINUI_SECRET_PROBE=leak

run() { # run <sha> [extra args] — the script's stdout
  local sha=$1; shift
  bash "$script" --worktree "$wt" --repo acme/runner --ref merge-candidate/x --sha "$sha" \
    --guard "$work/guard.sh" "$@" 2>"$work/stderr"
}
field() { node -e 'const o=JSON.parse(require("fs").readFileSync(0,"utf8"));console.log(process.argv.slice(1).map((k)=>JSON.stringify(o[k])).join(" "))' "$@"; }

# ── only checkouts the script made ──────────────────────────────────────────
init() { bash "$script" --init --worktree "$1" --url "$work/remotes/acme/runner.git" 2>/dev/null; }
git clone -q "$work/remotes/acme/runner.git" "$wt"
echo dirty >"$wt/src-tauri/state"
status=0; out="$(run "$good")" || status=$?
check "a checkout it did not make is refused, with no line" "2:" "$status:$out"
status=0; init "$wt" || status=$?
check "an existing checkout cannot be claimed" "2:dirty" "$status:$(cat "$wt/src-tauri/state")"
rm -rf "$wt"
mkdir -p "$work/bundle/.cargo"
echo 'paths = ["../store/schemas"]' >"$work/bundle/.cargo/config.toml"
status=0; init "$work/bundle/deep/runner" || status=$?
check "a directory under a cargo paths override is refused" 2 "$status"
init "$wt"
git init -q "$work/box/sib"; echo mine >"$work/box/sib/f"
check "a sibling it did not make is left alone" '"unknown" "sibling_not_ours:acme/sib" mine' \
  "$(run "$good" | field verdict reason) $(cat "$work/box/sib/f")"
rm -rf "$work/box/sib"

# ── verdicts ────────────────────────────────────────────────────────────────
line="$(QONTINUI_RUNNER_ROOT=/elsewhere CARGO_TARGET_DIR=/elsewhere run "$good")"
check "all roster tests passing is green" '"predicted_green" null [] false false 2' \
  "$(field verdict reason failing_tests build_failed lock_drift roster_tests_run <<<"$line")"
check "exactly one line is printed" 1 "$(wc -l <<<"$line" | tr -d ' ')"
check "a roster test the tree lacks is reported" '["demo-guard::a::deleted_since"] "candidate"' \
  "$(field roster_unresolved roster_from <<<"$line")"
check "only roster tests run, a moved one by its name" "a::census_holds new::moved_since" "$(paste -sd' ' "$work/ran.args")"
check "the sibling sits beside the worktree at its pin" "$sib_sha" "$(git -C "$work/box/sib" rev-parse HEAD)"
check "the guard is told to build this clone, whatever the caller exports" "$(cd "$wt" && pwd -P) unset" "$(cat "$work/guard.env")"
check "only packages and bins the tree has are built" \
  "build --tests -p qontinui-runner --bin qontinui-pr --message-format=json-render-diagnostics" "$(cat "$work/guard.args")"

check "a failing roster test is red and named" '"predicted_red" "roster_test_failed" ["demo-guard::a::census_holds"] 2' \
  "$(FAKE_RUN=red run "$good" | field verdict reason failing_tests roster_tests_run)"
check "a compile error is red" '"predicted_red" "build_failed" true' \
  "$(FAKE_BUILD=code run "$good" | field verdict reason build_failed)"
check "a compile error in a pinned sibling is red" '"predicted_red" "build_failed"' \
  "$(FAKE_BUILD=sibcode run "$good" | field verdict reason)"
check "two tests of one name are never guessed between" '"predicted_green" ["demo-guard::old::moved_since","demo-guard::a::deleted_since"]' \
  "$(FAKE_TWIN=1 run "$good" | field verdict roster_unresolved)"
touch "$wt/leftover"; run "$good" >/dev/null
check "leftovers of the last sha are cleaned" gone "$([ -e "$wt/leftover" ] || echo gone)"
check "lock drift alone is red, the roster still runs" '"predicted_red" "lock_drift" true 2' \
  "$(FAKE_LOCK=drift run "$good" | field verdict reason lock_drift roster_tests_run)"
check "lock drift never hides a build failure" '"predicted_red" "build_failed" true true' \
  "$(FAKE_LOCK=drift FAKE_BUILD=code run "$good" | field verdict reason lock_drift build_failed)"

# ── box faults are never a prediction ───────────────────────────────────────
# Never pipe into this: a subshell would lose the failure count.
unknown() { # unknown <name> <reason> <line>
  check "$1" "\"unknown\" \"$2\" false" "$(field verdict reason build_failed <<<"$3")"
}
unknown "a linker failure with no code error" guard_exit_101 "$(FAKE_BUILD=linker run "$good")"
unknown "a failed build script" guard_exit_101 "$(FAKE_BUILD=script run "$good")"
unknown "a linker that would not start" guard_exit_101 "$(FAKE_BUILD=noexec run "$good")"
unknown "corrupt crate metadata" guard_exit_101 "$(FAKE_BUILD=corrupt run "$good")"
unknown "a toolchain with no std, and the errors that follow" guard_exit_101 "$(FAKE_BUILD=nostd run "$good")"
unknown "a proc macro that will not load" guard_exit_101 "$(FAKE_BUILD=macro run "$good")"
unknown "a compile error in generated code of a dependency" guard_exit_101 "$(FAKE_BUILD=generated run "$good")"
unknown "a compile error in a registry crate" guard_exit_101 "$(FAKE_BUILD=registry run "$good")"
unknown "a compiler out of memory" out_of_memory "$(FAKE_BUILD=oom run "$good")"
unknown "cargo-guard postponing" guard_exit_75 "$(FAKE_BUILD=busy run "$good")"
unknown "a build past its timeout" build_timeout "$(FAKE_BUILD=slow run "$good" --timeout 2)"
unknown "a crashed test binary" roster_run_crashed:demo-guard "$(FAKE_RUN=crash run "$good")"
unknown "a test binary that cannot start" roster_run_crashed:demo-guard "$(FAKE_RUN=noload run "$good")"
if command -v flock >/dev/null; then
  exec 8>"$wt/.git/dry-candidate-check.lock"; flock 8
  unknown "a second check on the same clone" worktree_busy "$(run "$good")"
  exec 8>&-
  FAKE_DAEMON=1 run "$good" >/dev/null
  check "a daemon the build leaves behind does not keep the lock" '"predicted_green"' "$(run "$good" | field verdict)"
fi
unknown "a sha the remote lacks" candidate_fetch_failed "$(run "$(printf 'a%.0s' {1..40})")"
unknown "a sibling pin the remote lacks" sibling_failed:acme/sib "$(run "$badpin")"
printf '[[test]]\ntarget = "gone"\ntest = "x"\n' >"$work/none.toml"
unknown "a roster that matches nothing" no_roster_test_ran "$(run "$good" --roster "$work/none.toml")"
cp "$work/guard.sh" "$work/box/guard.sh"
check "a relative --guard still resolves after the cd" '"predicted_green"' \
  "$(cd "$work/box" && bash "$script" --worktree runner --repo acme/runner --ref x --sha "$good" --guard guard.sh 2>/dev/null | field verdict)"
git -C "$r" commit -q --allow-empty -m "main moves on"
git -C "$r" push -q "$work/remotes/acme/runner.git" main
run "$good" >/dev/null
check "origin/main is refreshed for every sha" "$(git -C "$r" rev-parse HEAD)" "$(git -C "$wt" rev-parse origin/main)"
status=0; run "$good" --repo acme/other >/dev/null || status=$?
check "a worktree of another repo is refused" 2 "$status"

echo "$cases cases, $failures failed"
[ "$failures" -eq 0 ]
