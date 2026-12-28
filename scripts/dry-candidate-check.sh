#!/usr/bin/env bash
# dry-candidate-check.sh — build one merge-candidate tip and run only the
# tree-invariant roster, then print ONE JSON line saying whether candidate CI
# should be expected to go red. Shadow instrument: it never pushes, comments,
# labels, or dispatches anything, and no merge decision reads it.
#
# Plan 2026-12-06-runner-merge-candidates-are-admitted-with-no-dry-check-of-
# their-rebased-tip-so-its-catch-rate-is-unmeasured (lever R14), Phase 1.
#
# Usage:
#   dry-candidate-check.sh --init --worktree <new dir> [--url <clone url>]
#   dry-candidate-check.sh --worktree <dir> --repo <owner/name> --ref <ref> --sha <40-hex>
#       [--roster <file>] [--target-dir <dir>] [--guard <cargo-guard.sh>] [--timeout <secs>]
#
# --init clones the repo into <new dir>, a directory that must not exist yet.
# That ONE clone is reused for every sha. The siblings a candidate pins are
# created beside it, at `<dir>/../<name>`, the depth `src-tauri/Cargo.toml` and
# candidate CI use. Each check force-checks-out over all of them, so the script
# only ever touches checkouts it made itself (each holds a marker file).
# It is a clone and not a linked worktree because cargo-guard keys its build
# lock on the primary checkout: from a worktree, every dry build would block
# every other agent's runner build. Keep it outside any directory whose
# `.cargo/config.toml` has a `paths` override (an allocated bundle does): cargo
# would build that crate instead of the candidate's pinned sibling.
#
# Verdicts (exit 0 for all three; the line is the answer):
#   predicted_red    the code does not compile, Cargo.lock is out of date, or a roster
#                    test failed. `failing_tests`, `build_failed` and
#                    `lock_drift` say which, each measured independently.
#   predicted_green  everything built and every roster test found passed.
#   unknown          no verdict: fetch or sibling failure, timeout, a
#                    cargo-guard refusal, a build failure with no compile error
#                    in the candidate's own source, a crashed test binary,
#                    another check running, or no roster test found. `reason`
#                    names it. Never fold it into either share.
# Exit 2 is a usage error or a checkout --init did not make; no line is printed.
#
# The roster is the candidate tree's own .qontinui/tree-invariant-tests.toml,
# or the one beside this script when that tree predates the file.
set -uo pipefail

self_repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ROSTER_REL=.qontinui/tree-invariant-tests.toml
MARKER=dry-candidate-check.claimed

init=0 worktree="" repo="" ref="" sha="" roster="" target_dir="" guard="" timeout_s=5400 url=""
usage() { echo "dry-candidate-check: $*" >&2; exit 2; }
while [ $# -gt 0 ]; do
  case "$1" in
    --init) init=1; shift ;;
    --worktree|--repo|--ref|--sha|--roster|--target-dir|--guard|--timeout|--url)
      [ $# -ge 2 ] || usage "$1 needs a value"
      case "$1" in
        --worktree) worktree=$2 ;; --repo) repo=$2 ;; --ref) ref=$2 ;; --sha) sha=$2 ;;
        --roster) roster=$2 ;; --target-dir) target_dir=$2 ;; --guard) guard=$2 ;;
        --timeout) timeout_s=$2 ;; --url) url=$2 ;;
      esac
      shift 2 ;;
    -h|--help) sed -n '2,/^set -uo/p' "${BASH_SOURCE[0]}" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) usage "unknown argument: $1" ;;
  esac
done

# Nothing of the caller's may point git or cargo at another tree.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR CARGO_TARGET_DIR CARGO_BUILD_TARGET
export GIT_TERMINAL_PROMPT=0

