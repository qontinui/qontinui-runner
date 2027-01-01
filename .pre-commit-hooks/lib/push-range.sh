#!/usr/bin/env bash
#
# push-range.sh — "which ref is this push measured against?"
#
# Sourced by `.pre-commit-hooks/cargo-prepush.sh`, `untimed-subprocess.sh` and
# `lib/gen-events-attribution.sh`. Split into its own neutral file because
# several pre-push hooks need the same question answered and none of them owns
# the answer: it used to live inside the attribution library, where the cargo
# gate could not reach it without dragging in codegen-attribution state it has
# nothing to do with.
#
# THE PROBLEM THIS SOLVES
#
# A pre-push hook that wants to scope itself to "what this push actually adds"
# needs a base ref. The obvious one — `@{upstream}` — is ABSENT on exactly the
# branches this fleet pushes most: an allocated agent worktree reserves a fresh
# branch, so its first push has no upstream at all and `git rev-parse
# --symbolic-full-name @{u}` fails outright. A hook keyed on `@{u}` alone
# therefore never takes its scoped path on any worktree.
#
# So the resolution is a CASCADE, each candidate validated before it is
# returned: the branch's own upstream, then the remote's published default
# branch, then the literal `origin/main`.
#
# THE DELIBERATE OMISSION
#
# `push_base_ref` takes NO position on what to do when every candidate fails.
# It prints a ref and returns 0, or prints nothing and returns non-zero. That
# is not indecision — its callers want OPPOSITE defaults:
#
#   * gen-events attribution fails CLOSED (unknown base -> never clear the
#     pusher, because clearing a guilty push loses the signal)
#   * the cargo pre-push gate fails OPEN (unknown base -> run the full gate,
#     because skipping it would let an unlinted push through)
#
# Baking either default in here would make the function unusable by the others.
# Keep it neutral.
#
# THE SECOND PROBLEM: `HEAD` IS NOT WHAT IS BEING PUSHED
#
# The cascade above answers "what is this branch measured against". It used to
# be the WHOLE answer, and that silently assumed the checked-out branch is the
# one in flight. It very often is not:
#
#     git push origin <sha>:refs/heads/topic     # HEAD irrelevant
#     git push origin some-other-branch          # HEAD is a different branch
#     git push --all                             # several refs at once
#
# A gate scoped `merge-base(base, HEAD)..HEAD` then measures a tree nobody is
# pushing. Measured on a fixture 2026-09-17: with `main` checked out and a
# Rust-changing `feature` branch pushed by name, `cargo-prepush.sh` printed
# "no src-tauri/ changes since origin/main — skipping cargo gate" and the
# unlinted commit went out. The failure direction is a FALSE SKIP, which is the
# expensive one: the gate reports a clean skip and nothing is checked.
#
# git hands a pre-push hook the answer on stdin, one line per ref:
#
#     <local ref> <local sha> <remote ref> <remote sha>
#
# and pre-commit, which consumes that stdin itself, re-exposes it as
# `PRE_COMMIT_FROM_REF` / `PRE_COMMIT_TO_REF`. `push_ranges` below reads
# whichever is available and falls back to the HEAD-based cascade — so a hook
# run by hand, or by its own tests, behaves exactly as it did before.
#
# The earlier "deliberately NOT sourced from PRE_COMMIT_*" note that stood here
# was right about the constraint and wrong about the conclusion: those vars
# cannot REPLACE the cascade, because a hook run directly has neither them nor
# stdin. They belong, as that note itself said, "as a first candidate INSIDE
# this function" — which is what `push_ranges` is.

# Resolve the ref this push is measured against, for the repo at $1.
# $2 — the commit the base must be an ancestry-relation of; defaults to HEAD.
# Prints the ref name and returns 0, or prints nothing and returns 1.
push_base_ref() {
    local repo="$1" tip="${2:-HEAD}" ref
    for ref in \
        "$(git -C "$repo" rev-parse --abbrev-ref --symbolic-full-name '@{upstream}' 2>/dev/null || true)" \
        "$(git -C "$repo" symbolic-ref --quiet --short refs/remotes/origin/HEAD 2>/dev/null || true)" \
        "origin/main"
    do
        [ -n "$ref" ] || continue
        git -C "$repo" rev-parse --verify --quiet "${ref}^{commit}" >/dev/null 2>&1 || continue
        git -C "$repo" merge-base "$tip" "$ref" >/dev/null 2>&1 || continue
        printf '%s\n' "$ref"
        return 0
    done
    return 1
}

