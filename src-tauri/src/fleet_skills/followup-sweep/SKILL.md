---
name: followup-sweep
description: "Sweep the open, anchored follow-up queue into ONE bounded, non-executable PR per repo (args: --tenant <uuid> [--repo <owner/name>] [--dry-run]); never merges. Also carries the checker it gates on: prove, file by file, whether a diff is NON-EXECUTABLE -- the check the follow-up sweep gates every batched fix on. Runs exec-equivalence.py: Python through coord's own non-executable-edit proof (POST /coord/exec-equivalence/python, plus client-side doctest, shebang and tool-directive refusals), Rust / TypeScript / JavaScript / shell through pinned tree-sitter grammars with comments removed (a Rust doc edit is inert only under a positive prose whitelist; tool directives stay executable), and every other file through the repo's declared code_paths (unknown whenever Rust source may include it opaquely). Answers non_executable | executable | unknown per file -- a missing grammar, an unreadable oracle or a silent coord is unknown, never non_executable. Exit 0 every file non_executable, 4 any executable, 5 any unknown and none executable, 2 no verdict."
user-invocable: true
---

# followup-sweep

Two parts: the sweep procedure (next section) and the checker it gates on
(`exec-equivalence.py`, documented from "The non-executable proof" below).

## The sweep: `/followup-sweep --tenant <uuid> [--repo <owner/name>] [--dry-run]`

Folds open, anchored follow-ups whose whole fix is non-executable into one
bounded PR per repo. It is a skill, not a command, so it ships in the runner's
`fleet_skills/` bundle and a coord-dispatched `run_skill followup-sweep` finds
it on every device. `--dry-run` runs steps 1-2 (it skips step 0's reconcile, which
writes) and prints each repo's batch and any `malformed` ids; it allocates and writes nothing. Selection and bounding are pure code:
`followup-sweep-select.py` (its test stays in the source repo beside it and is not part of the bundle). Never
merge: coord's merge train lands the PR.

Credentials: the runner proxy at `http://127.0.0.1:9876/plan-library/...` needs
the session's coord-mcp proxy nonce as `Authorization: Bearer`, staged in a
file (`-H @file`), never on argv. The web routes (`GET .../followups`) take a
coord device JWT. A session whose coord-mcp entry is a stdio shim stages its
nonce with `coord-mcp-shim.py --credential <f> --print-door <0600 file>` (the
credential-file read guard refuses only PRINTING the file, and names that door).
Web's own door is an alternative write route:
`https://api.qontinui.io/api/v1/plan-library/edges/<id>/resolution` and
`https://api.qontinui.io/api/v1/plan-library/edges/<id>/anchors`, with the coord
device JWT staged the same way. The routes take a device JWT that
carries `user_id` (`~/.qontinui/coord-device-jwt` does; the agent token
`/agents/allocate` mints does not and answers 401).

0. **Reconcile.** `POST http://127.0.0.1:9876/plan-library/followups/reconcile`
   as an in-session refresh; report its counts. (The scheduled reconcile is what
   closes follow-ups for every tenant; this only freshens the read.)
1. **Candidates.** For each repo, read its effective dial,
   `GET /coord/fleet-policy?domain=followup_sweep&repo=<r>`; a repo reading
   `off` is skipped, and so is one whose level cannot be read. Then read
   `GET /plan-library/followups?state=open&anchored=true`, following
   `next_cursor` until it is null and checking the count against the first page's
   `total` (a first-page read silently truncates), grouped by `anchors[].repo`; a follow-up anchored in several repos is skipped. Feed
   these to `followup-sweep-select.py` (one JSON document on stdin; a `--repo`
   filter goes in as that document's `"repo"` key, because the selector takes no
   flag other than `--bound-lines` and `--attempt`; a follow-up whose anchors are malformed comes
   back under `malformed`, never batched: leave it open and name it in the step 7
   report), which also skips any follow-up whose
   `size_class` is `plan_sized` (whoever set it) or is `small` with
   `size_class_source: sweep` (an earlier sweep already tried and reverted it).
   Unclassified follow-ups stay candidates: the sweep classifies on attempt.
2. **Collisions.** For each repo gather the paths in open PRs' diffs
   (`gh pr list` + `gh pr diff --name-only`) and the paths under live file
   claims (`coord_conflict_check`) and pass them as `open_pr_paths` /
   `claimed_paths`. A follow-up touching one is skipped. Globs are `fnmatchcase` (`*` also
   matches `/`) over git paths: the match is case-sensitive on every OS, so a glob
   that differs from a path only in case does not match it.