# abs <path>: absolute, whether or not it exists. The build runs elsewhere.
abs() { case "$1" in ""|/*|[A-Za-z]:*) printf '%s' "$1" ;; *) printf '%s/%s' "$PWD" "$1" ;; esac; }
[ -n "$worktree" ] || usage "--worktree is required"
worktree="$(abs "${worktree%/}")" roster="$(abs "$roster")" target_dir="$(abs "$target_dir")" guard="$(abs "$guard")"

d="$(dirname "$worktree")"
while [ ! -d "$d" ]; do d="$(dirname "$d")"; done
d="$(cd "$d" && pwd -P)" || usage "cannot read $d"
while :; do
  for f in "$d/.cargo/config.toml" "$d/.cargo/config"; do
    ! grep -qE '^[[:space:]]*paths[[:space:]]*=' "$f" 2>/dev/null ||
      usage "$f has a cargo \`paths\` override, which would replace the candidate's pinned siblings; use a directory outside it"
  done
  [ "$d" != "$(dirname "$d")" ] || break
  d="$(dirname "$d")"
done

if [ "$init" = 1 ]; then
  [ ! -e "$worktree" ] || usage "$worktree exists; --init makes its own clone and never claims a checkout"
  url="${url:-$(git -C "$self_repo" remote get-url origin)}" || usage "no origin to clone; pass --url"
  git clone --quiet --no-checkout --dissociate \
    --reference-if-able "$(git -C "$self_repo" rev-parse --path-format=absolute --git-common-dir)" \
    "$url" "$worktree" >&2 || usage "cannot clone $url"
  : >"$worktree/.git/$MARKER" || usage "cannot write the marker"
  echo "cloned $url to $worktree for dry candidate checks" >&2
  exit 0
fi

[ -f "$worktree/.git/$MARKER" ] || usage "$worktree is not a checkout --init made (each check force-checks-out over it)"
worktree="$(cd "$worktree" && pwd -P)"
git_dir="$worktree/.git" parent="$(dirname "$worktree")"
case "$sha" in *[!0-9a-f]*|"") usage "--sha must be 40 lowercase hex" ;; esac
[ ${#sha} -eq 40 ] || usage "--sha must be 40 lowercase hex"
[ -n "$repo" ] && [ -n "$ref" ] || usage "--repo and --ref are required"
case "$timeout_s" in *[!0-9]*|"") usage "--timeout must be whole seconds" ;; esac
[ -z "$roster" ] || [ -f "$roster" ] || usage "no such roster: $roster"
guard="${guard:-$self_repo/../qontinui-claude-config/scripts/cargo-guard.sh}"
[ -f "$guard" ] || usage "cargo-guard.sh not found at $guard; pass --guard"
target_dir="${target_dir:-$parent/target-dry}"
mkdir -p "$target_dir" || usage "cannot create $target_dir"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
start=$(date +%s)
build_failed=false lock_drift=null roster_sha="" roster_from=""
: >"$work/failing"; : >"$work/ran"; : >"$work/unresolved"

emit() { # emit <verdict> <reason>
  V=$1 R=$2 REPO=$repo REF=$ref SHA=$sha BUILD_FAILED=$build_failed LOCK_DRIFT=$lock_drift \
  ROSTER=$roster_sha ROSTER_FROM=$roster_from WALL=$(($(date +%s) - start)) \
  LOAD="$([ "$(uname -s)" = Linux ] && cut -d' ' -f1 /proc/loadavg)" \
  node -e '
    const fs = require("fs"), e = process.env, [dir] = process.argv.slice(1);
    const lines = (f) => fs.readFileSync(`${dir}/${f}`, "utf8").split("\n").filter(Boolean);
    console.log(JSON.stringify({
      schema: "dry-candidate/v1", verdict: e.V, reason: e.R || null,
      repo: e.REPO, ref: e.REF, sha: e.SHA,
      failing_tests: lines("failing"), build_failed: e.BUILD_FAILED === "true",
      lock_drift: JSON.parse(e.LOCK_DRIFT), roster_tests_run: lines("ran").length,
      roster_unresolved: lines("unresolved"), roster_version: e.ROSTER || null,
      roster_from: e.ROSTER_FROM || null, wall_secs: Number(e.WALL),
      host: require("os").hostname(), load1: e.LOAD ? Number(e.LOAD) : null,
      finished_at: new Date().toISOString(),
    }));' "$work"
  exit 0
}

# One check at a time per clone. Everything that may leave a process behind (an
# sccache server, a detached git gc) closes descriptor 9, or it would keep the lock.
if command -v flock >/dev/null; then
  exec 9>"$git_dir/dry-candidate-check.lock"
  flock -n 9 || emit unknown worktree_busy
else
  echo "dry-candidate-check: no flock here; do not run two checks on one clone" >&2
  exec 9>/dev/null
fi

# checkout_at <dir> <url> <sha> — detached, fetching only when absent.
checkout_at() {
  local dir=$1 url=$2 want=$3
  git -C "$dir" cat-file -e "$want^{commit}" 2>/dev/null ||
    timeout -k 10 900 git -C "$dir" fetch --quiet --no-tags "$url" "$want" >&2 9>&- || return 1
  git -C "$dir" checkout --quiet --force --detach "$want" >&2 || return 1
  git -C "$dir" clean -fdq >&2 || return 1 # untracked leftovers of the last sha
  [ "$(git -C "$dir" rev-parse HEAD)" = "$want" ]
}

# ── the candidate tree and its siblings ─────────────────────────────────────
origin="$(git -C "$worktree" remote get-url origin)"
case "${origin%.git}" in *[/:]"$repo") ;; *) usage "$worktree has origin $origin, not $repo" ;; esac
checkout_at "$worktree" "$origin" "$sha" || emit unknown candidate_fetch_failed
# workspace_assumption_roster_is_fresh compares against merge-base(HEAD,
# origin/main): for a tip that has not landed, the main it was cut from.
timeout -k 10 900 git -C "$worktree" fetch --quiet --no-tags origin +refs/heads/main:refs/remotes/origin/main >&2 9>&- ||
  emit unknown main_fetch_failed

# The directories whose source a compile error may blame on the candidate, in
# the spelling rustc prints.
own() { printf '%s/\n' "$(cygpath -m "$1" 2>/dev/null || printf '%s' "$1")" >>"$work/own"; }
own "$worktree"
pins="$worktree/.github/sibling-pins.conf"
[ -f "$pins" ] || emit unknown sibling_pins_missing
while read -r sib_repo sib_sha _; do
  case "$sib_repo" in ""|\#*) continue ;; esac
  sib="$parent/${sib_repo##*/}"
  sib_url="${origin%"$repo"*}$sib_repo.git"
  if [ ! -e "$sib" ]; then
    git init --quiet "$sib" >&2 && : >"$sib/.git/$MARKER" && git -C "$sib" remote add origin "$sib_url" ||
      emit unknown "sibling_failed:$sib_repo"
  fi
  [ -f "$sib/.git/$MARKER" ] || emit unknown "sibling_not_ours:$sib_repo"
  checkout_at "$sib" "$sib_url" "$sib_sha" || emit unknown "sibling_failed:$sib_repo"
  own "$sib"
