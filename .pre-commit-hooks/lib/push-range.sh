#!/usr/bin/env bash
#
# push-range.sh — "which ref is this push measured against?"
#
# Sourced by `.pre-commit-hooks/cargo-prepush.sh` and by
# `.pre-commit-hooks/lib/gen-events-attribution.sh`, and for the third problem
# below by `.pre-commit-hooks/untimed-subprocess.sh`. Split into its own neutral
# file because BOTH pre-push hooks need the same question answered and neither
# owns the answer: it used to live inside the attribution library, where the
# cargo gate could not reach it without dragging in codegen-attribution state
# it has nothing to do with.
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
# is not indecision — its two callers want OPPOSITE defaults:
#
#   * gen-events attribution fails CLOSED (unknown base -> never clear the
#     pusher, because clearing a guilty push loses the signal)
#   * the cargo pre-push gate fails OPEN (unknown base -> run the full gate,
#     because skipping it would let an unlinted push through)
#
# Baking either default in here would make the function unusable by the other
# caller. Keep it neutral.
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
#
# THE THIRD PROBLEM: NOT EVERY PUSH SENDS CODE
#
# A plan lane keeps its records under `refs/lanes/<name>/`, above all its ledger,
# a single TSV file. Nothing is built or landed from there, but a push of a
# ledger's row started the gates as if it were code:
#
#   * under pre-commit, for the first row. That commit has no parent, and then
#     pre-commit runs every hook over ALL files of the checkout.
#   * under the direct shim, for every row, because the shim ignores `files:`
#     filters. For the first row `push_ranges` also finds no merge-base and
#     returns 1, which the cargo gate reads as "run everything".
#
# Seven runner lanes needed 9 to 49 minutes between the two rows that open
# them (coord finding 1dce5fc7), and on a loaded Windows box one row's push was
# stopped after 90 minutes, unfinished (bde129cf). A lane's lease lives for 30.
# `push_updates_only_lane_records` is how a hook asks before it starts. It knows
# this one place and no other: "neither a branch nor a tag" would be too wide,
# because coord lands what agents push to `refs/agent/`.
#
# One kind of record brings code along: the second parent of `resolved/<n>` is the
# head of a lane after its rebase. What lands of it goes to the lane's branch in a
# push of its own, and that push is gated.
#
# Two more kinds of push bring no code that a hook could judge, and the lane tool
# makes the first of them as well:
#
#   * a lane's branch that is opened at, or set back to, a commit which main or a
#     lane on the remote already holds. `lane.sh evict` sets a lane's branch back after it has
#     saved a dead run's work. A gate then compared the two ends of the push, found
#     the Rust files that went away, and checked the checkout, where the unfinished
#     work still lay: the save was done and the lane stayed blocked.
#   * a push that only deletes. pre-commit starts no hook for one; the direct shim
#     starts them all, and they measured HEAD instead.
#
# `push_sends_nothing_to_judge` is the one question for all three, and the one that
# the hooks ask.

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

# A state that comes with the environment is not what this process read. The function
# below is undefined only when this file is loaded for the first time, so loading it
# again keeps a list that was read before.
declare -F _push_read_stdin >/dev/null || _PUSH_STDIN_STATE=""

