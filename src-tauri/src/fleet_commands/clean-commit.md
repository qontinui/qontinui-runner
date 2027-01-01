# Clean, Organize, and Commit (Full Workflow)

Run the complete cleanup workflow: lint, organize notes, review, commit, and push all repos.

## Instructions

This command runs the full workflow. Execute each phase in order.

**IMPORTANT**: All work must be completed. No task is too large. Do not skip any phase.

### Safety Rules

A workspace root is usually shared. It holds other sessions' linked worktrees,
other sessions' uncommitted work in the primary checkouts, and sometimes an
unrelated product's checkout. These rules bound every commit and push this
command makes:

1. **Your starting checkout, plus primary checkouts for everything else.** The
   checkout you start `/clean-commit` in is this run's own, whatever its kind: a
   linked worktree (the usual agent case) counts, and it is pushable whatever
   its kind, but only while every commit on the branch's own (first-parent)
   line since this run's start there is one this run verified (Phase 6 item 1);
   commits a merge of this run's brings in from another branch are allowed
   (that is how a merge of `main` ships, peer commits already on `main`
   included). A checkout switched to another branch, or rewound, after the run
   started is not pushed. Commits it already held unpushed before
   the run ship with this run's, and item 1 counts them, except a commit any
   earlier run refused, which keeps the checkout from being pushed (the record is
   by sha, so an amended or rebased copy of that commit is not recognised). A run that
   commits nothing there pushes nothing there, and says how many commits it
   leaves unpushed.
   Every OTHER repo this run touches, such as the dev-notes repository, must be a
   PRIMARY checkout directly under the workspace root. That means its `.git` is
   a DIRECTORY (`[ -d "$d/.git" ]`; equivalently `git -C "$d" rev-parse
   --git-dir` equals `--git-common-dir`). Another linked worktree has a `.git`
   FILE and belongs to whichever session created it. Worktree containers,
   `*-wt-*` checkouts and nested worktrees are never in scope for that reason.
2. **Push only the repos this run committed to.** Phase 6 never pushes "every
   repo with commits". It pushes exactly the repos in this run's ledger,
   `$R/changed-repos`. The record snippet in Phases 4 and 5 writes that ledger
   immediately before each commit. Apart from your starting checkout, a repo
   that already held unpushed commits when this run first committed there is
   reported, not pushed. So is one that received a commit this run did not make
   after that point. Such commits are a peer's, or another product's.
3. **Commit only this run's own paths outside your starting checkout.** In your
   starting checkout, Phase 4 may stage everything (`git add -A`). In any other
   repo, stage only the paths this run itself changed or moved there, which
   Phase 2 records in `$R/moved`. Never `git add -A` or `git add .`. List every
   other dirty path there as NOT THIS RUN'S, and leave it alone.
4. **Never commit to another product's repo.** A checkout of a different product
   beside yours is not this run's to change, even when it is dirty.

**Shell state.** Environment variables do not persist from one Bash call to the
next, but the working directory DOES. Every fence therefore reads this run's
state from its run directory, never from `$PWD` or from another fence's
variables. Every fence sets `R` to the literal `RUN DIR:` path printed below. That
path is a per-run nonce, so a concurrent `/clean-commit` never touches this run's
directory. That holds even for a sibling subagent sharing this session id.
Initialise it once, at the start of the run, from inside the checkout you are
cleaning:

Every fence assumes bash (it word-splits unquoted lists and tolerates a glob
that matches nothing). Where the shell is zsh, run each fence under `bash`.

```bash
start=$(git rev-parse --show-toplevel) && common=$(git rev-parse --path-format=absolute --git-common-dir) ||
  { echo "UNKNOWN -- start /clean-commit inside the checkout you are cleaning"; exit 1; }
BASE=$(dirname "$(dirname "$common")")   # the workspace root: the parent of this repo's PRIMARY checkout
[ -e "$BASE/.git" ] && { echo "UNKNOWN -- $BASE is itself a checkout, not a workspace root"; exit 1; }
# A fresh directory per run (a nonce), never keyed by session: sibling subagents share one
# session id. Prune first: a run directory none of whose files changed in 14 days belongs to
# no live run, so it is removed. Nothing newer is touched, whoever made it.
mkdir -p "$HOME/.qontinui/clean-commit-run" || { echo "UNKNOWN -- cannot create the run-directory root"; exit 1; }
for old in "$HOME/.qontinui/clean-commit-run"/*/; do
  old=${old%/}; [ -d "$old" ] && [ ! -L "$old" ] || continue   # never follow a link out of the run root
  recent=$(find "$old" -mtime -14 -print -quit) && [ -z "$recent" ] && rm -rf -- "$old"   # a find that fails keeps it
done
sb=$(git symbolic-ref HEAD) && sh=$(git rev-parse HEAD) || { echo "UNKNOWN -- $start is on a detached HEAD (or HEAD is unreadable): check out a branch first"; exit 1; }
R=$(mktemp -d "$HOME/.qontinui/clean-commit-run/XXXXXXXX") || { echo "UNKNOWN -- cannot create a run directory"; exit 1; }
printf '%s\n' "$start" > "$R/start"; printf '%s\n' "$BASE" > "$R/base"
printf '%s\n' "$sh" > "$R/start-head"; printf '%s\n' "$sb" > "$R/start-branch"   # where "since this run's start" begins in the starting checkout
: > "$R/changed-repos"; : > "$R/moved"; : > "$R/own-commits"
echo "RUN DIR: $R  START: $start  BASE: $BASE"   # every later fence starts with R="<this RUN DIR>"
```

