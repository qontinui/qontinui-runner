# Verify Plan Status

Audit one or more plans against the source code to determine whether the plan
has been fully implemented, partially implemented, or not started — then stamp
a status block on the plan. Plans are stamped IN PLACE — never relocated.

## Arguments

- `$ARGUMENTS` — one of:
  - A plan file path (e.g. `plans/restate-port-part-c.md`) — verify just this one.
  - A directory path — verify every `.md` plan in that directory whose status
    is unknown (no `> **Status:` block at the top).
  - Empty — verify every plan in `$QONTINUI_PLANS_DIR` (see below) whose status is
    unknown. That can be the full corpus (hundreds of plans), so bound it explicitly
    if you only mean to spot-check. State the scope in the final report (e.g.
    "Verified N plans in `<dir>`") so a partial sweep never reads as a complete one.

## Plan directories

Plan paths resolve from one environment variable. The qontinui runner injects it
into agent sessions from its `paths.plans_dir` setting; a session launched outside
the runner will not have it.

<!-- plan-corpus:start -->
> **The DB is authoritative for reads; this directory is an AUTHORING surface**
> *(plan `2026-08-16-plan-corpus-authority-and-run-provenance`, D2/D3 — canonical
> statement in `CLAUDE.md` -> "Plan corpus authority").* Discovery, search and
> selection resolve against `agent.work_artifacts` behind qontinui-web; the
> shipped runner scanner flows filesystem edits INTO it. So:
>
> * **`$QONTINUI_PLANS_DIR` being unset is NOT an error and NOT a dead end.** It
>   is a supported configuration — a tenant may author entirely through the web
>   UI and own no plans directory at all. Resolve the plan from the corpus
>   instead of asking the operator to invent a path.
> * **A git repo holding the plans directory is an OPTIONAL export target as a
>   product matter**, never a requirement — no tenant needs a git repo to
>   author, vet or ship a plan. Which directory a deployment writes new plans
>   to is that deployment's own operating rule (its `CLAUDE.md`, where it has
>   one), not a product one.
> * **Read the corpus through these doors, in this order** *(plan
>   `2026-08-27-plan-corpus-read-path-is-dark` Phase 4)*:
>   1. **The runner door — no credential.**
>      `GET http://127.0.0.1:9876/plan-library/search?kind=plan&slug=<stem>`,
>      then `GET http://127.0.0.1:9876/plan-library/artifacts/<id>` for the body
>      on a runner build that carries it. The runner attaches its own device
>      JWT; the caller presents nothing. A non-2xx names the host the runner
>      dialled — that is the runner's configured web base, and the answer is an
>      observation about that base, never about the corpus.
>   2. **The git doors — no credential, no service; only where the plans
>      directory is a git checkout.** Resolve the repo that holds it and the
>      directory's path inside that repo:
>      `REPO=$(git -C "$QONTINUI_PLANS_DIR" rev-parse --show-toplevel)` and
>      `DIR=$(git -C "$QONTINUI_PLANS_DIR" rev-parse --show-prefix)` (ends in
>      `/`; empty when the plans directory is the repo root). When
>      `$QONTINUI_PLANS_DIR` is unset or EMPTY, do not run them at all —
>      `git -C ""` succeeds against whatever repo the shell stands in, so its
>      answer is not the plans repo. Unset, empty, or either command exiting
>      non-zero: there is no git door on this machine — that is an absent
>      door, not a miss. So is a plans directory git does not TRACK in
>      that repo (one sitting gitignored, or untracked, inside an unrelated
>      work tree): after the fetch below, an EMPTY
>      `ls-tree --name-only origin/main "${DIR:-.}"` is an absent door,
>      never a miss.
>      Otherwise `git -C "$REPO" show "origin/main:${DIR}<stem>.md"` for a
>      body, `git -C "$REPO" ls-tree --name-only origin/main "${DIR:-.}"` to
>      enumerate (substitute the remote's default branch throughout if it is
>      not `main`). Authoring layer only (a plan authored through the web UI is
>      invisible here), exact stem match, `origin/main` as of the last fetch —
>      so fetch first:
>      `git -C "$REPO" fetch origin +refs/heads/main:refs/remotes/origin/main`,
>      exit code read unpiped (a bare `fetch origin main` in a clone whose
>      refspec does not cover `main` exits 0 and moves only `FETCH_HEAD`).
>      When that fetch was skipped or exited non-zero, a git-door MISS is
>      UNKNOWN (the ref may predate the plan); a hit still shows the plan
>      reached `origin/main`, but its body may lag it.
>   3. **The deployed door — a coord DEVICE JWT.**
>      `https://api.qontinui.io/api/v1/plan-library?kind=plan&slug=<stem>`, bearer
>      staged off argv. `~/.qontinui/coord-device-jwt` carries the `user_id`
>      claim the route requires; the agent token `/agents/allocate` mints does
>      not. A per-box dev backend on loopback is not a discovery door;
>      whatever it answers is an observation about that process.
>
>   On every list result **check that the returned `slug` equals the stem** — a
>   backend predating the `slug` filter ignores the parameter and returns an
>   unfiltered page (`work_unit_slug=<stem>` is the older exact door; it is null
>   for a hand-`POST`ed row) — and **read `corpus_health`**: a `plan_count` far
>   below the `ls-tree` count is a FROZEN corpus, and the sentence to write is
>   that observation. An `ls-tree` count taken after a skipped or failed fetch
>   describes an older `origin/main`, not the current one: it can hide a frozen
>   corpus or suggest one that is not there, so record it as UNKNOWN.
>   Never `q=<stem>`: it matches title and body, not the slug.
> * **A zero is UNKNOWN until a count says otherwise.** The body sync that fills
>   `agent.work_artifacts` is a property of each writing device's runner build
>   (opt-in under `QONTINUI_PLAN_LIBRARY_SYNC=1` before plan
>   `2026-09-03-plan-library-write-door-nonce-authorized-and-body-sync-on-by-default`
>   Phase 3, on by default after it) and is gated per cycle on the tenant's
>   `plan_capture` dial, so a `200` carrying an empty list from a frozen corpus
>   is byte-identical to "no such plan". Record `corpus_health` (or the two
>   counts, with the fetch's exit status beside the `ls-tree` one) beside the
>   zero, and never write a cause for a door that did not
>   answer — settle one against a second independent instance first.
> * **The scan-root roll-up can make a miss UNKNOWN; it never proves a plan
>   absent.** `corpus_health.scan_roots.by_source_repo` (under `data` on the
>   runner door) has one roll-up per `source_repo` key: the
>   `<repo>/<dir relative to the repo root>` of a device's `paths.plans_dir`,
>   so a hit on `origin/main:${DIR}<stem>.md` in a checkout named `<repo>` has
>   the key `<repo>${DIR:+/${DIR%/}}` — the bare `<repo>` when the plans
>   directory is the repo root.
>   - **No git door found the file:** the roll-up has nothing to add; the miss
>     is UNKNOWN on its own unless it came after the door-2 fetch exited 0,
>     and even then it speaks for the authoring layer only.
>   - **A git door found it, and you read by `slug=<stem>`:** the miss is
>     UNKNOWN unless both hold: (a) the roll-up for the file's key reads
>     `state: measured` with `min_behind: 0` (its `min_behind_is_floor` is
>     then always `false`); (b) after a `git fetch`,
>     `git -C "$REPO" cat-file -e "<ref_sha>:${DIR}<stem>.md"` exits
>     0 (any other exit, including an object this clone lacks, is UNKNOWN).
>     Read `ref_sha` off any `scan_roots.rows[]` entry whose `device_id` is in
>     `least_behind_device_ids` (they share it); that row's own `state` may
>     read `unknown` with a `ref_stale:` detail, and the roll-up's verdict is
>     the one that counts. Everything else is UNKNOWN: no `corpus_health` or
>     no `scan_roots` (on `/candidates`, `corpus_health_unavailable_reason`
>     names why), `scan_roots.state: unknown` (`no_observation:` or
>     `read_failed:`), no roll-up for the key, an `unknown` roll-up,
>     `min_behind` above 0, or `cat-file` failing.
>   - **Any other read** — `/candidates`, or a `status`, `q`,
>     `work_unit_slug`, `repo`, `intent_ref` or `since` filter — stays
>     UNKNOWN whatever the roll-up says: any writer can replace a row's body
>     or its metadata (`status`, `work_unit_slug`, `repos`, ...) without the
>     file changing, and nothing puts the file's values back until a scanner
>     re-sends it (a runner start or scan-loop restart, a change to its plans,
>     archive or prompts dir, or a `qontinui-pr plan-library-backfill` run).
>   - **Even when (a) and (b) hold,** the roll-up only stops adding doubt; the
>     miss is no stronger than the doors that produced it. The reading can be
>     up to ~45 min old when you read it (plus one reconcile tick), and the
>     ref it counted against can have been fetched up to 6 h before that
>     reading. It establishes neither that the working tree the body sync
>     scans still held the plan (a commit of its own or uncommitted work can
>     remove it) nor that the sync wrote it under `kind=plan`: a push not yet
>     made; a paused or failing sync; a runner that stopped, or a capture dial
>     shut, within the last 45 min; a file its scan skips (no line whose first
>     non-blank character is `#` and no `> **Status:` stamp, or unreadable,
>     including not UTF-8); a kind fork, which writes nothing; or a row whose
>     kind another write moved away from `plan`, locked or not (retry with
>     `slug=<stem>` and no `kind`).
>   - **Never measured:** `min_behind` counts default-branch commits, never
>     missing plans. The archive and prompts scan roots have no reading, and
>     neither does a writer that posts none: e.g. the web UI, a hand `POST`,
>     the runner's write door, `qontinui-pr plan-library-backfill`, a
>     secondary or temp runner instance, a runner build predating the report.
> * **The cache is one line.** A local plan cache exists only where your
>   deployment provides one; where its renderer cannot run on this machine it
>   is INOPERATIVE, not a degraded arm. When you read
>   `$QONTINUI_PLAN_CACHE_DIR/PLANS-CACHE.md`,
>   say so and quote its `Rendered:` stamp with the `api_base` beside it and
>   its `Last attempt:` line; stale or absent is UNKNOWN, never empty.
<!-- plan-corpus:end -->

- **`$QONTINUI_PLANS_DIR`** — the directory plans live in. **If it is unset, ask the
  user once where plans live, or DISCOVER one: from the workspace root,
  `ls -d plans */plans 2>/dev/null` and use the directory that actually exists** — say
  which, and ask when it finds none or more than one. Never fall back to a directory
  you have not confirmed is there; a named fallback fails silently on every machine
  that does not have it. Never assume an absolute
  path from another machine. It holds shipped and unshipped plans alike — status comes
  from the stamp, never from the directory.
- **Suite directories** — a multi-plan suite lives in its own directory *beside*
  `$QONTINUI_PLANS_DIR` (`$QONTINUI_PLANS_DIR/../<plan-dir>/`), with an optional
  `00-index.md`.

Neither directory has to be inside a git repo. Where this skill commits status edits
(§6) it first checks `git -C "<dir>" rev-parse --is-inside-work-tree`; when that fails,
the stamped files on disk are the whole ritual.

## Status block convention

A plan declares its state with a status block at the top:

```markdown
> **Status: SHIPPED <YYYY-MM-DD>.** <summary + commit SHAs>.
```

or `Status: SUPERSEDED by <other-plan>` / `Status: OBSOLETE`, or a partial /
not-started verdict appended to a lifecycle word (`Status: VETTED <date> —
partial: …`, `Status: DRAFT <date> — not started …`; §5 has the templates).
The lead word is always a lifecycle word — never `PARTIAL` or `NOT STARTED`.

## Instructions

### 1. Inventory the targets

Resolve `$ARGUMENTS` to a list of plan files. For each file, read its first
~80 lines to extract:

- **Title** (H1).
- **Existing status block** if any (skip already-stamped plans).
- **`Depends-On:` field** (optional) — see [Depends-On lookup](#depends-on-lookup) below.
- **Acceptance criteria** — the plan's own "Definition of done", phase
  acceptance gates, "Files to add/modify" lists, "Migrations" sections.
  These are the verifiable claims you'll check against the code.

Skip plans that already have a `> **Status:` block — those have been triaged.
List them in your final report so the user can spot any whose status drifted.

#### Depends-On lookup

A plan MAY declare upstream dependencies inline in its status block
using a `Depends-On:` suffix — in any stamp shape (blockquoted, plain
`**Status:** X`, or list-form `- **Depends-On**: <stem>`):

```markdown
> **Status: VETTED 2026-05-21.** <summary>. Depends-On: 2026-05-20-default-tenant-propagation, 2026-05-19-some-other-plan.
```

Read the stems, and each dependency's lifecycle word, through the stamp
parse owner (`_status-writers.md`) — the same reader `/vet-plan` and
`/implement-plan` call:

```bash
stamp_reader=<workspace-root>/qontinui-claude-config/scripts/lint-plan-status.py
if [ -r "$stamp_reader" ] && command -v python3 >/dev/null; then
  python3 "$stamp_reader" --depends-on "<plan path>"   # one stem per line
  python3 "$stamp_reader" --stamp "<dep plan path>"    # <TOKEN>\t<block>, per dep
fi
```

`--depends-on` exit 0 prints the stems (none is the common case); exit 3
means the plan's window holds no status stamp — UNKNOWN, report it, never
read it as "no dependencies". `--stamp` prints the dependency's lifecycle
word as its TOKEN (`SHIPPED`, `IN PROGRESS`, …) from any stamp shape; its
exit 3 is UNKNOWN too — record the dep as `UNKNOWN (no status stamp)` and
surface it, never as `DRAFT`. Any other exit from either is no answer;
apply the fallback rule below by hand, as you do where the script or
`python3` is absent.

Fallback rule (what `--depends-on` implements):

1. Locate the HEADER REGION: start at the first body status stamp (a
   frontmatter `status:` key only when there is none) — any shape, within
   the first 60 lines — and take every PHYSICAL line from it down to, not
   including, the first `##`-level heading (or line 60, whichever comes
   first). Strip `>` and `**` markers per line, and find EVERY
   case-sensitive `Depends-On:` occurrence in that region — the headline
   sentence, a trailing `History:` / re-vet line, or a
   `- **Depends-On**: <stem>` metadata line below the stamp's own block.
   A `Depends-On:` below the first `##` heading is body prose and is never
   read.
2. For each occurrence, consider only the remainder of that PHYSICAL line
   — never the following blockquote lines or paragraphs, which may name
   unrelated plans in prose.
3. Within that line, keep only date-prefixed plan-stem-shaped tokens
   (`YYYY-MM-DD-<kebab-slug>`, e.g. `2026-06-02-some-plan`). Prose, bare
   dates (`2026-05-21.`), and trailing punctuation never produce tokens
   — a stem requires at least one `-word` segment after the date. A token
   joined to a word character or `-` on either side
   (`2026-06-02-fix-API-thing`, `x2026-06-02-fix`) is no stem — reject it
   whole, never truncate. Each token is a bare plan **stem** — no `.md`
   extension, no path.
4. Union the stems across all occurrences, deduped, order-preserving.

   (A naive first-occurrence + split-on-commas parse mis-handled real
   status blocks whose prose contained a second `Depends-On:` or commas —
   it produced phantom missing-dep aborts.)

For each dep stem, resolve to a plan file using the [Plan stem resolution
chain](#plan-stem-resolution-chain) below. Capture each dep's status — the
`--stamp` TOKEN above, or, where the script is absent or gave no answer,
the lifecycle word of the dep file's first body stamp (a frontmatter
`status:` only when there is none) read by hand — one of `DRAFT`, `VETTED`,
`IN PROGRESS`, `SHIPPED`, `PARTIAL`, `NOT STARTED`, `SUPERSEDED`,
`OBSOLETE` (`PARTIAL` / `NOT STARTED` are legacy lead words — no writer emits
them now, but other plan directories may still carry them; a dep stamped
`VETTED <date> — partial: …` reads as `VETTED`). If the dep file can't be found in either
directory, record the dep as `MISSING (no plan file)` and surface it as a
drifted-status item in the final report.

A plan without a `Depends-On:` field is the common case — proceed with no
dep checks.

#### Plan stem resolution chain

To turn a bare stem (e.g. `2026-05-20-default-tenant-propagation`) into a
plan file path:

1. Try `$QONTINUI_PLANS_DIR/<stem>.md`.
2. If that doesn't exist, check the suite dirs beside it
   (`$QONTINUI_PLANS_DIR/../<plan-dir>/`).
3. If still unresolved, report `MISSING`.

Use `Read` (with the explicit absolute path; a `Read` failure is the
not-found signal) or `Glob` (`$QONTINUI_PLANS_DIR/<stem>.md`) to check.

### 2. Build a verification checklist per plan

For each plan, extract a small set (5–15) of verifiable claims. Examples by claim type:

- **"Files to add" or "New module"** → use Glob/Read to confirm the file exists
  and has the structure described.
- **"Migration vN"** → grep `MIGRATIONS` in `database/pg/mod.rs` for the version
  number; check `schema.pg.sql` for the same DDL.
- **"New endpoint POST /foo/bar"** → grep `mcp` modules for the route
  registration; confirm a handler function exists.
- **"New slash command /foo"** → confirm `.claude/commands/foo.md` exists.
- **"New Tauri command foo"** → grep the `ipc_group!` list in the module that
  defines `foo` for the symbol, and confirm that module has its
  `ipc_registry::GROUPS` entry (`src-tauri/src/ipc_registry.rs`). On a runner
  ref predating plan `2026-10-02-split-run-app-invoke-handler` the commands are
  still in `main.rs`'s central `generate_handler!` — grep there too.
- **"New React component Foo.tsx"** → confirm the file exists and is mounted
  in a parent component.
- **"Phase N — Foundation: ..."** → check the phase's "Definition of done"
  bullet list, treating each bullet as a sub-claim.

Do NOT require behavioral runtime checks — that's `/manual-test`'s job. This
skill verifies code-level shipment, not runtime correctness.

### 3. Verify each claim

For each claim, run the cheapest possible check that confirms or denies it:

- Glob for files mentioned by path.
- Grep for symbol names, route strings, migration version numbers, table names.
- Read 10–30 lines around any hit to confirm the structure matches what the
  plan describes.
- Cross-reference with `git log --oneline -- <path>` if you need to identify
  the commit that landed the change.

If a plan references commits in its body (e.g. "shipped in 879c36bb4"),
confirm the SHA exists with `git rev-parse 879c36bb4 2>/dev/null` and is
in the current branch's history with `git merge-base --is-ancestor 879c36bb4 HEAD`.

> **Canonical "is it shipped / landed?" check — ask coord, not a local tree.**
> Before deciding a plan or PR has (or hasn't) landed, read coord's derived
> delivery. **There are two doors, and which one you can open depends on your
> principal.**
>
> - **The agent door, and the one this skill's case-1 guard reads for every
>   principal:**
>   `coord_work_unit_list_citations(<stem>)` → `.delivery` (HTTP twin
>   `GET /coord/agent-work-units/<stem>/citations`, device or agent JWT). It is
>   coord's own delivery reduction over the plan's PR citations: `shipped`,
>   `evidence_complete`, `evidence_gaps`, `phases_declared_indices`,
>   `phases_delivered`, `phases_attested`, `phase_attestations`,
>   `phases_complete_scope` and `phases_remaining`, with each citation's merged-state
>   observed against **origin**. Read it through `/vet-plan` §0.25's arm table,
>   in that table's order (4, 3, 2, 1, 5, then 6). §5 "Settling case 1" below
>   says which arm lets this skill write. When it reads arm 2 because
>   `evidence_gaps` names a stale or never-observed citation, run
>   `coord_work_unit_refresh_citations(<stem>)` once and read the `delivery` it
>   returns (§5 "Settling case 1" says when that answer counts). That door is
>   the write-through read devices are granted for exactly this case. An
>   agent-minted (bootstrap) credential is refused it. That refusal leaves the
>   arm-2 read standing as UNKNOWN. It is never a verdict, and never permission
>   to write.
> - **The operator door:** the **`coord_query_delivery`** twin tool (HTTP:
>   `GET /coord/twin/delivery/verdict?work_unit_slug=<stem>` on the SSO surface;
>   `plan_slug` is a deprecated alias of that parameter). coord withholds it from
>   device and agent principals on purpose (`TWIN_QUERY_TOOLS_WITHHELD` in
>   qontinui-coord `agent_tool_access.rs`). Its HTTP twin answers a device JWT
>   `401 invalid operator token`. So an agent session uses the door above. A
>   refusal here is a fact about your principal, never about the plan.
>   `coord_query_delivery` returns a `DriftVerdict` (`instance="delivery"`)
>   that joins the plan's lifecycle status ⋈ its cited PRs' merged-state
>   (observed against **origin**, not your checkout) ⋈ best-effort deploy
>   state — **with `staleness_seconds`**, so a stale answer is visibly stale.
>   Read `components.status`, `components.prs[]` (`{repo,pr,merged}`),
>   `components.all_merged`, `drift_class` and `drift_subclass`
>   (`delivery:shipped_but_unmerged` = stamped shipped but a cited PR is still
>   open; `delivery:merged_but_unstamped` = PRs merged under a not-yet-shipped
>   plan).
>
> NEVER judge landed-state from a local working tree — a local tree can be
> days stale (the 2026-06-15 stale-checkout incident this check was built to
> prevent; pair with the `fetch-origin-before-judging-landed-state` lesson).
> Both doors observe origin, so you don't have to fetch and guess. The local
> `git` checks above remain valid for locating *which commit* implements a
> claim once coord's delivery read confirms it landed. For this skill's
> `SHIPPED` write, only the agent door's arm 1 confirms it (§5). The git checks
> are not the authority on *whether* it landed.

For plans that span multiple repos (a plan may touch several application repos,
the agent config, and the plans repository itself), check each repo's
log independently.

### 4. Categorize the plan

Based on the verification, place each plan in one of:

- **SHIPPED** — every claim verified; no open phase, no missing file/symbol/endpoint.
  Then read the plan's `## Done when` (below) to choose between bare `SHIPPED`
  and `SHIPPED — UNCONFIRMED (<claim ids>)`.
- **PARTIAL** — some claims verified, some missing. Note which.
- **NOT STARTED** — zero claims verified. The plan is still aspirational.

  `PARTIAL` and `NOT STARTED` are verdict *names* only — neither is ever
  stamped as the lead word of a status block. §5 appends them to a lifecycle
  word (`VETTED` or `DRAFT`, by the `<LW>` rule there).
- **SUPERSEDED** — the plan's body says it's superseded by another plan, OR
  the work is in main but not via the path the plan describes (a different
  approach landed). Cite the superseding artifact.
- **OBSOLETE** — the work is no longer applicable (technology removed,
  feature cancelled, etc.). The body usually says so explicitly.

  A plan whose route-around `History:` line owes work, or names an OPEN PR
  in any of its `work products:`, `owed for`, `route-around opened as` or
  `superseded successors:` segments, cannot take either terminal word until
  status-guard rule 6 releases it.
  This skill is the ONE executor of rule 6's two exits for these verdicts:
  **inherit** for a `SUPERSEDED` plan whose superseding plan is non-terminal
  (every open PR the line names moves to it as `owed for`, and this plan's
  line names them in `route-around transferred to <stem>: …`), and **close** for `OBSOLETE`, or
  for `SUPERSEDED` by landed work (a merged PR or a `SHIPPED` plan) with no
  non-terminal plan to inherit the line, under
  `git-operations` `an-obsolete-plans-owed-predecessor-is-closed`. Rule 6's
  discharge and reclassify exits run first, and when a non-terminal inheritor
  exists, inherit is the only exit and nothing is closed. Every other
  writer, `/implement-plan` included, only holds and reports
  `rule-6 exit available: run /verify-plan-status <stem>`. If neither exit
  completes, write the `— partial` verdict stamp (the PARTIAL form in §5) and
  report the hold.
- **IN FLIGHT — guard held** — the plan is stamped `IN PROGRESS` and §5's
  conditional guard refused the overwrite (case 3, a live peer; or the
  unidentified default). This is a **refusal, not a verdict**: you did not
  verify the plan this pass, and you must not report it as `NOT STARTED`
  merely because you found no evidence — that is the laundering the guard
  exists to stop.

### 5. Stamp a status block

For each plan, edit the .md to insert a status block immediately below
the H1:

```markdown
# <Plan Title>

> **Status: SHIPPED <YYYY-MM-DD>.** <1–3 line summary of what's live>.
> Commits: <repo>@<sha> (<short msg>); <repo>@<sha> (...).
> [Followup file: <relative path> if any.]

<rest of plan body unchanged>
```

For a PARTIAL verdict:
```markdown
> **Status: <LW> <YYYY-MM-DD> — partial: Phase <Z> open (<one-sentence reason>); Phases <X>, <Y> shipped (commits <sha>, <sha>) (verified <YYYY-MM-DD>).** <Followup ptr if any.>
```

For a NOT STARTED verdict:
```markdown
> **Status: <LW> <YYYY-MM-DD> — not started (verified <YYYY-MM-DD>).** No
> source-code evidence of any acceptance criterion. <Why it might still be
> worth doing OR why it's stale — one sentence either way.>
```

**The verdict is appended to a lifecycle word, never used as one.** `PARTIAL`
and `NOT STARTED` are not in `plan-discipline`'s vocabulary: the runner's plan
adapter pushes the stamp's first token to coord, where both land as
off-vocabulary statuses. The `<LW>` (lifecycle word) rule:

- **`<LW>` is `VETTED` ONLY when the stamp being replaced led with `VETTED`;
  otherwise it is `DRAFT`.** `vetted` is an Attested status in coord, and an
  adapter push coord refuses with a 403 retires the slug for the whole runner
  process. The legacy `PARTIAL` / `NOT STARTED` lead words were Free, so
  writing `VETTED` over an `IN PROGRESS`, a `SHIPPED` over-claim, a `DRAFT`, a
  legacy `PARTIAL` or an unstamped plan would add an attested push the old
  spelling never made. Never upgrade the lifecycle word.
- **When `<LW>` is `VETTED`, carry the replaced block's `> Vetted-by:` …
  `> Independence:` lines verbatim** as the last lines of the new block, after
  any `History:` line (where `/vet-plan` §5 and `/implement-plan` Step 0.5 put
  them; Step 0.5 reads them).
- **Never write "in progress" in the headline.** `/vet-imp-sweep` reads any
  `IN PROGRESS` in the headline as ownership by a live session. Say "open" or
  "remains" instead.
- The `IN PROGRESS` guard below is unchanged: a guarded `IN PROGRESS` is never
  overwritten by either form.

For SUPERSEDED / OBSOLETE: cite the replacement or the reason, and, when the block still owes route-around work, the rule 6 exit you took (the inheritor stem, or the PRs you closed) or the hold you kept.

**A SHIPPED verdict reads the plan's `## Done when` before it is written**
(roster rule: `.claude/commands/_status-writers.md` → "The `Done when` rule").
"Every claim verified live in code" is this skill's evidence that the code
LANDED; the plan's `## Done when` says what it was FOR, as claims coord
re-verdicts itself. Read every claim the section names — cited
`domain_spec/<name>#<claim_id>` and the `claim:` ids of any appended probe blocks —
from the served `claims[]` (`coord_get_prompt_document`):

- all `confirmed` → the SHIPPED block above, plus one line
  `Done when: <claim id> confirmed @<observed_at>; …`;
- any `unknown` / `contradicted` / absent from the served array / unreadable →
  ```markdown
  > **Status: SHIPPED — UNCONFIRMED (<those claim ids>) <YYYY-MM-DD>.** <1–3
  > line summary of what's live>. Done when: <claim id> <state> @<observed_at>; …
  > Commits: <repo>@<sha> (<short msg>); …
  ```
- `Done when: no claim — <reason>`, or no such section (a plan predating the
  template) → bare SHIPPED, quoting the escape or saying `no Done-when section`.
- a section that is present but unparseable — no claim bullet and no escape
  line → `SHIPPED — UNCONFIRMED (done-when-unparseable)`, in the UNCONFIRMED
  block above with `Done when: unparseable` in place of the claim list.

An existing `SHIPPED — UNCONFIRMED (…)` stamp is rewritten to bare `SHIPPED`
only when every named claim now reads `confirmed`; the claims alone never move
it to a partial or not-started verdict — the code landed. The runner normalises the
qualified stamp to `shipped`; the qualifier is for the human reader.

#### Single-stamp invariant — read before stamping

A plan must have **exactly one** `> **Status:` blockquote between the H1
and the body. Before writing your stamp:

0. The invariant governs `> **Status:` blockquotes only. A bare
   `**Difficulty:** <level>` line is not a blockquote and not a status
   declaration: leave it exactly where it is, together with the reason clause
   it carries on the same line. (`/create-plan` and `/vet-plan` §5 write it
   above the first sub-H1 heading, and the difficulty rubric reads it only
   there — moving or deleting it silently reverts the plan to its computed
   rating.)
1. Read the top of the plan **from `origin/main`, not from the local file**,
   when the plan directory is inside a git repo:
   `TOP="$(git -C "$QONTINUI_PLANS_DIR" rev-parse --show-toplevel)"`, then
   `git -C "$TOP" fetch -q origin +refs/heads/main:refs/remotes/origin/main`
   (exit status read unpiped — a failed fetch is a STOP for this plan), then
   record `BASED_ON=$(git -C "$TOP" rev-parse -q --verify
   "refs/remotes/origin/main:<repo-relative path>")` for this path and read the block from
   `git -C "$TOP" cat-file -p "$BASED_ON"`. `$QONTINUI_PLANS_DIR` usually names
   a shared checkout that can be thousands of commits behind, and a guard run
   against its copy never sees a peer's newer `IN PROGRESS`. Make your edits on
   a private scratch copy of that blob (`mktemp -d`), never over the shared
   checkout's file, which may hold a peer's uncommitted edit [policy:
   `git-operations` `shared-checkout-route-around`]; Step 6 publishes the
   scratch copy with `--based-on "$BASED_ON"`. Record one line per plan —
   `<repo-relative path> <BASED_ON> <scratch copy>` — in a private list file
   (`new` in place of the blob for a path origin does not hold). Identify EVERY top-of-file blockquote that
   asserts a status, lifecycle state, or verification date — lines
   starting `> **Status:`, `> **Edit YYYY-MM-DD —`, or `> **Update:`
   all count. **Record verbatim any block reading `IN PROGRESS`** — its
   token, its date and its session marker — before you touch anything.
   This step is the last point at which that marker is guaranteed
   readable, and the guard below cannot discriminate anything without it.
2. Use `Edit` to **delete every existing status-adjacent blockquote** —
   even if a different skill wrote it (`/vet-plan` writes `VETTED`;
   `/implement-plan` writes `IN PROGRESS` / `SHIPPED`). Yours replaces
   all of them. **One exception: a block reading `IN PROGRESS` is not
   yours to delete until the conditional guard below has cleared it** —
   see "Overwriting `IN PROGRESS`".
3. Then `Edit` again to insert your single new `> **Status:` block.
4. If folding in history is useful (e.g., the plan was previously
   stamped `VETTED` and your verify pass found it still
   not started), include that in **one trailing line inside your
   new block**, prefixed `History:` or `Previously:`. Never as a
   sibling blockquote. The route-around `History:` line that item 4b carries is the one permitted
   second `History:` line: keep it verbatim beside your trailing line (a
   takeover trail included), never merged into it.
4b. **Carry every route-around `History:` line verbatim**, whatever its head
   (`adopted from …; work products: …; route-around owed`, `[adopted from …;
   ][work products: …; ]route-around opened as <owner/repo>#P`, `inherited from <source stem>`,
   `route-around discharged: …` or `route-around transferred to <stem>: …`)
   and every segment it carries (`work products:`, `owed for`, `superseded successors:`,
   `inherited from`, `route-around discharged:`, `prior art:`, `gates:`),
   whatever
   lifecycle word you write. A plan carries at most one such line: an
   adopting run takes an inherited line as its own, and rule 6's inherit exit
   inserts its segments into a line already there, each at its place in the
   segment order (`/implement-plan` Step 4.5b item 5). It is the case-2c hand-off `/implement-plan`
   Step 0.5's route-around check reads, so folding history is NOT optional
   for it: dropping it strands the route-around. It is changed only by `/implement-plan` (its route-around check, and Step 4.5b item 5's transition, which rewrites the head and keeps every other segment, and Step 6), by this skill taking status-guard rule 6's exits (it is their one executor), or retired by status-guard rule 6.
5. **Carry the `**Area:**`, `Initiative-Item:` and `Depends-On:`
   declarations.** If any block you are replacing (item 2 deletes every
   status-adjacent blockquote, not only the Status one) carries an
   `Area:` declaration (`` > **Area:** `<area>` ``, or a line-leading plain
   `Area:`), an `Initiative-Item:` line or a
   `Depends-On:` declaration, carry each verbatim into your new block —
   `Depends-On:` as the suffix of your new `> **Status:` line, with its stems
   on the same physical line as the key (the scanner reads only the rest of
   that line, so a re-wrap that pushes them onto the next `>` line drops
   them), and `**Area:**` / `Initiative-Item:` each as a `>` line
   (conventionally directly under the Status line). Each must sit on or
   below the `> **Status:` line inside that same blockquote, with no blank
   line or non-`>` line in between — a `>` line above the Status line is not
   read — and never in a sibling blockquote. The runner's plan scanner reads
   all three only from this status blockquote, into `metadata.area`,
   `metadata.initiative_item` and `metadata.depends_on`, and its next push
   writes what it parsed (every active-directory push is a `metadata` merge
   patch in which an undeclared `area` or `initiative_item` is sent as
   `null`, a delete, and an undeclared `depends_on` as `[]`), so a stamp
   that drops any of them erases it from the work unit's `metadata` on the
   next scan. For `Depends-On:` that is worse than a clean erase: the runner
   skips the dependency-edge write for an empty set, so edge rows written
   earlier survive and coord goes on enforcing a dependency the plan no
   longer shows.

When `/verify-plan-status` finds existing stamps that disagree with
what you'd verify (e.g. a plan stamped `VETTED` whose acceptance
criteria still aren't shipped), consolidate: keep the lifecycle word in the heading and append the
verdict, using the §5 template and its `<LW>` rule (`Status: VETTED
<date> — not started (verified <date>).` when the replaced stamp led with
`VETTED`, else `Status: DRAFT <date> — not started …`), and put the
orthogonal finding in the body. Don't leave both.

#### Lifecycle states this skill writes

| State | When |
|---|---|
| SHIPPED | every claim verified live in code, and every `## Done when` claim reads `confirmed` (or the plan took the escape / predates the section) |
| SHIPPED — UNCONFIRMED (<claim ids>) | every claim verified live in code, but the named `## Done when` claims do not read `confirmed` |
| VETTED/DRAFT — partial | some phases shipped, others open (lead word by the `<LW>` rule in §5) |
| VETTED/DRAFT — not started | zero source evidence of any claim (lead word by the `<LW>` rule in §5) |
| DRAFT — brainstorm | too vague to verify (## Rules) |
| SUPERSEDED | a different approach landed; cite the replacement (owed route-around work: rule 6's inherit or close exit first) |
| OBSOLETE | the work no longer applies (owed route-around work: rule 6's close exit first) |

This skill writes `VETTED` or `DRAFT` only as the carried lifecycle word
of a partial / not-started verdict (and `DRAFT` for a brainstorm one; the `<LW>` rule in §5) — it never
upgrades a plan to `VETTED`, which `/vet-plan` owns — and never writes
`IN PROGRESS`, which `/implement-plan` owns. It never writes `PARTIAL` or
`NOT STARTED` as a lead word. If `/verify-plan-status` discovers a plan
whose existing `VETTED` stamp disagrees with reality, write the more
accurate state (`VETTED <date> — not started …`, `VETTED <date> —
partial: …`, `SHIPPED`) and capture the prior state in the History line. **`IN PROGRESS` is the one
exception: that stamp is CONDITIONALLY overwritable, never freely, and the
next subsection governs when.**

##### Overwriting `IN PROGRESS` — conditional, because this skill can LAUNDER it

This skill is the writer the laundering failure was first measured on (#485):
it downgraded a guarded `IN PROGRESS` to `NOT STARTED`, a token every other
writer declares freely overwritable. The shared guard block states the rule;
the subsection after it is this skill's own disposition.

<!-- status-guard:start -->
> **`IN PROGRESS` is a GUARDED STATE — it is never freely overwritable.**
> *(Roster and gate: `.claude/commands/_status-writers.md`, check #66. The full
> arm table and its evaluation order: `/vet-plan`, "`IN PROGRESS` is
> CONDITIONALLY overwritable".)* Before this command writes, replaces,
> downgrades or re-dates a plan's lifecycle stamp, read the stamp already there
> and apply these six rules.
>
> 1. **An `IN PROGRESS` stamp is a conditional STOP, not a value to replace.**
>    It protects a live peer's in-flight work. Read the whole HEADLINE, not only
>    its first token: after a non-terminal first token, an `IN PROGRESS` /
>    `IN_PROGRESS` anywhere in the headline makes it one
>    (`VETTED-WITH-CORRECTIONS 2026-10-04, IN PROGRESS.` is; the headline rule is
>    `/vet-imp-sweep` Step 3 filter 3b's).
> 2. **The discriminator is the SESSION MARKER, not the token.** A marker that
>    IS your own current session id is a resume: refresh the date and keep the
>    trail, never take over. A marker that is a different session id is a LIVE
>    PEER unless you can positively verify that session died — transcript
>    tail shows death (a death read on THIS device also
>    needs `bash <workspace-root>/qontinui-claude-config/scripts/lib/claude-successor.sh <sid>`
>    to answer 1, and a 0 or 2 is a STOP; across machines, `/vet-plan`'s "Case
>    2 across machines" decides) — and that either **case 2** holds (its
>    worktrees clean and 0 ahead of `origin/main` — a worktree that is not
>    is a STOP that names it and `/adopt-wip` — and no PRs and no branches
>    for the plan) or **case 2c, adopt by route-around**, holds (PRs or
>    pushed branches exist, and every case-2c conjunct in `/vet-plan`'s arm
>    table holds, among them: every open PR and bare pushed branch among them
>    is that session's, or another session's whose death reads by the same
>    test (a phase subagent is no exemption; a closed PR is prior art,
>    whoever wrote it), no `WIP` / `UNPUSHED`
>    checkout of that session holds work only on disk, and no open gate with
>    an armed continuation holds the plan beyond conjunct 3's named
>    exceptions) — **or that it delegated the plan to a hold gate whose
>    continuation you are (the arm table's case 2b)**. Only then adopt it and
>    append your own marker.
> 3. **No marker, or one you cannot positively attribute, is the UNIDENTIFIED
>    DEFAULT: STOP.** Not an overwrite, and not an adoption. Adoption is the
>    earned branch; stopping is the fallback.
> 4. **Do not LAUNDER it.** Rewriting the token into `NOT STARTED`, `PARTIAL`,
>    `DRAFT`, a terminal state or a bare re-date converts a hard STOP into a
>    state the other writers declare freely overwritable, and every downstream
>    reader then sees a well-formed stamp written by a trusted skill. That is
>    this guard's failure mode: laundering, not bypass (#485).
> 5. **An UNKNOWN is not permission.** A delivery read that is degraded, masked,
>    non-2xx, unparseable or carrying `merged_degraded_reason` leaves the
>    stamp's meaning unestablished. Fall through to STOP, never to overwrite,
>    and say the read was inconclusive.
> 6. **Owed route-around work blocks a terminal word.** While the block
>    carries a `route-around owed` or `… owed for …` `History:` line, never
>    write `SHIPPED`, `SUPERSEDED` or `OBSOLETE`: write the non-terminal word
>    your own rules allow (for `/verify-plan-status`, its `— partial` verdict
>    stamp), keep the line verbatim, and report it. Two exits, each on evidence, and each
>    rewrites ONLY the owed token, keeping the line's `adopted from …`,
>    `prior art:` and `gates:` parts: a predecessor that is MERGED, or CLOSED
>    after a successor carrying its content merged, is discharged (the token
>    becomes `route-around discharged: <evidence>` once none is left owed);
>    one that is CLOSED with no merged successor is reclassified from
>    `owed for` into `prior art: <owner/repo>#N (closed)` and removed from
>    `work products:`. Once nothing is left owed, the owed token is replaced
>    by `route-around discharged: <evidence>` if any predecessor was
>    discharged, and otherwise deleted; a discharged record that is not the
>    line's head stands in the slot `/implement-plan` Step 4.5b item 5's one
>    segment order fixes for it. **The PRs a route-around line names**
>    are those in its `work products:`, `owed for`, `route-around opened as`
>    and `superseded successors:` segments, never those in `prior art:` or a
>    `route-around transferred to …` token. A line that owes nothing still
>    holds one word: while any PR it names is OPEN, never write `SUPERSEDED`
>    or `OBSOLETE`, because that open PR can still land the work the word
>    calls dead. Two more exits release both holds for a plan whose verdict
>    is `SUPERSEDED` or `OBSOLETE`. `/verify-plan-status` is the ONE writer
>    that takes them; every other writer, `/implement-plan` included, keeps
>    the hold and reports `rule-6 exit available: run /verify-plan-status <stem>`.
>    Before either, run the two exits above over every PR the line names, so
>    each merged or closed one is recorded as `route-around discharged:` or
>    `prior art:` before any segment moves. Inherit comes first: when a
>    non-terminal plan supersedes this one, Inherit is the only exit and
>    nothing is closed, and if Inherit cannot finish, the hold stands.
>    - **Inherit** (`SUPERSEDED`, with a non-terminal inheritor). The
>      superseding plan must be non-terminal, must cite this plan, and must
>      not be held `IN PROGRESS` by a LIVE or UNKNOWN other session (if it is,
>      STOP and `coord_send_message` the holder naming the open PRs). Under
>      `git-operations` `an-obsolete-plans-owed-predecessor-is-closed`, then
>      re-check, exactly as Close does, that every OPEN PR the line names has
>      no live owner: a LIVE or UNKNOWN owner on any of them, other than the
>      session running this exit, means the hold stands, nothing moves, and
>      the owner is named. Every
>      OPEN PR the line names moves to it as `owed for`. If it carries no
>      route-around line, land `History: inherited from <this stem>; owed for
>      <owner/repo>#N[, …]` on it. If it already carries one, add only the
>      moved PRs that line names in no segment yet (`work products:`, `owed
>      for`, `route-around opened as`, `superseded successors:`) (or insert `; owed
>      for <owner/repo>#N[, …]` right after its head) and, unless the line
>      already carries it, insert `; inherited from <this stem>` after
>      any `superseded successors:` segment. Both go before any `route-around
>      discharged:` segment, `prior art:` and `gates:`, in the one segment
>      order `/implement-plan` Step 4.5b item 5 fixes; never add a second line.
>      Land it with `land-plan-stamp.sh --based-on <blob>` and read it back off
>      `origin/main`. Only then rewrite this plan's line: every segment that
>      names a moved PR, and the `route-around owed` token, are replaced by one
>      token, `route-around transferred to <stem>: <owner/repo>#N[, …]`, where
>      the first of them stood. Every other segment is kept (`adopted from …`,
>      `inherited from …`, `route-around discharged: …`, `prior art:`,
>      `gates:`), so the line no longer carries an owed token. If any step
>      fails, the hold stands. A retry after a failed rewrite of this plan's
>      line re-runs this exit only against the plan that already carries
>      `inherited from <this stem>`, and only while that plan still meets
>      every precondition above; its add step adds only the moved PRs that
>      line names in no segment yet, so nothing is added twice. Otherwise
>      the hold stands and is reported as above: while any plan carries
>      `inherited from <this stem>`, neither Close nor an inherit to a
>      different plan is taken, because that plan, or a plan it passed them
>      to, may still owe the moved PRs.
>    - **Close** (`OBSOLETE`, or `SUPERSEDED` by landed work — a merged PR or a
>      `SHIPPED` plan — and no non-terminal plan inherits the line). Under `git-operations`
>      `an-obsolete-plans-owed-predecessor-is-closed`, re-check at close time
>      that every OPEN PR the line names has no live owner. A LIVE or UNKNOWN
>      owner on any of them means the hold stands and nothing is closed.
>      That includes a live adopter's own successor (`route-around opened as
>      <owner/repo>#P`, owned by the session running this exit or by another
>      LIVE session): the hold is intended, not stuck, and that adopter closes
>      or finishes its own PR first.
>      Otherwise close each with a comment naming the evidence and the death
>      evidence and saying its branch is left untouched, and leave every
>      branch untouched. Then dispose of every open gate anchored to a closed
>      PR or whose predicate names one, `case-2c-close-predecessor` gates and
>      the `pr_merged` gates they ride included: withdraw each that this
>      session or a verified-dead author registered; for any other, or one
>      whose withdraw is refused, cancel its continuation
>      (`coord_cancel_continuation`); read every one back. The exit above then
>      moves each closed owed PR into `prior art: <owner/repo>#N (closed)`; a
>      closed PR in another segment stays as written and no longer holds. If
>      any step fails before the first close, the hold stands. A close that
>      is refused leaves that PR open, so the hold stands for it: record a
>      finding, and still dispose of the gates of the PRs that did close.
>      Once any PR is closed the hold can no longer be restored, so a gate
>      that is neither withdrawn nor cancelled is not left silent: record a
>      finding (`coord_post_finding`) naming its gate ids, and report those
>      gates in the closeout as unretired, as `/implement-plan` Step 4.5b
>      item 7 does.
<!-- status-guard:end -->

`IN PROGRESS` is the only lifecycle token whose overwrite is **load-bearing in
another command**. `/vet-plan` §5 ("`IN PROGRESS` is CONDITIONALLY
overwritable") and `/implement-plan` Step 0.5 both treat it as a conditional
**STOP**: a stamp whose session marker is not positively attributable to the
reading session is a live peer, or an unattributable stamp, and both stop the
run. Those same two commands declare the partial / not-started stamps **freely**
overwritable — `/vet-plan` §5: "the partial / not-started forms … and the
legacy `PARTIAL` and `NOT STARTED` are fine to overwrite"; `/implement-plan` Step 0.5: "replace it with the IN PROGRESS
block".

So a verify pass that rewrites a peer's `IN PROGRESS` to `NOT STARTED` does not
merely record a status. It **converts a hard STOP into a permissive arm** and
deletes the session marker that was the only discriminator — the same evidence
destruction `/vet-plan` Step 0.25 was moved ahead of §4 to prevent, reached
through a different door. The downstream commands cannot detect it: what they read
afterwards is a well-formed `NOT STARTED` stamp written by a trusted skill.

**`NOT STARTED` is also the wrong reading for a live peer, by construction.**
This skill defines `NOT STARTED` as *"zero source evidence of any claim"* —
which is exactly what a peer's un-pushed, uncommitted work looks like from
outside its worktree. Absence of evidence is UNKNOWN here, not a verdict
(`verification-and-evidence` `silent-empty-is-unknown`).

**So: before overwriting a status block that reads `IN PROGRESS`**, use the
block you recorded at the single-stamp invariant's sub-step 1 and apply
`/vet-plan` §5's disposition table.

`/vet-plan` §5 opens with a per-command table answering "is the stamp still
readable when you get here?", and it has no row for this command. **The answer
for `/verify-plan-status` is YES** — §5 is this skill's first write, nothing
before it edits the plan, so unlike `/vet-plan` (whose §4 has already rewritten
the file) the stamp is intact and you run the arms inline, as
`/implement-plan` does at its Step 0.45 check 1. Do not go looking for a
capture step this command does not have.

The cases map onto this skill's verbs:

| `/vet-plan` case | Disposition here |
|---|---|
| 0 — the marker **is your own** current session id | **Reachable, and not rare** — the marker names a *session*, not a command, and one session routinely runs `/implement-plan` (which stamps it) and later `/verify-plan-status`, directly or through `/pvi` or `/vet-imp`. There is no peer to protect here: **write the verified state freely**, naming the prior stamp as your own in the `History:` line. Evaluate this row FIRST — it is a positively attributed marker, so it must never fall to the unidentified default, which is defined by the absence of exactly that attribution. |
| 1 — the work has **landed** (delivery arm 1) | The plan is closed in substance. Write **`SHIPPED`** — a state this skill owns — when your own evidence scan agrees. If it does **not** agree, that disagreement IS the finding (coord's delivery read says landed and your evidence scan does not; on the operator door, a `delivery:` drift subclass): report it and leave the block alone. Never resolve it by writing `NOT STARTED` or `PARTIAL` over the marker. **Deliberate divergence, do not "restore consistency":** `/vet-plan` case 1 says *refuse and route to closeout* because `/vet-plan` writes only `VETTED`. Writing `SHIPPED` here IS that closeout — §5's own closeout paragraph assigns the plan-file terminal status to whoever can write it ("always yours to write"), and `SHIPPED` is this skill's state. Flipping this row to "refuse" would delete the only path by which a landed plan ever gets closed. |
| 2 — the stamping session is **dead with zero work products** (its transcript tail shows death, **and**, for a death read on this device, no live successor carries its id — `/vet-plan`'s successor void rule: `claude-successor.sh <sid>` answers 1, and a 0 or 2 is case 3 — **and** its worktrees are clean and 0 ahead of `origin/main` — one that is not is a STOP naming it and `/adopt-wip` — **and** no PRs and no branches exist for the plan) | Free to write the verified state. Name both the prior marker and the death evidence in the `History:` line. |
| 2b — **gate-delegated**: you are the cleared continuation of the hold gate G that the block's last `Held behind gate <full gate_id> (<predicate>; anchor <work_unit_id>)` line names (every `/vet-plan` case-2b conjunct read; the `anchor` token is parsed from the right) | Free to write the verified state. Name G and the prior marker, REPLACING the `Held behind gate` line with `History: adopted from <prior session id> via consumed hold <G full id>` — never keep it. |
| 2c — the stamping session is **dead and left pushed work products**: `/vet-plan`'s case 2c holds in full — every conjunct its arm table lists, read there rather than from a summary here (case 2's death test, PRs or pushed branches, and conjuncts 2-5) | Free to write the verified state, whatever lifecycle word it carries, subject to status-guard rule 6 (no terminal word over an owed line), and its `History:` line in `/vet-plan`'s exact grammar: `History: adopted from <prior sid> (case 2c, <death evidence>); work products: <owner/repo>#N[, …]; route-around owed[; prior art: <owner/repo>#N (closed) | <repo>:<branch>@<sha>[, …]]` (open PRs only after `work products:`; a closed-unmerged PR or a bare branch only after `prior art:`; with no open PR, no `route-around owed`). When the block already carries a route-around `History:` line (whole-list, partial, finished or inherited), write no second line: insert the newly found open PRs into THAT line as `; owed for <owner/repo>#N[, …]` at their slot in the one segment order (`/implement-plan` Step 4.5b item 5; a PR the line already names in any segment is not added again), and record `adopted from <prior sid> (case 2c, <death evidence>)` in the takeover trail line (single-stamp item 4) only. The `route-around owed` token is what `/implement-plan` Step 0.5's route-around check reads, under any lifecycle word. This skill implements nothing: it does not open, park or close any PR, and does not run `/implement-plan`'s "Case 2c route-around duties". |
| 3 — a **live peer** (marker ≠ yours and neither case 2's, 2b's nor 2c's checks hold) | **Do not overwrite.** Leave `IN PROGRESS` standing and report the plan as *in flight — not verifiable this pass*. |
| — **unidentified default**: no marker at all, or one you cannot positively attribute | **Do not overwrite**, exactly as case 3. An absent marker cannot reach case 2 or 2c, because their probes are keyed on a session id and there is none to probe. |

**Settling case 1.** Case 1 is settled by the delivery read §3 names,
`coord_work_unit_list_citations(<stem>).delivery`, for every principal. Read
it through `/vet-plan` §0.25's arm table, in its stated order: 4, 3, 2, 1, 5,
then 6. That table is the one authority for the read. Do not restate its
predicate here, because a shorter copy is a weaker one. **Case 1 holds only on
arm 1, with every one of its conjuncts.** Those include the phase
corroboration and the absence of a `NO PHASE ATTRIBUTION` gap, so
`shipped: true` with `evidence_complete: true` alone is not enough. Arms 2, 3
and 6 do not establish landing. Arm 6 includes `/vet-plan`'s partial-delivery
sub-case. Arms 4 and 5 say the work has not landed. **None of them is case
1**, so none of them lets this skill write `SHIPPED` on delivery grounds. The
table's other rows (0, 2, 2b, 3 and the default) still decide on their own
terms. One exception applies before you settle: an arm-2 read whose
`evidence_gaps` names a stale or never-observed citation gets one
`coord_work_unit_refresh_citations(<stem>)`, and the `delivery` that call
returns is the re-read. Read it through the same arm table, and only with
`refresh.refresh_errors` empty. **A gap-free `delivery` then counts under
any `refresh.verdict_source`; a gap surviving anything but `refresh_pass` is
UNKNOWN,** because no live read reached it. A call answered `skipped_cooldown`
read nothing: wait out `cooldown_remaining_secs` and issue it again, which does
not count against the once-per-pass limit below.

Do not settle by reading `coord_work_unit_list_citations` after the refresh.
The refresh pass retires a closed-never-merged citation with a live-read
marker that coord's own source calls "per-pass and never persisted"
(`crates/coord/src/work_unit_citation_refresh.rs`, the comment above the
`reevaluate_one` call; finding `719f100a`), and the list door is a SELECT-only
read of the persisted rows. A plan whose closed-unmerged
citation no supersession declaration retires therefore goes on reading arm 2
there with a `STALE cached row` gap, in the same second the refresh reports
`shipped: true`, `evidence_complete: true`, `evidence_gaps: []`. Quote both
reads in the `History:` line.

On a device bound to more than one tenant, `/vet-plan` §0.25's per-tenant fold
applies too, and a `FOUND` names the tenant that holds the delivered unit.

An operator's `coord_query_delivery` verdict of `delivery:merged_but_unstamped`
is a **lead, not case 1**. coord documents that drift class as a fact about
stamp-merge agreement, never about feature completeness. It carries no phase
corroboration, so it would close a five-phase plan after its Phase-1 PR merged.
Follow it with the arm-1 read above before writing anything. An agent cannot
open that door (§3), so a refusal from it decides nothing.

This command has no mandatory capture step, so the arm-1 read has **FOUR
branches, not three**:

- **You already issued the read** (§3 sent you there) — consume it,
  including any refresh and re-read §3 already ran. Do not issue a second
  read, and run the refresh at most once per plan per pass (a retry after
  `skipped_cooldown` is not counted).
- **You have NOT issued one.** Issue it now. This is the ordinary path: §3
  scopes its read to "before deciding a plan or PR has (or hasn't) landed",
  which a sweep may never have reached for this plan.
- **The agent-door read cannot be completed.**
  `coord_work_unit_list_citations` is masked, absent or on a dead transport
  (`"Command failed with no output"`), or it returns an unreachable,
  unparseable or non-2xx answer, **and** its HTTP twin
  `GET /coord/agent-work-units/<stem>/citations` fails too. **UNKNOWN.** On a dead transport, run `/coord-revive` and re-issue
  the read over the door it reports LIVE before you conclude anything.
- **Anything else.** UNKNOWN.

**Name the arm in the `History:` line when you write `SHIPPED` over an
`IN PROGRESS` stamp**, for example `case 1: list_citations arm 1, tenant <id>
(shipped, evidence_complete, phases_remaining [] corroborated by non-empty
phases_declared_indices covered by phases_delivered, no NO PHASE ATTRIBUTION gap)`;
when a declared phase was covered by a resolved attestation instead, name it:
`… covered by phases_delivered [1] + phases_attested [0] (attestation phase 0 →
<evidence_kind> <evidence_ref>, resolution resolved), …` — the fields a
`phase_attestations` row carries; the delivery read serves no attestation id.
When `phases_complete_scope` was the literal `true` instead, name the citation
that carried it. The bool names no citation, so read it off the cited PRs (the
citations list names them): the landed one whose body carries a
`Plan: … delivers: complete` marker. If you cannot identify it, write the line
without the parenthetical rather than guess: `… phases_remaining [] corroborated by phases_complete_scope
true (landed complete-scoped citation <repo>#<n>), no NO PHASE ATTRIBUTION
gap)`. Settled through a refresh, write `case 1: refresh <verdict_source> arm 1`
instead, because the list door may go on reading arm 2. Then a later reader can
check the verdict without re-deriving it.

**UNKNOWN lands on the unidentified default (do not overwrite), never on "not
started"** — `verification-and-evidence` `unknown-must-not-render-as-a-default`.
Case 1 is the only arm that lets this skill write over an `IN PROGRESS` plan at
all, so silently skipping the read does not fail safe *into permission*; it
fails closed, leaving the stamp alone.

**The exit, so this STOP is a guard and not a trap.** After this rule an
unmarked `IN PROGRESS` stamp — hand-written, operator-written, or predating the
marker convention — is refused by `/vet-plan` Step 0.25, `/implement-plan`
Step 0.5, `/vet-imp`, and now this skill. That is deliberate, and it is **not** a
dead end: it is corrected by the operator editing the stamp by hand, or by the
owning session resuming through `/implement-plan`, whose case 0 lets a session
refresh its **own** marker. Report the plan and name that exit. Do not
rationalize your way past the STOP because no automated corrector remains — an
unexitable-looking guard is exactly the condition under which
[[feedback_plan_already_stamped_by_other_session_is_live_peer]] was talked
past, at the cost of a full wasted implementation (PR #479 against PR #468).

`DRAFT`, `VETTED` (including the `VETTED/DRAFT <date> — partial` / `— not
started` forms this skill writes) and the legacy `PARTIAL` / `NOT STARTED`
lead words get none of this treatment —
nothing downstream reads them as a peer-liveness signal. This subsection is
scoped to `IN PROGRESS` alone.

#### Default behavior on already-stamped plans

By default, skip plans with an existing `> **Status:` block — they
have been triaged. List them in your final report. ONLY overwrite
when (a) the user explicitly asked for a re-verify, or (b) the
existing stamp is provably wrong (a referenced commit doesn't exist,
or a SHIPPED claim's files are missing). When you do overwrite, follow
the single-stamp invariant above.

**Neither (a) nor (b) lifts the `IN PROGRESS` guard.** A user asking for a
re-verify sweep is not attribution evidence about the stamping session, and
"provably wrong" is not establishable for a peer whose work is still unpushed —
that is the case the guard exists for. An `IN PROGRESS` block still needs its
disposition before it can be replaced.

### 6. Leave every plan where it is — the stamp is the archive

**This skill never moves a plan file.** A plan stamped SHIPPED / SUPERSEDED /
OBSOLETE stays in the exact directory it already occupies, exactly like PARTIAL and
NOT STARTED ones. The status block, not the location, records the outcome — and
there is no archive directory to move anything into.

- In `$QONTINUI_PLANS_DIR` → leave it there and commit the status edit.
- In a `$QONTINUI_PLANS_DIR/../<plan-dir>/` suite → leave it there, commit the
  status edit, and flip its `00-index.md` row **if that directory has one**.

> **Why:** this step used to `mv` shipped plans out of a separate untracked working
> directory into a git-tracked one. A later cleanup commit deleted five plans — three
> moved by that rule, plus two unrelated DRAFTs — and because the `mv` had already
> removed the three from the untracked source, those records existed nowhere on disk
> until they were recovered by hand (operator incident, 2026-07-21). The general rule:
> **a verification pass never relocates a plan**, and a plan only ever moves into a
> location at least as durable as the one it left. When the plan directory is a git
> repo, recovery is always possible:
> ```bash
> cd "$QONTINUI_PLANS_DIR"
> # newest deletion first (a plan may have been deleted and re-added):
> git log --diff-filter=D --oneline -1 -- <name>.md   # -> <del-commit>
> git checkout <del-commit>^ -- <name>.md             # atomic restore
> ```
> For a suite-dir plan, swap the path for `../<plan-dir>/NN-<name>.md`.

Publish the status edits — **only if the plan directory is inside a git repo** —
through `scripts/land-plan-stamp.sh`, once per stamped path. The helper lands each
stamp directly on the default branch by plumbing when the plans repo's ruleset
requires no PR, and otherwise cuts a NEW branch and opens a PR; it never pushes to
an existing branch and never touches the shared checkout's tree or index. This step
used to `commit` in the shared checkout and run a bare `git push`, which sends the
commit to whatever branch that checkout is on: a branch whose PR coord may already
have landed, where the stamp goes `DIRTY` and the first PR is left unobserved
(dossier `ff-landed-branch-poisoned-for-further-prs`).

```bash
if git -C "$QONTINUI_PLANS_DIR" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  TOP="$(git -C "$QONTINUI_PLANS_DIR" rev-parse --show-toplevel)"
  # One line per stamped plan, from sub-step 1: <repo-relative path> <blob it read> <scratch copy>
  while read -r REL BASED_ON COPY; do
    bash <workspace-root>/qontinui-claude-config/scripts/land-plan-stamp.sh --based-on "$BASED_ON" \
      "$TOP" "$REL" "$COPY" \
      "docs(plans): status-stamp $(basename "$REL" .md) — verified against source <date>"
  done < "<the stamp list sub-step 1 wrote>"
fi
```

**Exit 7 (STALE BASE)** means origin no longer holds the blob sub-step 1 read:
re-read that plan from origin, re-run the single-stamp invariant and the
`IN PROGRESS` guard against it, then re-stamp with the new blob — or report it
unstamped (`_status-writers.md` → "Publishing a stamp — the compare-and-swap").

Each call prints exactly one verdict line — `LANDED <commit|unchanged> <blob>` or
`PROPOSED <pr-url|branch> <branch>` — and that line is the evidence the stamp is
published. A non-zero exit means that stamp is **not** published: report it by
path rather than counting it in the final report's totals.
A `PROPOSED` stamp that declares supersession (its title ends `(supersedes #…)`, including a suffix you appended from `SUPERSEDES_SUFFIX`, or its body carries the `Supersedes (earlier stamps of this plan by this session)` line) obliges you to park each named predecessor and register its close, per `git-operations` `park-the-predecessor-while-its-successor-is-in-flight`.

If the check fails, the plan directory is a plain folder: the stamped files on disk
are the record, there is nothing to commit or push, and you must not create a repo to
hold them. That arm does not call `land-plan-stamp.sh` at all, so it has no
`--based-on` and no compare: a plain folder has no origin to race. (Closeout push authority covers docs/plans diffs wherever a repo exists.)

### 7. Final report

Single message back to the user:

```
Verified <N> plans in <scanned dir(s)>.

SHIPPED:
  - <plan>.md — <one-line shipment summary>; Done when: <claims confirmed | escape | no section>
  ...

SHIPPED — UNCONFIRMED (landed; Done-when claims not confirmed):
  - <plan>.md — <claim id> <state> @<observed_at>, ...
  ...

PARTIAL:
  - <plan>.md — Phase X done, Phase Y open
  ...

NOT STARTED:
  - <plan>.md
  ...

SUPERSEDED:
  - <plan>.md — replaced by <other>.md
  ...

ALREADY STAMPED (skipped):
  - <plan>.md — declared <status>
  ...

IN FLIGHT — guard held (not verifiable this pass):
  - <plan>.md — IN PROGRESS <date>, marker <marker, or "none">; case 3 / unidentified
  ...
```

**`IN FLIGHT — guard held` is a separate bucket on purpose; folding it into
`ALREADY STAMPED (skipped)` defeats the guard.** A refusal that reports
identically to routine triage is indistinguishable from never having run the
check — which makes the guard vacuously satisfiable and hides a live peer from
the one reader who could act on it. Carry the marker (or `none`) and the case:
those are the discriminator, and without them the next run re-derives from
scratch what this one already established.

For every plan that declared `Depends-On:` (whether you stamped it this
pass or skipped because it was already stamped), append a `Dependencies:`
sub-block under that plan's report line, listing each dep's stem, current
lifecycle status, and resolved location:

```
  Dependencies:
    - 2026-05-20-default-tenant-propagation — SHIPPED (plans dir)
    - 2026-05-19-some-other-plan — IN PROGRESS (plans dir)
    - 2026-05-18-removed-plan — MISSING (no plan file)
```

This makes upstream/downstream graph state legible from a single report
line without forcing the operator to crawl the dep tree by hand.

If any plan's stamped status disagrees with what you'd verify now (e.g. the
file says SHIPPED but a referenced commit doesn't exist on main, or a
`Depends-On:` token has no matching plan file), flag it as a "drifted
status" item in the report so the user can correct it.

## Rules

- **Read-only on plan content; only edit the status block.** Don't rewrite or
  reorganize the plan body. Don't fix typos. Just add/update the status block.
- **Don't run runtime checks.** `cargo run`, `npm run dev`, manual-test, etc.
  are out of scope. This is static verification of source-code presence only.
- **Don't fix incomplete plans.** If you find PARTIAL or NOT STARTED plans,
  do NOT start implementing them. The output is a status report, not a fix.
- **Cross-repo plans require cross-repo grep.** If a plan touches qontinui-web
  or ui-bridge or .claude commands, scan those repos too — don't just check
  qontinui-runner.
- **Per `feedback_no_destructive_git.md`:** no repo-wide stash/checkout/reset.
  **And never `mv`/`git mv` a plan file at all** — plans are stamped in place
  (§6); there is no in-progress → completed migration.
- **Don't touch in-progress plans you can't verify.** If a plan's claims are
  too vague to check (e.g. a brainstorm doc), stamp it `> **Status: DRAFT
  <YYYY-MM-DD> — brainstorm (verified <YYYY-MM-DD>): no concrete acceptance
  criteria; not actionable as-is.**` and leave it where it is. The lead word is
  `DRAFT`, never `BRAINSTORM` (off-vocabulary, rejected by the plan-status
  contract gate), and it is always `DRAFT` — a plan too vague to verify is not
  carried as `VETTED`.

## Implementation Notes

$ARGUMENTS