# Read git's pre-push protocol from stdin, ONCE, and keep it. Stdin gives its
# content a single time while several functions here need it, so the first call
# reads and later calls reuse what it kept (a `$(…)` subshell inherits it):
#
#   _PUSH_STDIN_STATE  complete   — every line was read and understood
#                      deletes    — every line was read, and each one deletes a ref
#                      none       — no ref information. `git push --mirror` can send an
#                                   empty list although it deletes, so an empty list
#                                   is never read as "only deletions"
#                      incomplete — a stalled read, a malformed line, or a last line
#                                   that was cut off
#   _PUSH_STDIN_PAIRS  "<local sha> <remote sha>", one line per pushed ref
#   _PUSH_STDIN_NAMES  the remote ref of each, one per line, in the same order
#   _PUSH_STDIN_GONE   the remote refs that the push deletes, one per line
#
# ⚠️ CONSUMES STDIN. That is safe here only because every caller is handed its
# OWN copy: the managed pre-push shim `cat`s git's stdin to a temp file and
# redirects each hook from it separately, precisely so "a hook that did read
# stdin would not starve every hook after it". A future runner of these hooks
# must preserve that. Never blocks: a terminal stdin is skipped outright and
# the read is time-bounded, so a caller that hands us an idle pipe costs
# seconds, not a hung push.
_push_read_stdin() {
    local local_ref local_sha remote_ref remote_sha rest read_rc=0 malformed=0
    [ -z "${_PUSH_STDIN_STATE:-}" ] || return 0
    _PUSH_STDIN_STATE=none
    _PUSH_STDIN_PAIRS=""
    _PUSH_STDIN_NAMES=""
    _PUSH_STDIN_GONE=""
    [ ! -t 0 ] || return 0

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
        push_range_is_zero_sha "$local_sha" && { _PUSH_STDIN_GONE+="$remote_ref"$'\n'; continue; }
        _PUSH_STDIN_PAIRS+="$local_sha $remote_sha"$'\n'
        _PUSH_STDIN_NAMES+="$remote_ref"$'\n'
    done

    # ⚠️ A TIMEOUT IS NOT EOF. `read -t` returns >128 when it gives up, and
    # the loop ends either way — so without this a ref list cut off
    # mid-stream would report as the COMPLETE push. If the dropped ref is
    # the Rust-bearing one and a surviving ref is TS-only, the verdict over
    # the "union" is a skip: the exact false skip this file exists to stop.
    # Every other "could not tell" here fails open; so does this.
    #
    # A line that failed the well-formedness screen was DROPPED, not
    # understood. With other lines surviving, the ref list we return is a
    # strict subset of the push — so it is incomplete, not empty. The
    # screen's own comment promises a fallback; this is what delivers it.
    #
    # A last line WITHOUT its newline was cut off. `read` fails on it exactly
    # as it does at the end of the list, and only its variables tell the two
    # apart: they hold the piece it got, and nothing at a real end.
    if [ "$read_rc" -gt 128 ] || [ "$malformed" -eq 1 ] || [ -n "${local_ref:-}" ]; then
        _PUSH_STDIN_STATE=incomplete
    elif [ -n "$_PUSH_STDIN_PAIRS" ]; then
        _PUSH_STDIN_STATE=complete
    elif [ -n "$_PUSH_STDIN_GONE" ]; then
        _PUSH_STDIN_STATE=deletes
    fi
    return 0
}

# True when all that this push sends goes to a plan lane's records, the refs under
# `refs/lanes/`. Nothing is built or landed from there, so a gate has nothing to look
# at. PUSH_LANE_NOTE then says so, as the start of the caller's message; otherwise it
# is empty.
#
# False in every other case, "cannot tell" included: any other ref in the push, a
# ref list that is half read or unreadable, a run that is no push at all, and a
# push that only deletes (`push_sends_nothing_to_judge` answers for that one).
#
# Under pre-commit the name comes from PRE_COMMIT_REMOTE_BRANCH. pre-commit sets
# it in its all-files case too, where PRE_COMMIT_TO_REF is absent. It names ONE
# ref, the first in git's list that has something new. A branch that is sent
# behind a lane's record therefore goes unchecked, and the note says so: it is the
# known limitation in `push_pushed_refs`. The lane tool sends each record alone.
push_updates_only_lane_records() {
    local names ref records=""
    PUSH_LANE_NOTE=""
    _push_read_stdin
    case "$_PUSH_STDIN_STATE" in
        complete)   names="$_PUSH_STDIN_NAMES" ;;
        none)       names="${PRE_COMMIT_REMOTE_BRANCH:-}" ;;
        *)          return 1 ;;
    esac
    while IFS= read -r ref; do
        case "$ref" in
            "") ;;
            refs/lanes/?*) records+="${records:+ }$ref" ;;
            *) return 1 ;;
        esac
    done <<< "$names"
    [ -n "$records" ] || return 1
    if [ "$_PUSH_STDIN_STATE" = complete ]; then
        PUSH_LANE_NOTE="this push sends only plan-lane records, and nothing is built or landed from those: $records"
    else
        PUSH_LANE_NOTE="pre-commit names one ref of this push, $records, a plan-lane record, from which nothing is built or landed (a branch sent behind it goes unchecked)"
    fi
}