3. **Fix.** `allocate-worktree.sh --repo <repo> --intent "followup sweep"` (a fleet
   script that the runner bundle does not carry; resolve it from the fleet's config
   checkout, never from this skill's directory, and on a device with no such
   checkout use any isolated worktree off the repo's default branch). The sweep
   opens new PRs, so it declares no intake class: exit 13 (repo intake hold) means
   skip that repo and report it, never build it in another worktree. For
   each selected follow-up, in the selector's order (`trivial` first, whoever set
   the class, then the rest, oldest first within each):
   - if the issue is no longer present, record `already_fixed` with the commit
     `git log -L` names as the fix (`POST .../edges/<id>/resolution`);
   - otherwise make the fix, then run `exec-equivalence.py --json` on that
     follow-up's hunk alone, save the report, and run
     `followup-sweep-select.py --attempt <report.json>`. Its first word decides,
     in code (the checker classifies every `unknown` reason once, in
     `UNKNOWN_REASONS`, and carries it per file as `transient`):
     - `keep`: every file reads `non_executable`; the hunk stays.
     - `classify`: a file reads `executable`, or `unknown` for a DURABLE reason
       (`transient: false`, a fact about the repository such as
       `included_by_rust_opaque:` or `compile_time_reader:`). Revert the hunk
       and set `size_class` (`small` or `plan_sized`) with
       `size_class_source: sweep` through `PUT .../edges/<id>/anchors`. That PUT
       REPLACES the anchors, so read the follow-up first and send its existing
       `anchors` back with the class; an empty set would blank them.
     - `retry`: every file that is not `non_executable` reads `unknown` for a
       TRANSIENT reason (`transient: true`: coord did not answer, no grammar
       pack, no code_paths oracle -- a fact about this device or this moment).
       Revert the hunk, leave `size_class` untouched, and count the follow-up
       under `skipped-unknown`, so the next sweep tries it again.
     - exit 3 (no answer: the report is unreadable or malformed, including the
       checker's own exit 2 with no report) is handled as `retry`, and also
       stops the repo as below. Exit 2 is a usage error.

     **Stop early.** When the `--attempt` line carries a
     `checker_unavailable=<block>:<state>` field (a run-level health block of
     the report -- `tree_sitter.state`, `coord.credential.state` or
     `code_paths.state` -- reads unhealthy, or the oracle reads `declared` with
     `code_paths.complete: false`, a served glob the checker dropped, which
     a coord config fix repairs), apply its answer to this hunk, then
     skip the rest of that repo's follow-ups as "checker unavailable": do not
     attempt and revert each one. In a report with `code_paths.complete: false`
     the selector counts `code_paths_oracle_incomplete` as transient, so a hunk
     whose only cause it is answers `retry` and keeps its class; an executable
     file or another durable reason beside it still answers `classify`.
4. **Bounds.** At most 20 follow-ups (excluded and colliding rows are tested
   before the bound, so they never take a slot; the `trivial`-first order only
   decides which eligible rows fill it) and 400 changed lines per PR (feed the verified hunks, in order, to
   `followup-sweep-select.py --bound-lines`); one PR per repo per run; the PR's files
   are a subset of the included follow-ups' anchored paths plus the derived
   artifacts step 5 regenerates. A migration revision is admissible only when its hunk is itself
   `non_executable` (the Phase 1 verdict). It goes through step 3's `--attempt`
   like any hunk: an `executable` or DURABLE-`unknown` one is reclassified, and
   a TRANSIENT-`unknown` one is reverted with its `size_class` left untouched.
5. **Verify, all before the PR opens.**
   - Regenerate the repo's committed derived artifacts and commit them with the
     batch (qontinui-web: `python backend/scripts/export_openapi.py`, again with
     `--base`, then `npm run generate-api-types:local`), because framework
     docstrings are published into the committed OpenAPI snapshot.
   - `exec-equivalence.py` on the whole diff (derived artifacts excepted) exits 0.
   - An independent reviewer subagent receives each note and its hunk, without
     your reasoning, and confirms each hunk addresses its note. A rejected hunk
     is reverted and its follow-up left open.
6. **Open the PR** with one `Resolves-Followup: <edge_id>` line per included
   follow-up, move each to `fixing` (`POST .../edges/<id>/resolution`), and
   read each back. `fixed` is written later by coord's land record, never by
   the sweep.
7. **Report.** Post one coord finding with the per-repo counts, one bucket
   for every outcome the procedure can reach. The selector counts its own
   decisions (its `counts` blocks); report those numbers rather than recounting:
   - `examined` (selector), `folded` (in the opened PR), `already-fixed`,
     `reclassified` (step 3's `classify`);
   - `skipped-for-size-class` and `skipped-for-collision` (selector);
   - `skipped-for-bound`, naming the bound: `rows` for the 20-follow-up cap
     (the selector's `skipped-for-bound`) and `lines` for the 400-line cap
     (`--bound-lines`' `skipped-for-bound`);
   - `skipped-unknown` (step 3's `retry`, or no answer), `rejected-by-review`
     (step 5), `skipped-multi-repo` (the selector's top-level count);
   - `skipped-malformed` (the selector's top-level count), naming each id of
     its `malformed` list: those follow-ups stay open, never batched;
   - the repos skipped whole: for the dial (`repo_skips`, with its reason,
     counted as `repos-skipped-for-dial`), and as "checker unavailable" (step
     3), naming the health block that read unhealthy and how many follow-ups
     were left unattempted.

## The non-executable proof

The checker is the sweep's verification sidecar (that plan's design decision
D7). The sweep may batch a follow-up only when its whole fix is
non-executable, and that is decided **per file by this checker, never asserted
by a model**. The checker is complete on its own.

## Run it

Against two commits (pass a merge-base when the head is a branch):

```bash
python3 <path-to-this-skill-dir>/exec-equivalence.py --repo-root . --base "$(git merge-base origin/main HEAD)" --head HEAD
```

Against the working tree, judged as each of two commits would record it, with
the worse reading kept per path. One is `git add -A`'s: staged and unstaged
edits plus untracked files that are not ignored, each read whole as git would
store it, with end-of-line conversion and working-tree-encoding applied, so a
CRLF checkout compares as a commit would store it. A file `git rm --cached`
left on disk is read that way too, but only when it is not ignored; an ignored
one is judged as the deletion alone. The other commit is the index's: what is
staged, where the working tree no longer holds it. In both modes git
attributes that change what a checkout holds are fail-closed: a changed path
whose `filter` (git-lfs, git-crypt), `text`, `eol`, `crlf`,
`working-tree-encoding` or `ident` is set on any side, or differs between
sides, reads `unknown`; a change to any `.gitattributes` makes every path
`unknown`, and so does a non-empty `$GIT_DIR/info/attributes`,
`core.attributesFile` or system `$(prefix)/etc/gitattributes` (unless
`GIT_ATTR_NOSYSTEM`; on a git before 2.42, which cannot name the system file,
every path is `unknown`), none of which a diff shows. Replace refs, `GIT_ATTR_SOURCE` and
`attr.tree` are never honoured:

```bash
python3 <path-to-this-skill-dir>/exec-equivalence.py --repo-root . --base HEAD
```

Use `python` where `python3` is the Windows Store alias. Add `--json` for one
machine-readable document (each file also carries `transient`, the class of an
`unknown`'s reason; the line report is unchanged), and `--code-paths '["src/**"]'` to supply the repo's
code globs instead of reading them from coord.

Each changed path prints one line, `<verdict> TAB <path> TAB <reason>`, then a
summary: `EXEC_EQUIVALENCE verdict=... exit=... files=... base=... head=...`.
Provenance -- which coord, which credential and tenant, where code_paths came
from, the grammar pack's state -- goes to stderr.

| Exit | Meaning |
|---|---|
| 0 | every changed file is `non_executable` (also a diff with no changed file: the summary says `files=0`) |
| 4 | at least one file is `executable` |
| 5 | at least one file is `unknown`, none `executable` |
| 2 | usage, git or internal error, or `--help` -- no verdict |

## What each verdict means

- `non_executable` -- proven: the change cannot alter what the repo does.
- `executable` -- NOT proven inert: coord's proof refused it, a token changed,
  a doctest, a doc-comment code block or a tool directive changed, a Rust doc
  changed outside the prose whitelist (anything but consecutive `///` / `//!`
  lines of plain prose, on a listed item, outside macros, under inert
  attributes), or a code file was added, removed or re-moded. It may still be
  harmless; it is not batched.
- `unknown` -- no proof could be attempted: coord did not answer, the grammar
  pack is missing or at another version, the repo's code_paths are
  undeclared or unreadable, some Rust source names an include it cannot
  resolve to a plain literal path (in code, or anywhere in a comment, a
  string literal or the text of a file an include names), builds doc text
  it cannot read (a non-literal `doc = ..`, a macro-built attribute, an
  include handed to a macro) (`included_by_rust_opaque:`), or names another
  compile-time file reader (`compile_time_reader:`). Those last cases
  reach EVERY file otherwise judged non_executable, source files
  included, not only non-code ones -- so a repo that includes anywhere
  through the common `concat!(env!("CARGO_MANIFEST_DIR"), ..)` pattern gets
  `unknown` for every comment edit. Treat it exactly like `executable` for
  batching -- an `unknown` hunk is never batched -- and never report it as
  either; step 3 decides reclassification by the reason (`--json`'s
  `transient`: TRANSIENT is retried, DURABLE is reclassified).

## Requirements

- Python 3.9 or newer for the checker itself, and **3.10 or newer for the
  tree-sitter arms** (the pinned pack's wheel is `cp310-abi3`), plus `git` and `bash` (found by `lib/bash_resolve.py`,
  never Windows' WSL launcher) with `curl`, for the coord credential.
- `tree-sitter-language-pack` at the version pinned as `TREE_SITTER_PACK_PIN`
  in `exec-equivalence.py` (`python3 -m pip install tree-sitter-language-pack==0.13.0`).
  That release bundles its grammars; a later 1.x release downloads grammar
  libraries at first use, which a verifier must not do, and any other version
  reads `unknown`.
- A coord credential, staged by `lib/stage-coord-bearer.sh` through the
  tenant-proof library beside it: code_paths are read under the tenant PROVEN
  to own the repo's GitHub origin; the Python route is auth-only. Nothing is
  sent to a coord url that is neither https nor loopback.

The script header in `exec-equivalence.py` is the contract: every arm, every
refusal, the environment it reads (`EXEC_EQ_COORD_URL` is its fixture mode)
and the residuals a `non_executable` does not cover.
