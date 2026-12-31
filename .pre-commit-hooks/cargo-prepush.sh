#!/usr/bin/env bash
# Pre-push guard: mirrors the default-target clippy/fmt gate of CI's ubuntu leg so a
# correctness failure is surfaced in 60-90s of local cycle time instead of
# 8-15 min of CI roundtrip per push. CI's parallel `clippy-windows` job ALSO
# lints test targets (`--all-targets`), so a deny-tier lint in shared
# #[cfg(test)] code passes this hook and fails that job (see the T1 note below).
# Tiered per plan 2026-07-05-lint-tiers-and-diff-scoped-gates: formatting
# auto-applies (never blocks), and clippy runs plain (no `-D warnings`) so only
# deny-tier (correctness/suspicious) lints from Cargo.toml [workspace.lints.clippy] block.
#
# The two halves are DECOUPLED, and the skip switch governs only the expensive
# one. `cargo fmt` takes seconds and can only help you; `cargo clippy` builds
# the whole workspace and is the thing people actually need to escape. Wiring
# both to a single switch meant anyone who skipped the slow build also silently
# lost the free formatting fix — and CI runs `cargo fmt -- --check` BEFORE
# `cargo test` inside the required `test (ubuntu-22.04)` / `test
# (windows-latest)` contexts, so the entire Rust suite never even executed.
# That stranded runner#812 and runner#806 on pure whitespace in 2026-07.
#
#   QONTINUI_PREPUSH_SKIP=1      skip clippy; cargo fmt STILL auto-applies
#   QONTINUI_PREPUSH_SKIP_ALL=1  skip both — the explicit total escape hatch
#   QONTINUI_PREPUSH_STRICT=1    turn the "cannot load this workspace" DECLINE
#                                below into a hard failure. Off by default; see
#                                the preflight's own comment for why declining
#                                is the right default there. It also turns the
#                                tree-lock and holder-deadline declines into one.
#   AGENT_BUILD_STALL_SECS / AGENT_BUILD_MAX_WALL_SECS
#                                the holder deadline on the guarded clippy
#                                (defaults here 600 / 2700; lib/shared-target.sh,
#                                "Bounding the build").
#   git push --no-verify        skips both, because git never invokes the hook
#                                at all. Nothing in this file can preserve fmt
#                                for you in that case; prefer
#                                QONTINUI_PREPUSH_SKIP=1.
#
# ⚠️ THE DIFF-SCOPE CHECK MUST SURVIVE A MISSING UPSTREAM. Do not "simplify"
# the `push_base_ref` cascade below back to `git rev-parse @{u}`. An allocated
# agent worktree reserves a fresh branch, so its branch has NO upstream until
# the first push completes — and every push from such a worktree is a first
# push. Keying the check on `@{u}` alone (as this hook did until
# 2026-08-26) makes the `if` false on every worktree, drops the hook into its
# conservative "run the gate" fallback, and charges a TS-only PR the full Rust
# gate for a diff containing no Rust. The intended edge case was the only path
# those pushes ever took. Plan:
# 2026-08-26-runner-prepush-gate-unrunnable-in-worktrees.
set -euo pipefail

if [[ "${QONTINUI_PREPUSH_SKIP_ALL:-}" == "1" ]]; then
  echo "[pre-push] QONTINUI_PREPUSH_SKIP_ALL=1 — skipping cargo fmt + clippy"
  exit 0
fi

# Backwards compatible: the long-standing name keeps working, but now scopes to
# the expensive half only. Other sessions and docs reference it, so it must not
# change meaning to "runs nothing" — it means "don't make me pay for clippy".
SKIP_CLIPPY=0
if [[ "${QONTINUI_PREPUSH_SKIP:-}" == "1" ]]; then
  SKIP_CLIPPY=1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(git rev-parse --show-toplevel)"

# Is stdin valid UTF-8, as judged by tool $1? Any name not listed fails. glibc
# `iconv` is laxer than the rest: it accepts code points above U+10FFFF.
utf8_valid() {
  case "$1" in
    iconv) iconv -f UTF-8 -t UTF-8 ;;
    python3 | python) "$1" -I -c 'import sys; sys.stdin.buffer.read().decode("utf-8")' ;;
    node) node -e 'new TextDecoder("utf-8", { fatal: true }).decode(require("fs").readFileSync(0))' ;;
    *) return 1 ;;
  esac >/dev/null 2>&1
}

# Set UTF8_CHECKER, once, to the first tool that can tell valid UTF-8 from
# invalid here, or to `none`. Each candidate has to answer both samples
# correctly, because being on PATH proves nothing: Git for Windows may ship no
# `iconv`, and the Windows Store `python3` can be a stub that does not run. Call it
# outside any pipe: a pipe stage is a subshell, and the answer would be lost.
UTF8_CHECKER=""
resolve_utf8_checker() {
  [[ -z "$UTF8_CHECKER" ]] || return 0
  local tool
  for tool in iconv python3 python node; do
    if printf 'caf\xc3\xa9' | utf8_valid "$tool" \
       && ! printf 'caf\xe9 x' | utf8_valid "$tool"; then
      UTF8_CHECKER="$tool"
      return 0
    fi
  done
  UTF8_CHECKER="none"
  echo "[pre-push] NOTE: no working iconv, python3, python or node to check UTF-8 with, so content edits to markdown and embedded files run the full gate"
}