# True when main or a lane on the remote $1 already holds the commit $2 and all below it,
# as far as this clone knows. These count:
#   * main and the lanes' branches, from refs/remotes/$1/;
#   * refs/remotes/$1/lanes/<name>/cut, where `lane.sh` notes a commit of a lane so that
#     a hook knows it;
#   * $3, the commit at which the remote has the pushed branch now (`-` or zeros when
#     nobody says). A clone that fetched by commit id has an old refs/remotes/$1/ and
#     knows that commit only from the push.
# Nothing else does. What is saved on other branches (wip/, rescue/, lane-evict/) and
# under refs/lanes/<name>/ (resolved/, evict/) may be judged by no gate, so the lane's
# branch that is pushed from there next must be.
#
# False when it cannot tell: no name of a remote (a push to a URL gives none), nothing
# of the above in this clone (rev-list then lists $2 itself), or a git call that fails.
#
# git adds `/*` to a --glob without a wildcard, hence `mai[n]`. A `*` there crosses
# slashes, hence the --exclude, which holds for the next --glob only.
_push_remote_has() {
    local new now=""
    case "$1" in ''|[!A-Za-z0-9]*|*[!A-Za-z0-9._-]*) return 1 ;; esac
    case "${3:--}" in
        *[!0-9a-f]*) ;;
        *[!0]*) git cat-file -e "$3^{commit}" 2>/dev/null && now="$3" ;;
    esac
    new="$(git rev-list --max-count=1 "$2" --not ${now:+"$now"} \
        --glob="refs/remotes/$1/mai[n]" --glob="refs/remotes/$1/lane/*" \
        --exclude="refs/remotes/$1/lanes/*/*/cut" --glob="refs/remotes/$1/lanes/*/cut" \
        2>/dev/null)" || return 1
    [ -z "$new" ]
}

# True when this push brings nothing that a gate could judge. This is what a hook asks
# before it starts. PUSH_PASS_NOTE then says why, as the start of the caller's message;
# otherwise it is empty.
#
# Each ref of the push has to be one of these:
#   * a plan lane's record (`push_updates_only_lane_records`);
#   * a branch lane/… or lane-evict/… at a commit that main or a lane on the remote
#     already holds (`_push_remote_has`). No other ref: a tag can start a release,
#     coord lands what is sent to refs/agent/, and a commit that reached a topic branch
#     unjudged must not pass on its way to main;
#   * a deletion, in a list that was read to its end.
#
# False in every other case, "cannot tell" included. Asks about the repository of the
# current directory; both kinds of hook start in the one that is being pushed.
#
# Under pre-commit it sees ONE ref of the push (the known limitation in
# `push_pushed_refs`), and `git push origin main topic` or `--all` can hide a branch with
# new code behind one that brings nothing. So a branch passes there only when it was
# pushed by its commit id, as `lane.sh` does it, and not by a name. A first ref that is
# pushed by id still hides whatever is sent behind it, and the note says so.
push_sends_nothing_to_judge() {
    local pairs names remote tip now ref records="" held="" one=""
    PUSH_PASS_NOTE=""
    if push_updates_only_lane_records; then
        PUSH_PASS_NOTE="$PUSH_LANE_NOTE"
        return 0
    fi
    case "$_PUSH_STDIN_STATE" in
        deletes)
            PUSH_PASS_NOTE="this push only deletes, so it brings no commit: ${_PUSH_STDIN_GONE//$'\n'/ }"
            PUSH_PASS_NOTE="${PUSH_PASS_NOTE% }"
            return 0 ;;
        complete)
            pairs="$_PUSH_STDIN_PAIRS"
            names="$_PUSH_STDIN_NAMES"
            remote="${QONTINUI_HOOK_REMOTE_NAME:-}" ;;
        none)
            # Without PRE_COMMIT_TO_REF pre-commit found a commit without a parent that
            # the remote lacks, or this is no push.
            [ -n "${PRE_COMMIT_TO_REF:-}" ] || return 1
            [ "${PRE_COMMIT_LOCAL_BRANCH:-}" = "$PRE_COMMIT_TO_REF" ] || return 1
            pairs="$PRE_COMMIT_TO_REF ${PRE_COMMIT_FROM_REF:--}"
            names="${PRE_COMMIT_REMOTE_BRANCH:-}"
            remote="${PRE_COMMIT_REMOTE_NAME:-}"
            one=" (pre-commit names one ref of a push; a branch sent behind it goes unchecked)" ;;
        *)  return 1 ;;
    esac
    while IFS=' ' read -r tip now <&3 && IFS= read -r ref <&4; do
        [ -n "$tip" ] || continue
        case "$ref" in
            refs/lanes/?*) records+=" $ref" ;;
            refs/heads/lane/?*|refs/heads/lane-evict/?*)
                _push_remote_has "$remote" "$tip" "$now" || return 1
                held+=" $ref" ;;
            *) return 1 ;;
        esac
    done 3<<< "$pairs" 4<<< "$names"
    [ -n "$held" ] || return 1
    PUSH_PASS_NOTE="this push brings no commit that main and the lanes of $remote lack:$held${records:+, beside plan-lane records:$records}$one"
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
#   1 — no commit is named: NO ref information at all (run by hand, or by a test), or
#       only deletions -> fall back to HEAD
#   2 — ref information that is INCOMPLETE (a stalled read, a malformed line, or
#       a last line that was cut off)
#
# 1 and 2 used to share a code, and the caller mapped both onto the HEAD
# fallback — which silently converted "I could not read the whole push" into
# "measure HEAD instead", the exact false skip this file exists to abolish.
push_pushed_refs() {
    _push_read_stdin
    printf '%s' "$_PUSH_STDIN_PAIRS"
    case "$_PUSH_STDIN_STATE" in
        complete)   return 0 ;;
        incomplete) return 2 ;;
    esac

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