done < <(tr -d '\r' <"$pins")

if [ -n "$roster" ]; then roster_from=argument
elif [ -f "$worktree/$ROSTER_REL" ]; then roster=$worktree/$ROSTER_REL roster_from=candidate
else roster=$self_repo/$ROSTER_REL roster_from=script; fi
roster_sha="$(git hash-object "$roster")" || emit unknown roster_unreadable

# ── lock drift, then the build candidate CI's `Build Rust tests` step does ──
# `cargo metadata --locked` resolves without compiling; it is that job's own
# first cargo call. The build below runs either way, so the two stay separable.
cd "$worktree/src-tauri" || emit unknown no_src_tauri
if timeout -k 10 900 cargo metadata --locked --format-version 1 >"$work/metadata.json" 2>"$work/metadata.err" 9>&-; then
  lock_drift=false
elif grep -qE 'lock file .* needs to be updated|cannot update the lock file' "$work/metadata.err"; then
  lock_drift=true
  timeout -k 10 900 cargo metadata --format-version 1 >"$work/metadata.json" 2>"$work/metadata.err" 9>&- || {
    cat "$work/metadata.err" >&2; emit unknown cargo_metadata_failed; }
else
  cat "$work/metadata.err" >&2
  emit unknown cargo_metadata_failed
