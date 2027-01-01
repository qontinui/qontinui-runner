# Create Plan

Turn a prompt — inline text, or a written-up problem/feature description held in a
file — into a new implementation plan file under `$QONTINUI_PLANS_DIR` (see
[Plan directories](#plan-directories)), in the same shape the rest of the
plan-lifecycle skills (`/vet-plan`, `/implement-plan`,
`/verify-plan-status`) already expect. This is the missing **first** stage of
that lifecycle: those three all *consume* an existing plan file; nothing
before this one *authors* it. (Note: Claude Code's built-in `/plan` is the
CLI's own plan-mode toggle, not a qontinui skill — this command is the
actual "write me a plan" entrypoint.)

The plan file is the deliverable. Research the codebase enough to ground
every claim in a real `file:line`, then write a plan that `/vet-plan` can
audit and `/implement-plan` can execute without having to rediscover
anything this step already found.

## Arguments

- `$ARGUMENTS` — one of:
  - A **path** to a prompt file (e.g. `<prompts-dir>/fix-merge-train-block-reason-ux.md`,
    absolute or relative). If the path exists, `Read` it in full — its
    content is the prompt.
  - **Inline text** — a problem description, feature request, or bug report
    typed directly as the argument. Used verbatim as the prompt.
  - **Empty.** Glob the prompts directory beside the plans directory
    (`$QONTINUI_PLANS_DIR/../prompts/*.md`), sort by mtime, and confirm the most
    recently modified candidate with the user before proceeding (list the top 3–5
    by name if the most-recent guess seems ambiguous, e.g. several touched the same
    day). If no such directory exists, ask the user for the prompt instead of
    guessing — an empty argument is not a licence to invent a topic.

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

- **`$QONTINUI_PLANS_DIR`** — the directory plans live in, and the directory this
  command writes into. **If it is unset, ask the user once where plans live, or
  DISCOVER one: from the workspace root, `ls -d plans */plans 2>/dev/null` and use
  the directory that actually exists** — say which, and ask when it finds none or
  more than one. Never fall back to a directory you have not confirmed is there; a
  named fallback fails silently on every machine that does not have it. Never assume
  an absolute path from another machine, and never write a plan to a path you had to
  guess without saying so.
- **Suite directories** — a multi-plan suite lives in its own directory *beside*
  `$QONTINUI_PLANS_DIR` (`$QONTINUI_PLANS_DIR/../<plan-dir>/`).

Neither directory has to be inside a git repo; this command only writes a file, so
nothing here requires one.

## Instructions

### 1. Resolve the prompt

Determine whether `$ARGUMENTS` is a real file path (`Read` it — a failure
means it wasn't a path) or inline text, per the Arguments section above.
Hold the resolved prompt text; everything below is grounded in it.

### 2. Check for an existing plan first

Before authoring anything, check **both** layers. They fail in different
directions, which is the whole reason to ask twice.

**a. The corpus** — the authoritative surface for discovery per the block above.
Where you already have a candidate stem, use the exact door; there is no `slug`
filter, so `q` is not the fallback:

```
GET <web-origin>/api/v1/plan-library?kind=plan&work_unit_slug=<stem>
```

Otherwise page `?kind=plan&limit=200` and match `slug` and title yourself.
**Never probe by stem with `?q=`** — it matches title and body, not the slug, so
it returns a false negative for a plan that is present.

**b. The plan directory**, when `$QONTINUI_PLANS_DIR` is set — `Glob`
`$QONTINUI_PLANS_DIR/*.md` for a title or slug that plausibly covers the same
problem (grep filenames/titles for the prompt's key nouns). **That directory
holds shipped AND unshipped plans alike** — a plan's status comes from its
`> **Status:` block, never from which directory it sits in (a plan is stamped
where it lives). Read the stamp before dismissing a match as unrelated. An unset
`$QONTINUI_PLANS_DIR` skips this half and is **not** an error — (a) is the surface
of record.

If a close match exists, surface it to the user and ask whether to extend
the existing plan (open it and add a phase/section) instead of authoring a
duplicate — do NOT silently create a second plan for the same problem.

**Two clean misses are not the same as one.** Proceed only when (a) returned a
result you can trust — a populated corpus that did not contain it. If (a) was
UNKNOWN (an empty page with the body sync unconfirmed, no credential, or
qontinui-web unreachable) then a `$QONTINUI_PLANS_DIR` glob is the only check that
actually ran: **say so in your report, and say which layer you are relying on**,
rather than reporting "no existing plan" as though both agreed. On this fleet the
document layer has measured empty against hundreds of plans on disk, so treating
its silence as absence is how the same plan gets authored twice.

### 2b. Read the fleet policy — before research and design

This step is mandatory and comes before Step 3. Plans written without the fleet
policy in view have repeatedly made decisions the engineering and other policies
already settle (effort or backward-compatibility weighed as priorities, deprecate
instead of delete, work split off rather than finished, verification skipped).
Policy is the authority on those; a plan is not the place to re-decide them.

1. **Fetch the documents fresh — never from memory.** They version frequently.
   Call `coord_list_prompt_documents`, then `coord_get_prompt_document` (kind
   `policy`) for each body you need. Read at least `engineering-priorities`,
   `planning-and-scope`, `plan-discipline`, `implementation-priorities`,
   `testing`, `verification-and-evidence`, `operating-rules`,
   `security-and-autonomy`, `production-and-cost` and `git-operations`, and
   `ux-priorities` as well when the plan touches a user-facing surface. Read any
   other document the index lists whose description matches the prompt's subject.
   Where the coord tools are not visible, use the `/policy` skill (`/policy list`,
   `/policy get policy <name>`) — it reads the same documents over the other doors.

   **When a phase creates a page, screen or panel, or changes what one shows or in
   which order, three more reads are mandatory (two are not kind `policy`):**
   every authored `audience_profile` whose audience reaches that surface (a row
   that reads `unedited_seed: true`, or that says it is an index, is not an
   audience), the `domain_spec` that owns the surface, and `ux-priorities`, read
   in full. Read them under the tenant proven to own the plan's repository (where the
   device is bound to more than one tenant, prove it first). Step 4 derives the
   surface from the first of these.
2. **Apply, don't just read.** Step 4's design choices, phase sizing, gates and
   sequencing are decided by these clauses wherever a clause speaks. Note each one
   you apply as `[policy: <doc>/<clause>]`.
3. **Record it in the plan** under `## Policy applied` (template in Step 5): the
   documents read with their versions, and one line per decision a clause governed.
   A clause the plan must deviate from is stated explicitly with the reason; a plan
   never contradicts a clause silently.
4. **If a document cannot be read**, write `Policy review: UNKNOWN (<what failed>)`
   in that section and continue; do not substitute memory and do not report it as
   reviewed. A clause with no coverage for a decision you had to make is a
   `POLICY_GAP` — record it there rather than inventing a rule.

### 3. Research the codebase

Identify the repo(s) the prompt touches (file paths, symbol names, or repo
names named in the prompt; if unnamed, infer from the subsystem described).
Then, in parallel:

- `Grep`/`Glob`/`Read` to confirm every file, function, and behavior the
  prompt asserts actually exists as described — prompts (like plans) often
  contain claims that are stale or slightly wrong by the time you act on
  them.
- Spawn `Explore` agents for anything broader than a targeted lookup
  (unfamiliar subsystem, "where does X actually happen" questions).
- Search for **prior art** — an existing helper, pattern, or abstraction
  that already covers part of what the prompt is asking for. The most
  common defect in hand-written plans is proposing new code that duplicates
  something that already exists under a different name; don't repeat that
  here.

**The heading carries the TREE, not just the date** *(plan
`2026-09-05-a-verification-report-never-states-the-tree-it-read`, Phase 4)*.
`origin/main` moves under a plan continuously — that is this fleet's ordinary
condition, not an edge case — so every `file:line` and every "SHIPPED / still
open" judgement in this table is a statement about ONE commit. Two dates alone
cannot tell a reader whether the corpus moved between them; a sha can, in one
comparison, instead of a re-check of every row. This is measured on the plan
that added the rule: its own prior-art table was resolved at `bddef06`, and by
the time it was vetted the tree was `b579b45` with two of its PR citations gone
stale in that window. Read the sha with `git -C <repo> rev-parse --short
origin/main` after a `git fetch`, and name the repo — a bare sha names no
checkout.

Build a **Discovered prior art** table (`Piece | Location | Notes`) from
what you find — omit the section entirely if the prompt is truly a
from-scratch feature with nothing to discover.

### 4. Design the plan

Decompose the work into phases — each phase a coherent, independently
testable unit, ordered **most-falsifiable-first** (assumption-killing work
before the builds that depend on it), and sized so each phase is executable
by a single `/implement-plan` phase subagent (split further, or flag for a
multi-plan handoff, if a unit is too large for that).

Judge every design choice — pattern selection, abstraction boundaries,
scope, sequencing — against the same priorities `/vet-plan` audits against:
**powerful features → scalability → robustness → clean code** (engineering;
decides *what* gets built), gated by the **UX priorities**
(predictability → discoverability → no-surprise reversibility → honesty
about uncertainty) on any user-facing surface, sequenced per the
**implementation priorities** (verified throughput, early risk retirement,
autonomy with checks, momentum through re-planning). Programming effort and
backward compatibility are **not** factors — this project has no
backward-compatibility constraint.

**A surface is derived from what its audiences come to it to do — before any
element is chosen** (served `ux-priorities`
`a-surface-is-designed-from-what-its-audiences-come-to-do`; read the clause, this
paragraph does not restate it). For a plan Step 2b's surface rule covers:

- If no authored profile reaches the surface, write `UNKNOWN (no authored
  profile)` as the section's `Who arrives`, make writing one the plan's first
  phase, and mark the first-screen table and Acceptance `pending that phase`.
- Run the `audience-task-analysis` skill on the profiles you read. Where this
  session has no such skill, follow the clause's own steps and write `clause only
  (skill not installed)` on the section's method line.
- Where a profile has no section for this surface, write the questions you
  derived into it first, each marked `proposed` (served `ux-priorities`
  `what-an-agent-adds-to-an-audience-profile-is-a-marked-per-surface-section`),
  then cite them by id. Do not keep the questions in the plan alone. Write them with the same
  prompt-document write tool or skill the plan uses for any served document; where
  no write door is visible, or the write is refused, keep them in the section marked `proposed — profile write
  UNKNOWN (<reason>)`.
- A top question the product cannot answer yet is the main finding. Choose the
  smallest definition, field or read that makes it answerable, record it as an
  assumption in the surface's spec and, as `proposed`, in the profile, and
  design with it. The choice is yours. It is not a question for the operator,
  and not the product/scope call the open-questions rule below lets you leave open; the
  first clause above names the only two cases that are. Its "for the operator to confirm"
  means open to later correction, not asked (served `ux-priorities`
  `what-an-agent-adds-to-an-audience-profile-is-a-marked-per-surface-section`).
- Fill the template's `## Audience and questions`, and answer its question
  about what you left off.

The four UX words above judge how a surface BEHAVES. This step decides what is
ON it and in what order. Do not take a surface's job from its own heading, its
module list or its permission table.

Resolve open questions **now** wherever these priorities decide them —
don't leave a question dangling just because it takes judgment; write the
decision inline with one sentence naming the deciding priority (mirrors
`/vet-plan`'s Decision policy, applied at authoring time instead of after
the fact). Leave a question genuinely **open** only when it's a
product/scope/stakeholder call nobody but the operator can make.

**Difficulty — decide whether to stamp, and default to NOT stamping.** Every
captured plan is rated by a lexical rubric (qontinui-web
`backend/app/services/plan_difficulty.py`) that routes it to a model tier. A
`**Difficulty:** <level>` line in the plan's header overrides that rating — and
it is a pin that is re-derived from the body on every re-rate, so it also stops
the plan's level moving with any future rubric improvement. At authoring time
the plan is not in the library yet, so you cannot see what the rubric will say.
Write the line **only** when you have positive reason to expect the rubric to be
wrong, under one of two named triggers:

- **deceptively small** → `high`: little prose, subtle design — concurrency and
  ordering, a migration's consistency window, a security or tenancy boundary.
- **large but mechanical** → `low`: many phases and files, no design risk. The
  rubric tops a mechanical plan out at `medium`, so this trigger is mainly what
  buys `low`.

Name which trigger applies in one clause on the same line. Neither applies →
**write no Difficulty line at all**; the rubric rates the plan on capture.

### 5. Write the plan file

**Filename:** `$QONTINUI_PLANS_DIR/<YYYY-MM-DD>-<slug>.md`. Get today's
date from the shell — never guess or rely on training knowledge:

```bash
date +%F
```

`<slug>` is a kebab-case derivation of the plan title (3–6 words, matches
the existing corpus in `plans/*.md`).

**Structure** (matches the existing `plans/*.md` corpus and the lifecycle
`/vet-plan` / `/implement-plan` / `/verify-plan-status` all read):

````markdown
# Plan: <Title>

> **Status: DRAFT <YYYY-MM-DD>.** <one-line summary of what this plan does>.
> **Area:** `<area>` — work-unit `metadata.area`; kebab-case only,
> `[a-z0-9]+(-[a-z0-9]+)*`, in THIS blockquote; free text here is dropped with a
> warning. Where the tenant keeps an autonomy-domain roster, pick an area it
> already lists, or add the new one to that roster in the same change, so a
> second spelling does not split one domain and a new area is not left unmapped.
> Omit the line when no area applies.

> **Repo(s):** <repo1>[, <repo2>...]

<!-- OPTIONAL: write the Difficulty line only on a Step 4 difficulty trigger; otherwise omit it and this comment. -->
**Difficulty:** <high|medium|low> — <deceptively small | large but mechanical>: <one clause>

## Why
<the motivating problem, pulled from the prompt + your own research —
not a copy-paste of the prompt>

## Audience and questions
<!-- Delete this comment. REQUIRED when a phase creates a page, screen or panel, or changes what one shows or its order; omit the
     section otherwise. Written BEFORE any element is chosen (served `ux-priorities`
     `a-surface-is-designed-from-what-its-audiences-come-to-do`). Question ids come from the per-surface section
     of the served audience_profile; a question that is not there yet is written there first, as `proposed`. -->
**Surface:** <route or screen> — <one line: what a person arriving here wants settled>
**Who arrives:** `audience_profile/<name>` v<n>: <role>, <role> (smallest and largest supported width: <WxH>, <WxH>, or UNKNOWN)
**Audience method:** <skill | clause only (skill not installed)>

| Question id | Role | When | The question, in their words |
| --- | --- | --- | --- |
| `<surface>.<role>.1` | <role> | every visit | <question> |

**First screen, per role and width** — every element, in order, with the question it answers:

| Role @ width | Element | Answers |
| --- | --- | --- |
| <role> @ <WxH> | <element> | `<question id>` |

**What did you decide NOT to put on this surface, and why?**
- <element> — <whose question it fails to answer, or how rarely it is needed; where it is reachable instead>

**Questions the product cannot answer yet:**
- `<question id>` — <the smallest definition, field or read that makes it answerable>. Recorded as an assumption in <the surface's spec> and as `proposed` in the profile. Phase <n> builds on it.

**Acceptance:** per role and width above, the answer to each every-visit question is on the first screen. Phase <n>'s Gate observes it (a UI or visual check, where the repo's test command cannot), or states UNKNOWN with the reason.

## Design decision(s) — <name the tradeoff, omit section if none>
<only for genuinely non-obvious choices; use a comparison table like
existing plans do (see `plans/2026-05-24-symbol-claim-tenant-scoping.md`
§"Design decision" for the shape) and end with **Resolved.** + the
deciding priority>

## Policy applied
<documents read + versions, e.g. `engineering-priorities` v4; one line per design
decision a clause governed, ending `[policy: <doc>/<clause>]`; any deliberate
deviation with its reason; any `POLICY_GAP`; or `Policy review: UNKNOWN (<what failed>)`. Required.>

## Discovered prior art (verified <YYYY-MM-DD> against <repo> `origin/main` <short-sha>)
| Piece | Location | Notes |
|---|---|---|
| ... | `path/file.rs:123` | ... |

## Phases

**Phase 1 — <name>**
- Concrete steps, each citing `file:line` where it applies.
- Requirements: <REQ ids this phase builds, or none — <reason>>
  <!-- REQUIRED when a repo in Repo(s) carries requirements/registry.yaml; omit it otherwise.
       Each REQ id's criterion text exists before the phase that builds it: a behaviour criterion
       with the domain_spec behaviour, a surface criterion at the surface's audience-first
       derivation. An earlier phase, or this phase before its first numbered step, may write it as a
       list item or numbered step whose FIRST token is the AC id followed by `:`
       (`- AC-<P>-<n>.<k>: <text>`), or as a table row whose first cell is the AC id. /vet-plan §3 refuses the rest. -->
- Gate: <the repo's actual test/CI command, e.g. `cargo test -p qontinui-coord`>
- Arming: <seam_class> | <what is observed to change> | <entry point the population uses>
  (or `Arming: none — <reason>`)
- Commits to: <owner/name>[, <owner/name>…]
  (or `Commits to: none — <reason>`)

**Phase 2 — <name>**
- ...

## Done when
- `domain_spec/<name>#<claim_id>` reads **confirmed** in the served `claims[]`
  (one bullet per claim; at least one, OR the escape line below; the id must
  exist in that array today and must not already read `confirmed`)
<!-- No probe-able claim exists yet? Name the spec the plan will add it to and
     append the block(s) in `text` fences — a `probe` fence IS a live claim.
     The `text` fence is display-only: when moving a block into the spec,
     change the `text` fence to a ```probe fence and drop the leading `probe`
     line. `addressed_by` is optional; `<phase>` is the phase index (`5`;
     coord also reads `phase5` / `Phase-5`) or the phase's lettered heading
     label (`A1`, `B5`) — a token that is neither reads `phase_unaddressable`
     and never fires. -->
- `domain_spec/<name>` gains, in the phase that makes it observable:

  ```text
  probe
  claim: <stable kebab-case id, unique in that document>
  anchor: <one JSON object — a typed anchor coord's anchor_observer resolves>
  verified_at: <RFC 3339 UTC>
  verified_against: <repo@sha, or the live door the reading came from>
  addressed_by: <this-plan-stem>#<phase>
  ```
<!-- Escape, counted and never silent — ONE line replacing the bullets above:
Done when: no claim — <reason no served claim can observe this plan's outcome> -->

## Risks
- ...

## Open questions
- Only genuinely operator-only calls (see Step 4). If none remain, omit
  this section rather than leaving it empty.

## Related
- `[[other-plan-stem]]` / memory names this plan builds on or supersedes.
````

**Where the `**Difficulty:**` line goes, when Step 4 says to write one.** On
its own line, below `> **Repo(s):**`, and **above the first `##`–`######`
heading** — never inside a blockquote's body text and never under a section.
The rubric reads a declared stamp only from the header region, which is
everything before the first sub-H1 heading (`_declared`, qontinui-web
`backend/app/services/plan_difficulty.py`); a stamp below `## Why` is dead text
that silently loses to the computed rating. Put the level token
directly after the colon — `**Difficulty:** high — deceptively small: …` — and
delete the template's `<!-- OPTIONAL … -->` comment either way.

**Every phase carries an `Arming:` line beside `Gate:`.** *(Plan
`2026-09-20-a-landed-change-is-never-observed-to-run-on-the-population-it-was-written-for`
Phase 4.)* `Gate:` says the code is correct; `Arming:` says what will be
OBSERVED to change when it runs on the population it was written for, and
through which entry point — the proposition `/implement-plan` Step 4.4b later
proves. The value is three `|`-separated fields,
`<seam_class> | <what is observed to change> | <entry point>`, where
`seam_class` is one of `gate`, `sentinel`, `sweep_narrowing`, `convention`,
`detect_deliver`, `counter`, `library` (a test-only bash library, observed
through one roster consumer suite) — or the whole value is `none — <reason>` for a
phase that changes no behaviour (docs, a plan edit). Name the entry point the
population actually calls, not the function the phase changes: a test that
enters through the changed function is the dossier
`shipped-fix-inert-on-its-population`. `/vet-plan` treats a phase without a
parseable `Arming:` line as a **Missing** defect and writes one; a corpus
measurement (check #75, report-only) counts how many new plans carry it.

**`Commits to:` names the repos a phase commits to, and the launchers read the
repo-intake cap for those** (`/implement-plan` Step 0.47 says when they fail
closed to the `**Repo(s):**` line) — a phase whose whole output is a read, a
verdict, a gate or a coord record writes `Commits to: none — <reason>`. Title each
phase as the template does, `**Phase <id> — <name>**` or a `##`–`####` heading
`### Phase <id> — <name>`,
its id used by no other title, under the plan's `## Phases` heading: the parser
fails closed on some other titles and does not see others,
and a phase it does not see can narrow the read
(`sweep-token-budget.py intake-repos` parses the lines, and the RESIDUE paragraph
of its docstring says which titles leave such a phase,
[policy: planning-and-scope/the-intake-cap-is-read-for-the-repos-a-run-commits-to]).

**Every plan carries a `## Done when` section — acceptance is a served claim,
not an attestation.** *(Plan
`2026-10-05-declared-intent-drives-autonomous-work-selection` Phase 2; the
principle is §5 of `2026-09-20-nothing-measures-the-product-against-its-declared-intent`.)*
`Gate:` and `Arming:` say a phase is correct and observed to run; `## Done when`
says what the plan was FOR, in a form coord re-verdicts on its own every tick.
Exactly one of three shapes, chosen in this order:

1. **Named claims** — one bullet per `domain_spec/<name>#<claim_id>` that must
   read `confirmed` in the `claims[]` coord serves beside that document
   (`coord_get_prompt_document`). **Only `domain_spec` is citable:** coord's
   claim sweep probes that kind alone (`PROBED_KINDS`, qontinui-coord
   `crates/coord/src/prompt_document_claims.rs`), so a claim on any other kind
   is never verdicted and can never read `confirmed`; widen this only when coord
   probes another kind. Read the document before you cite it: the claim id must
   **exist in the served array today AND must not already read `confirmed`** — a
   claim that is confirmed before any phase lands cannot be what this plan
   moves, so it is not this plan's acceptance (`/vet-plan` §3 check 2 marks it
   **Stale**). A stale row (`detail.stale: true`) whose `detail.stored_state` is
   `confirmed` counts as confirmed; a document whose `claims_state_source` is not
   `table` cannot be cited until it is. `unknown` and `contradicted` are the citable states.
   Prefer a claim in a document that `serves:` an initiative item, and prefer a
   behaviour-shaped anchor — a `content`/`blob` confirmation proves source, not
   behaviour, and `/vet-plan` flags it `source_only` on a goal-facing claim.
2. **Appended probe blocks** — when no served claim observes the outcome yet,
   name the spec the plan will add the claim to and write each block **in a
   `text` fence, never a `probe` fence** (a `probe` fence anywhere is parsed as
   a live claim of whatever document holds it). Use the grammar coord's
   `parse_probe_blocks` reads — `claim`, `anchor`, `verified_at`,
   `verified_against` — plus, optionally, `addressed_by: <this-plan-stem>#<phase>`,
   the link the verification-failure detector joins on (that plan's Phase 6;
   coord parses the key, and a block without it is still a valid claim). A
   `#<phase>` link reads landed only once a landed, non-document citation of the
   plan attributes that phase (`phases: <n>`) or declares `delivers: complete`.
   `<phase>` is the plan's integer phase index (`5`; coord also reads `phase5` /
   `Phase-5`) or, on a lettered plan, its phase heading label (`A1`, `B5`) —
   `AddressedBy::phase_index` (`crates/coord/src/prompt_document_claims.rs`) and
   `normalize_phase_label` (`crates/coord/src/delivery_view.rs`) are the
   grammar. A token that is neither (`5-g2`, `S1a`) reads `phase_unaddressable`
   and never fires (a leading lower-case letter is upper-cased first, so `b5`
   reads `B5`). A label link lands once a landed citation scopes a label the
   unit's phase declaration carries (`phases: B5`), or once any landed citation
   declares `delivers: complete`.
   On a PR, that means its `Plan:` marker carries the scope. This applies to a
   one-phase plan's `#1` too. Under a bare marker the link stays `unlanded`, and
   the detector never fires on it. `/implement-plan` Step 4.5
   (**DECLARE THE PHASES THIS PR DELIVERS**) has the grammar. **The `text` fence is
   display-only:** coord recognises a block only when its opening fence line is
   exactly ```` ```probe ```` (`PROBE_FENCE` in `prompt_document_claims.rs`), and
   the leading `probe` line inside the template stands in for that tag. When the
   phase moves a block into the spec, change the `text` fence to a ```` ```probe ````
   fence and drop the leading `probe` line — pasted as-is, the block is never
   parsed and the claim never exists. Copy one of the spec's own
   blocks as the shape; never invent an anchor `type` its anchor registry does
   not serve — where none observes the behaviour, the honest anchor is
   `{"type": "none", "reason": "…"}` naming the phase that will make it
   observable.
3. **The escape** — the single line `Done when: no claim — <reason>`. Permitted,
   and **counted**: `/vet-plan` reports every plan that takes it, and a reason
   that only says "hard to probe" is a defect, not a reason. Docs-only and
   plan-edit plans are the honest users of it.

`/implement-plan` and `/verify-plan-status` read this section at closeout: a
landed plan whose named claims do not read `confirmed` is stamped
`SHIPPED — UNCONFIRMED (<claim ids>)`, never bare `SHIPPED`.

**Do not add a `## Gates` section.** That block (`<!-- GATE-SWEEP:BEGIN -->`)
is machine-managed by `/gate-sweep`, and the `unit_ready` coord gate itself
is registered by `/vet-plan` §5.4 only once the plan is stamped VETTED. A
freshly drafted plan has neither yet.

Use `Write` — this is a new file, not an edit.

**Then commit and push it immediately, stamped `DRAFT`.** Author the plan in a
worktree — never the primary/shared checkout — and commit + push the new file at
creation, before it is vetted. An untracked plan is invisible to coord's
`conflict_check` and to the plan registry (so `/preflight`'s duplicate-work guard
can't see it), and it is unreadable by whoever has to vet it. `DRAFT` is a free
status; the order is write → commit → vet. (If the plans directory is not a git
repo — see [Plan directories](#plan-directories) — the file on disk is the whole
ritual.)

**A push is not the publication — land the plan with the helper.** A branch
pushed with no pull request, onto a repo that needs one, never reaches `main`:
the plan is published to `origin` and permanently invisible to every
`origin/main` reader, which is the population a peer vetter, `/preflight` and
the plan registry all read. Measured 2026-09-02, **9** plan
stems were pushed to `origin` and never proposed at all — no PR in any state, on
any branch carrying the stem — one of them a plan authored the day before by this
very step. So publish the new plan with:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/land-plan-stamp.sh --based-on new \
  "<plans-repo-root>" "<repo-relative plan path>" "<local plan file>" \
  "docs: add <plan-stem> (DRAFT)"
```

`--based-on new` asserts the path is not on origin yet. Exit 7 (STALE BASE)
means a plan already exists at that path: you are not creating it, you are
overwriting a peer's — pick a different stem, or read that plan instead.

Whether the plans repo needs a PR is decided by the helper's ruleset probe of
its default branch, not asserted here. With no PR-requiring rule it lands the
blob directly and prints `LANDED <commit|unchanged> <blob>`; with one, or when
the probe cannot tell, it cuts a fresh branch, opens a new PR with
**`gh pr create`** — the only opener it runs — with a line-anchored
`Plan: <stem>` marker in the body, and prints `PROPOSED <pr-url|branch> <branch>`.
To open it with `coord_create_pr` instead, set `LAND_PLAN_STAMP_NO_PR=1`: the
helper pushes and reads back the branch, prints it, and opens nothing; then open
the PR in `/implement-plan` Step 4.5b's served door order (the runner's loopback
door sits between the coord door and the `gh` fallback). When stderr carries a `SUPERSEDES_SUFFIX` line, append its value (it begins with a space; keep it) to the title you open the PR with; when it carries a `SUPERSEDES_BODY_LINE` line, put that line's value on its own paragraph just above the body's `Plan:` line. A `PROPOSED` stamp that declares supersession (its title ends `(supersedes #…)`, including a suffix you appended from `SUPERSEDES_SUFFIX`, or its body carries the `Supersedes (earlier stamps of this plan by this session)` line) obliges you to park each named predecessor and register its close, per `git-operations` `park-the-predecessor-while-its-successor-is-in-flight`.
It never pushes to an existing branch. A non-zero exit means the plan is NOT
published; report it. On `PROPOSED`, READ the PR back with
`gh pr list --repo <owner/repo> --head <branch> --state all --json number,state,headRefOid,url`
and take the PR number only from a row whose `headRefOid` is the head the
helper pushed (read it with `git -C <plans-repo-root> rev-parse origin/<branch>`, the ref the helper's own fetch leaves; its `PROPOSED` line names the branch, not the sha), never from the create call's exit status or output —
`--state all`, not `--state open`: an empty open-only answer cannot tell
"never proposed" from "closed under you". **Never `gh pr merge`, never
`--admin`** — coord is the sole merge authority. Runbook:
`knowledge-base/qontinui-specific/bodyless-work-units-and-stranded-plans.md`.

Note what publishing the plan does **not** by itself buy you: it does not make the
coord work unit's `vetted` status reachable.

**Do not restate the attestation rule in the plan you write.** Read it live and
link to it: `/policy get policy plan-discipline` (the Attested bullet and
`vetting-independence-is-context-independence`) and
`/policy get policy verification-and-evidence`
(`independence-is-context-not-credential`). A plan header that hardcodes the
mechanism goes stale the moment the operator moves it, and a stale rule read at
session boot for free beats a live one that costs a tool call — so the copy wins
and the plan misleads every later reader
[policy: never-pin-a-mutable-policy-value].

That has already happened. This command previously described a six-tier
`non_author_allows_identities` ladder over `{device, agent, session}` for the
work-unit check. **That was wrong about the code**: re-verified on qontinui-coord
`origin/main` 2026-10-03 at `f32fb04ad`,
`work_unit_registry::authorize_target_transition` takes the two actor keys
**plus an optional `independence` declaration** (`{verified, against, context}`),
and does the device-grain `owner == attester` compare **only when no
declaration is sent** — a well-formed one authorizes an Attested transition
without that compare, while still refusing `attester_unresolved` when the
caller's token derives no actor key; the gate ladder (`non_author_verdict` since
qontinui-coord#4928, formerly `non_author_allows_identities`) is called only from
`gates.rs`. Fourteen plan status blocks now carry that invented ladder as fact.

⚠️ **Whether the coord instance serving YOU advertises that declaration is a
READ, never an assumption — and NOT the one your own tool list answers.**
Measured 2026-09-23: the authoring session's advertised
`coord_work_unit_transition` schema carried four properties while the door
carried six, so a session trusting its own tool list would have recorded "not
served" when the door said otherwise. Read the door — `coord-revive.sh tools`,
then look for `independence` in that tool's `inputSchema` — and take the worked
declaration from `/vet-plan` → `self_attestation_forbidden`; if your own tool
list is the stale one, send it with
`coord-revive.sh call coord_work_unit_transition '<json>'` rather than the tool
your session advertises, and verify by read — a zero exit is not evidence the
write landed. The declaration is STORED on the unit, so one you did not earn is
a false witness statement with your actor key beside it.

⚠️ **Never re-allocate to get past `self_attestation_forbidden`** — a re-allocate no longer changes the verdict by itself (qontinui-coord#2561 — the refusal now says in its own words that the compare reads the device, not the agent id). A different hole — in GATE clearance, not this refusal: the `agent_non_author` ladder's caller-mintable session rung — was closed by qontinui-coord#4928 (plan `2026-09-26-gate-ladder-session-rung-is-caller-mintable-so-tier-5-proves-a-session-not-an-actor`): a differing session pair no longer admits, so minting one gets you nothing.
The re-allocate prohibition is that refusal's alone: `attester_unresolved` wants a caller
coord admits as an SoD actor, which is a credential remedy rather than a route
around a control.

What you may safely rely on, because it is mechanism rather than policy: the
plan FILE's own status stamp is always yours to write, and the coord transition
is best-effort — if it refuses, record that the status write was skipped and
why, and never report the underlying work as blocked because a status string
could not be written [policy: bookkeeping-writes-waivable-at-the-floor].
Publish for reviewability, `conflict_check` and the durable record.

### 6. Report

Under 100 words:
- The plan's path and title.
- Phase count and repo(s) touched.
- Size of the Discovered-prior-art table (roughly — "6 prior-art hits").
- Any question left genuinely open for the user (Step 4).
- The natural next step: `/vet-plan <path>` (or `/pvi <path>` to also
  implement it end-to-end).

## Rules

- **Ground every claim.** No `file:line` citation goes into the plan
  without having been verified via `Grep`/`Read` this session. "Almost
  certainly exists" is not good enough — that's exactly what `/vet-plan`
  exists to catch, but a plan that needs no correction is a faster plan.
- **DRAFT only.** Never stamp `VETTED` — that status, and the coord
  work-unit + gate registration that comes with it, belongs solely to
  `/vet-plan`.
- **Policy first.** Step 2b is mandatory before research and design, and the plan carries a `## Policy applied` section.
- **Don't duplicate an existing plan.** Step 2 is mandatory before writing.
- **Parallelize research.** Grep/Glob/Read concurrently; spawn `Explore` for
  anything broader than a single targeted lookup.
- **One new file.** The plan `.md` is the only thing this command writes.