# If nothing the crate compiles changed in the pushed range, skip the cargo gate.
#
# THE RANGE COMES FROM THE PUSH, NOT FROM `HEAD`. `push_ranges` (in
# `lib/push-range.sh`) reads git's pre-push protocol on stdin, falls back to
# pre-commit's `PRE_COMMIT_FROM_REF`/`PRE_COMMIT_TO_REF`, and only then to the
# historical `merge-base(<cascade ref>, HEAD)..HEAD`. See that file's second
# header section: scoping against HEAD measured the wrong tree whenever the
# branch in flight is not the checked-out one, and the failure direction is a
# FALSE SKIP — the gate reports a clean skip and an unlinted Rust change goes
# out. A push can carry several refs, so this is a LIST of ranges and the
# verdict is over their union.
#
# Conservative fallback in BOTH directions: if the range cannot be resolved, or
# either library is missing, RUN the gate. This hook fails OPEN where
# gen-events attribution fails CLOSED, which is exactly why `push_base_ref`
# takes no position on the fallback.
PUSH_RANGE_LIB="$SCRIPT_DIR/lib/push-range.sh"
CRATE_INPUTS_LIB="$SCRIPT_DIR/lib/crate-inputs.sh"
if [[ -f "$PUSH_RANGE_LIB" && -f "$CRATE_INPUTS_LIB" ]]; then
  # shellcheck source=lib/push-range.sh
  . "$PUSH_RANGE_LIB"
  # shellcheck source=lib/crate-inputs.sh
  . "$CRATE_INPUTS_LIB"

  ranges=()
  if ranges_out="$(push_ranges "$ROOT")"; then
    while IFS= read -r _line; do
      [[ -n "$_line" ]] && ranges+=("$_line")
    done <<< "$ranges_out"
  fi

  if [[ "${#ranges[@]}" -eq 0 ]]; then
    echo "[pre-push] no upstream, origin/HEAD or origin/main to scope the diff against — running the full gate"
  else
    # THE SCOPE IS NOT `src-tauri/`, and the gap is not only about embeds.
    # `cd src-tauri && cargo clippy` — this hook's own command, and CI's
    # (clippy-windows adds `--all-targets`) — also compiles the in-repo path dependencies (`crates/spec-check`,
    # `crates/runner-stats`, `crates/runner-win32`, `vendor/tao-0.37.2`), reads
    # what `build.rs` declares (`src/components/app/tab-types.ts`, whose
    # absence build.rs turns into a deliberate `panic!`), and takes its verdict
    # from the workspace build config (`clippy.toml`, `rust-toolchain.toml`,
    # the root `Cargo.toml`'s `[profile.*]`, `Cargo.lock`). A push touching only
    # those was skipped with "no src-tauri/ changes" — and `git log` holds one:
    # `2372b5de5 style(spec-check): apply cargo fmt to the crate`.
    #
    # `crate_input_paths` derives all of it from the SOURCE BEING PUSHED rather
    # than a hardcoded list — see that library's header for why a list goes
    # stale silently, and why it greps the manifests instead of asking
    # `cargo metadata`.
    #
    # An UNKNOWN from the deriver (return 1) is not an empty set: it means a
    # spelling it could not read, so the scope would be understated. Run the
    # gate.
    #
    # The EMBED subset is collected separately because it is the only one whose
    # members a content edit can be excused on — see the excuse predicate below.
    input_paths=()
    embed_paths=()
    inputs_ok=1
    for _range in "${ranges[@]}"; do
      _tip="${_range##* }"
      # ONE call: `crate_input_paths` leaves the embed subset in
      # CRATE_INPUT_EMBEDS, so the excuse predicate below does not pay a second
      # `git grep` over the same tip.
      # `&&`, never `;`: a command substitution's status is its LAST command's,
      # so `crate_input_paths …; printf …` returned printf's 0 and silently
      # discarded an UNKNOWN (rc 1) — the hook then skipped cargo on a range
      # it could not scope, the false skip this gate exists to prevent.
      if inputs_out="$(crate_input_paths "$ROOT" "$_tip" && printf '\034%s' "$CRATE_INPUT_EMBEDS")"; then
        embeds_out="${inputs_out#*$'\034'}"
        inputs_out="${inputs_out%%$'\034'*}"
        while IFS= read -r _line; do
          [[ -n "$_line" ]] && input_paths+=("$_line")
        done <<< "$inputs_out"
        while IFS= read -r _line; do
          [[ -n "$_line" ]] && embed_paths+=("$_line")
        done <<< "$embeds_out"
      else
        inputs_ok=0
      fi
    done

    if [[ "$inputs_ok" -ne 1 ]]; then
      echo "[pre-push] could not tell which files outside src-tauri/ the crate compiles — running the full gate"
    else
      # A MODIFIED markdown body cannot change either half's verdict: `cargo
      # fmt` formats Rust sources and `cargo clippy` lints Rust code, and no
      # build.rs step reads these files. They reach the binary only through
      # `include_str!` / `include_dir!` (the bundled fleet commands, skills and
      # agents), so the gate cannot judge a content edit — with ONE exception:
      # `include_str!` refuses a file that is not valid UTF-8, so an edit that
      # re-encodes a body (an editor saving UTF-16 or Windows-1252) breaks the
      # build. ADDING, DELETING, RENAMING, COPYING or retyping one also breaks
      # it: `include_str!` of a missing path is a compile error. So a `.md` is
      # excused only on status `M` AND only when its pushed blob is valid UTF-8
      # (with no working tool to check it, it counts as "not proven valid" and
      # runs the gate; see `resolve_utf8_checker`).
      # Every other path under src-tauri/ counts on any status, exactly as
      # before.
      #
      # An outside-tree path is excused on a content edit ONLY when its sole
      # route into the build is an embed. A modified `crates/…/*.rs`, a bumped
      # `Cargo.lock`, a retuned `clippy.toml` or a reshaped `tab-types.ts` all
      # change what compiles or what the verdict is read from, so they gate on
      # ANY status — which is why the excuse is keyed on the EMBED set rather
      # than on "outside src-tauri/". Conservative for an `include_bytes!`
      # target, which has no encoding requirement: a modified binary embed runs
      # the gate rather than being reasoned about.
      #
      # `-z --name-status` output is NUL-separated `<status> <path>` fields
      # (renames and copies carry `R<score> <old> <new>`). `-z` because without
      # it git quotes non-ASCII paths, and a quoted `"...md"` never matches.
      # A diff that FAILS runs the gate — the same
      # fail-open direction as the base-ref fallback above. (The `--name-only
      # | grep -q .` form this replaced skipped on a failed diff, because
      # pipefail made the pipeline non-zero and the `if !` read that as "no
      # changes".)
      gated_paths=()
      excused_paths=()
      diff_ok=1
      for _range in "${ranges[@]}"; do
        _base="${_range%% *}"
        _tip="${_range##* }"
        # A missing temp file, or a record cut off before its closing NUL, is
        # "could not tell" — and that runs the gate, never skips it.
        diff_file="$(mktemp 2>/dev/null)" || diff_file=""
        if [[ -n "$diff_file" ]] \
           && git -C "$ROOT" diff -z --name-status "$_base".."$_tip" \
                  -- src-tauri/ ${input_paths[@]+"${input_paths[@]}"} >"$diff_file" 2>/dev/null; then
          status=""
          while IFS= read -r -d '' status; do
            IFS= read -r -d '' path || { diff_ok=0; break; }
            if [[ "$status" == R* || "$status" == C* ]]; then
              IFS= read -r -d '' path || { diff_ok=0; break; }
            fi
            # The blob is read at the PUSHED TIP, never at HEAD: HEAD is not
            # necessarily in the pushed range at all, and `cat-file` on a path
            # HEAD does not carry fails — which would read as "not valid
            # UTF-8" and gate for the wrong reason.
            if [[ "$status" == "M" ]] \
               && { [[ "$path" == src-tauri/*.md ]] \
                    || crate_path_is_embed_only "$path" ${embed_paths[@]+"${embed_paths[@]}"}; } \
               && resolve_utf8_checker \
               && git -C "$ROOT" cat-file blob "$_tip:$path" 2>/dev/null \
                  | utf8_valid "$UTF8_CHECKER"; then
              excused_paths+=("$path")
            else
              gated_paths+=("$path")
            fi
          done <"$diff_file"
          # At EOF `read` leaves a partial field in `status`; a clean end leaves it empty.
          [[ -z "${status:-}" ]] || diff_ok=0
          rm -f "$diff_file"
          if [[ "$diff_ok" -eq 0 ]]; then
            echo "[pre-push] the diff of ${_base:0:12}..${_tip:0:12} was truncated — running the full gate"
          fi
        else
          [[ -z "$diff_file" ]] || rm -f "$diff_file"
          diff_ok=0
          echo "[pre-push] could not diff ${_base:0:12}..${_tip:0:12} — running the full gate"
        fi
        [[ "$diff_ok" -eq 1 ]] || break
      done

      if [[ "$diff_ok" -eq 1 && "${#gated_paths[@]}" -eq 0 ]]; then
        if [[ "${#excused_paths[@]}" -eq 0 ]]; then
          echo "[pre-push] no changes the crate compiles in the pushed range — skipping cargo gate"
        else
          echo "[pre-push] only content edits to src-tauri/ markdown and embedded files in the pushed range — skipping cargo gate"
          echo "[pre-push]   (fmt and clippy cannot judge an include_str! body; an added,"
          echo "[pre-push]   deleted or renamed .md would still run the gate):"
          printf '[pre-push]     %s\n' "${excused_paths[@]}"
        fi
        exit 0
      fi
    fi
  fi
else
  [[ -f "$PUSH_RANGE_LIB" ]] || echo "[pre-push] NOTE — missing $PUSH_RANGE_LIB, so the pushed range cannot be"
  [[ -f "$CRATE_INPUTS_LIB" ]] || echo "[pre-push] NOTE — missing $CRATE_INPUTS_LIB, so the crate's input scope cannot be"
  echo "          scoped. Running the full gate rather than skipping it."
fi

# ── Preflight: can cargo load this workspace at all? ─────────────────────────
#
# `src-tauri/Cargo.toml` path-deps three crates in a FILESYSTEM SIBLING repo
# (`../../qontinui-schemas/{rust,code-graph,rust-vision-core}`). Path deps are
# literal manifest paths, so from an allocated worktree at
# `<root>/qontinui-worktrees/<uuid>/qontinui-runner` they resolve INSIDE the
# bundle — where, on virtually every worktree on this fleet, no
# `qontinui-schemas` checkout exists.
#
# Without this preflight the failure lands in `cargo fmt` below (the script's
# first bare cargo call) and `set -euo pipefail` kills the push on a raw cargo
# dump: no `[pre-push]` framing, no cause, no remedy, and no mention of the
# skip variables — the exact class of misleading failure the clippy classifier
# further down was built to prevent. It is a MANIFEST-LOAD failure, so nothing
# in the developer's own diff explains it.
#
# Probe with `cargo metadata`, not a hardcoded sibling-path list: a hardcoded
# list covers today's three deps and silently stops covering a fourth added
# later. Asking cargo the question cargo will actually answer cannot drift from
# the manifest.
#
# Probed at $ROOT because the REPO root is the `[workspace]` root (`src-tauri`
# is a member), which is also how the failure presents ("failed to load
# manifest for workspace member .../src-tauri").
#
# ⚠️ `--no-deps` is load-bearing and must not be dropped here. It skips
# dependency resolution entirely, which is why the probe costs ~19ms warm and
# leaves `Cargo.lock` BYTE-IDENTICAL. That matters because this preflight sits
# ABOVE the Cargo.lock snapshot/restore trap below — a probe that rewrote the
# lock would break the hook's non-mutating invariant from outside the trap that
# protects it. If `--no-deps` is ever dropped, MOVE the probe below that trap.
STRICT="${QONTINUI_PREPUSH_STRICT:-0}"

# Typed decline for "the local environment cannot run this gate". Modelled on
# `cannot_evaluate()` in gen-events-drift.sh: always states the reason, the
# remedy, and the residual coverage. Never a bare `exit 0`.
#
# ⚠️ THE COVERAGE SENTENCE IS THE OPPOSITE OF ITS SIBLING'S, AND THAT IS
# DELIBERATE. gen-events-drift.sh truthfully tells you CI does NOT cover its TS
# domain. Here the reverse is true and verified: ci.yml runs
# `cargo fmt -- --check` and `cargo clippy` inside the REQUIRED
# `test (ubuntu-22.04)` context, plus a parallel `clippy-windows` job (check
# context `Clippy (windows)`, run with `--all-targets`). Copying
# the sibling's wording would tell developers they are unprotected when they
# are not.
cannot_evaluate() {
  local reason="$1"
  echo
  echo "[pre-push] CANNOT RUN THE CARGO GATE — $reason" >&2
  echo "[pre-push]   This is a MANIFEST-LOAD failure, not a lint failure. Nothing in" >&2
  echo "[pre-push]   your diff caused it: src-tauri/Cargo.toml path-deps three crates" >&2
  echo "[pre-push]   in a sibling qontinui-schemas checkout, and cargo resolves those" >&2
  echo "[pre-push]   paths relative to the manifest — so from a worktree bundle they" >&2
  echo "[pre-push]   point inside the bundle." >&2
  echo "[pre-push]   To enable the local gate: materialize a sibling qontinui-schemas" >&2
  echo "[pre-push]   checkout in this same worktree bundle, allocated with the SAME" >&2
  echo "[pre-push]   work_unit_id (see coordination-tiers.md, 'The sibling" >&2
  echo "[pre-push]   build-dependency checkout'). No environment variable can redirect" >&2
  echo "[pre-push]   a cargo path dependency; materializing the checkout is the only" >&2
  echo "[pre-push]   remedy." >&2
  echo "[pre-push]   Coverage while this is unresolved: CI STILL GATES BOTH HALVES." >&2
  echo "[pre-push]   ci.yml runs 'cargo fmt -- --check' and 'cargo clippy' inside the" >&2
  echo "[pre-push]   required 'test (ubuntu-22.04)' context, plus a parallel" >&2
  echo "[pre-push]   'Clippy (windows)' check (which also lints test targets)." >&2
  echo "[pre-push]   Declining here costs LATENCY, NOT COVERAGE:" >&2
  echo "[pre-push]   you lose the 60-90s local signal, not the gate itself." >&2
  if [[ "$STRICT" == "1" ]]; then
    echo "[pre-push]   QONTINUI_PREPUSH_STRICT=1 — treating this as a failure." >&2
    exit 1
  fi
  echo "[pre-push]   Not blocking the push — a missing sibling checkout is a property" >&2
  echo "[pre-push]   of this environment, not evidence of a defect in the pushed code." >&2
  echo "[pre-push]   Set QONTINUI_PREPUSH_STRICT=1 to block instead." >&2
  echo
  exit 0
}

# ── What a failed cargo run says about its own cause ─────────────────────────
#
# Both classifiers below (`cargo metadata`, `cargo clippy`) read the captured
# log through these. Each matches only a line the TOOL wrote, by its position
# and its case. rustc and cargo quote source lines in every diagnostic, so a
# word search over the whole log reads the pushed code's own text: a comment
# containing "killed" can turn a denied lint into "the build ran out of
# memory. Nothing is wrong with your code." A quoted line starts with its line
# number, or with a `|` gutter, and no pattern here matches after either. The
# TEXT of a message is different: a `compile_error!` or `must_use` reason that
# spells out one of these lines does match, and only adds a second cause.
#
# $1 is a log that `plain_log` has been through. A form that is missing here is
# meant to reach the "identifies no specific cause" arm; add it with a case in
# push-range-test.sh.
log_has() { LC_ALL=C grep -aqE "$1" "$2"; }

# Rewrite $1 without colour codes and trailing CRs, so neither can hide a line
# start or a line end.
plain_log() {
  local esc=$'\033' cr=$'\r' text
  text="$(LC_ALL=C sed -e "s/${esc}\[[0-9;]*[A-Za-z]//g" -e "s/${cr}\$//" "$1" 2>/dev/null)" || return 0
  printf '%s\n' "$text" > "$1"
}

log_says_oom() {
  log_has '^[[:space:]]*memory allocation of [0-9]+ bytes failed' "$1" \
    || log_has "^([[:space:]]*(= note: )?|error: couldn't create a temp dir: )Cannot allocate memory \(os error 12\)( at path |\$)" "$1" \
    || log_has "^(error:|[[:space:]])[[:space:]]*process didn't exit successfully: .*\((signal: 9, SIGKILL[^()]*|exit code: 0xc0000409[^()]*)\)\$" "$1" \
    || log_has '^[[:space:]]*(= note: )?(rustc-)?LLVM ERROR: out of memory' "$1" \
    || log_has '^error: linking with .* failed: signal: 9 \(SIGKILL\)' "$1" \
    || log_has '^[[:space:]]*(= note: )?LINK : fatal error LNK1102: out of memory' "$1" \
    || log_has '^[[:space:]]*(= note: )?(warning: [^ |]+: )?[^ |]+: out of memory allocating [0-9]+ bytes' "$1" \
    || log_has '^[[:space:]]*(= note: )?(warning: [^ |]+: )?[^ |]+: error: unable to execute command: Killed' "$1" \
    || log_has '^[[:space:]]*(= note: )?collect2: fatal error: .*terminated with signal 9 \[Killed\]' "$1" \
    || log_has '^[[:space:]]*error occurred in cc-rs: .*signal: 9 \(SIGKILL\)' "$1" \
    || log_has '^[[:space:]]*g?make(\[[0-9]+\])?: \*\*\* \[.*\] Killed' "$1" \
    || log_has '^[[:space:]]*[^ |]+: line [0-9]+:[[:space:]]+[0-9]+ Killed' "$1" \
    || log_has '^[[:space:]]*(warning: [^ |]+: )?[^ |]+: fatal error: Killed signal terminated program ' "$1"
}

log_says_corrupt_cache() {
  log_has '^error\[E0786\]' "$1" || log_has '^[[:space:]]*= note: .*failed to mmap' "$1"
}

# The shell's own line counts only in a log with no error about the code: a
# build script may try a tool, not find it, and carry on.
log_says_tool_missing() {
  log_has '^error: (no such command|linker .* not found)' "$1" \
    || log_has '^(error:|[[:space:]])[[:space:]]*could not execute process ' "$1" \
    || log_has "^error: 'cargo[^']*' is not installed" "$1" \
    || { log_has '^[[:space:]]*[^ |]+: (line [0-9]+: )?[^ |]+: command not found$' "$1" && ! log_has_code_errors "$1"; }
}

# cargo prints "due to N previous error(s)" when rustc REPORTED errors, and a
# `Caused by:` block instead when rustc was killed.
log_has_diagnostics() {
  log_has '^error: could not compile .* due to [0-9]+ previous error' "$1"
}

# An error about the code itself, known by what it carries: an error CODE, a
# place in the source (`--> file:line`) under its first line, a manifest that
# does not parse, or a build script's own panic. Any other `error:` line may
# still be about the code (a build script that prints why and exits), but most
# are cargo or rustc saying that something failed (a tool, a write, a link), and
# there are too many of those to list; so "no" here never means the code is
# fine. Two of rustc's have a code or a place and are still about the target
# directory: a corrupt .rmeta (E0786) and a dependency artifact that is gone.
# A build script may run cargo itself, so its indented lines count the same way;
# one that probes the compiler prints errors that are not the code's, which is
# why the messages say "other errors" and not "your errors".
# One process on purpose: a `grep | grep -q` pair answers "no" under pipefail
# once the log is long enough for the second grep to leave before the first has
# finished writing.
log_has_code_errors() {
  LC_ALL=C awk '
    /^[ \t]*error\[E0786\]/ || /^error: extern location for / { open = 0; next }
    /^[ \t]*error\[/                              { found = 1; exit }
    /^[ \t]*(error: )?failed to parse manifest at / { found = 1; exit }
    /^[ \t]*error: /                              { open = 1; next }
    /^[ \t]*(error|warning)/                      { open = 0; next }
    open && /^[ \t]*--> /                         { found = 1; exit }
    /^[ \t]+thread .* panicked at / && !/^[ \t]+thread .rustc/ { found = 1; exit }
    END { exit !found }
  ' "$1"
}

# cargo's own pair for a manifest that is not there: "failed to read
# `…Cargo.toml`", then a cause that ends in ENOENT (2) or, on Windows, a
# missing directory (3). A manifest that is present and WRONG is the pushed
# code's defect and must not match: that arm lets the push through. A sibling
# checkout that is present but incomplete does not match either: cargo's words
# for it are the same as for a broken manifest in the pushed code.
log_says_manifest_missing() {
  LC_ALL=C awk '
    /^[ \t]*failed to read `.*Cargo\.toml`$/ { state = 1; next }
    state == 1 && /^[ \t]*$/                { next }
    state == 1 && /^Caused by:$/            { state = 2; next }
    state == 1                              { state = 0 }
    state == 2 && /\(os error [23]\)$/      { found = 1; exit }
    state == 2 && /^[ \t]*$/                { state = 0 }
    END { exit !found }
  ' "$1"
}

METADATA_LOG="$(mktemp)"
cleanup_metadata_log() { rm -f "$METADATA_LOG"; }
trap cleanup_metadata_log EXIT

# `|| metadata_rc=$?` rather than `if ! cargo …; then rc=$?`: inside the body of
# an `if !`, `$?` is the status of the NEGATION (always 0), not cargo's.
metadata_rc=0
(cd "$ROOT" && cargo metadata --no-deps --format-version 1) >/dev/null 2>"$METADATA_LOG" || metadata_rc=$?

if [[ "$metadata_rc" -ne 0 ]]; then
  # Show what cargo actually said, then classify against the captured log —
  # the same grep-the-log-then-branch shape the clippy classifier below uses.
  # One hook, one reporting idiom.
  cat "$METADATA_LOG" >&2
  plain_log "$METADATA_LOG"
  if log_says_manifest_missing "$METADATA_LOG"; then
    cannot_evaluate "cargo cannot load this workspace: a path dependency's manifest is missing (exit $metadata_rc)"
  elif [[ "$metadata_rc" -eq 137 ]] || log_says_oom "$METADATA_LOG"; then
    echo "[pre-push] FAIL — the workspace probe ran out of memory. This is NOT a lint failure."
    if log_has_code_errors "$METADATA_LOG"; then
      echo "          The log ALSO holds other errors: read the error: lines above."
    else
      echo "          Your code was not fully checked."
    fi
    echo "          Free memory (close peer builds; check vmmemWSL) and retry, or"
    echo "          QONTINUI_PREPUSH_SKIP_ALL=1 git push to let CI gate."
    exit 1
  elif log_says_corrupt_cache "$METADATA_LOG"; then
    echo "[pre-push] FAIL — corrupt build cache. This is NOT a lint failure."
    echo "          A .rmeta is truncated, usually from a previously killed build."
    echo "          Delete the named artifact AND its debug/.fingerprint/<crate>-*"
    echo "          dir, then retry."
    exit 1
  elif [[ "$metadata_rc" -eq 127 ]] || log_says_tool_missing "$METADATA_LOG"; then
    echo "[pre-push] FAIL — cargo could not run at all (exit $metadata_rc). This is NOT a lint failure."
    # The usual cause on an agent box is that Rust is installed but missing from
    # a non-login shell's PATH. The helper names that case instead of telling the
    # pusher to install Rust.
    if [[ -f "$SCRIPT_DIR/lib/cargo-remedy.sh" ]]; then
      # shellcheck source=lib/cargo-remedy.sh
      . "$SCRIPT_DIR/lib/cargo-remedy.sh"
      cargo_unrunnable_remedy
    else
      echo "          Check the toolchain: install Rust via rustup."
    fi
    exit 1
  else
    # Honest terminal: non-zero, but nothing in the log identifies why. Say that
    # rather than guessing — a wrong specific cause is worse than an admitted
    # unknown, and this arm must NOT silently decline: an unclassified workspace
    # failure is not evidence that the environment is merely incomplete.
    echo "[pre-push] FAIL — 'cargo metadata' exited $metadata_rc, but the output identifies"
    echo "          no specific cause. Full output is above. Do NOT assume a lint:"
    echo "          re-run 'cargo metadata --no-deps' at the repo root before"
    echo "          changing any code."
    exit 1
  fi
fi
rm -f "$METADATA_LOG"
trap - EXIT

# ── Linked worktree: build into the SHARED target, not a cold private one ────
#
# The resolution itself lives in `lib/shared-target.sh`, because BOTH pre-push
# hooks build Rust and the other one (`gen-events-drift.sh`, via
# `src-tauri/scripts/generate_types.sh`) is a separate process that an export
# made here can never reach. See that file's header for the full rationale and
# for why the guard's target dir is BORROWED rather than run through.
#
# Missing library: keep today's behaviour and say so. Cold is slow, never wrong.
SHARED_TARGET_LIB="$SCRIPT_DIR/lib/shared-target.sh"
if [[ -f "$SHARED_TARGET_LIB" ]]; then
  # shellcheck source=lib/shared-target.sh
  . "$SHARED_TARGET_LIB"
  resolve_shared_target "$ROOT" "[pre-push]"
else
  echo "[pre-push] NOTE — missing $SHARED_TARGET_LIB, so the shared target cannot be"
  echo "          resolved. Building into this checkout's own target/."
fi

cd "$ROOT/src-tauri"

# A path dependency on a sibling repo (e.g. qontinui-schemas/rust) that sits
# ahead of the version pinned in the committed Cargo.lock makes every cargo
# invocation rewrite Cargo.lock. That churn is environment-local — it depends
# on which ref the sibling checkout is parked at (a feature branch cut before
# a sibling version bump, a sibling that's been pulled ahead, etc.) — and must
# NOT be committed. But pre-commit reports the hook as Failed whenever it
# leaves a tracked file modified, even when the gate itself passed. Snapshot
# Cargo.lock and restore it on exit so the gate is non-mutating regardless of
# local skew. A Cargo.lock change the developer actually intends rides in their
# own staged diff (which pre-commit hands us as the baseline), so this never
# reverts an intended update.
LOCK="$ROOT/Cargo.lock"
LOCK_BAK=""
if [[ -f "$LOCK" ]]; then
  LOCK_BAK="$(mktemp)"
  cp -p "$LOCK" "$LOCK_BAK"
fi
restore_lock() {
  if [[ -n "$LOCK_BAK" ]]; then
    cp -p "$LOCK_BAK" "$LOCK"
    rm -f "$LOCK_BAK"
  fi
}
trap restore_lock EXIT

# T2 (formatting) — auto-apply, never block, and never governed by the skip
# switches above. Run `cargo fmt` (writes) instead of `cargo fmt -- --check`
# (fails). Formatting is mechanical; there is no value in bouncing a push over
# whitespace, and CI is where `--check` does the enforcing.
echo "[pre-push] cargo fmt (auto-apply)"

# Fingerprint the src-tauri worktree against HEAD so we can tell whether fmt
# actually rewrote anything. A content hash rather than a filename list: a file
# that was already dirty before fmt and then got reformatted too would not show
# up as a change in the name set. Falls back to a constant when the fingerprint
# can't be taken, so a diagnostic can never be the thing that blocks a push.
# The trees fmt formats: the runner package (cwd) and the runner's relocated
# integration tests, `crates/runner-repo-tests` (plan
# 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests, Phase 4),
# which a bare `cargo fmt` from src-tauri does not reach.
FMT_PATHS=(src-tauri crates/runner-repo-tests)
fmt_fingerprint() {
  git -C "$ROOT" diff HEAD -- "${FMT_PATHS[@]}" | git hash-object --stdin || echo "unavailable"
}
fmt_before="$(fmt_fingerprint)"

# The files under src-tauri/ that ALREADY carry unstaged edits, recorded before
# fmt runs. Under pre-commit's own pre-push invocation this set is empty — the
# framework has stashed every unstaged edit and checked the tree out to the
# index — so `git add -u` used to stage exactly fmt's output and nothing else.
# Run WITHOUT that stash (the stash-free shim mechanism, or a hand run; see
# prepush-stash-guard.sh and findings 690aaeec / d0958551), a bare
# `git add -u -- src-tauri` would silently stage the caller's in-progress edits
# into their next commit. So only files that were clean before fmt are staged;
# a dirty file fmt also rewrote is left unstaged and named. Each dirty file's
# content hash is kept too, so the note names only the ones fmt touched.
dirty_before=()
while IFS= read -r -d '' _path; do
  dirty_before+=("$_path")
done < <(git -C "$ROOT" diff --name-only -z -- "${FMT_PATHS[@]}" 2>/dev/null)
dirty_hashes() {
  [[ "${#dirty_before[@]}" -gt 0 ]] || return 0
  printf '%s\n' "${dirty_before[@]}" | git -C "$ROOT" hash-object --stdin-paths 2>/dev/null || true
}
dirty_hashes_before="$(dirty_hashes)"

fmt_rc=0
# One invocation, both packages: a bare `cargo fmt` from src-tauri reaches only
# qontinui-runner, not the relocated integration tests (FMT_PATHS above).
cargo fmt -p qontinui-runner -p runner-repo-tests || fmt_rc=$?
if [[ "$fmt_rc" -ne 0 ]]; then
  # Formatting never blocks (T2 above). A parse error fmt trips on is either in
  # the pushed code — clippy below reports it as a compile error — or in an
  # unstaged edit this push does not carry.
  echo "[pre-push] NOTE — cargo fmt exited $fmt_rc; continuing (formatting never blocks)."
fi
fmt_after="$(fmt_fingerprint)"
dirty_hashes_after="$(dirty_hashes)"

# Re-stage the src-tauri files fmt rewrote that had no unstaged edits of their
# own. Tracked-file modifications only (no new/untracked files), as `git add -u`
# was. Best-effort: if nothing changed this is a no-op.
declare -A _was_dirty=()
for _path in ${dirty_before[@]+"${dirty_before[@]}"}; do
  _was_dirty["$_path"]=1
done
to_stage=()
while IFS= read -r -d '' _path; do
  [[ -n "${_was_dirty[$_path]+x}" ]] || to_stage+=("$_path")
done < <(git -C "$ROOT" diff --name-only -z -- "${FMT_PATHS[@]}" 2>/dev/null)
# The caller's dirty files fmt rewrote: same order on both sides, so compare
# line by line. An unreadable hash on either side names the file (over-report).
left_dirty=()
if [[ "${#dirty_before[@]}" -gt 0 ]]; then
  mapfile -t _hb <<<"$dirty_hashes_before"
  mapfile -t _ha <<<"$dirty_hashes_after"
  for _i in "${!dirty_before[@]}"; do
    if [[ -z "${_hb[$_i]:-}" || "${_hb[$_i]:-}" != "${_ha[$_i]:-}" ]]; then
      left_dirty+=("${dirty_before[$_i]}")
    fi
  done
fi
if [[ "${#to_stage[@]}" -gt 0 ]]; then
  git -C "$ROOT" --literal-pathspecs add -- "${to_stage[@]}" || true
fi

if [[ "$fmt_before" != "$fmt_after" ]]; then
  echo
  if [[ "${#to_stage[@]}" -gt 0 ]]; then
    echo "[pre-push] NOTE — cargo fmt rewrote files, and they are now STAGED."
  else
    echo "[pre-push] NOTE — cargo fmt rewrote files."
  fi
  echo "          A pre-push hook cannot alter commits that are already being"
  echo "          pushed, so THIS push still carries the unformatted tree and"
  echo "          CI's required 'Format Rust code check' will red it. Commit"
  echo "          (or amend) the staged fmt fix and push again."
  if [[ "${#left_dirty[@]}" -gt 0 ]]; then
    echo "          fmt also reformatted these files IN PLACE, but they already held"
    echo "          UNSTAGED edits of yours, so nothing in them was staged:"
    printf '            %s\n' "${left_dirty[@]}"
  fi
  echo
fi

if [[ "$SKIP_CLIPPY" == "1" ]]; then
  echo "[pre-push] QONTINUI_PREPUSH_SKIP=1 — skipping clippy (fmt above still ran)."
  echo "[pre-push] cargo gate passed (fmt only; CI will gate clippy)."
  exit 0
fi

# T1 (correctness) — block. Plain `cargo clippy`: NO `--all-targets` (that
# compiles #[cfg(test)] modules this PR didn't touch, a frequent source of
# unrelated-lint push blocks, and it would lengthen every push on fleet
# hosts). This makes the hook LOOSER than CI's `clippy-windows` job for test
# code — that job runs `--all-targets` per PR (qontinui-runner#2392), so a
# deny-tier lint in shared #[cfg(test)] code is caught there, not here; the
# ubuntu leg stays default-target like this hook. Also NO `-D warnings` (that
# would promote every warning to an error and neuter the Cargo.toml tiering).
# Lint levels come solely from the root Cargo.toml's `[workspace.lints.clippy]`
# (src-tauri opts in with `[lints] workspace = true`): a
# `deny`-tier (correctness/suspicious) lint still exits non-zero and blocks,
# while `warn`-tier (style/complexity/perf) lints are emitted but do not fail
# the push. See plan 2026-07-05-lint-tiers-and-diff-scoped-gates.
echo "[pre-push] cargo clippy (levels from Cargo.toml [workspace.lints.clippy]; deny-tier blocks)"

# Capture clippy's output as well as showing it, so the failure message below can
# name the ACTUAL cause instead of asserting one.
#
# This block used to be `if ! cargo clippy; then echo "a deny-tier lint fired"`,
# which mapped EVERY non-zero exit onto one specific cause. That is false-safe in
# the worst direction: it accuses you of writing a correctness bug when the
# toolchain, the build cache, or the machine is at fault, and the message is
# specific enough to be believed. Three distinct non-lint failures were observed
# on one box on 2026-07-29 alone — a truncated `libserde-*.rmeta` (`E0786`) left
# by an OOM-killed build, `tauri-runtime-wry` aborting with
# STATUS_STACK_BUFFER_OVERRUN, and a cold build heading for the bin crate that
# OOMs — every one of them reported as "a deny-tier clippy lint fired".
#
# `set -o pipefail` is already on (line 23), so the pipeline's status is cargo's
# whenever cargo is the failing stage.
#
# `|| clippy_rc=$?` rather than `if ! cargo …; then rc=$?` — the SAME idiom the
# metadata preflight above uses, and for the same reason. Inside the body of an
# `if ! cmd`, `$?` is the status of the NEGATION, which is always 0. This block
# used to read `if ! cargo clippy …; then rc=$?`, so `rc` was always 0: the
# `-eq 127` arm below could never fire on its own, and the honest-terminal arm
# reported "cargo clippy exited 0" in a branch reached only on non-zero exit —
# a misleading number in the one message written specifically to avoid asserting
# a cause it cannot support.
CLIPPY_LOG="$(mktemp)"
cleanup_clippy_log() { rm -f "$CLIPPY_LOG"; }
# A missing lib/shared-target.sh (noted above) defines no release; the trap
# must still run the other two.
declare -F release_shared_target >/dev/null 2>&1 || release_shared_target() { :; }
trap 'restore_lock; cleanup_clippy_log; release_shared_target' EXIT

# Build under the shared target's TREE LOCK and freshness ledger, or not at all.
# Without them cargo replays a PEER worktree's units from a shared target as
# Fresh, and clippy reports that peer's errors as this tree's: on 2026-10-29 a
# false `error[E0432]` for a module that existed in the pushed tree (coord
# finding 7b603cde; see lib/shared-target.sh). Taken AFTER the skip exit, so a
# fmt-only push takes no lock, and after every scope-sensitive git call above.
GUARD_RC=10
if declare -F guard_shared_target >/dev/null 2>&1; then
  GUARD_RC=0
  guard_shared_target "$ROOT" "[pre-push]" "$ROOT/src-tauri" || GUARD_RC=$?
fi
# The one decline path, shared by a guard that could not be taken and by a
# guarded build the holder deadline stopped (lib/shared-target.sh, "Bounding
# the build"): both cost LATENCY, NOT COVERAGE, and both block only under
# QONTINUI_PREPUSH_STRICT=1. $1 is the reason; the rest are the lines saying
# why clippy produced no verdict.
decline_guarded_clippy() {
  local reason="$1" line; shift
  echo >&2
  echo "[pre-push] CANNOT RUN CLIPPY GUARDED — $reason." >&2
  for line in "$@"; do echo "[pre-push]   $line" >&2; done
  echo "[pre-push]   CI still gates clippy ('test (ubuntu-22.04)', 'Clippy (windows)'); fmt above" >&2
  echo "[pre-push]   still ran. This costs LATENCY, NOT COVERAGE." >&2
  if [[ "$STRICT" == "1" ]]; then
    echo "[pre-push]   QONTINUI_PREPUSH_STRICT=1 — treating this as a failure." >&2
    exit 1
  fi
  echo "[pre-push]   Not blocking the push. Set QONTINUI_PREPUSH_STRICT=1 to block instead." >&2
  exit 0
}
case "$GUARD_RC" in
  0|10) ;;
  *)
    decline_guarded_clippy "${SHARED_TARGET_GUARD_REASON:-guard rc $GUARD_RC}" \
      "A clippy run without the tree lock can replay a PEER worktree's build as" \
      "Fresh and report errors that are not in this tree, so it is not run."
    ;;
esac

clippy_rc=0
# `9>&-`: the tree lock's descriptor (flock arm) must not leak into cargo or a
# daemon it spawns, which could otherwise hold the lock past this hook's exit.
#
# `guarded_build` (lib/shared-target.sh) runs it under the holder deadline
# (abs_run) when qontinui-claude-config's lib is here, else exactly as a bare
# `cargo clippy`. As a pipeline element under `pipefail` the pipeline's status
# is the build's whenever the build is the failing stage (tee does not fail),
# so `clippy_rc` is cargo's status, or 124 when abs_run returned a deadline
# stop. On the path where the element exec'd into cargo the status is the
# SIGTERM's 143, and `shared_target_build_stopped` reads the deadline's own
# verdict for this hook's pid instead.
declare -F guarded_build >/dev/null 2>&1 || guarded_build() { "$@"; }
declare -F shared_target_build_stopped >/dev/null 2>&1 || shared_target_build_stopped() { return 1; }
guarded_build cargo clippy 9>&- 2>&1 | tee "$CLIPPY_LOG" || clippy_rc=$?
if shared_target_build_stopped "$clippy_rc" "[pre-push]"; then
  decline_guarded_clippy "$SHARED_TARGET_GUARD_REASON" \
    "The run was stopped, not judged: no clippy verdict, and its output above is" \
    "partial. Retry once the peer build holding cargo's target lock finishes."
fi
if [[ "$clippy_rc" -ne 0 ]]; then
  rc="$clippy_rc"
  echo
  # Classify by what the log actually contains (the log_* functions above). Order
  # matters: resource and toolchain failures can also emit an `error:` line, so
  # they are tested first.
  plain_log "$CLIPPY_LOG"
  if [[ "$rc" -eq 137 ]] || log_says_oom "$CLIPPY_LOG"; then
    if log_has_code_errors "$CLIPPY_LOG"; then
      echo "[pre-push] FAIL — the build ran out of memory, and the log ALSO holds other"
      echo "          errors: read the error: lines above."
    else
      # Never "your code is fine": a build that stopped early cannot show that,
      # and a build script may have rejected the code in words no pattern knows.
      echo "[pre-push] FAIL — the build ran out of memory. This is NOT a lint failure."
      echo "          A build process was killed or could not allocate, so your code"
      echo "          was not fully checked."
    fi
    echo "          Free memory (close peer builds; check vmmemWSL) and retry, or"
    echo "          QONTINUI_PREPUSH_SKIP=1 git push to let CI gate."
  elif log_says_corrupt_cache "$CLIPPY_LOG"; then
    if log_has_code_errors "$CLIPPY_LOG"; then
      echo "[pre-push] FAIL — corrupt build cache, and the log ALSO holds other errors:"
      echo "          read the error: lines above."
    else
      echo "[pre-push] FAIL — corrupt build cache. This is NOT a lint failure."
    fi
    echo "          A .rmeta is truncated, usually from a previously killed build."
    echo "          Delete the named artifact AND its debug/.fingerprint/<crate>-*"
    echo "          dir, then retry. (A bare 'cargo clean' is blocked on shared"
    echo "          target dirs, so remove just the one crate's files.)"
  elif [[ "$rc" -eq 127 ]] || log_says_tool_missing "$CLIPPY_LOG"; then
    if log_has_code_errors "$CLIPPY_LOG"; then
      echo "[pre-push] FAIL — a build tool is missing or could not be started, and the log"
      echo "          ALSO holds other errors: read the error: lines above."
    else
      echo "[pre-push] FAIL — clippy could not run at all (exit $rc). This is NOT a lint failure."
    fi
    echo "          Check the toolchain: rustup component add clippy."
  elif log_has "^error(\[E[0-9]{4}\]|: couldn't read )" "$CLIPPY_LOG"; then
    # A rustc error CODE is a compile error, not a clippy lint (lints carry
    # none), and so is an include_str! file that cannot be read. Calling it "a
    # lint fired" sent the 2026-10-29 push hunting a lint that did not exist.
    echo "[pre-push] FAIL — a compile error (or deny-tier lint) — see the error lines above."
    # Said on EVERY coded error, guarded or not: the tree lock only knows builds
    # that take it, and cargo-guard.sh (until qontinui-claude-config#1823),
    # rust-analyzer or a raw cargo can still leave a peer's units in the target
    # (see lib/shared-target.sh, "WHAT IT DOES NOT COVER").
    if [[ "$GUARD_RC" == "10" ]]; then
      echo "          This target is UNGUARDED, so a peer checkout's stale build can"
      echo "          be the cause."
    else
      echo "          The target was guarded, but builds that skip the tree lock can"
      echo "          still leave a peer checkout's stale units behind."
    fi
    echo "          If the error names code that EXISTS in this tree, re-run with a"
    echo "          private CARGO_TARGET_DIR before changing any code."
    echo "          Fix it, or QONTINUI_PREPUSH_SKIP=1 git push to let CI gate."
  elif log_has_diagnostics "$CLIPPY_LOG" && log_has_code_errors "$CLIPPY_LOG"; then
    # Both, so that neither an unrecognised kill nor a failed link is a "lint".
    # rustc gives a syntax error no code, so nothing here tells it from a lint.
    echo "[pre-push] FAIL — a deny-tier (correctness/suspicious) clippy lint fired, or"
    echo "          the code does not parse — see the error lines above."
    echo "          Fix it, or QONTINUI_PREPUSH_SKIP=1 git push to let CI gate."
  else
    # Honest terminal: non-zero, but nothing in the log identifies why. Say that
    # rather than guessing — a wrong specific cause is worse than an admitted
    # unknown.
    echo "[pre-push] FAIL — cargo clippy exited $rc, but the output identifies no"
    echo "          specific cause. Full output is above. Do NOT assume a lint:"
    echo "          re-run 'cargo clippy' directly before changing any code."
  fi
  exit 1
fi

echo "[pre-push] cargo gate passed."