fi

# CI's package and bin list, less whatever this (possibly older) tree lacks.
mapfile -t build_args < <(node -e '
  const m = JSON.parse(require("fs").readFileSync(process.argv[1], "utf8"));
  const members = new Set(m.workspace_members);
  const pkgs = m.packages.filter((p) => members.has(p.id));
  const bins = new Set(pkgs.flatMap((p) => p.targets.filter((t) => t.kind.includes("bin")).map((t) => t.name)));
  // CI builds the holder on its Linux leg only.
  const linux = process.platform === "linux" ? ["qontinui-pty-holder"] : [];
  for (const p of ["qontinui-runner", "session-lifecycle", "session-lifecycle-cli", "runner-repo-tests", "qontinui-spec-check", ...linux])
    if (pkgs.some((x) => x.name === p)) console.log(`-p\n${p}`);
  for (const b of ["mock_claude_cli", "qontinui-pr", "qontinui_specs", ...linux]) if (bins.has(b)) console.log(`--bin\n${b}`);
' "$work/metadata.json" | tr -d '\r')
[ "${#build_args[@]}" -gt 0 ] || emit unknown no_packages

QONTINUI_RUNNER_ROOT="$worktree" QONTINUI_DISABLE_KEYCHAIN=1 CARGO_TERM_COLOR=never CARGO_GUARD_TARGET="$target_dir" \
  timeout -k 30 "$timeout_s" bash "$guard" build --tests "${build_args[@]}" \
  --message-format=json-render-diagnostics >"$work/build.json" 2>"$work/build.err" 9>&-
rc=$?
if [ "$rc" -ne 0 ]; then
  tail -60 "$work/build.err" >&2
  [ "$rc" -ne 124 ] && [ "$rc" -ne 137 ] || emit unknown build_timeout
  if [ -n "$(bash "$self_repo/scripts/ci/oom-signature.sh" --step dry-build --build-phase --log "$work/build.err" 2>/dev/null)" ]; then
    emit unknown out_of_memory
  fi
  grep -qE 'No space left on device|os error (28|112)\)' "$work/build.err" && emit unknown disk_full
  # Red needs positive evidence: cargo's own 101 AND a compile error located in
  # the candidate's source or a pinned sibling's. Everything else (a failed
  # build script, a linker or rustc that would not start, an OS error, any other
  # exit code) may be the box, so it is not a prediction. A crate or proc macro
  # that will not load anywhere in the log vetoes red, because rustc then
  # reports errors in good source that only follow from it.
  if [ "$rc" -eq 101 ] && tr '\134' / <"$work/build.err" | awk '
    NR == FNR { own[tolower($0)] = 1; next }
    /^error\[E0(46[0-4]|514|786)\]/ || /^error: extern location for / ||
      /^error: .*\.(so|dylib|dll|rlib|rmeta)/ { box = 1 }
    /^error: (failed to run custom build|could not (compile|exec))/ { live = 0; next }
    /^error(\[E[0-9]+\])?: / {
      live = !/internal compiler error/ && (!/\(os error [0-9]+\)/ || /\(os error 2\)/)
      next
    }
    /^(warning|note)/ { live = 0 }
    live && /^ *--> / {
      sub(/^ *--> /, ""); sub(/^\/\/\?\//, "")
      # rustc names a workspace file relative to the root, any other in full.
      if ($0 !~ /^(\/|[A-Za-z]:|\.\.\/)/) found = 1
      for (dir in own) if (index(tolower($0), dir) == 1) found = 1
    }
    END { exit !(found && !box) }' "$work/own" -; then
    build_failed=true
    emit predicted_red build_failed
  fi
  emit unknown "guard_exit_$rc"
fi

# ── the roster ──────────────────────────────────────────────────────────────
node "$self_repo/scripts/ci/cargo-test-executables.mjs" <"$work/build.json" |
  tr -d '\r' | sed -n 's/^ *Executable `\(.*\)`$/\1/p' >"$work/exes"
# `target<TAB>test` per roster entry. Every value is a plain double-quoted
# string, which tree_invariant_roster_resolves pins.
awk -F'"' '/^\[\[test\]\]/ { t="" } /^target = "/ { t=$2 } /^test = "/ { print t "\t" $2 }' \
  "$roster" | tr -d '\r' >"$work/roster"

# The run step's environment, with nothing of the operator's reachable.
mkdir -p "$work/cfg" "$work/secure" "$work/xdg"
for v in "${!QONTINUI_@}" "${!COORD_@}"; do unset "$v"; done
export QONTINUI_DISABLE_KEYCHAIN=1 QONTINUI_CONFIG_DIR="$work/cfg" \
  QONTINUI_SECURE_STORAGE_DIR="$work/secure" XDG_CONFIG_HOME="$work/xdg" \
  COORD_HTTP_URL=http://poison.invalid QONTINUI_TEST_BIN_DIR="$target_dir/debug"
crashed=""
for target in $(cut -f1 "$work/roster" | sort -u); do
  # cargo names the file <target with - as _>-<hash>[.exe].
  exe="$(grep -E "[/\\\\]${target//-/_}-[0-9a-f]+(\.exe)?$" "$work/exes" | head -1)"
  if [ -z "$exe" ]; then
    awk -F'\t' -v t="$target" '$1 == t { print t "::" $2 }' "$work/roster" >>"$work/unresolved"
    continue
  fi
  if ! timeout -k 10 120 "$exe" --list >"$work/list" 2>"$work/list.err" 9>&-; then
    crashed=$target; tail -40 "$work/list.err" >&2
    continue
  fi
  # A test that moved module since is found by its function name, when only one
  # test has that name.
  awk -F'\t' -v t="$target" -v out="$work/unresolved" '
    NR == FNR { sub(/\r$/, ""); if (sub(/: test$/, "")) { have[$0] = 1; n = split($0, p, "::"); leaf[p[n]] = $0; many[p[n]]++ } next }
    $1 != t { next }
    $2 in have { print $2; next }
    { n = split($2, p, "::"); if (many[p[n]] == 1) print leaf[p[n]]; else print t "::" $2 >> out }
  ' "$work/list" "$work/roster" | sort -u >"$work/select"
  [ -s "$work/select" ] || continue
  mapfile -t tests <"$work/select"
  timeout -k 30 900 "$exe" --exact "${tests[@]}" >"$work/run" 2>&1 9>&-
  rc=$?
  tr -d '\r' <"$work/run" | sed -n 's/^test \(.*\) \.\.\. ok$/\1/p' | sed "s/^/$target::/" >>"$work/ran"
  tr -d '\r' <"$work/run" | sed -n 's/^    \([A-Za-z0-9_:]*\)$/\1/p' | sort -u |
    grep -Fxf "$work/select" | sed "s/^/$target::/" >"$work/red"
  cat "$work/red" >>"$work/ran"
  cat "$work/red" >>"$work/failing"
  if [ -s "$work/red" ]; then tail -80 "$work/run" >&2
  elif [ "$rc" -ne 0 ]; then crashed=$target; tail -40 "$work/run" >&2; fi
done

[ "$(git -C "$worktree" rev-parse HEAD)" = "$sha" ] || emit unknown tree_moved
[ ! -s "$work/failing" ] || emit predicted_red roster_test_failed
[ "$lock_drift" != true ] || emit predicted_red lock_drift
[ -z "$crashed" ] || emit unknown "roster_run_crashed:$crashed"
[ -s "$work/ran" ] || emit unknown no_roster_test_ran
emit predicted_green ""