An UNKNOWN from any fence is never clean. Resolve it, and do not report success
over it.

---

## Special Handling: configuration repositories

**If your workspace includes a configuration repository — one holding slash commands and markdown files (for example the repo your workspace's `.claude` directory comes from) — treat it specially.**

- **DO NOT** run linting/formatting on this repo
- **DO NOT** move any markdown files from this repo
- **ONLY** commit and push changes at the end

This repo is handled separately in Phase 6 (Push All Repos). It is pushed only if
this run committed to it (Safety Rule 2).

---

### Phase 1: Clean Code

**Skip the configuration repository in this phase.**

**NOTE: Code formatting is NOT a concern.** Do NOT run black, isort, prettier, or any formatters.

Run the linting pipeline:

1. **Detect project type** from `pyproject.toml` or `package.json`

2. **Python projects**:
   ```bash
   poetry run ruff check . --fix
   poetry run mypy --package app  # Adjust package name
   ```

3. **Mypy iterative fixing**:
   - Run mypy, capture errors
   - Use parallel Task agents to fix in batches
   - Repeat until 0 errors
   - Common fixes:
     - `# type: ignore[arg-type]` - SQLAlchemy filters
     - `# type: ignore[assignment]` - Column types
     - `# type: ignore[unreachable]` - Runtime null checks
     - `param: str | None = None` - Explicit Optional

4. **JS/TS projects**:
   ```bash
   npm run lint:fix && npm run typecheck
   ```

---

### Phase 2: Organize Notes

**Skip the configuration repository in this phase.** Do not move any files from the config repo.

Move dev files to your workspace's dev-notes repository — the separate repo
your deployment keeps plans and working notes in. If your workspace has none,
leave the files where they are, skip this phase, and say so in the Final Report.

1. **Find files to move**: `PLAN*.md`, `TODO*.md`, `NOTES*.md`, `IMPLEMENTATION*.md`, temp scripts

2. **Never move**: `README.md`, `CLAUDE.md`, `CONTRIBUTING.md`, `CHANGELOG.md`, `LICENSE.md`

3. **Never touch**: Any files in the configuration repository (all markdown files are intentional)

4. **Move to**: `<dev-notes-repo>/{project}/docs/` (or `/scripts/`, `/tests/`), where `<dev-notes-repo>` is that repository's PRIMARY checkout under your workspace root (Safety Rule 1). Record each destination path, relative to that repository, as one line in `$R/moved`. Phase 5 commits exactly those paths and nothing else there (Safety Rule 3).

5. **Add date prefix** if not present: `YYYY-MM-DD-filename.md`

---

### Phase 3: Review Changes

1. **Run**: `git status` and `git diff --stat`

2. **Verify NOT staged**:
   - `CLAUDE.md`
   - `.env` files
   - Credentials/secrets

3. **Identify files that should NOT be in git**:
   - Large binary files (>.exe, .pkg, .pyz, .zip, .tar.gz over 50MB)
   - Build artifacts (build/, dist/, *.pyc, __pycache__/)
   - IDE/editor files (.idea/, .vscode/, *.swp)
   - OS files (.DS_Store, Thumbs.db)
   - Dependencies (node_modules/, .venv/, venv/)
   - Compiled outputs (*.o, *.so, *.dll)

   **For any such files found**:
   - Add patterns to the repo's `.gitignore` BEFORE committing
   - Use `git reset HEAD <file>` to unstage if already staged
   - Files should remain in the working directory but not be tracked

4. **Categorize changes** by type (feat/fix/refactor/style/docs/test/chore)

---

### Phase 4: Commit

**CRITICAL - NEVER INCLUDE**:
- "Generated with Claude"
- Any attribution beyond the harness trailers (no "generated by" lines in the
  subject or body)

**Trailers.** The harness ends every commit message with
`Co-Authored-By: <model> <noreply@anthropic.com>` and `Claude-Session: <url>`;
keep exactly those, and the per-clone `prepare-commit-msg` hook adds
`Session-Id:` and, when a name is set, `Session-Name:`. Aligned 2026-09-09 with
the harness rule; the old "no Co-Authored-By" line was a rule main's own
history had not followed. No repo may reject those trailers: the operator
retired the `no-claude-attribution` `commit-msg` pre-commit hook on 2026-09-25,
and served `git-operations` clause `commit-trailers-are-the-harness's` now says
so (a repo may still reject a "generated by" line in the subject or body). The
hook is being removed from `qontinui-mcp`, `qontinui-hal-mcp`, `qontinui-prm`
and `ui-bridge-mcp`, and `scripts/git-hooks-doctor.sh` flags any reintroduction as
`REJECTS_HARNESS_TRAILERS`.

**Commit format**:
```
<type>: <short summary>

Areas changed:
- Area 1: Description
- Area 2: Description
```

```bash
R="<the RUN DIR printed at the start of the run>"   # this run's own directory
{ [ -s "$R/start" ] && [ -s "$R/base" ] && START=$(cat "$R/start") && BASE=$(cat "$R/base"); } || { echo "UNKNOWN -- run directory $R is not initialised (Start of run): commit and push nothing"; exit 1; }
top=$(git rev-parse --show-toplevel) && head=$(git rev-parse HEAD) || { echo "record: UNKNOWN repo/HEAD -- do not commit"; exit 1; }
# `git add -A` is for your starting checkout only (Safety Rule 3).
[ "$top" = "$START" ] || { echo "REFUSE -- $top is not this run's starting checkout ($START): cd there"; exit 1; }
# The durable refusal record, in the repository's COMMON git dir (shared by every worktree).
unv="$(git rev-parse --path-format=absolute --git-common-dir)/clean-commit-unverified"
# Record the first-parent commits on this branch since the run started (or, after a rewind,
# not under the run's start) that are not this run's, so a later run does not ship them as
# "pre-run". Only while still on the run-start branch: another branch's commits are not ours to judge.
record_unowned() {
  local s sb hb list
  # Both operands are observed before they are compared: a failed read is never an equal empty string.
  s=$(cat "$R/start-head") && sb=$(cat "$R/start-branch") && [ -n "$sb" ] &&
    hb=$(git symbolic-ref HEAD 2>/dev/null) && [ "$hb" = "$sb" ] ||
    { echo "record: $top left its run-start branch -- nothing recorded; report it"; return 0; }
  if git merge-base --is-ancestor "$s" HEAD; then set -- "$s..HEAD"; else set -- HEAD --not "$s"; fi
  list=$(git rev-list --first-parent "$@") || { echo "record: FAILED to list commits since run start in $top -- report it"; return 0; }
  list=$(printf '%s\n' "$list" | grep -vxFf "$R/own-commits"); [ -n "$list" ] || return 0
  if printf '%s\n' "$list" >> "$unv"; then
    echo "record: $(printf '%s\n' "$list" | wc -l) commit(s) in $top that are not this run's recorded in $unv (no /clean-commit run pushes them)"
  else
    echo "record: FAILED to record commit(s) in $top that are not this run's in $unv -- report them:"; printf '  %s\n' "$list"
  fi
}
git add -A || { echo "record: UNKNOWN -- git add -A failed in $top: do not commit"; exit 1; }
# Snapshot what this run staged. The commit counts as this run's only if it carries exactly this
# tree, so a path a peer stages between here and the commit is caught, never shipped.
tree=$(git write-tree) || { echo "record: UNKNOWN index -- do not commit"; exit 1; }
# A merge in progress is committed even when its resolution changes nothing, so it is finished.
[ -e "$(git rev-parse --git-path MERGE_HEAD)" ] || [ "$tree" != "$(git rev-parse "HEAD^{tree}")" ] ||
  { grep -qxF -- "UNKNOWN $top" "$R/own-commits" &&
      { echo "nothing new to commit in $top; this run's earlier commit there was REFUSED, so nothing ships"; exit 1; }
    if [ -s "$R/own-commits" ] && git rev-list "$(cat "$R/start-head")..HEAD" 2>/dev/null | grep -qxFf "$R/own-commits"; then
      echo "nothing new to commit in $top; this run's earlier commit(s) there go to Phase 6"; exit 0; fi
    record_unowned
    # Unpushed = not on origin's default branch and not on this branch's own remote ref.
    pub=""; for ref in refs/remotes/origin/HEAD refs/remotes/origin/main "refs/remotes/origin/$(git symbolic-ref --short HEAD 2>/dev/null)"; do
      git show-ref -q --verify "$ref" && pub="$pub $ref"; done
    ahead=$(git rev-list --count HEAD --not $pub 2>/dev/null) && [ -n "$pub" ] || ahead="UNKNOWN"
    echo "nothing to commit in $top; this run pushes nothing there -- NOT PUSHED: $ahead commit(s) not on origin (report them: this run committed nothing there, so it does not push them)"; exit 0; }
# Safety Rule 2: record the repo and its pre-commit HEAD in the ledger (first commit only): <sha> <path>.
cut -d' ' -f2- "$R/changed-repos" | grep -qxF -- "$top" || printf '%s %s\n' "$head" "$top" >> "$R/changed-repos"
# Capture output so a pre-commit-hook *rejection* can be reported to coord's
# commit predict-verify loop (cooperative abort-report — see note below).
commit_out="$(git commit -m "$(cat <<'EOF'
<type>: <summary>

<body>
EOF
)" 2>&1)"; commit_rc=$?
printf '%s\n' "$commit_out"
# Record the commit as this run's only if its parent is the HEAD read above (else a peer
# interleaved) AND it carries the tree snapshotted above (else a peer staged in between).
if [ "$commit_rc" -eq 0 ]; then
  new=$(git rev-parse HEAD) && [ "$(git rev-parse "$new^" 2>/dev/null)" = "$head" ] &&
    [ "$(git rev-parse "$new^{tree}")" = "$tree" ] && printf '%s\n' "$new" >> "$R/own-commits" ||
    { printf 'UNKNOWN %s\n' "$top" >> "$R/own-commits"
      # Durable, per repository (the COMMON git dir, shared by every worktree of it): a
      # LATER run, from any checkout, must not ship this commit as "pre-run" either.
      # Every commit since the HEAD read above: this run's commit, and any a peer stacked on it.
      n0=$(cat "$unv" 2>/dev/null | wc -l)
      if [ -n "$new" ] && git rev-list "$head..$new" >> "$unv" && [ "$(wc -l < "$unv")" -gt "$n0" ]; then
        echo "UNKNOWN -- HEAD moved or the index changed around this commit in $top: no /clean-commit run will push it (recorded in $unv)"
      else
        echo "UNKNOWN -- HEAD moved or the index changed around this commit in $top: this run will not push it, but recording it in $unv FAILED -- report the sha so no later run ships it"
      fi
      # Name what differs, so a pre-commit hook that re-stages files can be told from a peer.
      git diff-tree -r --no-renames --name-only "$tree" "$new" 2>/dev/null | sed 's/^/  differs from the snapshot: /'
      record_unowned
      exit 1; }
fi
if [ "$commit_rc" -ne 0 ]; then
  # Forward WHY the commit was rejected to coord (best-effort, fail-open —
  # never blocks, never edits git). Then FIX the hook rejection and retry.
  # NEVER `--no-verify`: that bypasses both the hook AND the supervision signal.
  echo "commit failed in $top (rc=$commit_rc): nothing recorded as this run's -- fix the hook rejection and re-run this fence"
  record_unowned
  bash <workspace-root>/.claude/scripts/report-commit-abort.sh "$commit_out"
  exit 1
fi
# A peer commit under this run's verified commit is not this run's: record it now, in case
# the run stops before Phase 6.
record_unowned
```

> **When every `differs from the snapshot:` path is one this run staged**, a
> pre-commit hook rewrote it (lint-staged and formatters do). The commit is
> still NOT this run's by the fence, so the repo is not pushed. Report it as
> unshipped in the summary, naming those paths and the commit sha, and leave
> the push to a reviewer. Never append the sha to `own-commits` by hand, and
> never amend or `--no-verify` to make the trees match. The sha is also
> recorded in the repository's common git dir, shared by every worktree
> (`"$(git rev-parse --path-format=absolute --git-common-dir)/clean-commit-unverified"`),
> so no later `/clean-commit` run ships it as a pre-run commit either; only the
> reviewer who has inspected it removes that line. Phase 5 and `/improve-all`
> record their refusals in the same file. The record is best-effort across
> runs: it covers what a run saw and recorded (its refusals, and commits on its
> branch that were not its own), not a peer's commit made after the last run
> that looked. A line recorded wrongly (two runs in one checkout each record
> the other's commits) blocks that branch until a reviewer who has checked the
> commit deletes its line from the file by hand.

> **Cooperative abort-report (commit-action effect signatures §6.2).** A
> pre-commit hook can reject a commit (non-zero exit, no ref change), which the
> coord filesystem observer can't see — it would only infer a reasonless
> Failure after a settle-timeout. The `report-commit-abort.sh` call above is the
> committer cooperatively reporting its *own* rejection to
> `POST /coord/commits/abort`, so the declared commit signature resolves to a
> Failure-with-reason and a per-(repo,branch) oplog of hook rejections accrues.
> It is strictly best-effort and fail-open: it never changes your commit, never
> retries, and never affects exit status. It is **not** a substitute for fixing
> the rejection — investigate the hook output and retry; do not `--no-verify`.
>
> On machines with the **commit-abort wrapper** installed
> (plan `2026-06-06-commit-abort-wrapper`), the hook itself auto-reports rejections
> when gated on (`~/.qontinui/commit-abort-reporter.enabled` or
> `QONTINUI_COMMIT_ABORT_REPORTER_ENABLED`). The explicit call above is the
> universal fallback — it stays correct everywhere (a double report is
> harmless: same match keys, best-effort oplog), so keep it.

---

### Phase 5: Commit Dev Notes

If files were moved to the dev-notes repository, commit exactly the paths Phase 2
recorded in `$R/moved`. Any other dirty path there is NOT THIS RUN'S (Safety
Rule 3). List it, and leave it staged or unstaged exactly as you found it:
```bash
R="<the RUN DIR printed at the start of the run>"   # this run's own directory
{ [ -s "$R/start" ] && [ -s "$R/base" ] && START=$(cat "$R/start") && BASE=$(cat "$R/base"); } || { echo "UNKNOWN -- run directory $R is not initialised (Start of run): commit and push nothing"; exit 1; }
N="$BASE/<dev-notes-repo-dir>"
[ -d "$N/.git" ] || { echo "UNKNOWN -- $N is not a primary checkout under $BASE (Safety Rule 1): do not commit"; exit 1; }
[ -s "$R/moved" ] || { echo "nothing this run moved -- no dev-notes commit"; exit 0; }
cd "$N" || exit 1
head=$(git rev-parse HEAD) || { echo "record: UNKNOWN HEAD -- do not commit"; exit 1; }
cut -d' ' -f2- "$R/changed-repos" | grep -qxF -- "$N" || printf '%s %s\n' "$head" "$N" >> "$R/changed-repos"   # Safety Rule 2
git add --pathspec-from-file="$R/moved"
# Paths given to commit mean ONLY those are committed, even if a peer staged others.
git commit --pathspec-from-file="$R/moved" -m "docs: archive development notes from {project}" || { echo "commit failed: nothing recorded"; exit 1; }
# Record it as this run's only if its parent is the HEAD read above (else a peer interleaved).
new=$(git rev-parse HEAD) && [ "$(git rev-parse "$new^" 2>/dev/null)" = "$head" ] && printf '%s\n' "$new" >> "$R/own-commits" ||
  { printf 'UNKNOWN %s\n' "$N" >> "$R/own-commits"
    # Durable across runs and worktrees, as in Phase 4: no later /clean-commit ships it as pre-run.
    unv="$(git rev-parse --path-format=absolute --git-common-dir)/clean-commit-unverified"
    n0=$(cat "$unv" 2>/dev/null | wc -l)
    { [ -n "$new" ] && git rev-list "$head..$new" >> "$unv" && [ "$(wc -l < "$unv")" -gt "$n0" ]; } ||
      echo "  recording it in $unv FAILED -- report the sha"
    echo "UNKNOWN -- HEAD moved around this commit in $N: it will not be pushed"
    git status --porcelain -z --untracked-files=all | tr '\0' '\n' | sed "s/^/NOT THIS RUN'S (left as found): /"
    exit 1; }
git status --porcelain -z --untracked-files=all | tr '\0' '\n' | sed "s/^/NOT THIS RUN'S (left as found): /"
```

---

### Phase 6: Push All Repos

**Always push every repo this run committed to, and only those (Safety Rule 2)**:

1. **Resolve the repos to push from this run's ledger.** The ledger holds your
   starting checkout, plus the dev-notes and configuration repositories if this
   run committed there. Your starting checkout is pushable whatever its kind
   (Safety Rule 1), but only while its HEAD is the commit Phase 4 verified and
   every commit on the branch's first-parent line since this run's start there
   is in `$R/own-commits`: an `UNKNOWN` record for it, a HEAD missing from
   `$R/own-commits`, or any other commit on that line prints a SKIP and pushes
   nothing (a hook-rejected commit leaves the checkout in the ledger with no
   own commit, so it prints `SKIP -- HEAD is not a commit this run verified`;
   report it as nothing committed). It is also skipped when the checkout
   switched branch or was rewound since the run started, and when it carries a
   commit any `/clean-commit` or `/improve-all` run refused (a foreign commit
   this item finds is recorded the same way). Commits it held unpushed before
   the run ship with it, and item 1 prints their count; when that count is
   UNKNOWN it is not pushed. To bring `main` in, pull or merge it BEFORE the
   run starts, or start the merge with `git merge --no-ff --no-commit origin/main`, resolve
   every conflict (Phase 4's `git add -A` stages a file still holding conflict
   markers as resolved), and let Phase 4 commit it; a merge or fast-forward committed by hand after the
   run started puts commits on the branch's own line that are not this run's,
   so it is skipped as foreign. Any other ledger repo must be a primary checkout directly
   under the workspace root. It is skipped if its pre-run HEAD was
   already ahead of its upstream, because those commits are not this run's. It is
   also skipped if any commit on its first-parent line since this run's first
   commit there is not this run's. A commit counts as this run's only when it is listed in
   `$R/own-commits`; a `Session-Id:` trailer does not count, because sibling
   subagents share it. The fence then prints `SKIP -- foreign commit since run
   start`. The repo is also skipped if its checkout has moved, meaning it is off
   its default branch or this run's start is no longer an ancestor of HEAD. That
   prints `SKIP -- checkout moved since run start`:
     ```bash
     R="<the RUN DIR printed at the start of the run>"   # this run's own directory
     { [ -s "$R/start" ] && [ -s "$R/base" ] && START=$(cat "$R/start") && BASE=$(cat "$R/base"); } || { echo "UNKNOWN -- run directory $R is not initialised: push nothing"; exit 1; }
     L="$R/changed-repos"
     [ -f "$L" ] || { echo "UNKNOWN -- ledger $L missing: push nothing"; exit 1; }
     # First-parent commits in "$start..HEAD" of "$top" that are not this run's: ownership is $R/own-commits
     # ALONE, and an "UNKNOWN <path>" line there makes the repo unpushable. 1 = cannot read.
     foreign_since_start() {
       local revs c
       [ -f "$R/own-commits" ] || return 1
       grep -qxF -- "UNKNOWN $top" "$R/own-commits" && { echo "UNKNOWN-commit"; return 0; }
       # The branch's own line: every first-parent commit since start must be this run's. A
       # merge this run committed is on that line; what it brings in from another branch is not.
       revs=$(mktemp) && git -C "$top" rev-list --first-parent "$start..$h" > "$revs" || return 1
       while read -r c; do
         grep -qxF -- "$c" "$R/own-commits" || printf '%s\n' "$c"
       done < "$revs"
       rm -f "$revs"
     }
     # The remote refs a push of this branch does not re-ship: origin's default and its own.
     published_refs() {
       local ref
       for ref in refs/remotes/origin/HEAD refs/remotes/origin/main "refs/remotes/origin/${hb#refs/heads/}"; do
         git -C "$top" show-ref -q --verify "$ref" && printf '%s\n' "$ref"
       done
     }
     # Still on the default branch, with this run's start in HEAD's history.
     checkout_in_place() {
       local default
       default=$(git -C "$top" symbolic-ref refs/remotes/origin/HEAD 2>/dev/null | sed 's|^refs/remotes/origin/||'); default=${default:-main}
       [ "$hb" = "refs/heads/$default" ] && git -C "$top" merge-base --is-ancestor "$start" "$h"
     }
     # Every check below reads the branch ($hb) and its tip ($h) pinned ONCE per repo, and the
     # PUSH verdict records exactly those: item 2 pushes that sha, and only if HEAD has not moved.
     pin_head() {
       hb=$(git -C "$top" symbolic-ref HEAD 2>/dev/null) && h=$(git -C "$top" rev-parse --verify "$hb^{commit}") &&
         [ "$(git -C "$top" symbolic-ref HEAD 2>/dev/null)" = "$hb" ]
     }
     plan_push() {
       printf '%s\t%s\t%s\n' "$top" "$hb" "$h" >> "$R/push-plan"
       echo "$top: PUSH $hb @ $h"
     }
     : > "$R/push-plan"
     echo "ledger: $(wc -l < "$L") repo(s)"
     while read -r start top; do                   # ledger line: <pre-run HEAD> <repo path>
       pin_head || { echo "$top: SKIP -- UNKNOWN or detached HEAD; report, do not push"; continue; }
       if [ "$top" = "$START" ]; then
         echo "(this run's starting checkout)"
         # It ships only when every commit since this run's start there is one Phase 4
         # verified: an UNKNOWN record (a failed tree/parent check), a HEAD not in
         # own-commits, or any other commit in start..HEAD (a peer's, or an earlier
         # run's) is not pushed. Pre-run unpushed commits ride along and are counted.
         if [ ! -f "$R/own-commits" ] || grep -qxF -- "UNKNOWN $top" "$R/own-commits"; then
           echo "$top: SKIP -- UNKNOWN commit (tree/parent check failed or no record); report, do not push"; continue
         fi
         start=$(cat "$R/start-head" 2>/dev/null) && [ -n "$start" ] ||
           { echo "$top: SKIP -- UNKNOWN run-start HEAD; report, do not push"; continue; }
         # A commit any refusal recorded (clean-commit Phases 4-6, /improve-all) never ships as "pre-run".
         unv="$(git -C "$top" rev-parse --path-format=absolute --git-common-dir)/clean-commit-unverified" ||
           { echo "$top: SKIP -- UNKNOWN git dir; report, do not push"; continue; }
         if [ "$hb" != "$(cat "$R/start-branch" 2>/dev/null)" ]; then
           echo "$top: SKIP -- checkout switched branch since run start; report, do not push"; continue
         fi
         if ! git -C "$top" merge-base --is-ancestor "$start" "$h"; then
           # Rewound or rewritten on the same branch: what is on it now and not under the run's
           # start is not this run's. Record it so a later run does not ship it as "pre-run".
           new_revs=$(git -C "$top" rev-list --first-parent "$h" --not "$start" | grep -vxFf "$R/own-commits")
           if [ -z "$new_revs" ] || printf '%s\n' "$new_revs" >> "$unv"; then
             echo "$top: SKIP -- branch rewound or rewritten since run start (any new commits on it recorded in $unv); report, do not push"
           else
             echo "$top: SKIP -- branch rewound or rewritten since run start (recording its new commits in $unv FAILED: report them); report, do not push"
           fi
           continue
         fi
         if ! foreign=$(foreign_since_start); then
           echo "$top: SKIP -- UNKNOWN whether a foreign commit landed since run start; report, do not push"; continue
         elif [ -n "$foreign" ]; then
           # Record it (a HEAD that is not this run's lands here too), so a later run whose start
           # is past it does not ship it as "pre-run".
           if printf '%s\n' "$foreign" | grep -vx 'UNKNOWN-commit' >> "$unv"; then
             echo "$top: SKIP -- foreign commit since run start (recorded in $unv); report, do not push"
           else
             echo "$top: SKIP -- foreign commit since run start (recording it in $unv FAILED: report the shas); report, do not push"
           fi
           continue
         fi
         grep -qxF -- "$h" "$R/own-commits" ||
           { echo "$top: SKIP -- HEAD is not a commit this run verified; report, do not push"; continue; }
         unpushed=$(git -C "$top" rev-list "$h" --not $(published_refs)) ||
           { echo "$top: SKIP -- UNKNOWN unpushed set; report, do not push"; continue; }
         if [ -s "$unv" ] && printf '%s\n' "$unpushed" | grep -qxFf "$unv"; then
           echo "$top: SKIP -- carries a commit a /clean-commit or /improve-all refusal recorded (listed in $unv); report, do not push"; continue
         fi
         pub=$(published_refs); [ -n "$pub" ] && prior=$(git -C "$top" rev-list --count "$start" --not $pub 2>/dev/null) ||
           { echo "$top: SKIP -- UNKNOWN how many pre-run unpushed commits would ship (no origin ref to measure against); report, do not push"; continue; }
         echo "$top: carries $prior pre-run unpushed commit(s) with this run's"
         plan_push; continue
       fi
       if [ ! -d "$top/.git" ] || [ "$(dirname "$top")" != "$BASE" ]; then
         echo "$top: SKIP -- not a primary checkout directly under $BASE (Safety Rule 1)"; continue
       fi
       if ! checkout_in_place; then
         echo "$top: SKIP -- checkout moved since run start; report, do not push"; continue
       fi
       # No upstream yet (a new branch): measure against the remote default instead.
       if ! prior="$(git -C "$top" rev-list "@{u}..$start" 2>/dev/null)" &&
          ! prior="$(git -C "$top" rev-list "origin/HEAD..$start" 2>/dev/null)"; then
         echo "$top: SKIP -- UNKNOWN whether it held unpushed commits before this run; report, do not push"
       elif [ -n "$prior" ]; then
         echo "$top: SKIP -- held unpushed commits before this run; report, do not push"
       elif ! foreign=$(foreign_since_start); then
         echo "$top: SKIP -- UNKNOWN whether a foreign commit landed since run start; report, do not push"
       elif [ -n "$foreign" ]; then
         echo "$top: SKIP -- foreign commit since run start; report, do not push"
       else
         plan_push
       fi
     done < "$L"
     ```
   An empty ledger means this run committed nothing, so there is nothing to push;
   report any `NOT PUSHED` count Phase 4 printed.

2. **Push each repo listed `PUSH`, re-checked at the moment of the push.** Item 1's
   verdict is stale the moment it prints: a peer can commit or switch branch in
   between. So this fence pushes the exact sha item 1 verified, and only while
   HEAD is still that sha on that branch. Anything else prints `SKIP -- moved
   since the verdict` and pushes nothing for that repo:
```bash
R="<the RUN DIR printed at the start of the run>"   # this run's own directory
[ -f "$R/push-plan" ] || { echo "UNKNOWN -- no push plan at $R/push-plan (run item 1 first): push nothing"; exit 1; }
[ -s "$R/push-plan" ] || echo "push plan is empty: item 1 listed no repo PUSH, so nothing is pushed"
rc=0
while IFS=$'\t' read -r top branch sha; do   # branch is the full ref, refs/heads/<name>
  now=$(git -C "$top" rev-parse HEAD 2>/dev/null); on=$(git -C "$top" symbolic-ref HEAD 2>/dev/null)
  if [ "$now" != "$sha" ] || [ "$on" != "$branch" ]; then
    # Commits on that branch that are not under the verified sha are not this run's: record
    # them so no later run ships them as "pre-run" (only while still on that branch).
    if [ -n "$sha" ] && [ "$on" = "$branch" ]; then
      git -C "$top" rev-list --first-parent HEAD --not "$sha" | grep -vxFf "$R/own-commits" \
        >> "$(git -C "$top" rev-parse --path-format=absolute --git-common-dir)/clean-commit-unverified" || :
    fi
    echo "$top: SKIP -- moved since the verdict (verified $branch@$sha, now ${on:-?}@${now:-?}); re-run item 1"; rc=1; continue
  fi
  if [ -n "$top" ] && [ -n "$sha" ] && [ -n "$branch" ] && git -C "$top" push origin "$sha:$branch"; then echo "$top: PUSHED $branch @ $sha"; else echo "${top:-<blank plan line>}: PUSH FAILED or refused a blank plan field (item 3)"; rc=1; fi
done < "$R/push-plan"
exit $rc
```

> **Does a PR still carry this push?** Per repo: if `<branch>` (the PUSH line's
> full ref with `refs/heads/` stripped — `gh pr list --head` takes the short
> name and matches nothing given the full ref) has a PR, coord
> may already have landed it — `CLOSED`, `MERGED`, or still OPEN with its head
> on `origin/main` by content — and the push then succeeds while nothing carries
> it toward `main`. Shared checkouts are routinely parked on exactly such a
> branch. Decide it by
> `knowledge-base/qontinui-specific/coord-ff-lands.md` → "Pushing to a branch
> whose PR may already have landed": check before the push and again after it,
> and take that section's fresh-branch path when the PR carries nothing.

> **Fail-fast push.** A push that prints NOTHING for 30 s is a credential prompt
> you cannot see, never a slow network — do not wait, do not retry the bare
> command. Inside a runner session the runner already sets the full
> non-interactive posture, so a silent hang there is a BUG: kill it and report it
> (a coord finding, plus the dossier `git-push-hang-credential-helper`). Outside
> one, push with
> `GIT_TERMINAL_PROMPT=0 GIT_ASKPASS=/qontinui-runner/askpass-disabled git -c credential.helper= -c credential.helper='!gh auth git-credential' push …`
> — the empty helper MUST precede the gh helper, because git APPENDS credential
> helpers rather than replacing them. Detail:
> `knowledge-base/qontinui-specific/git-push-non-interactive.md`.

3. **Handle push failures**:
   - A non-fast-forward rejection (the remote moved): do NOT pull, merge or rebase
     inside the run. Item 1 then reads the integrated commits, this run's rewritten
     ones among them, as foreign, records them in `clean-commit-unverified`, and
     every later run refuses the branch. Publish the verified sha to a NEW branch
     (`git -C <repo> push origin <sha>:refs/heads/<new-branch>`), open a PR from
     it, and report it.
   - A large file blocks the push: report the repo as not pushed. A `.gitignore`
     entry does not remove the file from the commit that already holds it, and a
     commit made after Phase 4 is not one this run verified.
   - Any other failure: fix its cause without moving HEAD, then run items 1 and 2
     again. If that cannot be done, report the repo as not pushed.

---

### Final Report

Summarize:
- Linting results (before/after error counts)
- Files moved to dev-notes (with count)
- Commit details for each repo (hash, message summary)
- Push status for each repo (success/failed with reason)