# Resolve the ref "what the default branch already has" is measured against,
# for the repo at $1. The cascade runs in the OPPOSITE order to
# `push_base_ref`: the remote's published default branch, then `origin/main`,
# and the branch's own upstream only when neither resolves. It prints a FULL
# refname (`refs/remotes/origin/main`), never a short one. A short
# `origin/main` resolves `refs/heads/origin/main` before the remote-tracking
# ref, so a local branch with that name would silently stand in for it.
# $2 — the commit the base must be an ancestry-relation of; defaults to HEAD.
# Prints the ref and returns 0, or prints nothing and returns 1.
#
# Why the default branch and not the upstream: this is the question the
# codegen drift attribution asks, "does this branch's change, relative to what
# main already has, move the bindings?". After a rebase the upstream is the
# PRE-rebase head. Its merge-base is the OLD fork point, and every main commit
# the rebase pulled in then reads as the push's own (coord findings 8d16b76e,
# 79415d3d). The cargo gate keeps `push_base_ref`. It asks a different
# question, "what does this push add", and fails open.
push_default_base_ref() {
    local repo="$1" tip="${2:-HEAD}" ref
    for ref in \
        "$(git -C "$repo" symbolic-ref --quiet refs/remotes/origin/HEAD 2>/dev/null || true)" \
        "refs/remotes/origin/main" \
        "$(git -C "$repo" rev-parse --symbolic-full-name '@{upstream}' 2>/dev/null || true)"
    do
        case "$ref" in refs/*) ;; *) continue ;; esac
        git -C "$repo" rev-parse --verify --quiet "${ref}^{commit}" >/dev/null 2>&1 || continue
        git -C "$repo" merge-base "$tip" "$ref" >/dev/null 2>&1 || continue
        printf '%s\n' "$ref"
        return 0
    done
    return 1
}

# The display form of a full refname: `refs/remotes/origin/main` reads
# `origin/main`, and `refs/heads/x` reads `x`.
push_ref_short() {
    local ref="$1"
    ref="${ref#refs/remotes/}"
    ref="${ref#refs/heads/}"
    printf '%s\n' "$ref"
}

# True when $1 is git's all-zero sha (ref does not exist on the remote yet, or
# is being deleted). Both object formats: 40 hex for sha1, 64 for sha256.
push_range_is_zero_sha() {
    case "$1" in
        *[!0]*) return 1 ;;
        "") return 1 ;;
        *) return 0 ;;
    esac
}

# The (local sha, remote sha) pairs this push carries, one per line.
#
# Sources, in order:
#   1. git's pre-push protocol on stdin — the authoritative answer, and the
#      only one that covers a multi-ref push.
#   2. PRE_COMMIT_TO_REF / PRE_COMMIT_FROM_REF — what pre-commit exposes after
#      consuming that same stdin.
# THREE outcomes, and the caller must tell them apart:
#   0 — a COMPLETE ref list
#   1 — NO ref information at all (run by hand, or by a test) -> fall back to HEAD
#   2 — ref information that is INCOMPLETE (a stalled read, a malformed line)
#
# 1 and 2 used to share a code, and the caller mapped both onto the HEAD
# fallback — which silently converted "I could not read the whole push" into
# "measure HEAD instead", the exact false skip this file exists to abolish.
#
# ⚠️ CONSUMES STDIN. That is safe here only because every caller is handed its
# OWN copy: the managed pre-push shim `cat`s git's stdin to a temp file and
# redirects each hook from it separately, precisely so "a hook that did read
# stdin would not starve every hook after it". A future runner of these hooks
# must preserve that. Never blocks: a terminal stdin is skipped outright and
# the read is time-bounded, so a caller that hands us an idle pipe costs
# seconds, not a hung push.
push_pushed_refs() {
    local local_ref local_sha remote_ref remote_sha rest found=0 read_rc=0 malformed=0

    if [ ! -t 0 ]; then
        # ⚠️ `read` drives the loop from INSIDE the body, not from the `while`
        # condition. After `done`, `$?` is the status of the last command in the
        # BODY — always 0 here — so a condition-driven loop cannot tell a
        # timeout from EOF no matter what it inspects afterwards. Measured: the
        # first spelling of this fix looked right and caught nothing.
        while :; do
            # `|| read_rc=$?`, never `if ! read …; then read_rc=$?`: inside the
            # body of an `if !` the status is the NEGATION's, which is always 0.
            # The same idiom, for the same reason, as `cargo-prepush.sh`'s
            # metadata and clippy blocks.
            read -r -t 2 local_ref local_sha remote_ref remote_sha rest \
                || { read_rc=$?; break; }
            # Only well-formed protocol lines. Anything else is a caller
            # piping us something that is not a ref list, and guessing at it
            # would be worse than falling back.
            [ -n "${local_sha:-}" ] && [ -n "${remote_sha:-}" ] && [ -n "${remote_ref:-}" ] \
                || { malformed=1; continue; }
            [ -z "${rest:-}" ] || { malformed=1; continue; }
            case "$local_sha$remote_sha" in *[!0-9a-fA-F]*) malformed=1; continue ;; esac
            # A deletion pushes no commits; there is nothing to scope.
            push_range_is_zero_sha "$local_sha" && continue
            printf '%s %s\n' "$local_sha" "$remote_sha"
            found=1
        done
        # ⚠️ A TIMEOUT IS NOT EOF. `read -t` returns >128 when it gives up, and
        # the loop ends either way — so without this a ref list cut off
        # mid-stream would report as the COMPLETE push. If the dropped ref is
        # the Rust-bearing one and a surviving ref is TS-only, the verdict over
        # the "union" is a skip: the exact false skip this file exists to stop.
        # Every other "could not tell" here fails open; so does this. A last
        # line without its newline is the same cut: `read` reports EOF for it,
        # but leaves what it got in the variables, which a complete list does not.
        if [ "$read_rc" -gt 128 ] || [ -n "${local_ref:-}" ]; then
            return 2
        fi
        # A line that failed the well-formedness screen was DROPPED, not
        # understood. With other lines surviving, the ref list we return is a
        # strict subset of the push — so it is incomplete, not empty. The
        # screen's own comment promises a fallback; this is what delivers it.
        if [ "$malformed" -eq 1 ]; then
            return 2
        fi
    fi
    [ "$found" -eq 0 ] || return 0

    # ⚠️ KNOWN LIMITATION, not an oversight. pre-commit consumes git's stdin
    # itself and re-exposes ONE ref pair, so on a machine where the hooks run
    # through pre-commit rather than the direct shim, a multi-ref push
    # (`git push --all`) is scoped to whichever ref pre-commit picked. Nothing
    # in the environment distinguishes "one ref was pushed" from "one of
    # several", so there is no signal to fail open on, and inventing one would
    # mean running the full gate on every push through pre-commit. Recorded
    # here rather than papered over; the direct shim, which is what this fleet
    # installs, hands us the whole list and does not have this limitation.
    if [ -n "${PRE_COMMIT_TO_REF:-}" ]; then
        push_range_is_zero_sha "$PRE_COMMIT_TO_REF" && return 1
        printf '%s %s\n' "$PRE_COMMIT_TO_REF" "${PRE_COMMIT_FROM_REF:-}"
        return 0
    fi
    return 1
}

# The ranges this push actually carries, as "<base sha> <tip sha>" lines.
#
# $1 — repo root.
# For each pushed ref: the tip is the LOCAL sha in flight, and the base is the
# remote's current sha when the remote already has the ref and we hold that
# object, otherwise `merge-base(<cascade ref>, tip)`. A ref whose base cannot
# be resolved at all is DROPPED and the function returns 1, so the caller can
# fail open rather than scope against a partial answer.
#
# With no pushed-ref information at all it falls back to the historical
# behaviour — `merge-base(<cascade ref>, HEAD)..HEAD` — and returns 0.
push_ranges() {
    local repo="$1" tip remote_sha base base_ref line incomplete=0 emitted=0
    local refs refs_rc=0
    refs="$(push_pushed_refs)" || refs_rc=$?

    # 2 is "I read SOME of the push". Falling back to HEAD here would answer a
    # different question confidently; the caller's only safe move is the gate.
    [ "$refs_rc" -ne 2 ] || return 1

    if [ -z "$refs" ]; then
        base_ref="$(push_base_ref "$repo")" || return 1
        base="$(git -C "$repo" merge-base "$base_ref" HEAD 2>/dev/null)" || return 1
        printf '%s %s\n' "$base" "HEAD"
        return 0
    fi

    while IFS=' ' read -r tip remote_sha; do
        [ -n "$tip" ] || continue
        git -C "$repo" rev-parse --verify --quiet "${tip}^{commit}" >/dev/null 2>&1 \
            || { incomplete=1; continue; }
        base=""
        if [ -n "$remote_sha" ] && ! push_range_is_zero_sha "$remote_sha" \
           && git -C "$repo" rev-parse --verify --quiet "${remote_sha}^{commit}" >/dev/null 2>&1; then
            # The remote already has this ref: what it has is exactly the base.
            base="$remote_sha"
        else
            if base_ref="$(push_base_ref "$repo" "$tip")"; then
                base="$(git -C "$repo" merge-base "$base_ref" "$tip" 2>/dev/null)" || base=""
            fi
        fi
        [ -n "$base" ] || { incomplete=1; continue; }
        printf '%s %s\n' "$base" "$tip"
        emitted=1
    done <<EOF
$refs
EOF

    { [ "$emitted" -eq 1 ] && [ "$incomplete" -eq 0 ]; } || return 1
    return 0
}

# Does this push leave the named files ALONE?
#
#   push_leaves_alone <repo> <pushed refs> <pathspec>...
#
# For a check whose verdict depends only on the named files, 0 means it has
# nothing to say about this push. <pushed refs> is what `push_pushed_refs`
# printed with exit 0. Each pathspec is taken from the top of the tree, and `*`
# crosses `/` (`*.rs` means every Rust file). Pass plain ones only, no `:(…)`.
#
#   0 — at EVERY pushed tip the named files are the same as in a commit the
#       remote already has: the one the pushed ref points at now, or the one
#       where the tip left the default branch. The second covers a new branch,
#       and a rebase, whose old head differs by all that main gained meanwhile.
#   1 — some pushed tip differs, or it could not be told (no ref list or no
#       room to read it back, no default branch or one that is not origin's, a
#       failing git call). The caller runs its check in full.
#
# WHY. The fleet's direct pre-push shim ignores a hook's `files:` filter and
# counts on each hook to decline cheaply. Three of this repo's five did not.
# So EVERY push, even one that carries a single text file, paid for an export
# build in release mode, the attribution suite (61 s, 139 s of CPU) and the
# subprocess scan (45 s). The build is the worst of them, because it joins the
# machine's build group: measured 2027-01-01 on a 128-core machine whose group
# other builds had filled, it got 2 s of CPU in 58 s and was stopped unfinished.
push_leaves_alone() {
    local repo="$1" refs="$2" tip remote_sha base_ref base path
    local specs=()
    shift 2
    [ -n "$refs" ] || return 1
    for path in "$@"; do specs+=(":(top)$path"); done
    while IFS=' ' read -r tip remote_sha; do
        [ -n "$tip" ] || continue
        if [ -n "$remote_sha" ] && ! push_range_is_zero_sha "$remote_sha" \
           && _push_same_files "$repo" "$remote_sha" "$tip" "${specs[@]}"; then
            continue
        fi
        base_ref="$(push_default_base_ref "$repo" "$tip")" || return 1
        # The cascade may also answer with a local branch or with another
        # remote's. Neither shows what origin has.
        case "$base_ref" in refs/remotes/origin/*) ;; *) return 1 ;; esac
        base="$(git -C "$repo" merge-base "$base_ref" "$tip" 2>/dev/null)" || return 1
        _push_same_files "$repo" "$base" "$tip" "${specs[@]}" || return 1
    # bash may write a here-string to a temp file. When it cannot, the loop
    # never runs, and without this "no ref looked at" would read as "alone".
    done <<< "$refs" || return 1
    return 0
}

# True when the pathspecs select the same content in commits $2 and $3 of the
# repo at $1. git's 1 (they differ) and its errors (an object this checkout
# does not hold) are both false. `git --literal-pathspecs push` and its
# siblings export a variable to every hook, and under it `*.rs` names one file
# called `*.rs`: nothing would ever differ. So those are dropped here. So is
# `diff.relative`, which hides what is outside the directory git runs in.
_push_same_files() {
    local repo="$1" from="$2" to="$3"
    shift 3
    env -u GIT_LITERAL_PATHSPECS -u GIT_GLOB_PATHSPECS -u GIT_NOGLOB_PATHSPECS \
        -u GIT_ICASE_PATHSPECS \
        git -C "$repo" -c diff.relative=false \
        diff --quiet --no-ext-diff --no-renames "$from" "$to" -- "$@" \
        >/dev/null 2>&1
}
