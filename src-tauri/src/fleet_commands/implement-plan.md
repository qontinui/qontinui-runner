# Implement Plan

Execute an approved implementation plan end-to-end in a single session, without stopping between phases.

**Prerequisites:** A plan must already exist and be approved in the current conversation.

## Arguments
- `$ARGUMENTS` - Optional: specific notes or constraints for this implementation run
- `--phase N` — Optional. On a **phase-claimable** plan (`/preflight` §0c's
  parsed declaration — `How to take a phase` / `independently claimable` /
  `Phase-Claimable: yes`, never inferred), scopes THIS ENTIRE RUN to phase N
  alone: Step 0.6 claims and Step 1 spawns cover phase N only, never the
  "for each phase" whole-plan loop those steps otherwise run. See "Phase-scoped
  runs (`--phase N`)" below for exactly what narrows and what does not. Passing
  `--phase N` against a plan that is NOT phase-claimable is a usage error —
  report it and stop before Step 0.4, rather than silently scoping a plan that
  was never declared safe to split.
- `--lane <owner/repo>/<name>` — Optional. Implement the plan in a shared
  **plan lane** and release it into the lane's batch instead of opening a PR
  of its own. See "Lane mode (`--lane`)" below for the six steps it changes;
  without the flag nothing changes. `--lane <owner/repo>/<name> --close
  --batch <n> [--backstop] [--retry]` with no plan closes that batch (the
  continuation of the batch's close gate; the backstop gate adds `--backstop`,
  a rebase-conflict retry adds `--retry`).

## Plan directories

Every plan path below resolves from one environment variable. The qontinui runner
injects it into agent sessions from its `paths.plans_dir` setting; a session
launched outside the runner will not have it.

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
  that does not have it. Never assume an absolute path
  from another machine, and never write a plan somewhere you had to guess.
- **Suite directories** — a multi-plan suite lives in its own directory *beside*
  `$QONTINUI_PLANS_DIR` (`$QONTINUI_PLANS_DIR/../<plan-dir>/`), optionally carrying an
  `00-index.md`.

**Neither directory has to be inside a git repo.** Wherever this skill commits or pushes
a plan edit it first checks `git -C "<dir>" rev-parse --is-inside-work-tree`; when that
fails, the edit on disk is the whole ritual. Nothing here requires a second repo.

## Phase-scoped runs (`--phase N`)

*(Plan `2026-09-06-multi-phase-plans-have-no-per-phase-lifecycle-in-vet-plan-preflight-and-coord`
Phase 1/Phase 2 item 3 — canonical spec; `/preflight` §0c defines the phase
reserve key this section's claim reuses, and `/vet-imp`'s Arguments section
forwards `--phase N` here as well as to `/vet-plan --phase N`.)*

`--phase N` narrows THIS RUN to a single phase of a phase-claimable plan. It
changes seven things below and nothing else — every other step (Step 0.4's
dependency gate, Step 0.5's IN PROGRESS stamp, Step 4/4.3-4.7's PR flow, Step 6's
SHIPPED-stamp gate) still applies to the WHOLE plan document exactly as written,
because a phase-scoped run is one session's contribution to a plan multiple
sessions are implementing concurrently, not a separate plan.

1. **Step 0.6's phase-claim loop and Step 1's "for each phase" spawn loop each
   run over exactly ONE phase — phase N — not every phase in the plan.** Every
   other mechanic in those two steps (the resource key
   `plan:<plan-stem>:phase:<n>`, `kind: "phase"`, the owner token, the
   heartbeat ledger, the conflict-resolution flow on a foreign `held`) is
   unchanged; only the loop bound narrows from "every phase" to "phase N".
2. **Step 0.5's, Step 0.6's and Step 0.47's step 6's withdraws of the
   vet→implement safety net target the PHASE-QUALIFIED gate, not the bare
   one.** Look up the gate row
   whose `phase_name` is `vet→implement safety net (phase N)` for this specific
   N — never the bare `vet→implement safety net`, which on a phase-claimable
   plan is `/vet-plan` §0.21's WHOLE-PLAN net and is not this phase's concern:
   it dispatches the whole plan, which neither this run nor its hold gate
   carries. `/vet-plan` §0.21 point 3 arms no net at all on a phase-scoped vet,
   so the usual answer here is no row: say so and carry on. Step 0.45 (d) is
   the exception and still retires the bare net: its hold stamps the whole
   plan HELD and blocks the unit, so the whole-plan net's run would stop at
   Step 0.45 check 1, a session spent for nothing.
3. **Step 0.5's IN PROGRESS stamp becomes a scoped status line, not a
   whole-plan block replace** — the same splice `/vet-plan` §0.21 point 2 uses
   for a scoped VETTED line, applied to IN PROGRESS: append (never replace) a
   line `Phase N: IN PROGRESS <date> (session <short-id>).` after the existing
   status paragraph, via the same separate-index pinned-`$BASE` push recipe.
   The single-stamp invariant governs the top-level `> **Status:` blockquote
   only; a phase-scoped line is not that blockquote and does not compete with
   it. **Do not run the guarded-state disposition table (case 0-3) against the
   whole-plan stamp on a phase-scoped run** — that table decides whether THIS
   session may move the PLAN's own lifecycle word, which a single-phase run
   never does.
4. **Step 6's SHIPPED stamp is a whole-plan decision and is UNCHANGED — a
   phase-scoped run does not make it.** When phase N's work lands, record it
   the same way `/vet-plan` §0.21 point 4 records a phase-scoped vet verdict,
   in the object keyed by phase index, written ONLY as this `metadata_patch`:
   `{"phase_vets": {"<N>": {"verdict": "shipped", "date": …, "session": …, "pr": …}}}`.
   Send all four fields, never a read-modify-write and never an array, so it
   sets `metadata.phase_vets.<N>` and leaves every other phase's entry alone. It replaces that phase's `/vet-plan` entry by design: one verdict per phase, the latest (no consumer reads `phase_vets` today).
   Whether the WHOLE plan is now SHIPPED is a separate question this run does
   not answer — leave the plan's own status word to whichever session (this
   one or a later one) is implementing the last remaining phase, or to
   `/verify-plan-status`.
5. **Step 0.47's hold gate anchors on `"repo_intake hold (phase N)"`, not the
   bare `"repo_intake hold"`** (its step 1), and its continuation carries this
   run's arguments, `--phase N` included. coord de-duplicates a registration
   onto an open gate with the same work unit, `phase_name` and predicate,
   whatever its continuation, so on one shared anchor a phase hold and a
   whole-plan hold would collapse onto one gate that resumes only the first
   run's work.
6. **Step 0.5's "Retire the repo-intake holds this run supersedes" retires
   only phase N's holds**: a bare-anchor hold whose continuation carries
   `--phase N`, the `repo_intake hold (phase N)` hold, and `/implement-phase`'s
   `repo_intake hold — Phase N` hold. It leaves the whole plan's hold armed,
   because a whole-plan hold is the trigger for the other phases,
   which this run does not carry. It runs even though this run arms no
   implement→ship net: it follows that step, which reports
   `NO implement→ship net (phase-scoped)`.
7. **Step 0.47 reads phase N's `Commits to:` line, not the union of every
   phase's.** It runs `intake-repos --phase N`
   [policy: planning-and-scope/the-intake-cap-is-read-for-the-repos-a-run-commits-to],
   so a phase that commits nothing to a held repo is not held behind that repo's
   backlog; its skip is reported with scope `phase:<N>`.

Everything else in this skill — Step 0.4's dependency gate, the concurrent-work
reconnaissance in Step 0.45, the plan reserve in Step 0.48 (still whole-plan;
`--phase N` adds the NESTED phase claim on top of it, never instead of it), the
PR flow in Step 4 onward, and Step 7's `/unattended` — reads "the plan" exactly
as it would on a whole-plan run, because a phase-scoped run is still one run
against the one plan document.

## Lane mode (`--lane`)

*(Plan `2026-12-12-plans-land-in-lanes-so-one-pr-carries-several-plans`
Phase 2 — canonical spec; D1, D3, D4, D6, D7, D8 and POLICY_GAPs 1–2 of that
plan are the design this section implements. `/implement-phase` and `/vet-imp`
forward `--lane` here verbatim.)*

**Without `--lane` nothing in this section applies and no step below changes.**
The flag is the arm: a run without it takes today's path, one worktree and one
PR per plan.

With `--lane <owner/repo>/<name>` the plan is implemented on a shared **plan
lane** — one branch (`lane/<name>/<batch>`), one worktree and one coord lease —
and is *released* into the lane's current batch instead of opening its own PR.
The batch lands later as ONE lane PR carrying every released plan's `Plan:`
marker, opened by whichever session closes the batch. This section changes six
steps and nothing else; every hook below points back here.

**Two served clauses govern it, and both are read LIVE at L1** (never from this
summary, which they override): `git-operations`
`a-plan-lane-lease-holder-owns-the-lane-branch-and-worktree` (who owns the lane
branch and worktree, and when recovery may move a lapsed holder's work) and
`planning-and-scope`
`a-released-lane-plan-is-watched-by-its-read-back-lane-close-gate` (what makes
a released plan WATCHED). Both are bounded to qontinui/qontinui-coord and to
this plan's lanes, and both expire on their own terms.

**The tool is `lane.sh`**, kept in the plans repository's `<plans checkout>`
at `investigation-results/2026-12-12-plan-lanes/lane.sh` — on this fleet,
`bash <workspace-root>/qontinui-dev-notes/investigation-results/2026-12-12-plan-lanes/lane.sh`.
That shared checkout is routinely hundreds of commits behind `origin/main` and
must never be pulled to catch up (served `git-operations`
`shared-checkout-route-around`). When that path is absent, or the checkout's
copy differs from `origin/main`'s, read it at `origin/main` through the pinned
reader and run the saved copy:

```bash
git -C <plans checkout> fetch origin +refs/heads/main:refs/remotes/origin/main
bash <workspace-root>/qontinui-claude-config/scripts/lib/pinned-read.sh --root <plans checkout> \
  cat refs/remotes/origin/main investigation-results/2026-12-12-plan-lanes/lane.sh --save "<scratch dir>/lane.sh"
bash "<scratch dir>/lane.sh" <verb> --lane <owner/repo>/<name> --tenant <owner tenant> ...
```

A pinned read that does not answer FOUND is UNKNOWN: take today's path (L1).

**Every `lane.sh` call passes `--tenant <owner tenant>`** — the tenant PROVEN
to own the lane repo by `ctc_owner_tenant <owner/repo>` (the owner probe the
"Coord access" section of the workspace CLAUDE.md names), never a default and
never `$QONTINUI_TENANT_ID` by inheritance (served `coordination`
`repo-writes-go-to-the-owning-tenant`). An unproven owner is UNKNOWN: L1 does
not admit.

**Its contract** — one stdout verdict line, first token is the verdict, and
the exit code agrees with it. Branch on the verdict token, never on the prose
after it. Exit `2` is a usage error on every verb, and `UNKNOWN reason=` (5)
is a possible answer from every verb.

| Verb | Verdicts (exit) |
|---|---|
| `acquire --lane L --stem S --worktree <abs>` | `LEASE_GRANTED lane= batch= tip= branch=` (0) · `LEASE_HELD lane= holder=` (3) · `RECOVERY_NEEDED lane= reason= stem= holder_session=` (4) |
| `heartbeat --lane L` | `HEARTBEAT lane= result=ok` (0) · `LEASE_HELD lane= holder=` (3) |
| `release --lane L --stem S --review-id <id> --verify-log <file>` | `RELEASED tip= … lease=` (0) · `REFUSED condition=<dirty_tree\|missing_plan_trailer\|no_verify_banner\|ratchet_raised\|missing_review_id\|unpushed_tip> detail=` (4) |
| `record-gates --lane L --batch <n> --close-gate <uuid> --backstop-gate <uuid> [--pr-gate <uuid>]` | `RECORDED …` (0) |
| `close --lane L --batch <n>` | `CLOSED pr_body=<file> branch= tip= … lease=` (0) · `ALREADY_CLOSED batch=` (0) · `LEASE_HELD` (3) · `REFUSED condition=<rebase_changed_content\|empty_batch\|dirty_tree\|unreleased_tip\|batch_mismatch>` (4) |
| `evict --lane L --stem S` | `EVICTED ref=lane-evict/<stem>/<8 hex> tip= … lease=` (0) · `EVICTED ref=none` (0: nothing unreleased to move — a RELEASED plan's commits are never moved) · `LEASE_HELD lane= holder=` (3) |
| `status --lane L` | `STATUS lane= holder= holder_session= stem= batch= released=<n> closed= stems= tip=` (0) |

`--worktree` defaults to `$PWD` on every verb except `acquire`, which needs it
explicitly — so run the other verbs from inside the lane worktree. The lane's
ledger lives in the LANE repo on origin at `refs/lanes/<name>/ledger`;
`lane.sh` writes it, never this skill by hand. There is no lease-release verb:
`release`, `close` and `evict` drop the lease themselves and say so in their
`lease=` field — read it.

**`UNKNOWN` never admits.** An unread lease, tip, ledger or verdict holds; it
is never read as granted, released or closed (served
`verification-and-evidence` `unknown-must-not-render-as-a-default`).

**Finding a lane PR.** Every lane-PR lookup below reads `coord_pr_status`
(`repo`, `head_branch=lane/<name>/<n>`) first, and falls back to the `gh pr list`
spelled there only when coord does not answer.

### L1. Admission — before Step 0.47

Run after Step 0.4's dependency gate and before Step 0.47. A plan is **not
admitted** to a lane, and this run continues on today's path with the flag
dropped (say so in the Step 6 report: `lane: not admitted (<reason>)`), unless
ALL of the first three hold and none of the rest does:

1. **The lane repo is `qontinui/qontinui-coord`** — the only repo both clauses
   cover.
2. **Both clauses are served and in force**, read live this run (`/policy get
   policy git-operations` and `/policy get policy planning-and-scope`): each
   clause is present, and none of its expiry conditions holds — the lane plan
   does not read SHIPPED, SUPERSEDED or OBSOLETE, its Phase 5 verdict is not
   FAIL, and today is not past 2027-02-28. A read that fails is UNKNOWN, and
   UNKNOWN does not admit.
3. **The owner tenant is proven** (`ctc_owner_tenant qontinui/qontinui-coord`
   answers a tenant this device may act in).
4. **A known wait.** A phase that waits on the operator, on another repo's
   land, or on a deploy — any phase whose `Gate:` line names a predicate this
   run cannot satisfy by committing in the lane repo.
5. **An unlanded `Depends-On:` outside the lane.** A dependency Step 0.4 read
   as not yet on `main`, unless `lane.sh status` names it in `stems=` of this
   same lane.
6. **A D10 exemption.** A red-main fix (`/fix-red-main`) or a fix on `main`
   for a red lane batch's cause; a security fix or a `security-grant` plan;
   urgent work the plan or the operator marks as needing its own land; an
   alembic migration or any cross-repo lockstep change; a change to a gating
   workflow; fixer, steward or shepherd work; a diff that touches the lane
   repo's merge-profile escalate paths.
7. **A second repo.** The plan's `**Repo(s):**` names a repo other than the
   lane's `<owner/repo>` that this run would commit code to (plan stamps in the
   plans repository excepted — they go through `land-plan-stamp.sh` as always).
8. **D5 depth.** The previous batch's lane PR (`lane/<name>/<n-1>`, read with
   `gh pr list --repo <owner/repo> --head lane/<name>/<n-1> --state open`) is still open AND the
   current batch (`lane.sh status`) already stands at a close trigger (k plans
   released, or the diff cap). At most one open lane PR plus one assembling
   batch: the batch cannot take another plan until its predecessor lands. An
   unreadable PR list is UNKNOWN and does not admit.

Intake is unchanged: Step 0.47 still runs, a lane changes no plan's intake
class, and on a HOLD repo the plan is admitted only on its own honest
`Intake-exempt:` line (plan D9). A plan that IS admitted keeps every other early
step as written: Step 0.48's plan reserve, Step 0.5's IN PROGRESS stamp, Step
0.6's phase claims.

### L2. The lease replaces worktree allocation

Wherever this skill would allocate a worktree for the lane repo (the Rules
bullet "Edit work runs in an allocated worktree", Case 2c item 1), this run
instead takes the lane's lease on the lane's worktree.

**Which worktree.** The lane's one allocation (`allocate-worktree.sh` with no
`--work-unit`; plan open question 4; with the plan's `--intake-exempt` when L1
admitted it on that line, as "Allocate THROUGH coord" says), on this device. When none exists here,
allocate it once that way, then read `lane.sh status` (`tip=`) BEFORE
acquiring:

- **`tip=<sha>`** — `git fetch origin refs/lanes/<name>/ledger` and the lane
  branch, then `git checkout --detach <sha>`.
- **`tip=none`** (the lane has no ledger yet) — leave the fresh allocation at
  origin's default branch; `acquire` opens batch 1 from that branch itself.

`acquire` accepts a clean worktree whose HEAD is the batch tip or an ancestor
of it (it fast-forwards that case). It answers `RECOVERY_NEEDED` for a dirty
tree, for a HEAD carrying commits the tip does not, and with
`reason=origin_unreleased` when the lane branch on origin is not at the
ledger's released tip.

```bash
bash <lane.sh> acquire --lane <owner/repo>/<name> --tenant <owner tenant> \
  --stem <plan-stem> --worktree <abs lane worktree>
```

- **`LEASE_GRANTED`** — record `batch`, `tip` (this is `tip_at_acquire`) and
  `branch`. Every phase agent works in that worktree, on that branch. While the
  lease is live the lane branch and worktree are this run's (served
  `git-operations` `a-plan-lane-lease-holder-owns-the-lane-branch-and-worktree`):
  before the batch closes it only APPENDS to the branch, by fast-forward pushes.
  **Keep the lease alive**: `lane.sh heartbeat --lane L --tenant <t>` at every
  phase boundary and at least every 10 minutes (or put the lane key
  `lane:<tenant>:<owner/repo>:<name>` on the claim-heartbeat ledger). The ttl
  is 1800 s, the lease lapses after 30 silent minutes, and the hold box is 8 h
  (plan D3). `HEARTBEAT` (0) is the only good answer. On `LEASE_HELD` (3) or
  `UNKNOWN` (5) the lease is not this run's: **push nothing**. Re-`acquire`, and
  re-read the origin tip and the ledger before any push; if the lease cannot be
  re-taken, evict this plan (L6).
- **`LEASE_HELD`** — another plan holds the lane. Do not wait in-session: take
  today's path for this plan (drop the flag, report `lane: held by <holder>`),
  or end the run with a gate whose continuation re-runs this command with
  `--lane` verbatim. Never work in the lane worktree without the lease.
- **`RECOVERY_NEEDED stem=<s> holder_session=<id>`** — the prior holder left a
  dirty tree or an unreleased tip. **When `holder_session=` is THIS run's own
  session** (a resumed run finding its own earlier work — a re-dispatched run is a new
  session and never matches), the
  work is this run's: go straight to L6 for `<s>` — never wait on yourself.
  Otherwise recovery moves another session's work, so it
  runs only when the served clause calls the lease LAPSED, every reading taken
  live:
  1. the prior holder's lane claim **lapsed**. The `RECOVERY_NEEDED` answer
     itself is that live reading:
     - `lane.sh` takes the lease BEFORE it inspects the tree (`take_lease`).
     - It prints `RECOVERY_NEEDED` only after coord answered `granted` or
       `renewed` to this run. A `held` answer exits `LEASE_HELD`, and any
       other answer exits `UNKNOWN`.
     - coord grants a lease only once the prior holder's claim expired or
       was released.

     So do not ask coord again whether the claim is "expired". A read now
     names THIS session (the id `lane.sh` resolves:
     `$QONTINUI_AGENT_SESSION_ID`, else `$CLAUDE_CODE_SESSION_ID`). Reading
     that as UNKNOWN would make recovery unreachable;
  2. the prior holder's session (`holder_session=`) meets conditions 1, 2 and 4
     of `git-operations` `finished-owner-with-no-claim-counts-as-gone-for-route-around`
     (row `finished` or `closed`; send gate `promptable.verdict: no`;
     `last_acted_at` at least 60 minutes old), or its row reads `closed`;
  3. that session holds **no live claim** (`coord_who_is_working_on` /
     `coord_session_census`).

  Any reading UNKNOWN or failing counts as live: evict nothing, wait, and after
  60 minutes of waiting post a coord finding naming the lane and the reading;
  this plan takes today's path. When all three hold: `lane.sh evict --lane L
  --stem <s> --tenant <t>`, then post a finding naming the lane, the evicted
  stem, the evict branch's sha and that stem's `tip_at_acquire`, and
  `coord_send_message` the stalled session (`session:<holder_session>`) with
  the `lane-evict/…` ref and that `tip_at_acquire`. That session is finished
  or closed (condition 2), so the message alone continues nothing. Unless the
  evict was a regeneration evict (L6, "A regeneration evict"), also register,
  and read back, a `time_elapsed` 60 s gate on the evicted plan's work unit
  (`phase_name` `lane-evict <s> replay`) carrying L6's replay continuation for
  `<s>` with `arm=now`. If that gate does not read back, the finding says the
  evicted plan is NOT continued. Then `acquire` again. An evict that answers `LEASE_HELD` or `UNKNOWN` counts as live: move
  nothing, take today's path. **One evict-and-retry per run**: a second
  `RECOVERY_NEEDED` means today's path. Name the evicted stem and its ref in the Step 6 report.
- **`UNKNOWN`** — take today's path, or wait behind a gate. Never proceed as
  if granted.

### L3. Commits — the `Plan:` trailer is mandatory

Every commit this run makes on the lane branch carries the line-anchored
trailer `Plan: <plan-stem> phases: <n>` (the phases that commit delivers;
`delivers: complete` on the commit that finishes the plan), beside the harness
trailers Step 4 already requires. That trailer is the only per-plan attribution
the lane PR has: coord reads `Plan:` lines from commit messages as well as from
the PR body (`parse_plan_citations_scoped`), and D6's bisect at the plan
boundaries reads them. **Check it locally BEFORE the push**: walk
`git log --format=%B tip_at_acquire..HEAD` per commit and fix any message that
lacks it (reword your OWN unpushed commits only). **Never amend or reword after
a push** — the branch is append-only for a holder. A body line of your own that
happens to begin `Plan:` is also read as a citation: rewrap it.

Phase agents get the same instruction in their Step 1 prompt, plus: commit on
the lane branch, never push, never rebase, never open a PR.

### L4. Release replaces Step 4.5b

Steps 4, 4.3, 4.4 and 4.4b run as written — the review stays **per plan**
(plan D7), over this plan's range `tip_at_acquire..HEAD` on top of its
batch-mates. Then, instead of Step 4.5's PR body and Step 4.5b's PR:

1. **Full local verification** through the lane repo's own verification
   wrapper (the one its CLAUDE.md names for that repo), with stdout AND stderr
   teed to one file (`… 2>&1 | tee <file>`); that file is `--verify-log`.
   `release` accepts the banner that shows how many tests ran: cargo's
   `test result: ok. N passed`, the wrapper's `tests_ran=N`, or nextest's
   summary line. Regenerate any derived inventory with its own test's command
   first; never raise a ratchet to make a release pass.
2. **Check the trailers (L3), then run `release` ONCE BEFORE pushing** (the
   command in item 3). `release` does NOT push: it reads the tip back with
   `git ls-remote` and refuses `unpushed_tip` when origin does not hold it.
   That check runs LAST, after the trailer, ratchet and review-id checks, and
   a refusal writes nothing. So `REFUSED condition=unpushed_tip` on this
   pre-push call means every other condition already passed: only then push
   the lane branch yourself (`git push origin HEAD:refs/heads/<branch>`, a
   fast-forward, no force) and run `release` again. Any OTHER refusal is
   fixed (item 4) before anything is pushed, because a pushed, unreleased
   tip makes every later `acquire` answer `RECOVERY_NEEDED
   reason=origin_unreleased`. An `UNKNOWN` from this pre-push call
   (`origin_unreadable`, `ledger_unreadable`, …) has pushed nothing: retry
   the call, and never evict for it. Item 4's `UNKNOWN` arm is for the
   post-push call only.
3. **Release**, from the lane worktree:

   ```bash
   bash <lane.sh> release --lane <owner/repo>/<name> --tenant <owner tenant> \
     --stem <plan-stem> --review-id <review id> --verify-log <file>
   ```

   **The review id** is the Step 4.4 record of this plan's clean review round:
   `review-arm:<session-id>@<reviewed_head_sha>` — the session id
   `review-arm-record.sh` keyed `~/.qontinui/review-arm/<session-id>.json` on,
   and the `reviewed_head_sha` of the `reviews[]` row it wrote for this plan
   (`plan_stem` equal to this stem). A run whose review-arm artifact was NOT
   written (no session id resolved) has no review id: do not invent one —
   `missing_review_id` is the correct refusal.
4. **Branch on the verdict.** `RELEASED tip=<sha>` — go on to item 5.
   `REFUSED condition=<c>` — fix the named condition and release again;
   `dirty_tree` and `unpushed_tip` are this run's own state, `ratchet_raised`
   means revert the raise, never argue it, and `missing_plan_trailer` after a
   push cannot be fixed by rewording (L3) — evict (L6). `missing_review_id`
   with no review-arm artifact cannot be fixed in this run (do not invent an
   id): nothing has been pushed (item 2), so evict this plan (L6, the
   origin-at-`tip_at_acquire` arm) and take today's path. `UNKNOWN` — the push may
   have landed while the ledger write did not, or the release may have been
   recorded and its answer lost: **re-read the ledger** before deciding
   (`git fetch origin refs/lanes/<name>/ledger` and its `ledger.tsv`). Only a
   `release` row for this stem whose `to` column equals this run's pushed HEAD
   means THIS release landed — `stems=` membership does not, since an earlier
   partial release of the same stem also puts it there. No such row means
   nothing was released for this HEAD, and the pushed commits are on a branch no PR
   carries and no ledger row names, which `/unattended` classifies DROPPED —
   evict (L6) rather than leave them unattributed.
5. **Stamp the plan header** with one added line, written through
   `land-plan-stamp.sh` like every other stamp:
   `> Lane: <owner/repo>/<name> batch <n>, released <UTC time> at <sha>`.
   **No new status word** — a released plan stays `IN PROGRESS` and its work
   unit stays `in_progress` (served `plan-discipline`: `archived` is not a
   status, and neither is `released`). Partial release at a phase boundary is
   allowed: trailer `phases: 1,2`, and the remaining phases re-queue.

Steps 4.5, 4.5b and 4.8 do not run for the lane repo — they are the lane PR's,
and run once, at close (L5). Step 4.7 corroborates the review-arm artifact
against PRs this run opened; a release run opens none, so it records that and
corroborates nothing. Step 4.6's follow-up edges cite the lane branch and the
released tip where they would cite a PR. Any OTHER repo this run committed to
(plan stamps aside) means L1 admitted wrongly: that repo's PR follows today's
path.

### L5. What this run leaves watched — instead of a `pr_merged` gate

A released plan has no PR yet, so Step 6's `pr_merged` gate has nothing to
name. **The batch's close and backstop gates are the watch until the lane PR
opens** — served `planning-and-scope`
`a-released-lane-plan-is-watched-by-its-read-back-lane-close-gate`; it governs
over this summary:

1. **Read `lane.sh status`** and record `batch`, `closed=`, `tip` and the
   released stems from `stems=` (or the ledger's release rows) — never infer
   them from the `released=` count.
2. **The gate pair.** A batch closes on the first of: k plans released (pilot
   k = 4), T = 12 h since its first release, 1 500 changed lines or 40 files,
   or 2 h idle with no eligible plan queued (plan D4; the ledger carries Phase
   0's re-registered values when they differ). Both gates hang on **the work
   unit of the batch's FIRST released plan** (the first stem in `stems=`), with
   `phase_name` `lane <owner/repo>/<name> batch <n> close` and
   `lane <owner/repo>/<name> batch <n> backstop`. Read that unit's gates
   (`coord_gate_list`). **Whenever the read finds no open pair for this batch**
   — on the batch's first release, or later because a pair is missing —
   register BOTH through `/gate`:
   - the **close gate** `{"kind":"time_elapsed","duration_secs":<D>}`, where
     `D` = T − (now − the batch's first release time), floored at 60 s. The
     first release time is the `time` column (UTC) of the earliest `release`
     row for batch `<n>` in the ledger's `ledger.tsv`, so a pair registered
     late, or re-registered, still fires no later than T after the first
     release. Continuation
     `{"action":"run_skill","skill":"implement-plan","args":["--lane","<owner/repo>/<name>","--close","--batch","<n>"]}`;
   - the **backstop gate** `{"kind":"time_elapsed","duration_secs":<D + 7200>}`
     (T + 2 h), continuation
     `{"action":"run_skill","skill":"implement-plan","args":["--lane","<owner/repo>/<name>","--close","--batch","<n>","--backstop"]}`
     — the `--backstop` marker is how the closing run knows which gate
     dispatched it.

   When a pair exists, read back THOSE gate ids and never register a second
   pair. Read both back with their gate ids in full; each must show
   `armed && will_dispatch`.
3. **Record them in the ledger**, after both read-backs:
   `lane.sh record-gates --lane L --tenant <t> --batch <n> --close-gate <id>
   --backstop-gate <id>` → `RECORDED` (0). `UNKNOWN` (5) means the ledger does
   not carry the pair: the plan is NOT watched yet — retry. If it still
   cannot be recorded, post a coord finding naming the lane, the batch, both
   gate ids and the `record-gates` reading, and report the plan
   `IMPEDED (environment)` with that `finding_id`. Never route it to a fresh
   branch or a PR of its own: the batch still carries the released commits,
   and its close gate is armed. The `gates` row this writes is the ledger row
   the served clause's watch reads.
4. **When this release reached a close trigger** (k stems released, or the
   diff cap), this session is the closer: run the close below now, in this run.
5. Step 6 then runs with the plan still `IN PROGRESS`: no SHIPPED stamp, the
   work unit not transitioned, and the report line
   `lane: released <stem> into <owner/repo>/<name> batch <n> at <sha>; watched by close gate <gate_id> + backstop <gate_id>`
   (or, after a close, by the lane PR's `pr_merged` gate).

**Closing a batch** — `/implement-plan --lane <owner/repo>/<name> --close
--batch <n> [--backstop] [--retry]` (no plan stem), or item 4 of L5 inside a
release run. A gate-dispatched close run has no plan.
- It runs this "Closing a batch" procedure, and for opening the lane PR only
  Step 4.5b items 1–3.
- It skips plan resolution and the "plan must already exist" prerequisite.
- It skips Steps 0.x through 6, except the steps this procedure itself names
  (Step 4.4's review in item 5, Steps 4.5, 4.5b and 4.8 at the lane PR). It
  skips Step 4.5b item 0's per-plan `origin/main` re-read: every plan in the
  batch reads `IN PROGRESS` there, and that stop is not this run's to take.
- It still runs Step 7, over its own outputs: the lane PR, and the gates it
  registered and withdrew.

`close` takes the lease itself; do not `acquire` first. The
continuations this procedure registers, spelled out — never paraphrase them as
"this run's args":

- **bare** —
  `{"action":"run_skill","skill":"implement-plan","args":["--lane","<owner/repo>/<name>","--close","--batch","<n>"]}`
  (the close gate's, and every plain re-gate below);
- **backstop** —
  `{"action":"run_skill","skill":"implement-plan","args":["--lane","<owner/repo>/<name>","--close","--batch","<n>","--backstop"]}`
  (the backstop gate's only);
- **retry** —
  `{"action":"run_skill","skill":"implement-plan","args":["--lane","<owner/repo>/<name>","--close","--batch","<n>","--retry"]}`
  (the batch's ONE retry gate, `phase_name`
  `lane <owner/repo>/<name> batch <n> retry`, on the same work unit as the
  pair).

**The one retry is spent** when this run carries `--retry`, or a gate with that
retry `phase_name` already exists on the unit in any state
(`coord_gate_list`) — so a later backstop run sees it too. A
`coord_gate_list` that cannot be read counts as spent: take the hold arm. A **re-gate** below
is a `time_elapsed` gate of 2100 s with the bare continuation, read back: 2100
rather than 1800 because a `REFUSED` close and a `RECOVERY_NEEDED` acquire both
keep the lease until its 1800 s ttl.

**An `UNKNOWN` re-gates only inside the backstop's bound.** An `UNKNOWN` can be
deterministic: for example, `lane.sh` answers exit 5 on every run when no
machine id or session id resolves. A re-gate on it would then fire every
2100 s forever. This rule covers these arms, and only these:
- item 2's unreadable predecessor PR;
- an `UNKNOWN` from item 4's `lane.sh status`;
- an `UNKNOWN` from 5.1's `acquire`;
- an `UNKNOWN` from 6's `close`;
- 5.3's post-push re-gate;
- 5.3's pre-push "retry the call", which retries once in this run and is then
  covered here.

On those arms, a re-gate is allowed only in a **bare run**, and only while the
batch's backstop gate still reads `open` (`coord_gate_list` on the pair's
unit). A bare run is any run that carries neither `--backstop` nor `--retry`,
including L5 item 4's inline close inside a release run. In every other case,
this run takes the retry ladder instead:
- the run carries `--backstop` or `--retry`;
- the backstop gate has left `open`, or a read that succeeded finds none;
- the backstop gate cannot be read.

`record-gates`' `UNKNOWN` is not covered. It has its own arms, before and
after the lane PR exists.

The retry ladder works as follows. If the retry is not yet spent, register
the retry gate (`time_elapsed` 2100 s, the retry continuation), read it back,
and stop. If the retry is spent, take the hold arm, with reason
`UNKNOWN at item <i>: <the verdict's reason=>`. So a deterministic `UNKNOWN`
reaches the hold arm by T + 2 h + 2100 s, at most two runs after the
backstop. A `LEASE_HELD` and a still-open predecessor PR are real waits, and
re-gate as written.

**When `lane.sh status` answers `UNKNOWN`, read the batch from the ledger.**
The same missing identity that makes `acquire` and `close` answer `UNKNOWN`
makes `status` answer it too. Status is where `stems=` and the pair's work
unit come from. Take the unit from the gate that dispatched this run when it
names one, because that gate hangs on the pair's unit by construction.
Otherwise read the ledger:
1. `git fetch origin refs/lanes/<name>/ledger`.
2. Take `stems=` from that ledger's `release` rows for batch `<n>`.
3. The pair's unit is the first released stem's work unit.

These reads only place the gates and name the stems: the run then takes item
4's arm under the bound above, and does not go on to close. The retry gate,
the hold gate and the backstop read hang on that unit, and the hold arm
reports those stems.

If the ledger cannot be read either, post a coord finding naming the lane,
the batch and both readings. Then:
- In a bare run, while the backstop reads open, the open backstop is the
  watch. Stop.
- Otherwise, if the dispatching gate named the unit, take the bound above
  with that unit.
- Failing both, the finding says the batch's released plans are **NOT
  WATCHED**. Report them as `IMPEDED (environment)` with that finding id, as
  L5 item 3 does, and stop.

**`record-gates` answering `UNKNOWN` before a lane PR exists**: keep every gate
registered, say in the coord finding that the ledger's `gates` row is missing
— so the batch's plans are NOT WATCHED — and stop. (After the PR exists, item 8
says what an `UNKNOWN` means there.)

**Recovery in a close run.** A close run has no plan of its own, so L2's
plan-path arms (today's path, report `lane: held`) mean nothing here. When a
dirty worktree or a `RECOVERY_NEEDED` meets this procedure: if its
`holder_session=` (from the verdict, or from `lane.sh status`) is THIS run's
own session, that stem goes to L6, and then this close run re-gates and stops
(a `--backstop` or `--retry` run takes the retry ladder instead, so the
batch is never left without a gate); otherwise post a coord finding naming the
lane, the stem, the holder session and the reason, and take the retry ladder —
retry not yet spent, register the retry gate (`time_elapsed` 2100 s, the retry
continuation), read it back, and stop; retry spent, the hold arm.

**The hold arm** — the terminal arm whenever a batch cannot close on its own.
Register ONE non-expiring gate so the batch stays in front of someone:
`operator_approval` with `clearance_audience` `"agent"`, `phase_name`
`lane <owner/repo>/<name> batch <n> hold`, the bare continuation, and a prompt
naming the lane, the batch and the reason; read it back with its gate id in
full. When that hold gate already reads `open` on the unit, read it back and
register no second one. Do NOT record it with `record-gates --close-gate`: it is not a close
gate. **While held, the batch's released plans are NOT watched** under served
`planning-and-scope`
`a-released-lane-plan-is-watched-by-its-read-back-lane-close-gate` — that
clause's item 1 requires a `time_elapsed` close gate with a deadline no later
than T, and its anti-trigger excludes any other gate. So this run reports
every stem in `stems=` as **IMPEDED** (`/unattended`'s vocabulary), naming the
hold gate id, and posts a coord finding naming the lane, the batch, every
stem, the reason and the hold gate id, which says the plans are not watched
and records a **POLICY_GAP**: the clause has no arm for a held batch; the
proposed amendment is to admit a read-back hold gate. Then stop.

1. **Backstop check — only when `--backstop` is present.** If no lane PR exists
   for batch `<n>` (`gh pr list --repo <owner/repo> --head lane/<name>/<n> --state all`), post a
   coord finding naming the lane, the batch and every stem in `stems=`, then
   continue — the close below is the re-close. Without `--backstop`, skip this.
2. **D5 — the predecessor first.** For `<n>` > 1, read batch `<n-1>`'s lane PR
   (`coord_pr_status`, then `gh pr list --repo <owner/repo> --head lane/<name>/<n-1> --state all`).
   It counts as **landed** when coord reports it landed, OR GitHub reads
   `MERGED`, OR it reads `CLOSED` with its plan commits on `main` by content
   (coord's rebase lands often read `CLOSED` —
   `knowledge-base/qontinui-specific/coord-ff-lands.md`; match by `Plan:`
   trailers and patch ids, not by sha). Landed: continue. Still open, or
   unreadable (UNKNOWN): re-gate and stop. **No lane PR found for `<n-1>` at
   all**: read batch `<n-1>`'s gates (`coord_gate_list` on its first released
   plan's unit). Its `lane <owner/repo>/<name> batch <n-1> hold` gate open —
   the hold arm, reason `predecessor batch <n-1> held`. Otherwise re-gate and
   stop; a `--backstop` run takes the hold arm instead, with reason
   `predecessor batch <n-1> has no PR`, so the wait is bounded. `CLOSED` and NOT landed: the
   predecessor was abandoned under this batch — the hold arm, reason
   `predecessor lane PR closed unlanded`. The reason for waiting: `close`
   rebases `old_base..head` onto `main`, where `old_base` is batch `<n-1>`'s
   frozen head; with that head not yet on `main`, the rebase drops batch
   `<n>`'s base, and the PR would be built without the code it was written on.
3. **Already closed?** Fetch the ledger (`git fetch origin
   refs/lanes/<name>/ledger`) and look in `ledger.tsv` for a `close` row for
   batch `<n>`. When one exists, skip items 4 and 5, and item 6's `close` call: put the
   worktree at that row's `tip` column (`git checkout -B lane/<name>/<n>
   <tip>`, after item 4's allocation step if this device has no lane worktree)
   and go straight to item 6's `ALREADY_CLOSED` arm, with `pr_body=` read from
   the row's `extra` column.
4. **Put the worktree at the batch tip.** As in L2's "which worktree": on a
   device without the lane's allocation, allocate it; then fetch the ledger and
   the lane branch, read `lane.sh status` (`tip=`, `batch=`), and
   `git checkout -B lane/<name>/<n> <tip>` — the named local branch, not a
   detached HEAD, because `close` rebases that branch by name. A worktree that
   is dirty, or whose HEAD carries commits the tip does not, is someone's
   unreleased work: "Recovery in a close run" above decides it, and nothing
   else does.
5. **Regenerate and verify INSIDE the lane, before closing** (plan D4 step 3).
   On the clean tree at the status tip, run full local verification and the
   derived inventories' own tests WITHOUT writing anything, to learn which
   inventories are stale and which plan's change made each stale. All
   current: go to item 6. Otherwise, in this order:
   1. Post a coord finding with resource key
      `lane-regen:<owner/repo>/<name>:<n>:<that plan's stem>`, naming this
      run's session id (the id `lane.sh` resolves). It is what tells a later
      recovery that an evict of this run's acquire is a regeneration (L6, "A
      regeneration evict"). Then
      `bash <lane.sh> acquire --lane L --tenant <t> --stem <the plan whose
      change made it stale> --worktree <abs lane worktree>` — BEFORE any
      regenerated file is written, while the tree is still clean (a tree this
      run dirtied first would answer `RECOVERY_NEEDED reason=dirty_tree`).
      `LEASE_GRANTED`: go on. `RECOVERY_NEEDED`: "Recovery in a close run"
      above. `LEASE_HELD` or `UNKNOWN`: re-gate and stop. `USAGE_ERROR`
      (exit 2) or any other answer: it recurs on every run, so post a coord
      finding and take the retry ladder, then the hold arm.
   2. Regenerate with each inventory's own command, commit with the subject
      `chore: lane regen <inventory>` and that plan's `Plan:` trailer, review
      the hunks this run authored (D4 step 4; Step
      4.4's review id), and run full local verification again into the verify
      log. Do NOT push yet (L4 item 2's order).
   3. `release` that stem with that log, once, before any push — so the
      ledger's tip includes the commit. `REFUSED condition=unpushed_tip` means
      every other check passed: push the lane branch (fast-forward) and
      `release` again. `release` drops the lease; `close` re-takes it.
      `RELEASED`: go to item 6. `REFUSED` with any other condition
      (deterministic — `ratchet_raised`, `missing_plan_trailer`,
      `no_verify_banner`, …) has pushed nothing: run L6's
      origin-at-`tip_at_acquire` arm (`lane.sh evict`) for that stem FIRST,
      the evict alone. A regeneration commit is never replayed: the next
      close regenerates the inventory again. Then post a coord finding naming
      the condition and take the retry ladder — retry not yet spent, register
      the retry gate (`time_elapsed` 2100 s, the retry continuation), read it
      back, and stop; retry spent, the hold arm, reason
      `regeneration release refused: <condition>`. `UNKNOWN` before the
      push has pushed nothing: retry the call once. On a second `UNKNOWN`,
      first run L6's origin-at-`tip_at_acquire` evict for that stem. It is a
      regeneration evict, so it is recorded and never replayed. Then follow
      "An `UNKNOWN` re-gates only inside the backstop's bound".
      `UNKNOWN` after the push:
      re-read the ledger exactly as L4 item 4 does. A `release` row for this
      stem whose `to` equals the pushed HEAD means the release landed and only
      its answer was lost: go to item 6. With no such row, the pushed,
      unreleased regeneration commit goes to L6's origin-ahead arm for that
      stem first (its push to an evict branch alone, never replayed); then
      re-gate and stop. `USAGE_ERROR` (exit 2) or any other answer: the same
      L6 step, then the retry ladder and the hold arm, as for `REFUSED`.
6. `bash <lane.sh> close --lane L --tenant <t> --batch <n>`, from the lane
   worktree:
   - `CLOSED pr_body=<file> branch=<b> tip=<sha> … lease=<l>` — read `lease=`
     (dropped). Go to item 7.
   - `ALREADY_CLOSED batch=<n> pr_body=<file|unknown>` (0) — closed by an
     earlier run, which may have died before its PR. Check
     `gh pr list --repo <owner/repo> --head lane/<name>/<n> --state all`. **A PR exists**: read back
     its `pr_merged` gate (the ledger's `gates` row for the batch names it);
     when that gate does not read back, do item 8 for it; then stop. **No PR**:
     continue from item 7 with the verdict's `pr_body=`. When it reads
     `unknown`, or names a file that is not on this device, rebuild the body:
     one `Plan: <stem> <scope>` line per stem in `stems=` (the scope from that
     stem's commit trailers on `origin/main..lane/<name>/<n>`), then the review
     table from the batch's `release` rows in the ledger (`review_id`, `banner`,
     `tip`, `time`). If it cannot be rebuilt, post a coord finding naming the
     batch, re-gate, and stop.
   - `LEASE_HELD` (3) — a plan holds the lane: re-gate and stop.
   - `UNKNOWN` (5) — hold: re-gate and stop.
   - `REFUSED condition=rebase_changed_content` — the rebase onto `origin/main`
     changed more than the base (plan D6). `lane.sh evict` cannot take a
     RELEASED plan out of a batch (it answers `EVICTED ref=none`), and lane.sh
     has no verb that re-records the ledger tip after a hand rewrite, so a
     manual drop would leave the ledger's tip naming commits origin no longer
     carries. Treat it as D6's cannot-attribute arm: post a coord finding naming
     the batch, the refusal's `detail=` (a conflicting rebase reports
     `rebase_conflicted_onto_<sha>`; a content change names the range-diff
     file — cite that file when the detail names one) and the stems whose
     `Plan:` trailers sit on the conflicting commits. **Retry not yet spent**:
     register the retry gate (`time_elapsed` 2100 s, the retry continuation),
     read it back, and stop. **Retry spent** (any run, a backstop run
     included): the hold arm, reason `rebase_changed_content`. Never resolve
     another plan's conflict by hand.
   - `REFUSED condition=empty_batch` — nothing to close: stop.
   - `REFUSED condition=dirty_tree` / `unreleased_tip` — item 4 was not
     honoured or a holder wrote since: back to item 4.
   - `REFUSED condition=batch_mismatch` — the `--batch` this run carries is not
     the lane's current batch: read `lane.sh status` and stop (the right gate
     pair exists or L5 item 2 registers it).
7. **Re-verify, then open the PR.** On the rebased tip, re-run full local
   verification and confirm the inventories are still current — no NEW commit
   is made after `CLOSED`. All green: open ONE PR for `lane/<name>/<n>` with the
   body file through **Step 4.5b's door order and read-back**, exactly as
   written there (the body carries one `Plan:` line per plan and the review
   table); Step 4.8's escalate-hit clearing applies to this PR. Red, or a
   regeneration now needed: do not open the PR. Post a coord finding naming
   the batch and the failing check. **Retry not yet spent**: register the retry
   gate (the next run meets `ALREADY_CLOSED` and resumes here) and stop.
   **Retry spent**: the hold arm, reason `post-close verification red`.
8. **Hand over, in this order.** Register through `/gate` and read back a
   `pr_merged` gate on the lane PR naming every plan in the body, and cite the
   PR on every plan's work unit; register and read back a `pr_ci_red` gate on
   the same PR whose `run_skill` continuation runs plan D6's
   fix-forward-then-drop (which stands coord's red lane down for that PR;
   each fix commit is checked with the D6 test-weakening guard,
   `guard_test_weakening.py --base <fix>^ --tip <fix> --test-lists base.txt tip.txt`
   and an empty constituent manifest); for each plan evicted from the batch,
   read back its `lane-evict <stem> replay*` gate (L2 or L6 registered it).
   Only when none reads back, and the evict is not a regeneration evict (L6),
   register L2's 60 s replay gate for it; then
   `lane.sh record-gates --lane L --tenant <t> --batch <n> --close-gate <id>
   --backstop-gate <id> --pr-gate <pr_merged id>`. An `UNKNOWN` here does NOT
   leave the plans unwatched: the `pr_merged` gate that has read back watches
   them (the clause's HANDOVER; L5 item 5). Post a coord finding naming that
   gate id and saying only that the ledger's `gates` row lacks `pr_gate`, and
   carry on. ONLY THEN — the PR exists and its `pr_merged` gate has read back —
   withdraw the batch's close, backstop, retry and hold gates (the hold gate
   too when `record-gates` answered `UNKNOWN`); a close gate withdrawn first is
   a dropped watch.
9. The next batch, `lane/<name>/<n+1>`, is cut from this closed batch's head by
   the next `acquire` (depth one: L1 item 8 admits nothing further while this
   PR is open and the next batch reaches its own trigger, and item 2 holds that
   batch's close until this PR lands).

### L6. Eviction — a wait mid-plan, or the hold box

When a wait appears mid-plan (a phase turns out to need the operator, another
repo's land or a deploy), or the 8 h hold box expires, the run evicts itself.

**What self-eviction may touch.** The served `git-operations` clause reserves
rewriting the lane branch (`--force-with-lease`) to the closer, to a D6 fix or
drop, and to recovery of a LAPSED holder; a self-evicting holder is none of
those. So read the origin tip first (`git ls-remote origin refs/heads/<branch>`)
and compare it with `tip_at_acquire`:

- **Origin is at `tip_at_acquire`** (this run pushed nothing unreleased — the
  normal case, since a holder pushes only at release): run
  `bash <lane.sh> evict --lane <owner/repo>/<name> --tenant <t> --stem <plan-stem>`.
  It moves this plan's local work to `lane-evict/<stem>/<8 hex>`, reads it
  back, and resets only the worktree; it rewrites no lane-branch commit.
  `EVICTED ref=none` means there was nothing to move.
- **Origin is ahead of `tip_at_acquire`** (this run pushed and the release did
  not record): do NOT run `evict`, which would reset the lane branch. Commit
  any uncommitted work first, the way `lane.sh evict` does (`git add -A`,
  subject `wip: lane evict <stem> (uncommitted work at eviction)`), so the
  replay treats it alike. Push this plan's head to a new branch
  `lane-evict/<stem>/<first 8 hex of this session id>`, read it back with
  `git ls-remote`, leave the lane branch untouched, stop heartbeating, and
  post a coord finding naming the lane, the stem and the pushed sha. The next acquirer's recovery (L2) resets the branch once this
  lease is lapsed under the clause.

**When "Closing a batch" sends a stem to L6, L6 ends at the evict.** This
holds for every run executing that procedure: a gate-dispatched close run
(`--close`, no plan stem), and L5 item 4's inline close inside a release run.
The procedure reaches L6 from "Recovery in a close run" and from item 5.3. The
stem it sends there is never this run's own plan in its plan-run sense. A
release run's own plan was already released before the close began, and a
close run has no plan at all. So none of them replays, allocates or opens a
PR for that stem. L6 is only the evict step above: `lane.sh evict`, or the
origin-ahead arm's push to an evict branch. Nothing below the evict step
runs, and no PR is opened. After the evict:
- **A regeneration evict** (defined below) is recorded and nothing more is
  done, because the next close regenerates the inventory.
- **Any other evict** is a plan's unreleased work. Register, and read back,
  L2's 60 s replay gate on the evicted plan's work unit: `time_elapsed`,
  `phase_name` `lane-evict <stem> replay`, the replay continuation with
  `arm=now`. That plan's own run then replays it. A gate that does not read
  back is named in the coord finding, which says the evicted plan is NOT
  continued.
- `EVICTED ref=none` moved nothing, and needs no gate.

Then return to the step that sent the run to L6, and follow what that step
says next. An evict that answers `LEASE_HELD` or `UNKNOWN` moved nothing. It is handled as that verdict is in the step that sent it
(`UNKNOWN` under "An `UNKNOWN` re-gates only inside the backstop's bound").

Outside "Closing a batch", either way, continue on **today's path from a fresh allocation, replaying
only this plan's own commits**. Two values drive the replay:
- **The evict ref** is the `lane-evict/…` ref named above, or by L2's
  recovery message.
- **`tip_at_acquire`.** A self-evicting run uses the `tip=` its own
  `LEASE_GRANTED` printed. For a stem evicted by L2's recovery, it is the
  `tip` of the LAST `acquire` row for that stem in the batch the evict ran in.
  `lane.sh`'s own `stem_acquire_tip` reads that same row. A stem can have
  several `acquire` rows (a partial release, the closer's regeneration), and
  an earlier row's tip would replay released and batch-mate commits.

**A regeneration evict is never replayed.** It holds the closer's inventory
regeneration, which is correct only on top of the lane batch, and the next
close regenerates the inventory again. An evict is a regeneration evict when:
- every commit in `<tip_at_acquire>..<evict ref>`, other than a trailing
  `wip: lane evict` commit, has a subject starting `chore: lane regen`, and
  there is at least one such commit; or
- the range is only a `wip: lane evict` commit, and a finding with resource
  key `lane-regen:<owner/repo>/<name>:<n>:<stem>` (Closing a batch, item 5.1)
  names the session recorded as `evicted_session` on the `evict` row whose
  `ref=` is the evict ref being judged. A stem can have several `evict` rows
  in one batch, and only that row counts. A finding naming any other session,
  such as a closer whose acquire was refused while the plan held the lease,
  does not count.

A findings read that fails leaves the evict a plan evict, and it is replayed.
A lost replay loses work, while a stray regeneration replay is caught by its
own PR's verification.

1. Allocate a worktree (`allocate-worktree.sh --work-unit <id>`, forwarding the
   plan's intake class as "Allocate THROUGH coord" below says). Its base
   is `origin/main`, or the peer PR head it names on a `stacked_on` line;
   use the base it prints.
2. Fetch the ref, then replay this plan's range there:

   ```bash
   git fetch origin "refs/heads/<the lane-evict ref>" && E=$(git rev-parse FETCH_HEAD)
   git log -1 --format=%s "$E"
   ```

   - **The head's subject does not start `wip: lane evict`**: run
     `git cherry-pick <tip_at_acquire>..$E`.
   - **It does**: that head is `lane.sh evict`'s commit of the uncommitted
     work (`git add -A`, `--no-verify`, no `Plan:` trailer). Run
     `git cherry-pick <tip_at_acquire>..$E~1` (skip it when `$E~1` is
     `tip_at_acquire` itself), then `git cherry-pick --no-commit $E`. Its
     contents become this run's uncommitted work, reviewed and committed like
     any other.
   - **`EVICTED ref=none`** left nothing to replay. Start from the phase that
     stopped, with nothing picked.
   - **An `evict` that answered `LEASE_HELD` or `UNKNOWN`** (this run lost
     the lease, e.g. L2's heartbeat path) moved nothing. Commit any
     uncommitted work and push this plan's head to `lane-evict/<stem>/<first 8
     hex of this session id>` yourself, reading it back, exactly as the
     origin-ahead arm does. That is the ref to replay.
3. **Never check out the `lane-evict/…` ref, and never push to it again.**
   - Its head is stacked on the lane batch tip, which carries every
     batch-mate's released commits (and, from batch 2 on, the earlier
     batches') with their `Plan:` trailers. A PR from it would land those
     plans outside their lane PR.
   - The ref is also the frozen record that a later recovery `evict`
     compares against. A further push there makes that `evict` answer
     `UNKNOWN evict_push_refused`.
4. **A cherry-pick conflict.** Leave the pick stopped and first find what
   the plan was built on. That needs only git objects, the ledger and the PR
   lookup. Walk this lane's batches up to and including the batch the evict
   ran in (a replay run reads it from its hint's `batch=`), oldest first, and take the first whose lane PR has not landed (coord's land
   stamp, "Finding a lane PR"). Decide by batch landed-ness, never by
   `git patch-id`, which under-reports after a merge of `main` into a branch.
   - **Every such batch has landed**: the conflict is with `main` itself.
     Resolve the stopped pick, run `git cherry-pick --continue`, and go on to
     step 5 in this allocation. No gate.
   - **Otherwise**: run `git cherry-pick --abort` and open no PR. Hand the
     allocation back (`allocate-worktree.sh --done --path <abs> --abandon`),
     so a re-run does not leak one. Post a coord finding naming the lane, that
     batch, this stem, the evict ref and `tip_at_acquire`. A re-gate posts no
     new finding; post one again only when the arm below changes. Then
     register on the plan's work unit, reading each gate back:
     - **That batch's lane PR is OPEN**: a `pr_merged` gate on it with NO
       continuation, and a `gate_cleared` gate on that gate carrying the
       replay continuation with `arm=land`. Both go on `phase_name`
       `lane-evict <stem> replay land`. A replay continuation on the
       `pr_merged` gate itself would fold with coord's automatic gate on the
       lane PR (served `git-operations`
       `a-distinct-landing-follow-up-must-not-ride-a-pr-merged-continuation`).
       Also register a `time_elapsed` 86400 s net on `phase_name`
       `lane-evict <stem> replay net`, carrying the replay continuation with
       `arm=net`. It covers a lane PR that closes unlanded, which fails the
       land gates. **When the `gate_cleared` registration answers
       `continuation_dropped_born_cleared:`**, the lane PR landed in between
       and nothing will run the replay (`_gate-registration.md` → "Registration
       warnings" → What "born cleared" means: the predicate was satisfied at the
       door). Withdraw both land gates, and register L2's 60 s replay gate with
       `arm=now` instead.
     - **That batch has no lane PR yet**: a `time_elapsed` 2100 s gate on
       `phase_name` `lane-evict <stem> replay wait`, carrying the replay
       continuation with `arm=wait`. Its run looks again.
     - **That batch's lane PR is CLOSED without landing, or its hold gate is
       open** (`phase_name` `lane <owner/repo>/<name> batch <n> hold`, read
       with `coord_gate_list`): an `operator_approval` gate
       (`clearance_audience` `"agent"`, `phase_name`
       `lane-evict <stem> replay hold`, the replay continuation with
       `arm=hold`). Its prompt names that PR or hold gate, and says what
       attesting does: the plan's evicted commits are replayed onto `main` now
       and their conflicts resolved there, without the batch, and nothing the
       plan released into that batch is carried. Report the plan
       `IMPEDED (environment)`, with the finding id and the hold's gate id.
       A backstop gate that has merely left `open` is not a hold: the close it
       started may still be running, or may have re-gated.

   The **replay continuation** is
   `{"action":"run_skill","skill":"implement-plan","args":["<plan-stem>"],"hint":"L6 replay <the lane-evict ref> from <tip_at_acquire> arm=<now|land|net|wait|hold> lane=<owner/repo>/<name> batch=<b>"}`.
   `<b>` is always the batch the evict ran in (the batch of the stem's
   `evict` row), never the batch a gate waits on. It carries no `--lane`, so
   L1 cannot admit the plan to a lane again.

   **A run whose continuation hint starts `L6 replay`:**
   1. It skips L1 and every lane step, but still takes Step 0.48's plan
      reserve. Holding behind a live reserve is what stops a second replay run.
      A reserve still held after Step 0.48's wait is not stolen: the run
      re-gates with its own arm and stops.
   2. It reads its arm, lane and batch from the hint. Before it allocates, it
      checks:
      - **A PR already carries the plan.** A PR carrying this plan's
        `Plan: <stem>` marker, opened after the evict, whose head is NOT a
        `lane/<name>/*` branch. The lane PR does not count: it lists every
        stem released into the batch, including a plan evicted after a
        partial release. Such a PR → report `work_completed`; there is nothing
        to replay.
      - **A regeneration evict** (above) → report `work_completed`; it is
        recorded, never replayed.
      - **`arm=land`, `net` or `wait`**: it re-runs step 4's lookup, up to the
        hint's `batch=`. While that lookup still finds a batch whose lane PR
        has not landed, it re-gates as step 4 says, registering only the gates
        that do not already read back open on the plan's unit, and stops.
      - **`arm=now`** goes straight on.
      - **`arm=hold`**: the attestation is the decision. It goes straight on,
        and a conflict at step 4 is resolved against `main` in this
        allocation, as the main-conflict arm does.
   3. Only then does it start at step 1 here, with that ref and tip.
   4. **Once it opens its PR**, it withdraws the plan's other open
      `lane-evict <stem> replay*` gates.
5. **Otherwise** carry on from the phase that stopped, through Steps
   4.4–4.8 and a PR of its own. The PR declares no supersession (plan D8).

Report `lane: evicted at <phase> (<reason>) -> <the lane-evict ref>`, and on
step 4's gated arm append `, replay gated on <gate_id>`.

## Instructions

This skill orchestrates the full implementation workflow. **Phases run as subagents to save context.** The main conversation tracks progress and coordinates — heavy work happens in agents.

### Step 0: Create Phase Checklist

Create a task checklist so progress is tracked. Use TaskCreate for one task per phase, plus tasks for manual testing, spec updates, and commit as applicable. Mark each task complete (TaskUpdate) immediately when done.

### Step 0.3: Name this session + terminal after the plan

Derive a human name from the plan filename and use it to title the session
and the terminal window. The rule: take the plan **stem** (filename without
`.md` or directory — the same `<plan-stem>` Step 0.6 computes), strip a
leading `YYYY-MM-DD-` date prefix, and strip a trailing ` plan` / `-plan` /
`_plan` word if present.
(e.g. `2026-05-21-coordination-improvements` → `coordination-improvements`;
`2026-06-02-fleet-auth-plan` → `fleet-auth`.)

> ⚠️ **FIRST: are you a SUBAGENT? If so, write NO title-hint file — report a
> `/rename` line instead.**
>
> A Claude Code subagent inherits its parent's `$CLAUDE_CODE_SESSION_ID` — it is
> a context inside one harness session, not a session of its own — so the
> hint file the snippet below writes, `~/.qontinui/session-titles/<id>`, is the
> **parent's**. A `/implement-plan` run inside a batch subagent (`/vet-imp` calls it in
> its own context) would retitle the orchestrator's terminal with its own plan
> name, and every later subagent would overwrite the one before. It reaches the
> parent's commit attribution too: the fleet's session-name populator (its tier
> 2) copies that hint file into `~/.qontinui/session-names/<id>` when no name
> exists yet, and that file is the source of the `Session-Name:` commit trailer
> and the `ListAgents` address. The two contexts are **not separable by any
> mechanical signal** (measured 2026-09-04: identical environment, identical
> pid, no per-context marker), so you are the only thing that knows — the same
> arm `/vet-imp` Step 1.5, `/unattended` Step 5 and `/finish-session` Part A
> step 0 carry. In a subagent, derive the name (the snippet's `DISPLAY=`
> assignment only) but skip the `mkdir` and the `printf` into the hint
> file, and put the
> name in your report as a ready-to-paste `/rename <name>` line for the parent
> to apply. Plan
> `2026-10-12-vet-plan-and-implement-plan-title-hint-retitles-the-parent-terminal-from-a-subagent`.

Run this once, substituting `<plan-stem>`:

```bash
DISPLAY=$(printf '%s' "<plan-stem>" \
  | sed -E 's/^[0-9]{4}-[0-9]{2}-[0-9]{2}-//; s/[-_ ][Pp][Ll][Aa][Nn]$//')
mkdir -p "$HOME/.qontinui/session-titles"
printf '%s\n' "$DISPLAY" > "$HOME/.qontinui/session-titles/$CLAUDE_CODE_SESSION_ID"
echo "$DISPLAY"
```

**Terminal title:** automatic. Writing the title-hint file is all you need —
the `set-terminal-title.sh` Stop hook reads it and titles the terminal when
this turn ends. Do NOT try to `echo` an escape sequence yourself; the harness
strips tool-stdout control bytes, so it would silently no-op.

**Session label (`/rename`):** this is the one thing a command cannot set on
its own — Claude Code only renames the session when the operator types
`/rename`, never programmatically mid-turn. So surface the derived name to the
operator as a ready-to-paste line, e.g.:

> Session named `coordination-improvements`. To set the Claude session label,
> paste: `/rename coordination-improvements`

The paste only affects the in-app session label; the terminal title is already
handled by the title-hint file above.

This step is best-effort: if `$CLAUDE_CODE_SESSION_ID` is unset or the write
fails (or you are a subagent, per the arm above), skip the write and
continue — naming never blocks implementation.

### Step 0.4: Verify dependencies satisfied

Before stamping the plan IN PROGRESS, check whether the plan declares any
upstream dependencies and confirm they're satisfied. This gate exists so
that a plan whose upstream prerequisites haven't shipped doesn't silently
get implemented against a half-built substrate.

#### Read the plan's `Depends-On:` field

A plan MAY declare upstream dependencies inline in its status block
using a `Depends-On:` suffix — in any stamp shape (blockquoted, plain
`**Status:** X`, or list-form `- **Depends-On**: <stem>`):

```markdown
> **Status: VETTED 2026-05-21.** <summary>. Depends-On: 2026-05-20-default-tenant-propagation, 2026-05-19-some-other-plan.
```

**Canonical resolver (preferred):** the stamp parse owner
(`_status-writers.md`), the same reader `/vet-plan` and
`/verify-plan-status` call. It reads the stems and each dependency's
lifecycle word from every stamp shape:

```bash
stamp_reader=<workspace-root>/qontinui-claude-config/scripts/lint-plan-status.py
if [ -r "$stamp_reader" ] && command -v python3 >/dev/null; then
  python3 "$stamp_reader" --depends-on "$QONTINUI_PLANS_DIR/<this-plan>.md"   # one stem per line
  python3 "$stamp_reader" --stamp "<dep plan path>"   # <TOKEN>\t<block>, per dep (next section)
fi
```

`--depends-on` exit 0 prints the stems (none is the common case); exit 3
means this plan's window holds no status stamp — UNKNOWN, not "no
dependencies": say so in the report, and proceed only after reading the
plan's head yourself and finding no `Depends-On:` there. Any other exit
is no answer; apply the fallback rule below by hand, as you do where the
script or `python3` is absent.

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

If the plan has no `Depends-On:` field, skip this step silently and proceed
to Step 0.5. **This is the common case.**

#### Look up each dep's status

For each dep stem, resolve to a plan file:

1. Try `$QONTINUI_PLANS_DIR/<stem>.md`.
2. If that doesn't exist, check the suite dirs beside it (`$QONTINUI_PLANS_DIR/../<plan-dir>/`).
3. If still unresolved, the dep is **missing** — abort (see below).

Use `Read` (a failure is the not-found signal) or `Glob` against the
absolute path. Once located, read the dep's lifecycle word as the TOKEN of
`"$stamp_reader" --stamp <dep plan path>` (above) — one of `DRAFT`,
`VETTED`, `IN PROGRESS`, `SHIPPED`, `PARTIAL` (legacy), `NOT STARTED`
(legacy), `SUPERSEDED`, `OBSOLETE`, from any stamp shape (a
`VETTED <date> — partial: …` / `DRAFT <date> — not started …` stamp, the
form `/verify-plan-status` now writes, reads as its lead word; legacy
`PARTIAL` / `NOT STARTED` — no writer emits them — stay readable), so a plain
`**Status:** SHIPPED` dep reads `SHIPPED`. Its exit 3 (no status stamp in
the window) is **UNKNOWN**, never `DRAFT`: surface the dep as
`UNKNOWN (no status stamp)` through the conflict prompt below, exactly like
an unfinished dep. Any other exit is no answer: then, as where the script
or `python3` is absent, read the dep file's first body stamp (a frontmatter
`status:` only when there is none) by hand and parse the lifecycle word.

#### Gate behavior

After resolving every dep, apply these rules:

- **All deps `SHIPPED`** → proceed silently to Step 0.5. No prompt.
- **Any dep in `DRAFT` / `VETTED` / `IN PROGRESS` / `NOT STARTED` (legacy) / `PARTIAL` (legacy),
  or `UNKNOWN (no status stamp)`**
  → surface a conflict via `AskUserQuestion` (see below). Do NOT stamp
  IN PROGRESS until the operator resolves.
- **Any dep file is missing** (no searched directory has `<stem>.md`)
  → **abort the skill** with an actionable error before stamping anything.
  Example error text (print the directories you actually resolved, not the
  variable names):
  ```
  Cannot start implementation: plan declares Depends-On: <stem>, but no
  matching plan file exists at:
    $QONTINUI_PLANS_DIR/<stem>.md
    $QONTINUI_PLANS_DIR/../<plan-dir>/NN-<stem>.md

  Fix the Depends-On stem in the plan's status block (typo? renamed
  upstream?) or remove the entry if the dep no longer applies, then
  re-run /implement-plan.
  ```
  Do not auto-correct or guess at the intended stem — that's the
  operator's call. An abort here is correct behavior: a Depends-On that
  references nothing is a broken graph edge.
- **Any dep stamped `SUPERSEDED` or `OBSOLETE`** → surface via
  `AskUserQuestion` the same as the unfinished-dep case. The dep being
  terminally closed doesn't necessarily mean the current plan should
  proceed (its premise may have moved); the operator picks.

#### Conflict prompt (`AskUserQuestion`)

Header: `Dependency not satisfied`

Question body: list each unresolved dep with its stem, current status,
and resolved location, e.g.:

```
This plan declares Depends-On dependencies that aren't fully shipped:

  - 2026-05-20-default-tenant-propagation — IN PROGRESS (plans/)
  - 2026-05-19-some-other-plan — VETTED (plans/)

How do you want to proceed?
```

Options:

- **Abort** — stop the skill. Releases any coord claims this session
  already acquired (per Step 0.6 try/finally semantics) and exits without
  stamping the plan or launching phase agents.
- **Override-and-proceed** — operator accepts the risk; continue to
  Step 0.5. Capture the override decision in the IN PROGRESS stamp's
  body (e.g., `History: Started despite unresolved deps — operator
  override 2026-05-21.`) so future verifiers see the trail.
- **Pause-until-resolved** — stop the skill *without* aborting the
  broader chain. Emit a single-line note to the operator that the plan
  will need to be re-driven once the upstream lands, then exit. Do not
  stamp the plan.

#### Why this gate exists

`Depends-On:` is an explicit edge in the plan graph — authored, not
inferred. The gate is the read-side enforcement of that edge: when the
graph says "plan A depends on plan B," `/implement-plan` MUST NOT silently
proceed on A while B is still open. The three-way choice (abort / override
/ pause) gives the operator control without forcing a hard block.

This step runs **before** the IN PROGRESS stamp so an aborted run leaves
no trail in the plan file — concurrent agents and future operators see a
clean VETTED plan, not a half-stamped one.

### Step 0.45: Concurrent-work reconnaissance (cheap process guard)

The coord phase claim (Step 0.6) catches another session that is
**live-acquiring the same plan+phase right now**. It does NOT catch work
that already **merged** — a claim is released on completion, so a peer that
finished the same plan an hour ago leaves no live claim, and you'd
re-implement a superset that's already on `main`
([[feedback_check_main_for_concurrent_plan_work]]). This step is the cheap,
no-coord-dependency complement: a 10-second look for already-done or
in-flight work BEFORE you stamp IN PROGRESS.

Do all four (they're fast and independent):

1. **The plan's own status block.** Re-read the top of the plan you're
   about to implement. If it already reads `SHIPPED` / `SUPERSEDED` /
   `OBSOLETE`, STOP and surface to the operator — another run already took
   it (Step 0.5 covers the lifecycle rules, but check here *before*
   stamping so you don't race).

   **`IN PROGRESS` does NOT get the "recent date" qualifier, and this check
   alone is not sufficient for it.** It is read off the whole headline, not
   only the first token (guard rule 1 below): `VETTED-WITH-CORRECTIONS
   2026-10-04, IN PROGRESS.` is an `IN PROGRESS` stamp. A stale-dated foreign `IN PROGRESS` is
   exactly the lagging stamp that cannot be trusted — a session that
   correctly stopped with a gate watching leaves one *by design*. So on any
   `IN PROGRESS`, regardless of date, apply Step 0.5's disposition (which
   consults coord's derived delivery) rather than deciding here. Note the
   two differ in kind: this step surfaces to the operator with a **Proceed
   anyway** option, whereas Step 0.5's live-peer and unidentified arms are a
   hard STOP. **A Proceed-anyway here does NOT carry past Step 0.5** — it
   releases you from this check only; Step 0.5 still applies its own disposition
   and can still stop the run.

   **A VETTED plan can be HELD — then STOP, before the reserve.** When the
   stamp defers ALL remaining phases behind one or more cited gates ("do not
   implement until gate `<id>` clears" — `/vet-plan` §5.4 step 6's hold-gate
   skip), read each cited gate on this plan's work unit
   (`GET $COORD_HTTP_URL/coord/agent-gates?work_unit_id=<id>`, or
   `coord_gate_inspect` by id for a claim-anchored one). Arms, in order:
   - **Any cited gate is OPEN — armed or not** → the plan is **held**. Do not
     stamp IN PROGRESS, do not launch a phase agent, and do NOT cancel, mute or withdraw
     any gate — the hold gate is the plan's real net. Report the hold (each
     `gate_id`, verdict, `armed`/`will_dispatch`) and go straight to Step 7.
     An open gate that is NOT armed is still a hold: nothing will dispatch when
     it clears, so say so in the report — that is a missing trigger to fix, not
     permission to implement.
   - **Any cited gate is not found, unreadable, failed, misconfigured, muted or
     withdrawn** → UNKNOWN, not permission. Surface it with `AskUserQuestion`
     (header `Hold gate`, options **Abort** / **Proceed anyway**) rather than
     implementing forbidden work by default.
   - **EVERY cited gate has cleared** → the hold is lifted, but a clear is not
     automatically an implementation order. If a cleared gate's continuation
     targets `/vet-imp` (or `/vet-plan`) on this plan and has not been consumed
     with `work_completed`, the trigger owes a re-measure and re-vet FIRST —
     stop, report it, and let that dispatched run decide. Otherwise proceed;
     the plan's own DEFER/PROCEED text still governs what you implement.

   This check is also `/implement-plan`'s **capture step**. While you are here —
   read-only, and before the reserve — record the status block verbatim (token,
   date, session marker) and run the delivery arm table. Step 0.5 consumes what
   you capture, and this is the last point at which the stamp is guaranteed
   readable.

   **The delivery read is tenant-scoped, so name the tenants before trusting a
   not-found.** Run
   `bash <workspace-root>/qontinui-claude-config/scripts/recon-tenant.sh <owner/repo>...` (every one of the plan's Repo(s))
   from the same cwd whose `.mcp.json` serves this session's coord tools, and
   record every tenant consulted beside the delivery verdict. Under `MATCH` run
   the arm table on the one answer. Under `MULTI` re-issue the delivery read in
   EVERY listed tenant (each printed `bearer <tenant>=<path>`, over
   `POST https://coord.qontinui.io/mcp`, `-H "@<path>"`), classify each answer
   by its RESPONSE SHAPE with `/vet-plan` §0.25's shape table (a not-found body
   or a clean arm-5 body is `clear`, an arm-1 body is `found`, anything else or
   no answer is `unknown` — by shape, not by the arm rows, whose recon conjunct
   applies only to the folded result), and fold with
   `recon-tenant.sh --union --tenants <…> --set <h>`. `FOUND` means arm 1 — **STOP and route to closeout**, it
   wins over any UNKNOWN; `CLEAR` means proceed (arm 5 if any tenant answered
   it, else arm 4); `UNKNOWN` means arm 6. A clean arm 5 from the session's
   tenant alone is not arm 5 while another bound tenant may hold a `shipped`
   unit. Until every tenant has answered — and under recon `UNKNOWN` — a
   not-found or a single-tenant arm 5 is **arm 6 (UNKNOWN), never "the unit does
   not exist" or "not delivered"** (`/vet-plan` §0.25, the fold table below its
   arm table). **What arm 6 means here:** a recon `UNKNOWN`, or a fold that is not
   `CLEAR`/`FOUND`, gives the delivery read NO permission to proceed and is not
   evidence in either direction — the run falls through to the stamp arms only,
   and the report must say the delivery read was inconclusive across tenants and
   name each tenant that could not be read (or, under recon `UNKNOWN`, that the
   tenant set itself could not be established). Then
   delete the bearers: `rm -rf` the directory the printed bearer paths sit in —
   recon-tenant.sh's own per-run directory. A peer writing under a tenant this device is
   NOT bound to stays invisible even then, so a not-found here never licenses
   taking over a peer's `IN PROGRESS` stamp — that needs Step 0.5's positive
   signal, in addition to its other case-2 or case-2c checks.
2. **Merged work on `main`.** For each repo the plan touches, scan recent
   history for the plan's stem, session tags, or distinctive symbols:
   ```bash
   git -C <repo> log origin/main -20 --oneline | grep -iE "<plan-stem keywords>"
   ```
   A hit means the plan (or a superset) may already be live — read the
   commit, and if it covers the plan's scope, surface to the operator
   rather than re-implementing.
3. **Open PRs — AND pushed branches that never got one.** Check for every
   PR, in any state, implementing the same plan, and for pushed branches
   carrying its stem. Branch names are often TRUNCATED (an allocated
   `agent/<device>-<session>/<stem>` branch can end mid-stem, as in
   `…-routes-around-its`), so match on a PREFIX of the stem — its first 40
   characters — not the whole of it:
   ```bash
   gh pr list --repo <owner/repo> --state all --search "<plan-stem keywords>"
   git -C <repo> ls-remote --heads origin "*<first 40 characters of the plan stem>*"
   ```
   A PR whose body carries the `Plan: <stem>` trailer, or one the plan's work
   unit cites (`coord_work_unit_list_citations`), is a hit too, whatever its
   branch is called. A SHORT stem — fewer than 20 characters after its
   `YYYY-MM-DD-` date — is not UNKNOWN by itself: search its FULL stem instead
   of a prefix, beside the `Plan:` trailer and work-unit citation probes. The
   result reads UNKNOWN, never "no branches", only when a probe failed (a
   failed `ls-remote`, an unreadable citation list) or `ls-remote` matched a
   branch that nothing ties to THIS plan. Three things are settled BEFORE that
   untied-branch test, in this order:
   - **Not a hit.** A branch whose `agent/<device>-<session>/…` shape or
     head-commit `Session-Id` trailer is YOUR OWN session is your own work. One
     whose head-commit `Plan:` trailer names a DIFFERENT stem is another plan's
     work. Neither is a hit.
   - **Tied by a trailer.** A bare branch whose head commit carries a
     `Plan: <stem>` trailer for this plan is tied to it, exactly as a PR body's
     `Plan:` line or a work-unit citation is.
   - **Tied by its name and a dead author.** No fleet hook writes a `Plan:`
     commit trailer (the fleet's `prepare-commit-msg` hook writes `Session-Id`
     and `Session-Name` only), so most bare branches carry none. A dead
     author is not evidence of which plan a branch is for: a dead session's
     branch for a DIFFERENT plan can share the 40-character prefix. So for a
     branch the prefix matched and no `Plan:` trailer names another stem, the
     NAME must tie it first: the branch name's final path segment (after the
     `agent/<device>-<session>/` prefix) EQUALS this plan's full stem exactly.
     A truncated name ties only by one recovery route: its head commit's
     full `Session-Id` trailer resolves (`coord_session_census
     session_id=<id>`) to a session whose recorded plan or work unit is this
     plan's stem. Otherwise it stays UNKNOWN: STOP, and the report names the
     branch so an operator or a later run can record it. Then identify the author from the
     head commit's full `Session-Id` trailer (the `agent/<device>-<session>/`
     shape carries only a 12-hex prefix, which is not enough) and run case 2's
     death test on that author (`/vet-plan`'s arm table, as Step 0.5 runs
     it). Only a name that ties AND an author that passes tie the branch to
     this plan. A name that does not tie, an author that reads LIVE or
     UNKNOWN, or a head commit with no full `Session-Id` leaves the branch
     untied, and the untied-branch test below reads UNKNOWN exactly as before.
   **UNKNOWN here is STOP-and-report, on any plan**,
   whatever its stamp: name the probe that could not answer, or the untied
   branch.
   Sort each hit. A **merged** PR is delivery evidence — take it to check 2
   and the delivery read, not to a peer verdict. A **closed-unmerged** PR is
   PRIOR ART, whoever wrote it: a closed PR is read, never acted on, so its
   author does not matter. Record it after `prior art:` as
   `<owner/repo>#N (closed)`, the same way `/vet-plan`'s closed-unmerged row
   records it, and never count it as a live peer. Every other hit — an
   **open** PR or a **pushed branch with no PR** — is judged by its authoring
   session (its head commit's `Session-Id` trailer, the
   `agent/<device>-<session>/…` branch shape, or
   `coord_session_census {pr: "<owner/repo#n>"}`):
   - an author that is YOUR OWN current session id makes the hit your own
     work (a resume, or this run's own successor): neither a live peer nor a
     case-2c product;
   - an author that is another session, LIVE or UNKNOWN, makes an OPEN PR or a
     pushed branch with no PR a live peer — coordinate rather than
     double-build. Only open PRs and bare pushed branches can be live peers;
     an OPEN PR whose author reads LIVE and that carries this plan's Step
     0.47 step 7 park comment is first un-parked by the means that parked it
     (`gh pr ready <n> -R <owner/repo>`, or `coord_set_pr_hold {repo,
     pr_number, held: false}`, over coord's own `POST /mcp` on `WITHHELD`),
     read back, and reported `predecessor park: released <owner/repo>#N
     (author LIVE)` in the closeout report — here, before any STOP or hold
     this check leads to, because a live-peer path never reaches Step 0.5's
     release;
   - an author that passes case 2's death test (`/vet-plan`'s arm table, as
     Step 0.5 runs it) makes an OPEN PR a case-2c work product, and a bare
     pushed branch PRIOR ART. This check does not decide it: carry the list,
     with every closed-unmerged PR's prior-art entry, to Step 0.5, whose
     route-around check takes it as its second input whatever the stamp says,
     so a plain `VETTED` or `DRAFT` plan with a dead author's open PR is routed
     around rather than built beside it.
4. **Unpublished peer work on disk.** Checks 1-3 all read something a peer
   *published* — a status stamp, a commit on `main`, a PR. A peer who has been
   editing for hours and committed nothing publishes none of them, and so does
   a peer who committed but never pushed. Every one of those reads comes back
   clean while the work is very much held:
   ```bash
   bash <workspace-root>/qontinui-claude-config/scripts/scan-worktree-wip.sh         "<repo>/<path-the-plan-touches>/*" ...
   ```
   Pass the paths the plan's phases will edit. Exit `1` names the checkout, its
   branch and the intersecting files, tagged `WIP` (uncommitted) or `UNPUSHED`
   (committed, never pushed) — treat either as a live peer. Exit `3` is
   **INCOMPLETE**, which is not an all-clear: the scan has a hole in it, so
   close the hole and re-run rather than reading it as clean.

   **While you are here, RECORD THE BASELINE — same globs, one more command**
   *(plan `2026-09-05-a-verification-report-never-states-the-tree-it-read`
   Phase 5)*:
   ```bash
   bash <workspace-root>/qontinui-claude-config/scripts/landed-since.sh record         "<repo>/<path-the-plan-touches>/*" ...
   ```
   This is the ONE thing that cannot be recovered later. Everything in checks
   1–4 reads a surface as it stands *now*; the question *"did a peer LAND my
   work while I was building?"* needs a **starting point**, and nothing in this
   fleet recorded one before this (verified 2026-09-05: no `baseline_sha` /
   `session_start_sha` / `base_sha` anywhere in `scripts/` or `.claude/`). A
   probe with no baseline is not a weaker probe; it is no probe. **Record here
   even if `/preflight` step 4b already recorded this session**: `record`
   MERGES per repo and per ref — a repo already in the baseline under the same
   ref keeps its sha (a baseline never moves forward past what a peer landed in
   between), a repo recorded under a different ref has only its own entry
   replaced (`replaced <repo>: ref Y -> X`), a repo this plan reaches for the
   first time is added at the sha just fetched, and the globs are unioned;
   `kept <repo> <sha>` names each one it left alone. A repo whose default
   branch is not `main` (e.g. `master`) needs no `--ref`: each repo is
   recorded at its own default branch. Until 2026-09-19
   this line said *"record once per session — a second record overwrites"*,
   and a `/vet-imp` session that recorded its round-1 runner globs then ran a
   coord plan at round 3 had NO coord baseline and could not take one: `check`
   answered INCOMPLETE for the very paths it was editing. Exit `3` means, e.g.,
   a glob reached no checkout or a fetch failed — the baseline covers less than
   you asked for, which is UNKNOWN rather than clear.

   The matching `check` runs **before every rebase** and at Step 4.7; it reads
   each repo at the ref it was recorded under, and an explicit `--ref`
   (which must be `origin/<branch>`; anything else exits 2) overrides that for
   every repo in the run. Until it
   existed, a rebase conflict was the FIRST signal that a peer had shipped your
   work: occurrence 4's PR #583 landed 3 of the 4 defects the session was
   fixing. `scan-worktree-wip.sh` above cannot see that — it reads uncommitted
   work on disk, once, before the window opens — and neither can
   `coord_conflict_check`, which scans UNMERGED branches, so the signal vanishes
   at the moment the peer's branch merges and is deleted.

   This is not hypothetical. On 2026-08-19 this exact step caught a peer holding
   ~30 staged files that implemented a plan's Phase 1 — better than the plan
   did — after `coord_who_is_working_on` had returned `verdict: "clear"` twice
   for the same paths and `coord_session_worktrees` returned zero rows. The
   worktree was hand-made, so nothing registered it. See `/preflight` step 4b,
   which runs the same scan one stage earlier, at authoring time.

   **A PR search alone is structurally blind to pushed-but-unproposed work.**
   In the 2026-08-20 three-way collision the peer's branch
   `followup/1026-ci-apt-marker` sat on `origin` with 2 commits and no PR, so
   this probe read clean over the top of the very work it existed to find. The
   rate is not a one-off: **1 of 40** newest branches in `qontinui-web` on
   2026-08-21 and **1 of 40** again on 2026-08-25 against a fully refreshed
   branch set; fleet-wide on 2026-08-25, **6** such branches across 4 repos.
   So also sweep every `origin` branch for work no PR has proposed:
   ```bash
   bash <workspace-root>/qontinui-claude-config/scripts/unproposed-branch-sweep.sh \
     --repo <your-checkout-of-repo> --slug <owner/repo>
   ```
   It fetches with `--prune` first, reads **every** remote branch (no name
   filter), subtracts every PR head ref in any state (fork PRs aside), and lists
   a branch only when it carries a commit whose patch has never been on the
   default branch (`git patch-id` against the default's whole history, so a
   rebase-landed branch is not a false positive). Output is
   one `<branch> (+<n> not on <default>, no PR)` line per branch, top 40 by
   that count, plus a line naming how many it cut when there are more. Exit `0`
   is a completed sweep; exit `3` is UNKNOWN and is never clean — the fetch or
   `gh` failed, the PR list reached its limit, no default branch resolved, the
   clone is shallow or single-branch, or a branch could not be compared (the
   script header lists every arm). This used to be an inline block
   whose five-prefix name allowlist (`agent/`, `followup/`, `impl/`, `feat/`,
   `fix/`), blind `head -40` and `gh pr list --limit 400` each discarded part of
   the answer silently: a live fix sat on a `docs/` branch for a week while it
   reported clean (plan
   `2026-09-11-branch-shaped-detector-excludes-most-branch-prefixes`).

   **This sweep is advisory and session-local.** It is not a store, coord holds
   no row anyone reads as a result of it, and it runs only when a session happens
   to reach this step. The durable detector is coord's
   **`coord_query_train_health` → `unproposed_branches`** (with
   `unproposed_branches_total` / `_truncated`), which judges by content
   containment and records what it finds. Read both, because each covers the
   other's blind spot: coord's `never_proposed` arm ignores a branch until its
   newest push is 24 h old and sees only repos wired to its GitHub App, which is
   exactly the in-flight peer this step exists to catch.

   **`--state all`, not `--state open`, is deliberate.** A branch whose PR was
   CLOSED unmerged HAS been proposed — it is not pushed-no-PR, and scoring it
   as such produces false positives. (This is not hypothetical: the incident
   branch above acquired a closed PR between 2026-08-21 and 2026-08-25, which
   is exactly the transition that flips a branch out of this signal.) Treat a
   returned branch the same as an open PR: read its tip, and if it touches this
   plan's scope, coordinate rather than double-build. **Zero here is only
   informative when the sweep ran** — any exit other than `0` is UNKNOWN, not
   clean: `3` is the script's own UNKNOWN, and `127` means the script is not
   on this device (the helper is not provisioned here, the same dependency
   checks 1-2 already have).

If any surface shows the work is already done or in-flight, surface a
one-line summary + the evidence (commit SHA / PR number / branch name + its
not-on-default count / checkout path) via `AskUserQuestion` (header `Already implemented?`,
options: **Abort** / **Proceed anyway** — e.g. the existing work is partial). If
all four are clean, proceed to Step 0.48. This is a reconnaissance — read-only
apart from check 3's sweep refreshing each repo's remote-tracking refs (`fetch
--prune`, `remote set-head`) — and it costs from ~10 s to about a minute on a
repo with hundreds of branches, far cheaper than building a redundant PR that
gets closed.

**Holding behind a live peer is a third outcome, and it must be VISIBLE.** When
the evidence says the plan should neither abort nor proceed but WAIT — a peer's
unlanded work restructures the seam this plan edits, so the plan must build on it
after it lands — take the hold **instead of** the `AskUserQuestion` above. That is
a sequencing fact read off the evidence, not a choice to offer
[policy: do-reversible-mechanical-work]. The hold writes, so it comes after Step
0.48's plan reserve: take the reserve, do (a)–(d) below, release it as Step 0.48
specifies, report the hold — the peer `<owner/repo#n>`, the resume `gate_id`,
the script's verdict line from (a), the unit status read back at (c) and the net
row (d) withdrew — and go straight to Step 7. Steps 0.5–6.5 owe nothing else for
a held plan.

- **(a) Put the hold in its OWN bold run directly after the stamp's
  `**Status: …**` run**: ``**HELD <date> behind <owner/repo#n>, resume gate
  `<gate_id>`**``, with the id as a full UUID or a backticked hex prefix of 8+
  characters. Write it as one clause: a `;` inside the `**Status:**` span ends the
  HELD clause there and loses the gate (`gate=-`), and `/vet-imp-sweep` releases a hold only through
  the gate its stamp names. `/vet-imp-sweep` decides from the stamp on
  `origin/main`, and its non-dispatch screen
  (`scripts/nondispatch-span-verdict.py`) reads hold markers in that verdict
  span, in a bold run that opens with the marker, or in a sentence tied to a
  named phase. A plain-text `HELD` sentence elsewhere in the blockquote is not
  read, and the plan stays in the sweep's pool. Confirm with the script: it must
  print `NONDISPATCH` naming your gate. Then push the stamp with the same
  mechanism Step 6 uses for the SHIPPED stamp.
- **(b) Register a resume gate** that watches the peer's landing and carries the
  continuation that re-dispatches this plan (`/blocked`, or `/gate`).
- **(c) Transition the work unit to `blocked`**:

  ```
  coord_work_unit_transition {slug: "<plan-stem>", to_status: "blocked", from_status: "<status read now>",
    reason: "HELD behind <owner/repo#n> (session <id>, plan <stem>); resume gate <gate_id>"}
  ```

  Then read the unit back and require `status: blocked`. If the `from_status` guard
  refuses, re-read the unit and decide again. Never retry without the guard
  (`/vet-plan`'s CAS rule). `/admin/coord/work-units` shows the unit's status, so
  without (c) the operator sees `vetted` (ready) on a plan no agent may implement.
  Measured 2026-09-29 on `2026-09-29-coord-main-red-verdict-does-not-disclose-its-age`:
  the hold was in resume gate `f4b17edf` and in the status blockquote, but outside
  the verdict span, so the sweep's screen still read the plan DISPATCHABLE. The
  unit also still read `vetted` until the operator asked why the page offered it.

- **(d) Withdraw the `vet→implement safety net`** with Step 0.5's "Retire the
  vet→implement safety net" procedure. Select the row by its `phase_name`
  (`vet→implement safety net`, or a non-canonical spelling of it) and exclude
  (b)'s resume gate by its `gate_id`, never by predicate kind: a resume gate may
  itself be `time_elapsed`. Only Step 0.5 normally retires that net, and the hold
  skips Step 0.5. `/vet-plan` armed the net because nothing was held when it
  vetted (its hold-gate skip did not apply). Left armed, it dispatches a redundant
  `/implement-plan` on the held plan within 30 minutes of arming, possibly
  already. No net row found is the expected outcome when `/vet-plan` registered
  none; report it and carry on. Withdraw with the reason `safety net retired:
  plan held behind <owner/repo#n>`, not the procedure's takeover reason, since no
  session takes the plan over. Stop after the withdraw: do not arm the
  implement→ship net that follows the procedure in Step 0.5, because it is keyed
  on the reserve the hold releases and would dispatch at once.

Nothing has to undo (c): the resumed run's Step 0.5 transition to `in_progress`
carries no `from_status` guard, so it moves `blocked` forward like any other
status. **A hand-set `blocked` is not yet durable on every build.** coord's derive
retraction and an old-build plan adapter can overwrite it (plan
`2026-09-28-a-hand-set-blocked-status-does-not-survive-a-derive-retraction-or-an-old-build-scan`).
So the read-back is the evidence, never the transition's `ok`. If a later read
shows `vetted` again, re-apply it and cite that plan; do not treat the hold as
lifted.

### Step 0.47: Repo intake preflight — is a target repo backlogged?

> **Lane mode (`--lane`):** run "Lane mode" L1 (admission) first. A plan it does not admit continues here on today's path with the flag dropped; an admitted plan still takes this step unchanged.

New implementation work for a repo whose train cannot land what it already
holds only deepens that repo's queue. Coord answers per repo (plan
`2026-11-25-merge-capacity-before-new-work-fixer-priority-and-repo-intake-cap`
Phase 4) — still read-only, and before the reserve below.

**First, the exemption arm.** A plan whose header declares
`**Intake-exempt:** <class> — <reason>` is not held by this cap when the class is
drain-class work [policy: planning-and-scope/a-repair-of-the-intake-cap-is-drain-class]
or the operator's ruling on that one plan
[policy: planning-and-scope/an-operator-ruling-exempts-one-named-plan-from-the-intake-cap].
Read the declaration with the one parser of that line:

```bash
python3 -I <workspace-root>/qontinui-claude-config/scripts/sweep-token-budget.py intake-exempt --plan <the plan file> --stem <plan stem> --verify [--plans-repo <owner/name>]
```

The classes it accepts are the classes `intake-exempt --classes` prints; this step
keeps no list of its own. Pass `--plans-repo <owner/name of the plans repo>`
whenever the file it parses is not inside the plans checkout (a scratch copy, or a
body read through a corpus door): only a checkout supplies the origin slug that the
operator arm reads the record's owning tenant from. Always pass `--stem <plan stem>`:
for an `operator` line the verifier refuses to run without it (a usage error, exit
2), since a stem taken from the file's own name would let a copy named `plan.md` be
exempted by any record holding that word. Only this live read
exempts: never pass `--record-json` here, since a saved answer prints
`operator_unverified … why=saved_answer` whatever the record says (the clause reads
the record LIVE at launch, never from a cache).

- `INTAKE_EXEMPT class=<c> reason=<r>` → still read the intake below, but proceed on
  HOLD or UNKNOWN, recording `repo_intake: <verdict> — exempt (<c>: <r>)` in the
  final report.
- `INTAKE_EXEMPT class=operator record=decision_record/<n> verified=<v> provenance=<p> attestation=<a>`
  (`<v>` is `yes` or `shape_only`) → the same, recording
  `repo_intake: <verdict> — exempt (operator: decision_record/<n>, verified=<v>)`.
  `--verify` read the record LIVE, under the tenant proven to own the plans repo,
  and found the clause's five conditions as a parser reads them (a non-empty
  `source` for the fifth; `/vet-plan` reads what that source quotes);
  `shape_only` means coord does not yet stamp who decided a record, and the report
  line says so.
- `INTAKE_EXEMPT operator_unverified record=decision_record/<n> why=<reason>`,
  `INTAKE_EXEMPT none` or `INTAKE_EXEMPT invalid line=<n>` → no exemption. An
  unreadable record is UNKNOWN, so the cap applies.
- `why=door_override`, or any line ending ` door=override` → no exemption:
  `$SWEEP_TOKEN_BUDGET_OWNER_CALL`, a test seam, replaced the owner-proof door, so no
  coord read stands behind it, and the verifier never prints a seam read as a
  `class=` line. Unset it and run the line again.

Where the script cannot run, apply the same rule to the header region by eye —
exactly one line, one of the five classes `fixer`, `steward`, `shepherd`,
`control-repair` and `throughput`, in lowercase, then a dash and a reason — but
never for `operator` or `security-grant`: those two exempt only through the
script, so a box that cannot run it reads them as no exemption. `/vet-plan`
judges whether the declared class is honest against the plan's content; this step
only reads it. Without the line, a `--phase N` run of a plan another session
already started is not exempt — it is new implementation work on the same repo.

**Then the intake — first, which repos this run commits to.** The cap counts
pull requests, and a run raises that figure only in a repo it commits to, so the
cap is read for the repos the run's phases declare on their `Commits to:` lines,
not for every repo on the plan's `**Repo(s):**` line
[policy: planning-and-scope/the-intake-cap-is-read-for-the-repos-a-run-commits-to].
Ask the one parser of those lines, with `--phase N` on a `--phase N` run:

```bash
python3 -I <workspace-root>/qontinui-claude-config/scripts/sweep-token-budget.py intake-repos --plan <the plan file> [--phase N]
```

- `INTAKE_REPOS scope=… basis=declared repos=<r1,r2>` → the repos to read are
  exactly its `repos=`, whether or not the header lists them. `repos=none` →
  read no repo and proceed.
- Any other basis (`undeclared`, `invalid`, `no_phase`) → read every repo on the
  plan's `**Repo(s):**` line, and with it every repo the `declared=` field lists
  (`declared=none` lists none). A phase with no line, a line that does not parse,
  more than one line, or a requested phase the parser cannot find is read as
  committing to every `**Repo(s):**` repo, and `declared=` carries the repos the
  in-scope lines that do parse name, so a repo such a line names is read even
  where the header omits it. A phase the parser cannot see at all, under a title it does not
  read or hidden by a title it reads, can still narrow the read
  (planning-and-scope v20, Fail closed): the RESIDUE paragraph of `sweep-token-budget.py`'s
  docstring says which titles leave one.
  `/vet-plan` rewrites such a title.
  A reason after a repo list can narrow the read too (v20 defines the form, and
  finding `c315298f` records the change): the parser reads the list, and a repo the
  reason names bare is not read.
- No `INTAKE_REPOS` line (the script is absent or exited 2) → read the in-scope
  phases' `Commits to:` lines by eye with the same grammar (`Commits to:
  <owner/name>[, <owner/name>…]` or `Commits to: none — <reason>`, one line per
  phase, a line inside a code fence not counting; a whole-plan run takes the
  union); on any doubt, read the `**Repo(s):**` line too.
  Doubt includes a phase in scope with no line, with two lines, or with a line
  outside that grammar, and a line inside an HTML comment or indented four or
  more columns, which does not count as the phase's line. There, read the whole
  `**Repo(s):**` line and every repo the phase's lines name, commented and
  indented ones included, as the parser's `undeclared` and `invalid` answers do
  with `declared=`.
- A declared repo whose read below answers `UNKNOWN` `repo_not_authority` voids
  the narrowing — a typo must not uncap the real repo: read the rest of the
  `**Repo(s):**` line too, and record
  `repo_intake: <repo> declared but outside the tenant's authority — narrowing void`.
- For every `**Repo(s):**` repo this run does not read, record
  `repo_intake: <repo> not read — the run commits nothing there (<scope>)` in the
  final report (`<scope>` is the line's `scope=`: `whole` or `phase:<N>`), as
  visibly as an exemption. A declared token matches a `**Repo(s):**` entry by its
  name part, case-insensitively, for this report only.

**Then the intake.** For each repo to read, one after
another (never in parallel — two concurrent reads of a cold intake both miss), run:

```bash
python3 -I <workspace-root>/qontinui-claude-config/scripts/sweep-token-budget.py decide --repo <r> \
  --state "$HOME/.qontinui/implement-plan/intake-budget.json" --work-type implement-plan --launcher implement-plan
```

and branch on its second line, `REPO_INTAKE repo=<r> verdict=<v> … reason=<why>
[client_unanswerable=1] reads=<n> intake_basis=<b> direct_advances=<n|unknown>
lands_age_secs=<n|measured|unknown>`, ignoring the account line above it and the
exit code (both are the budget gate's business, not this step's). The script
re-reads a transient read failure itself and reports `reads=<n>`; this step
carries no reason list of its own, so the two cannot drift.

**When the script cannot answer, ask coord's MCP door instead.** That is: the line
carries `client_unanswerable=1` (this client could not ask at all — no unexpired
credential, no device id, coord opted out — which says nothing about coord), OR
there is no `REPO_INTAKE` line (the script is absent, `python3` is missing, or it
exited 2 on a usage error or an unreadable state file). Then call the coord MCP
tool `coord_query_launch_budget` with `repo=<owner/name>`; if its `repo_intake`
reads `verdict: UNKNOWN` with any reason other than `repo_not_authority`, call it
ONCE more after at least 10 s (matching the script's own first wait), and apply the rows below to the last answer's `repo_intake` object
(`verdict`, `reason`, `backlog_days`, …):

| Any target repo's `repo_intake` reads | Do |
|---|---|
| `verdict: HOLD`, `reason: repo_backlog` | Stop before Step 0.48 — reserve nothing, stamp nothing. Register the hold gate below, then report `SKIPPED: repo_backlog <repo> <days>d (gated <gate_id>)` (its `backlog_days`), the same skip `/vet-imp-sweep` Step 3 records, so a sweep caller backfills from another repo. |
| `verdict: LAUNCH` everywhere | Proceed, and carry `repo_intake: LAUNCH (<basis>)` per repo into the final report — the line's `intake_basis=` (the MCP answer's `basis`, absent read as `unserved`): `lands_without_prs` is the landing-mode arm for a repo whose work lands by direct push, `pr_backlog` the PR-backlog arm, `unserved` a coord that predates the field, `off_contract` a value outside the known arms (or an intake object coord served off contract). It names the arm; never branch on it. |
| `verdict: UNKNOWN` with any reason other than `repo_not_authority` — after the script's re-reads, or after the MCP fallback above also answered UNKNOWN — no `repo_intake` in the answer (a coord that predates it), an argument refusal, or neither the script nor the tool could answer | Stop before Step 0.48 — reserve nothing, stamp nothing. Register the hold gate below, then report `SKIPPED: repo_intake_unknown <repo> <reason> (gated <gate_id>)`. An answer that could not be had withholds the launch; it is never read as LAUNCH [policy: verification-and-evidence/unknown-must-not-render-as-a-default]. |
| `verdict: UNKNOWN`, `reason: repo_not_authority` | Proceed, and carry `repo_intake: UNKNOWN (repo_not_authority)` into the final report — an answer about the request (the repo is outside the tenant's authority, so coord has no backlog figure and the cap does not apply), not a failed read. |

**A carried land count is reported as carried.** When a repo's line reads
`lands_age_secs=<n>` with a number (on the MCP fallback, a non-null
`lands_age_secs`), coord's land read failed and its verdict rests on the count it
measured that many seconds earlier: add `lands carried <n>s` beside that repo's
`repo_intake:` record or `SKIPPED:` report. `measured` and `unknown` add
nothing. Display only; never branch on it.

A plan the exemption arm exempts replaces both Stop rows with Proceed, recording
the exemption as above: the arm printed an `INTAKE_EXEMPT class=…` line, or, where
the script cannot run, the by-eye rule read one of its five drain classes (never
`operator` or `security-grant`).

**The hold gate — a held plan resumes when its repo drains.** A Stop row above
is not the end of the plan; it is a wait on an observable, so it gets a coord gate
whose predicate IS the cap (plan
`2026-11-28-a-repo-intake-hold-has-no-resumer-and-two-launchers-skip-the-cap`
Phase 3). `/implement-phase`'s Part 0.0 runs this same block; keep the two in sync.

1. **Anchor.** Nothing is reserved yet, so the plan may have no work unit. Read
   it by slug (`coord_work_unit_list(slug_prefix=<stem>)`, keeping only the row
   whose `slug` equals the stem); if there is none, `coord_work_unit_upsert` with
   the stem as `slug` and the plan's title as `title` — nothing else, so no status
   is written — and read it back the same way. Anchor every hold gate on
   (`work_unit_id`, `phase_name`), where `phase_name` is `"repo_intake hold"`
   on a whole-plan run, `"repo_intake hold (phase N)"` on a `--phase N` run,
   and whatever the caller substitutes (`/implement-phase` does) — everywhere
   below, the step-2 query included. A `--phase N` run gets its own anchor
   because coord de-duplicates a registration onto an open gate with the same
   work unit, `phase_name` and predicate, whatever its continuation.
2. **Reuse before registering.** List the anchor's gates
   (`GET $COORD_HTTP_URL/coord/agent-gates?work_unit_id=<id>&phase_name=<that phase_name, URL-encoded>`)
   and keep the rows reading `verdict: open`. Reuse — quote its `gate_id`,
   register nothing for that repo — a gate whose predicate is
   `repo_intake` for this repo, or any open `time_elapsed` gate on this anchor
   (the anchor's `phase_name` already scopes it to this hold; a reused timer
   covers every held repo, as in step 3); but only when
   `coord_gate_inspect(gate_id)` shows its continuation still armed
   (`has_continuation: true` and `will_dispatch: true`),
   the gate not `muted` (a muted gate is never evaluated, so it never
   clears), and the continuation re-running this command (the `skill`
   step 3's continuation names), and, on a whole-plan
   run, its row's `continuation_spawn.args` carry no `--phase`. A gate
   failing those tests is another run's hold (a phase hold an older copy of
   this command registered on the bare anchor, or another command's gate),
   or a hold whose continuation is gone: do not reuse it, and let step 3
   register as usual. A failing `time_elapsed` gate is simply not reused:
   coord stamps each timer's `since` at registration, so two timers never
   de-duplicate. A failing `repo_intake` gate for a held repo is where
   step 3's registration for that repo lands, by coord's de-duplication;
   step 3 says what follows.
3. **Pre-flight, then register.** First check whether coord serves the kind:
   `coord_check_gate_predicate` on the first held repo's predicate. Any refusal of
   `repo_intake` means not served — the pre-flight's `valid: false` with
   "unrecognized predicate kind", the same refusal at registration (a 400 / tool
   error that creates no gate), or the client's own schema-enum refusal before
   the call reaches coord. **Served:** register one gate per held repo, all on
   that anchor — predicate `{"kind":"repo_intake","repo":"<owner/name>"}`,
   `clearance_audience: "agent"`, no `gate_class`, and a continuation that
   re-runs this command:
   `{"action":"run_skill","skill":"implement-plan","args":["<the plan's stem, then this run's flags, verbatim>"],"repos":["<owner/name of each repo the hold read>"],"hint":"<brief>"}`.
   `args` is exactly one entry, the stem plus the flags (`--phase N`,
   `--wait-timeout=…`) and nothing else: no note, and no chain state a caller
   passed in (a reserve hand-off, a net armed, "the acquire should answer
   granted"). Two reasons. The join below is by work identity, the
   continuation's skill and args, so free text splits two runs of the same
   work and defeats step 2's reuse. And chain state is false by the time the
   gate dispatches: in the measured case hold `7055825e` registered at
   13:36:17Z with args naming an armed net that step 6 withdrew at 13:36:30Z,
   and coord serves `args_head` cut at about 200 characters, so the resumed
   run reads a stale, truncated head as current (plan
   `2026-12-08-an-intake-hold-resumes-on-stale-chain-state-and-leaves-a-freeze-breaking-predecessor-landable`).
   A run-scope note goes in the hint's `Why:`, and chain state, dated, in its
   `Tried:` (step 4).
   `repos` is there so the resumed run gets a worktree, not the workspace root:
   with an empty `repos` the runner allocates nothing and starts the session
   in the shared workspace root, the reason `/vet-plan` §5.4 step 5 gives its
   net the same field. `repos` reaches only a hold registered with it: one
   registered before this field was added, which step 2 reuses,
   keeps the continuation it was registered with, so its resume still starts
   in the shared workspace root, and,
   for a `repo_intake` gate, a new registration cannot replace it, because
   coord de-duplicates that registration onto the same row (below).
   The plan is named by its stem (`--phase N` and any
   other flag kept as given) because the session then starts in that
   worktree, possibly on another device: an absolute path names one
   device's file (for a `/pvi`-authored plan, one reclaimable worktree's),
   while the stem resolves through the plan corpus from either.
   LAUNCH clears the gate; HOLD keeps it open with the backlog in its reason;
   UNKNOWN keeps it open and never clears it. coord holds a cleared continuation
   until every same-class gate on the anchor has cleared (`dispatch_held_by`), so
   one resume follows the last held repo to drain. That join is by work
   identity, the continuation's skill and args: a gate step 2 reused that
   another run registered with other args neither waits for this run's gates
   nor holds them, so it resumes on its own repo's drain: the run it starts
   meets the other repos' hold and stops, or, when they drain together, a
   second session of the same work starts (under `/implement-plan` it stops
   at Step 0.48's reserve conflict). Where a held repo's anchor already holds
   a gate step 2 did not
   reuse, that repo's registration de-duplicates onto it: coord arms this
   run's continuation onto it (`continuation_adopted_dedup_hit:`) when it
   carries none and this device registered it, drops this run's
   continuation (`continuation_dropped_dedup_hit:`) when it cannot, and
   answers `continuation_unconfirmed_dedup_hit:` when it cannot tell, which
   step 5's read-back settles (one that reads back without this run's
   continuation is a drop). On a drop, or an adoption onto a muted gate
   (which never clears), register one `time_elapsed` gate of 86400 s on the
   anchor with the same continuation, so the plan keeps a trigger that
   re-runs this command: a `time_elapsed` predicate never equals the
   blocking gate's `repo_intake` one, so it cannot de-duplicate onto it. It
   shares this run's work identity, so this run's other gates on the anchor
   wait for it too, and the hold then resumes once every held repo that one
   of this run's gates watches has drained and its 24 h have passed. A muted
   blocker, or one carrying other work, holds nothing, so the run the timer
   starts re-reads that repo and re-holds while it stays held. Post a finding
   (`coord_post_finding`) naming the blocking gate, so it can be cleared.
   One such timer per run covers every held repo.
   **Not served:**
   register ONE `{"kind":"time_elapsed","duration_secs":86400}` on the same
   anchor with the
   same continuation, and report
   `(gated <gate_id>, time_elapsed fallback: repo_intake not served)`.
4. **The brief** is the six-line one (`_gate-registration` → "The brief — a
   continuation with no `hint` is a fresh agent with no context"): `Plan:` the
   stem, `Why:` "held by the repo-intake cap: <repo> read <verdict> <reason/days>;
   re-run Step 0.47 before anything else", `Blocked:` `repo_backlog` or
   `repo_intake_unknown`, `Tried:` "Step 0.47 only — nothing reserved or
   stamped[; as of <UTC>: <chain-state facts, each dated>]" — the bracket
   carries what step 3 keeps out of `args` (a reserve released to this run, a
   net armed or withdrawn), each fact with the time it was read.
5. **Read it back** (`coord_gate_inspect(gate_id)`) before quoting the id
   [policy: coordination/gate-read-back]. `open` is the expected verdict — an
   UNKNOWN intake reads `open` too, with its reason. `cleared` at registration
   means the repo turned LAUNCH between the two reads: the continuation was dropped
   (`continuation_dropped_born_cleared:`), so re-run Step 0.47 now instead of
   stopping. `misconfigured` or `failed` is not a gate
   [policy: coordination/gate-warnings-mean-not-usable]: withdraw it and register
   step 3's timer. If no transport registers anything, report
   `(gate NOT registered: <why>)` and write the gate spec verbatim, per
   `_gate-registration` [policy: gate-registration-transport-floor].
6. **Retire the `vet→implement safety net` — the hold gate is now the plan's
   net** (plan
   `2026-11-30-a-repo-intake-hold-leaves-the-vet-to-implement-net-armed`).
   `/vet-plan` §5.4 may have armed that net before this hold existed, and no
   withdraw is reachable from here: Step 0.5 and Step 0.6 retire it only on a
   run that proceeds, and Step 0.45 (d) only on its own hold. Left armed, it
   clears at its 30 minutes and dispatches an `/implement-plan` that reads this
   same hold, reuses this gate and stops — a session spent for nothing. The
   hold gate carries the net's work, a re-run of this command, keyed on the
   repo draining instead of on a clock: the same reason `/vet-plan` §5.4
   step 6's hold-gate skip arms no net on a held plan, a skip that cannot
   apply here, since it reads a hold the plan's status block cites and Step
   0.47 stamps nothing.
   `/implement-phase` skips this step. A caller that reaches this block through
   a pointer keeps the net unless its hold gate re-runs `/implement-plan`: the
   usable test below requires it.
   - **When:** withdraw it only once every held repo has a usable hold gate —
     step 5 read it back `open`, not `muted`, with `has_continuation: true`,
     `will_dispatch: true` and continuation `skill: implement-plan`, or step 2
     reused one that passes the same test. A registration answering
     `continuation_dropped_dedup_hit:` is a reuse, judged the same way, and one
     `time_elapsed` fallback covers every held repo. On a whole-plan run, a
     reused or dedup-hit gate whose continuation carries `--phase` is not
     usable: it is a `--phase N` hold registered under the bare anchor
     (before step 1 gave phases their own, or by an older copy of this
     command), and its resume re-runs only phase N. Read that from the row
     step 2's list door serves, whose `continuation_spawn.args` is uncapped,
     not from `coord_gate_inspect`'s `args_head`, which coord cuts
     at 200 characters, a length a plan's absolute path can exceed. When only
     `args_head` can be read: it holds the first `args` entry alone (step 3
     writes one), and one cut short (it ends in `…`) is not usable.
     Every retire action below, withdraw or cancel, waits on this test. If
     any held repo has none — `(gate NOT registered: …)`, a `misconfigured`
     or `failed` gate whose timer fallback failed too, or a gate that re-runs
     something else — act on no row: the net is the plan's only trigger, and
     the run it dispatches retries the registration. Report the net as it
     stands, firing no cancel on this arm:
     `vet net: left armed <gate_id> (no usable hold gate)` while it is open or
     cleared with its dispatch still pending, else `vet net: already fired
     <gate_id>` or `vet net: already withdrawn <gate_id>`.
   - **Which rows:** read the unit's gates (`coord_gate_list {work_unit_id,
     open_only: false}`, or the device-authed
     `GET $COORD_HTTP_URL/coord/agent-gates?work_unit_id=<id>`), and first
     exclude every hold gate this block registered or reused, by `gate_id`,
     never by predicate kind: step 3's fallback is itself an armed
     `time_elapsed` gate.
     Exclude too any gate whose `phase_name` begins `repo_intake hold`: it is
     another run's hold, which this run must not retire.
     Of the rest, take every row whose `phase_name` is
     `vet→implement safety net`, whatever its verdict — but
     on a `--phase N` run, only the phase-qualified net,
     `vet→implement safety net (phase N)` ("Phase-scoped runs" point 2). A
     re-vetted unit carries several, because `/vet-plan` §5.4
     withdraws the prior net and arms a new one, and the read returns every
     verdict: the armed row is the net, and the others record what became
     of earlier ones. Act on no other row. An armed `time_elapsed` row under
     another name may be a net registered under a non-canonical
     `phase_name`, or a different gate (a Step 6.5 deferred-phase gate, a
     retry): report it as `vet net: unmatched <gate_id> (<phase_name>)` and
     leave it. On a `--phase N` run the bare whole-plan net is left armed by
     design ("Phase-scoped runs" point 2): report it as
     `vet net: whole-plan net left armed <gate_id>` instead.
   - **How, for each row reading `open`:** Step 0.5's "Retire the
     vet→implement safety net" procedure — the optional pre-dispatch cancel,
     then `coord_withdraw_gate {gate_id, reason}` or its bare device-authed
     HTTP twin — and read the row back `withdrawn`.
     The reason is `safety net retired: plan held by the repo-intake cap`
     followed by ` (<repo> <verdict> <reason/days>), hold gate <gate_id>`, one
     group per held repo, not the takeover reason: no session takes the plan
     over; any cancel carries the same reason. Report `vet net: withdrawn
     <gate_id>`. A read-back that does not show `withdrawn` reports
     `vet net: left armed <gate_id> (<why>)` while `continuation_cancelled_at`
     is null, and `vet net: cancelled <gate_id> (withdraw refused: <why>)`
     once the cancel landed.
   - **Not the registrant** (the net came from another device, the two agent
     ids differ, or the net records no registrant): the procedure's Fallback,
     the cancel alone and never the mute. Read
     the row back for `continuation_cancelled_at`, then report
     `vet net: cancelled <gate_id> (not the registrant; it clears inert)`. A
     read-back without it leaves the net armed: `vet net: left armed
     <gate_id> (<why>)`.
   - **Rows not reading `open`:** one cleared with a continuation not yet
     consumed → fire the cancel, as the procedure's "not open" response says,
     read `continuation_cancelled_at` back, and report
     `vet net: cancelled <gate_id> (cleared before the withdraw)`,
     or `already fired` when the cancel answers `409 already_consumed`. A fired
     row (its continuation consumed) or a withdrawn one needs nothing, and is
     reported only when no row was open or cancelled, because beside a live net
     an older row is history. Then name the newest such row:
     `vet net: already fired <gate_id>` (that run reads this same hold and
     reuses this gate), or `vet net: already withdrawn <gate_id>` (a re-hold: a
     flapping intake, a sweep re-pick, a second run inside the window).
   - **No row** is expected when `/vet-plan` armed none (a §5.4 skip, a
     phase-scoped vet, a run long after the vet): `vet net: none found`. A gate
     read that failed is `vet net: UNKNOWN (<why>)`, never none found.

   Step 0.47 took no plan reserve, so it arms no implement→ship net: that net
   watches the run's own reserve, and this run holds none. Read and write
   under the tenant the hold gate was registered in.
7. **Park a freeze-breaking dead-author predecessor for the hold** (plan
   `2026-12-08-an-intake-hold-resumes-on-stale-chain-state-and-leaves-a-freeze-breaking-predecessor-landable`).
   Skip this step when step 5 sent the run back to re-run Step 0.47.
   The case-2c PR half ("Case 2c route-around duties" item 5) parks a
   routed-around predecessor only at Step 4.5b item 5, which a held run
   never reaches, so for the whole hold — as long as the repo's backlog,
   14 days in the measured case — such a PR stays ready, in scope for
   coord's fixer lanes (which skip held PRs and drafts) and landable once one
   rebases it. Nothing is routed around yet: Step 0.5 runs after this block.
   So the candidates are what this run has already read: (a) the open PRs the
   status block's route-around `History:` line owes (its `work products:`
   and `owed for` items, as Step 0.5's route-around check reads them), and
   (b) the dead-author OPEN PRs Step 0.45 check 3 sorted as case-2c products.
   With neither, report `predecessor park: none (no candidates)`. Park a
   candidate only when both hold:
   - **Its author reads dead** under `/vet-plan`'s "Case 2c — the conjuncts
     and the work products" conjunct 2, run for that PR's author: the death
     test with its successor void, and the PARKED `resource:` probe. LIVE:
     do not park; contact the author, step 2 of
     [policy: `planning-and-scope` `discovered-work-goes-to-its-author-else-you`],
     and report `predecessor park: not parked <owner/repo>#N (author LIVE,
     contacted)`. UNKNOWN: do not park, and report `predecessor park:
     skipped <owner/repo>#N (owner UNKNOWN)`.
   - **Its landing would break a decision this run can cite**: a served
     `decision_record`, read live, reading `withdrawn: false` and status
     `accepted`, whose body covers the PR's change; or a row of the lever
     register (the plans repo's
     `investigation-results/2026-12-03-merge-train-congestion-phase-0/lever-register.json`)
     for a lever the PR's change moves, whose `frozen_by` is set (quote the
     row). With nothing citable, do not park here — the PR half parks it at
     resume, as before — and report `predecessor park: not parked
     <owner/repo>#N (nothing citable)`.

   **Already parked:** a candidate that reads parked (`gh pr view <n> -R
   <owner/repo> --json isDraft` true, or `coord_pr_status` `hold` non-null)
   and already carries this plan's park comment — a re-hold, from step 3's
   24 h timer or a flapping intake — gets nothing placed and nothing posted:
   report `predecessor park: already parked <owner/repo>#N`. One that reads
   parked without that comment was parked by someone else: place nothing and
   post nothing either, since the comment is what a later release acts on and
   that park is not this plan's to lift. Report `predecessor park: already
   parked <owner/repo>#N (not by this plan)`.

   Otherwise park it by draft, the park the served clause names: `gh pr
   ready --undo <n> -R <owner/repo>`, read back `isDraft`. Only when GitHub
   refuses the draft (a free-plan org's private repo) fall back to
   `knowledge-base/qontinui-specific/coord-merge-train.md` "Holding a PR".
   In a repo whose own workflow lands its PRs, which that section names, a
   coord hold stops nothing: place none, and report `predecessor park: FAILED
   <owner/repo>#N (<draft refusal>; a coord hold does not bind here)`.
   Elsewhere run `scripts/lib/coord-hold-served.sh`; `SERVED` → `coord_set_pr_hold
   {repo, pr_number, held: true, reason}`; `WITHHELD` → the same call over
   coord's own `POST /mcp`; `NOT_SERVED` or `UNKNOWN` → not parked, report
   `predecessor park: FAILED <owner/repo>#N (<draft refusal>; hold probe
   <verdict>)`. Read a hold back (`coord_pr_status` `hold`). coord counts a
   hold and a draft alike as held (`is_held = hold OR draft`). After a park
   that reads back (none on FAILED), post a comment (`gh pr comment <n> -R <owner/repo> --body …`) that quotes the
   citation and names the plan stem and the hold gate id — or, on `(gate
   NOT registered: …)`, says no hold gate was registered and why — and names
   the successor once one exists. Read the comment back: a release finds the
   park by it, so if it did not post after one retry, undo the park, read that
   back, and report `FAILED`. Report `predecessor park: drafted
   <owner/repo>#N` or `predecessor park: held
   <owner/repo>#N`. The close still waits for the successor, as items 5-7 of
   "Case 2c route-around duties" say, and a resumed run that does not route
   it around releases the park (Step 0.45 check 3 for a LIVE author, Step
   0.5 "Release a hold-time park" otherwise); a resumed `/implement-phase`
   releases it only for a LIVE author
   [policy: `git-operations` `park-the-predecessor-while-its-successor-is-in-flight`].
   `/implement-phase` runs this step on candidate set (a) alone: it runs no
   Step 0.45.

After the steps, print each hold gate's verdict and `will_dispatch` (from step
2's inspect or step 5's read-back) beside the `SKIPPED` line, which stays as the
table gives it, with step 6's `vet net:` lines when it ran and step 7's
`predecessor park:` lines (every one: `drafted`, `held`, `already parked`,
`none`, `not parked`, `skipped`, `FAILED`),
and go straight to Step 7, whatever step 6 reported, unless step 5 sent the run
back to re-run Step 0.47.

`UNKNOWN repo_not_authority` proceeds, so it never reaches this block — and coord
refuses a `repo_intake` gate on such a repo anyway, since it could never clear.

### Step 0.48: Reserve the PLAN in coord (before the first write)

Everything up to here is read-only. Everything after it writes: the IN PROGRESS
stamp (Step 0.5) is the mutation that advertises *"I own this plan"*, and until
2026-08-25 it landed **one step before** the exclusion primitive that would have
told this session it does not. Two sessions that both pass Step 0.45 both stamp,
and the `held` signal — when it finally fires at Step 0.6 — fires against a file
both have already written. Exclusion must precede mutation. That is why this step
sits here and not after the stamp.

**Two granularities, both needed — do not collapse them:**

| | Key | Means | Who collides on it |
|---|---|---|---|
| **Plan reserve** (this step) | `plan:<plan-stem>` | "this document is mine to move" | a vetter vs. an implementer; two vetters; two implementers before either picks a phase |
| **Phase claim** (Step 0.6) | `plan:<plan-stem>:phase:<n>` | "this phase's agent is mine to spawn" | two implementers on the same phase number |

The phase key is the reserve key with `:phase:<n>` appended — the phase claim is
strictly **nested under** the reserve, never an alternative to it. A vetter and an
implementer editing the same plan file share no phase number, so the Step 0.6 key
could never see them collide; that is the hole this step closes. Measured
2026-08-25 across `qontinui-web` / `qontinui-runner` / `qontinui-coord` /
the agent-config repo: **14 strict duplicate-PR pairs in 60 days** (one MERGED
+ one CLOSED-unmerged, < 4 h apart, ≥ 2 shared files, Jaccard ≥ 0.50), out of 1588
PRs in window.

This is the same reserve `/preflight` step 0 specifies
(`.claude/skills/preflight/SKILL.md` → "0. Reserve the plan (free today — do this
FIRST)"), on the same key, and `/vet-plan` step 0.2 and `/vet-imp` Step 1.1 issue
the identical call. Wiring all three lifecycle commands to one protocol makes
**`/preflight` load-bearing for the entire plan lifecycle** — a bug in it now
breaks vetting and implementing alike, not one steward loop. That is the accepted
trade: one implementation to keep correct beats four that drift.

#### Identity, session and coord base — resolved ONCE, here

Every later coord call in this run (Steps 0.5, 0.6, 0.6.5, 0.7.5) reuses these
values verbatim. Resolve them once; do not re-derive them per phase.

1. **Plan-stem.** From the plan path (e.g.
   `$QONTINUI_PLANS_DIR/2026-05-18-agent-spawn-coordination.md`), the filename
   without `.md` — `2026-05-18-agent-spawn-coordination`. This is the canonical
   cross-agent key: the same string `coord.plans`, `coord.sessions.plan_slug`,
   `unit_ready` gates, the `Plan: <stem>` PR marker and `Depends-On:` all use.
2. **Machine UUID.** Env `QONTINUI_MACHINE_ID` first. Else read
   `~/.qontinui/machine.json` and parse **`"device_id"`** — the canonical name
   post-unified-devices — falling back to `"machine_id"` if present (the legacy
   shape). DO NOT fabricate a value if neither source supplies one; take the
   skip-and-warn path (Step 0.6, "Skip-and-warn for non-coord environments").

   > **This chain used to read `"machine_id"` only, and that was a third
   > fail-open route.** On a current device `~/.qontinui/machine.json` contains
   > `{"device_id": …, "hostname": …}` and carries **no `machine_id` key at
   > all** — so a perfectly well-registered device fell straight through to
   > skip-and-warn and ran uncoordinated, for a reason with nothing to do with
   > coordination. Step 0.6.5 already parsed the correct key; the claim path did
   > not. Keep both spellings, `device_id` first.

   **The wire field does not follow the local key.** `/claims/acquire`,
   `/claims/heartbeat` and `/claims/release` take **`machine_id`**;
   `POST /coord/status` (Step 0.6.5) takes **`device_id`**. Send the same UUID
   under whichever field the route names, regardless of which local key supplied
   it.
3. **`AGENT_SESSION_ID` (the owner-token discriminator).** Resolve a stable
   per-session UUID ONCE, before the first acquire, and reuse it for every
   acquire / heartbeat / release in this run:

   ```bash
   AGENT_SESSION_ID="${QONTINUI_AGENT_SESSION_ID:-${CLAUDE_CODE_SESSION_ID:-}}"
   ```

   `CLAUDE_CODE_SESSION_ID` is the harness session UUID — per-session-unique and
   inherited by spawned phase agents (they run in the same Claude session), so a
   child agent's heartbeat owner-token matches the parent's acquire
   automatically. If both are empty (older Claude Code), omit the field — coord's
   `None` fallback preserves machine-only behavior. (The `coord-curl.sh` wrapper
   injects the same value with the same precedence — plus a fallback to the
   shared, last-writer-wins `~/.qontinui/agent_session_id` file that this step
   deliberately omits — but only for a call to the
   base the caller CONFIGURED — `COORD_HTTP_URL`, else a non-websocket
   `COORD_URL`. With neither set it stamps nothing, including on the hosted
   default below, so sending the field explicitly is what keeps the claim path
   attributed.)
4. **Coord HTTP base.** Env `COORD_HTTP_URL` first. Else
   `https://coord.qontinui.io`.

#### The reserve call

Preferred — over MCP, which also scans sibling open PRs for the same slot:

```
coord_reserve_resource(kind="plan", name="<plan-stem>")
```

Fallback that survives a dead MCP transport — and this fallback is the *point*,
not a courtesy. `POST /claims/acquire` is **unauthenticated** (verified
422-on-empty-body 2026-08-21 and again 2026-08-25: *"missing field `kind`"*, not
a 401), while `coord_reserve_resource` has **no HTTP route at all**. In the
session that produced this step the MCP transport was dead and the claim door was
open the whole time:

```bash
curl -fsS --max-time 120 -X POST "$COORD_HTTP_URL/claims/acquire" \
  -H "Content-Type: application/json" \
  -d "$(cat <<EOF
{
  "kind": "semantic_resource",
  "resource_key": "plan:<plan-stem>",
  "machine_id": "<machine_id>",
  "agent_session_id": "$AGENT_SESSION_ID",
  "metadata": {
    "plan": "<absolute-plan-path>",
    "skill": "implement-plan"
  }
}
EOF
)"
```

**The `--max-time 120` is load-bearing, not cosmetic — do not lower it.** This
reserve pays a collision scan on top of the SET-NX, and that scan is *volatile*:
the same call, on the same code, measured **43.8 s cold on 2026-08-26** (47.3 s
also observed) and **7.75 s cold on 2026-08-30**, with warm readings spread
2.4-6.0 s inside a single minute. A budget under the cold cost does not report
"slow" — it reports a **timeout**, and the fail-closed arm below then correctly
reads a perfectly **healthy** coord as an unreachable one. That is not
hypothetical: two runs at a 20 s budget failed exactly that way, which is what
motivated plan
`2026-08-26-mandatory-plan-reserve-cold-cost-trips-its-own-fail-closed-arm`.
120 s is a **floor with headroom, not a target.** Since that plan's Phase 2 moved
the collision scan off the synchronous reserve path, this call is expected to
answer at plain-acquire speed — a scan-free `phase` acquire on this same door
measured **0.33 s** (Step 0.6's phase claim never paid the scan and needs no such
floor). If it ever again takes tens of seconds, the cost has regressed: report
the measured number, do not quietly raise the floor.

**Send the owner token.** `/preflight`'s written HTTP fallback omits both
`machine_id` and `agent_session_id`; this call must carry them. Without
`<machine_id>:<agent_session_id>` a second session **on this same box** silently
takes over the first's reservation — the identical bug that plan
`2026-06-03-coord-session-scoped-claim-owner-plan` (SHIPPED 2026-06-03; coord
PR #271 makes `acquire` SET/compare the owner token and the heartbeat/release Lua
match on it, and the client-side config change sends it) fixed for phase claims. Not
sending it here reintroduces that bug one key space over. (Omit the
`agent_session_id` line entirely if `$AGENT_SESSION_ID` resolved empty — never
send an empty string.)

#### Branch on the result

- **`granted` / `claimed`** — a fresh reservation. **This run is the OWNER and
  therefore the releaser** (see below). Proceed to Step 0.5. This is the normal
  outcome under `/vet-imp` too, once its `/vet-plan` has armed a vet→implement
  net: `/vet-imp` Step 3 then hands the reserve off (releases it) before
  invoking this skill, so this run owns the heartbeat and the release.
- **`renewed`**, or a **`held` whose `current_holder_session` equals your own
  `$AGENT_SESSION_ID`** — this session already holds the reserve. Under
  `/vet-imp` this is the outcome when no net was armed and the chain kept its
  Step 1.1 reserve; it re-issues this same call on this same key inside the same
  harness session. If `/vet-imp` Step 3 attempted a hand-off (it recorded
  `RESERVE_HANDED_OFF` or `RESERVE_HANDOFF_UNKNOWN`), a `renewed` here means the
  hand-off release did NOT land and nothing is heartbeating the key: run
  `/vet-imp` Step 3's `renewed` recovery (re-`add` + `start`, require `LIVE`)
  NOW, before Step 0.5. **A re-reserve by
  the same owner token is a renewal, not a conflict** — proceed, and do **not**
  release at the end of this run; the acquirer releases.
  **`renewed` is only as narrow as the door's owner token, and the MCP result
  says which.** The HTTP `/claims/acquire` fallback is session-scoped
  when it carries `agent_session_id`. Over `coord_reserve_resource`
  (MCP) read the result's `owner_scope`: `"session"` means coord scoped the
  token to your verified session, so `renewed` is YOUR hold — a second session
  on this box would read `held`. `"device"` means the runner did not resolve
  your session on that call, so the token is the bare DEVICE and a second
  session on this same box ALSO reads `renewed`; an ABSENT `owner_scope` (a
  coord build predating qontinui-coord#2697) means the same. On `"device"` or
  absent, a `renewed` is YOUR hold only if something earlier in THIS session
  reserved the plan (you are nested under `/vet-imp`, or this run re-reserves
  its own key). If nothing did, treat it as `held` by a same-box peer — the
  rule below.
  A scope flip changes what `held` means. Coord's acquire compares tokens
  exactly, so if THIS session's earlier reserve read `"device"` and this one
  reads `"session"`, your own bare-device hold answers `held` naming THIS
  machine (`holder`). Read the result's `current_holder_session`
  (`coord_claim_check` carries it as `holder.session_id`): present and equal to
  your own session id = YOUR hold, read it as `renewed`; present and different =
  that peer session holds it. ABSENT = a bare-device hold: yours only if THIS
  session, or the chain enclosing it, received `granted` on a device-scoped
  (`owner_scope: "device"`) reserve of this key (a `renewed` does not count — it
  can mean a same-box peer already held the bare-device token); otherwise a
  same-box peer. A coord predating qontinui-coord#3213 sends no
  `current_holder_session` on any reserve `held`, so keep the conservative
  reading there — treat it as `held` by a same-box peer, the rule below.
- **`held` by a DIFFERENT owner — STOP.** Do not stamp, do not edit the plan, do
  not launch a phase agent. Report the holder, then run **Step 0.6's
  conflict-resolution flow verbatim** (`AskUserQuestion`, header `Claim
  conflict`, options **Abort** / **Wait** / **Steal**) with `kind=semantic_resource`
  and this step's key — one flow, two key spaces, no second copy. When
  `holder` equals THIS machine and `current_holder_session` differs from
  `$AGENT_SESSION_ID`, say so explicitly rather than implying a different box:

  ```
  Another session on THIS machine (session <current_holder_session>) already
  holds plan:<plan-stem>.
  ```

  This is the signal that was absent in both documented incidents. It is a STOP,
  not a warning: the whole point of moving the reserve ahead of the stamp is that
  nothing has been written yet, so aborting here leaves no trail.
  **Under a `/vet-imp` that recorded `RESERVE_HANDED_OFF` or
  `RESERVE_HANDOFF_UNKNOWN`** (promote the latter to `RESERVE_HANDED_OFF`, per
  `/vet-imp` Step 3), a `held` here means
  the vet→implement net's rescue (or a sweep or peer) took the plan while the
  chain was parked: take `/vet-imp` Step 4's late-chain arm — stand down with no
  conflict flow and no **Steal** — instead of this STOP's operator question.
  Nothing has been written, so skip Steps 0.5–6.5 and go straight to Step 7.
- **`fork_risk`, or a non-empty `forking_siblings`** — **the reserve no longer
  carries this.** Reserve answers **exclusion only**: `granted` / `claimed`,
  `renewed`, or `held` plus the `holder`. The fleet-wide collision scan that
  produced the fork-risk overlay moved off the synchronous reserve path (plan
  `2026-08-26-mandatory-plan-reserve-cold-cost-trips-its-own-fail-closed-arm`
  Phase 2 — it was 87-96 % of the reserve's cost, and it was already best-effort,
  degraded to an empty sibling list on any error). Do **not** wait for, or branch
  on, an outcome that can no longer fire. A caller that wants fork risk asks for
  it explicitly: **`coord_predict_resource_collisions`** — the same predictor
  reserve used to call, reached directly. Running it is optional here; when you
  do and it names siblings, name them in your first text turn and read them
  before proceeding, exactly as Step 0.7.5 requires for a racing semantic
  resource. If an older coord build still answers `fork_risk` or a non-empty
  `forking_siblings`, read it as the advisory overlay it always was — name the
  siblings — never as a hard holder.
- **`topic_conflict` / `topic_unknown` / `invalid_topic`** — surface verbatim and
  abort. Not expected from this call shape; handle defensively.

#### When the reserve cannot be ANSWERED — fail CLOSED

**First, separate a client budget from an outage — the preferred arm's timeout is
not settable from this file.** `coord_reserve_resource` runs on the MCP
**client's** budget; there is no `--max-time` to write here, so the only thing
this step can do is make that failure *recognisable*. A `coord_reserve_resource`
failure that arrives **faster than the `--max-time` floor above** is a suspected
**client-side budget**, NOT evidence that coord is down. The documented next move
is to re-issue the reserve over the `/claims/acquire` fallback **with the
explicit `--max-time`** — and that retry happens **BEFORE** the verdict below,
never after it. The timed fallback is the cheap disambiguator between *slow* and
*gone*, and it is the one arm whose budget this file actually controls. Only when
the **explicitly-timed** fallback ALSO fails is the arm below reached:

> **Coord unreachable** (connection error, timeout, non-2xx, unparseable body)
> on a device that DID resolve a machine UUID: this is **UNKNOWN, not free.** Do
> not stamp and do not launch any phase agent. Report the transport failure
> verbatim, run `bash <session-workdir>/.claude/skills/coord-revive/coord-revive.sh --floor-claim` from the real cwd
> (`<session-workdir>` = the directory the runner provisioned this session's `.claude/` into),
> paste its `FLOOR-CLAIM:` block verbatim, and re-issue over the door it
> reports LIVE. "No door is live" is licensed ONLY by that block reading
> `verdict=FLOOR`; then surface to the operator via `AskUserQuestion`
> (**Abort** / **Proceed uncoordinated**) — proceeding is a decision someone
> makes, never a default reached by falling through an undocumented branch.
> A `verdict=UNKNOWN` (exit 5: sampled under this box's own load, or an
> unreadable load) is UNKNOWN — re-run after the builds finish, and never
> write "unavailable" from that sample.
>
> "No door is live" is also exactly as wide as `/coord-revive`'s own AXES table.
> A full sweep ends with
> `axes: hosts=127.0.0.1,coord.qontinui.io,api.qontinui.io prefixes=/coord-mcp,/mcp,/agents/credential,/coord/agent-,/api/v1 credentials=proxy-nonce,acting-bearer,device-jwt,bootstrap-agent-jwt,user-device-jwt unprobed=native-coord-mcp-tools`
> and `VERDICT: DEAD`; an `unprobed=` entry beyond the native-tools row comes
> with `VERDICT: UNKNOWN` and a `FLOOR-CLAIM:` line reading
> `verdict=UNKNOWN … reason=axis-unprobed`, which is **not** "no door" — probe
> that axis before choosing between the two options above.

Step 0.6 states the same arm for the phase claim. It is one rule at two
granularities, not two policies.

#### Keep the reserve ALIVE — start the heartbeat, on `claimed` only

The reserve has a finite TTL and coord evicts it when nothing heartbeats it. A
plan implementation routinely outlives that TTL, so the reserve lapses mid-run
unless something renews it — and the first symptom is a `not_held` at Step 6's
release, hours after the plan actually stopped being protected.

`scripts/coord-claim-heartbeat.sh` owns that loop. Start it **only when this
step returned `claimed` / `granted`** — the acquirer owns the heartbeat exactly
as it owns the release. On `renewed` (under `/vet-imp`, a chain that armed no
net and so kept its Step 1.1 reserve) do **nothing** here: that chain is already
heartbeating this key, and a second loop only doubles the request rate against it.

```bash
# Ledger path — resolve ONCE here; Step 0.6, Step 1 and Step 6 all reuse it.
CLAIM_LEDGER="$HOME/.qontinui/claim-ledger/${AGENT_SESSION_ID:-nosession}.ledger"

# --ttl is the `ttl_seconds` coord GRANTED, copied off the reserve response
# this step just received (both doors return it) -- never a guess. The
# loop's cadence is derived from it and `add` refuses without it.
bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh add \
  --ledger "$CLAIM_LEDGER" \
  --kind semantic_resource \
  --key "plan:<plan-stem>" \
  --ttl "<ttl_seconds>"
# --max-runtime 86400 (24h): since the claim heartbeat extends its own cap while the owner is demonstrably
# alive, this is the EXTENSION period, not a guess at the work's duration; it binds
# only an owner whose liveness is UNKNOWN, and --max-runtime-hard (default 7 days)
# is the absolute bound (plan 2026-10-27-the-claim-heartbeat-cap-clears-the-nets-of-a-live-session).
bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh start --ledger "$CLAIM_LEDGER" --max-runtime 86400
```

`start` detaches a background loop that re-heartbeats each row in the
ledger when THAT row falls due — every min(max(its own TTL/3, 60 s), TTL/2)
since its last ok, so a short-TTL row added to a loop already sleeping on long
rows is still renewed inside its grant — replaying the owner token
`<machine_id>:<agent_session_id>` on every request — coord matches on that pair,
so a heartbeat without it renews nothing and lets the claim age out anyway.
On a coord predating qontinui/qontinui-coord#2206 the heartbeat never answered
`not_held` (that was only the RELEASE door's word): `HeartbeatResult`
(`claims.rs`) had exactly two variants, `ok` and `stolen`, and `heartbeat`
folded BOTH non-renewals into `stolen`. What separated them there is
`current_holder`, not the verdict word: a NAMED holder is a token mismatch or a
real theft - drop the owner token and coord names *you*, since you are still the
stored owner - while `current_holder: null` means the key was already GONE and
the grant had expired. `scripts/coord-claim-heartbeat.sh` makes that split for
you and records the null case `lapsed`. The two have opposite recoveries - fix
the owner token, versus a fresh `acquire` - so read `current_holder` before
deciding which happened. That is the shape of a coord PREDATING
qontinui/qontinui-coord#2206. #2206 landed 2026-09-17 and is deployed: a current
coord answers the expired case `not_held` and makes `current_holder`
non-optional on `stolen`, so there the verdict word IS the discriminator again.
`hb_row` maps both spellings, so the LOOP reads either coord correctly.

`status --ledger "$CLAIM_LEDGER"` prints one line per row and a
verdict on its exit code: `LIVE` (0), `STALE` (3), `DEAD` (4), `STOLEN` (5),
`LAPSED` (7), `EMPTY` (8), `MAX_RUNTIME` (9 — the loop ended on its own
runtime bound: the `--max-runtime` cap with the owner's liveness UNKNOWN, or the
`--max-runtime-hard` ceiling; not a coord verdict; re-`add` then `start`),
`OWNER_GONE` (11 — the loop saw its owning session exit, go idle, or be closed or
finished by coord, and RELEASED every row; Step 0.5's implement→ship net fires on
exactly this), `TRANSFERRED` (12) and `TRANSFER_UNKNOWN` (13 — `/resume-foreign`
handed, or may have handed, the claims to a successor session: stop, never
re-acquire).
Anything but `LIVE` means the claim is **UNKNOWN, not held**.

#### Refresh the agent token — (b) before every phase launch, (c) before every closeout write

A bare agent JWT expires on its own clock, and that clock is shorter than a
multi-phase implementation: the reserve succeeds, phases run for hours, and the
Step 6 closeout writes then 401 against a token that was valid at Step 0.48.
`scripts/coord-agent-refresh.sh` renews it **in place** and mints no new
identity. Run it, with no arguments, at three points in this command: here,
immediately after the reserve; **(b)** immediately before every phase launch
(Step 1); and **(c)** immediately before every Step 6 closeout write (the status
stamp's coord writes, the work-unit transition, gate attestations, findings, and
both claim releases).

```bash
bash <workspace-root>/qontinui-claude-config/scripts/coord-agent-refresh.sh
```

It prints exactly one verdict line. `PROXIED` (the runner refreshes for you),
`FRESH <exp> <ttl>` and `REFRESHED <new_exp>` all exit 0 and mean carry on.
`CREDENTIAL_ONLY <exp>` (exit 6), `EXPIRED <exp>` (exit 7) and
`REFUSED <status> <body>` (exit 8) each mean the next coord write will fail
authentication: report the verdict verbatim and follow the next step the helper
names. **Never** call `POST /agents/allocate` to work around one — that door is
prohibited as a credential rung, and this helper is why nobody needs it.

Every coord bearer this command reads resolves **file first**
(`$HOME/.qontinui/agent-jwt/<AGENT_SESSION_ID>`), then `$COORD_AGENT_JWT` — the
file is what the helper rewrites, so an env-first read would keep sending the
stale token after a successful `REFRESHED`.

#### Release — the acquirer releases, and only the acquirer

In the same try/finally as the phase-claim releases (Step 0.6 → "Claim release on
phase completion") and the final `/coord/status` clear (Step 0.6.5), and on every
abort path including the conflict flow's **Abort**. **Release through the one
door, then `stop` the loop.** `plan-reserve-release.sh release` withdraws this
plan's implement→ship net (Step 0.5) FIRST, then `remove`s the heartbeat row, then
POSTs `/claims/release`: a release with the net still open clears it and dispatches
a duplicate session. `<why>` becomes the net's reason, `implement→ship net
retired: <why>`; drop `--net-gate` when Step 0.5 armed no net. Pass `--repo
"<owner/name>"` for the plan's repo (its **Repo(s):** line): the script proves
which of this device's tenants owns it and reads and writes the net under that
tenant (served `coordination` `repo-writes-go-to-the-owning-tenant`). Without
it, the script derives the repo from the cwd checkout's origin. It finds the
session's ledger itself (no `--ledger`) and runs at most about 90 s, inside the
Bash tool's 120 s default (its RUNTIME header):

```bash
bash <workspace-root>/qontinui-claude-config/scripts/plan-reserve-release.sh release \
  --stem "<plan-stem>" --repo "<owner/name>" --net-gate "<net gate_id>" --reason "<why>"
# Only after reading its final line: NOT on exit 7, 2 or 64 (below).
bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh stop --ledger "$CLAIM_LEDGER"
```

⚠️ **Exit 7 `RELEASE_WITHHELD` means NOTHING was released and the heartbeat row
was kept** (`release=withheld heartbeat=kept`). A net could not be retired or
read, so the script refused to clear it by releasing. Do **not** run `stop`.
Fix the cause the `NET_UNRETIRED` line names and run the release again: a plan
another tenant owns needs `--repo`, and an expired device JWT needs a fresh
one. Or withdraw the net by hand
(`coord-owner-call.sh --repo <owner/name> --call coord_withdraw_gate
'{"gate_id":"<id>","reason":"<why>"}'`) and run it again. Only after a named
remedy has failed, pass `--release-with-unretired-net` and report the net id as
unretired, because a redundant session is then expected.

`remove` of the last row stops the loop by itself and `stop` is idempotent
**once the ledger is empty**, so running `stop` after the script is safe. Both are
**skipped on `renewed`, exactly as the release is** — this run neither
started that loop nor owns it.

⚠️ **`stop` REFUSES (exit 6) while rows remain.** The ledger is keyed on
`$CLAUDE_CODE_SESSION_ID`, which a subagent **inherits** from its parent, so one
file is shared by every context under one harness session and this loop is the
sole renewer of every row in it. A refusal here means the script's `remove` did not
run, or a sibling context still holds claims — report which, and do not `--force`
past it. See Step 6 item 7 for the full rule, including why the `renewed` skip
does not cover the subagent case.

⚠️ **`stop` — and a `remove` of the last row, which returns `stop`'s exit
code — reports what it OBSERVED, and two more exits are not "stopped".**
`9`: the loop is still alive after TERM and then KILL, or the signal was refused;
the pidfile is kept. `10`: UNKNOWN — the pidfile names a live pid whose command
line cannot be read; there is no usable pidfile and the process table is
unreadable; or the pidfile's loop WAS stopped (a `stopped pid=…` line comes
first) but the unreadable table cannot rule out a second loop. On either exit,
quote the `stop-failed …` / `unknown=1 …` line in your report and never record
the loop as stopped. The script reports its own `remove` as `heartbeat=rc_<n>` on
its final line and releases anyway, because the release is what
coord reads. A loop that is still running with its rows gone (a refused signal,
or an UNKNOWN) ends by itself at its next pass over the empty ledger. A loop
that outlived KILL will NOT end by itself, so name its pid as left behind.
`--force` changes neither answer. What each line means: `scripts/README.md` →
"`stop` reports only what it observes".

The script prints a line per net it found, then ONE final verdict line; quote
that line in your report. `RELEASED` (exit 0) is clean. `RELEASE_WITHHELD
<id|unknown>` (7): the net read or a withdraw failed, a `--net-gate` was not this
plan's net, or the 60 s retire budget ran out, so nothing was released (above).
`NET_UNRETIRED <id|unknown>` (3) is the same failure under
`--release-with-unretired-net`: the release ran, so report the id (or `unknown`)
as unretired and say a redundant session is expected (Step 0.5).
`NET_FIRED <id>` (6): the net `--net-gate` names had already fired, so report the
duplicate it dispatched; a consumed net it does not name is read as a predecessor's
(`NET_INERT`) and changes nothing. `NOT_HELD` (4) and `RELEASE_UNKNOWN` (5) are the
release half, below. `UNKNOWN` (2: no machine id, or no temp dir) and a usage
error (64) did nothing and released NOTHING: the reserve is still held, so fix
the cause and run it again.
A `NET_CANCELLED <id>` line saying the withdraw was refused as not-the-registrant
is the `NotRegistrant` fallback: the continuation is cancelled and the gate is
never muted, so the release clears it inert. The final line's `--` note names it.
`owner=` names the tenant whose bearer carried the gate doors. `owner=-` (no
repo), `refuted`, and `unknown` with `owner_src=cwd` or `owner_src=-` (no
`--repo`, and the proof could not run) mean the session's own doors carried
them. `proven` (proven, but its bearer was only a bootstrap mint,
or could not be read) and `unknown` with `owner_src=flag` mean NO door read the
plan on a device bound to several tenants (or of unknown bindings): the
session's default tenant is never asked in the owner's place, so the release is
withheld (exit 7). On a device proven bound to ONE tenant the session's own
doors read in both cases, since that tenant is the only possible owner.
`holder=unknown` means the holder read failed and the script fell back to
device-wide selection, so a net of another holder on this same device may have
been touched: check the per-net lines before you report.

The release MUST carry the SAME `agent_session_id` used at acquire — the owner
token is the match key, so a release that omits it or sends a different session
returns `"not_held"` and leaves the reservation to TTL out. The script resolves
the pair exactly as this step's acquire does; pass `--machine-id` /
`--session-id` when this run resolved it another way. **If this run got
`renewed` rather than a fresh grant, do NOT release**: an outer `/vet-imp` still
holds the chain open, and releasing here would drop the reserve mid-lifecycle.
`NOT_HELD` is evidence the reserve LAPSED, not a clean no-op: report it, with the
since-when from `status`. When another owner holds it now, the final line says
`holder=other` and that owner's net was left alone (`NET_INERT <id> held by …`).
`RELEASE_UNKNOWN` means no readable answer came back,
so the reserve may stay held until its TTL.

#### Is a plan reserve MANDATORY? Ask the grammar registry, not this file

Step 0.7.5 fixes the rule: *a resource is mandatory-reserve iff coord has a
**registered `SemanticResource` grammar** for it AND it is NOT land-time
re-pointable*, with the registry as the single source of truth and an explicit
prohibition on hand-maintained lists here. A plan document satisfies the second
half — a plan is never land-time re-pointable.

**The `plan` grammar IS registered** (coord, 2026-08-25 — the sibling half of
this plan's Phase 4). Read the live registry rather than this sentence:

```bash
curl -s "$COORD_HTTP_URL/coord/claims/semantic-resource-grammars"
```

It serves `{class, key_shape, description, land_time_repointable}` plus the rule
text, and `plan` (`plan:<plan-stem>`, not land-time re-pointable) resolves
`mandatory_reserve: true`. The reserve response echoes the same verdict under
`grammar`. So the plan reserve is **mandatory now, by the rule** — not by a list
in this file. If the registry ever stops serving `plan`, the reserve degrades to
advisory automatically and correctly; that is the mechanism working, not a
regression.

> Note the registry did not exist before 2026-08-25. Step 0.7.5 named it as the
> single source of truth while the classes lived only in prose — so "ask the
> registry" was unanswerable, and the honest reading of any earlier
> mandatory-vs-advisory claim in these files is UNKNOWN. It is answerable now.

Mandatory governs whether *skipping* the call is a violation; it softens no
branch above. Always issue the call, always STOP on a foreign `held`, always fail
closed on an unanswerable one. Do not write `plan` into a hand-maintained
mandatory list here — that is what Step 0.7.5 forbids and what the registry
replaces.

### Step 0.5: Stamp the plan as IN PROGRESS

**This edit is the first write of the run, so Step 0.48's plan reserve must
already have returned `granted` / `claimed` / `renewed` before you make it.** A
foreign `held`, or a reserve that could not be answered, stops the run *here* —
before anything has been written — which is the whole reason the reserve moved
ahead of this step.

This step WRITES a plan's lifecycle stamp over whatever is already there, so
the roster's guard applies before the edit:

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

**Re-read the plan off `origin/main` IMMEDIATELY before this edit** *(plan
`2026-09-17-a-sender-cannot-see-its-ack-and-recon-reads-answer-for-the-credentials-tenant`,
D4)*. Step 0.45 check 1 captured the stamp minutes or hours ago, and a peer can
push a COLLISION NOTICE or its own `IN PROGRESS` in between — on 2026-09-17 one
did, ~5 h before the PR, and nothing re-read the file. So, in the plans checkout:

```bash
# The full refspec, exit code read UNPIPED: a bare `fetch origin` in a clone
# whose refspec does not cover main exits 0 and leaves origin/main stale, and a
# failed fetch would let the pinned read below answer exit 0 off an OLD ref.
if ! git -C <plans checkout> fetch -q origin +refs/heads/main:refs/remotes/origin/main; then
  echo "STOP: the fetch of origin/main failed, so the re-read below would read a stale ref"
  exit 1
fi
bash <workspace-root>/qontinui-claude-config/scripts/lib/pinned-read.sh --root <plans checkout> cat origin/main plans/<stem>.md
```

A fetch that fails is a **STOP** — report it; never fall through to the read.

A foreign `COLLISION` or `IN PROGRESS` marker that was not in the check-1 capture
is a **STOP**, exactly as check 1 already is. Exit `2` (UNKNOWN) is a STOP too,
never a pass, and so is exit `1` (the plan is not on `origin/main` at all).

Edit the plan .md to update its status block to:

```markdown
> **Status: IN PROGRESS <YYYY-MM-DD>.** Implementation started by
> session <short session id or branch name>. Phase tasks: <N>. Started
> from <prior status — usually VETTED <date>>.
```

Rules:
- **Before any rule below: the route-around check.** Every non-terminal rule in this list consults it first. A terminal stamp (`SHIPPED`, `SUPERSEDED`, `OBSOLETE`) does not. Status-guard rule 6 forbids writing a terminal word over an owed line until its inherit or close exit has released it, and those exits are `/verify-plan-status`'s alone: this skill never runs them, and where one is the way out it holds and reports `rule-6 exit available: run /verify-plan-status <stem>`. So an owed line on a terminal stamp predates that rule or broke it: REPORT it, never act on it, and let the terminal rule below decide. It has two inputs. Input (a) non-empty makes this run a case-2c adopter; input (b) makes it one only when it holds a dead author's open PR. A closed-unmerged PR, or a dead author's tied bare branch, is recorded as `prior art:` but never by itself makes the run an adopter. This holds whatever the stamp's lifecycle word (`DRAFT`, `VETTED`, `VETTED/DRAFT … — partial …`, or an `IN PROGRESS` that the `IN PROGRESS` rule below adopts under case 2c): (a) a `History:` line in the status block that still owes route-around work — either the whole-list form `/vet-plan`, `/verify-plan-status` and this skill all write, `History: adopted from <prior sid> (case 2c, <death evidence>); work products: <owner/repo>#N[, …]; route-around owed[; prior art: <owner/repo>#N (closed) | <repo>:<branch>@<sha>[, …]]` (the stamp's own session marker records who adopted), whose products are its `work products:` list plus any `owed for` items inserted into it at their place in the segment order (Step 4.5b item 5) — open PRs only; its `prior art:` items are read, never owed — or the partial form Step 4.5b item 5 leaves, `…; route-around opened as <owner/repo>#M; owed for <owner/repo>#N[, …]`, whose products are only the `owed for` items (a `work products:` segment ahead of its `route-around opened as` head names the predecessors that transition already routed around and parked: named, never owed again), or the inherited form status-guard rule 6's inherit exit lands on a superseding plan, `History: inherited from <source stem>; owed for <owner/repo>#N[, …]` (or the same `; owed for …` and `; inherited from <source stem>` segments inserted, in Step 4.5b item 5's segment order, into a route-around line the plan already carried), whose products are its `owed for` items. On a plan carrying an inherited line, that line IS the adopting run's route-around line: this run inserts its `; owed for` and `; gates:` segments into it, each at its place in the segment order (Step 4.5b item 5), and Step 4.5b item 5's transition rewrites it, and no second route-around `History:` line is ever added beside it. A `route-around transferred to <stem>: <owner/repo>#N[, …]` token owes nothing here: those items moved to `<stem>`, which owes them now. Until that token is written (an inherit exit whose rewrite of this plan's line failed), a plan carrying `inherited from <this stem>` means the transfer is half-done: STOP, name that plan, and report `rule-6 exit available: run /verify-plan-status <this stem>`, which finishes or re-decides the transfer; never re-adopt a PR this plan's line still names while that half-done transfer stands; (b) the hits Step 0.45 check 3 sorted here — a dead author's OPEN PRs are products; closed-unmerged PRs, whoever wrote them, and a dead author's bare pushed branches are prior art (read, recorded after `prior art:`, never owed). Only open PRs can be owed, so only they get the successor, parking and close below. **First, settle what has already ended.** An owed predecessor that is now MERGED, or CLOSED after a successor carrying its content merged, is discharged by status-guard rule 6's first exit; one that is CLOSED with no merged successor is reclassified by its second exit, moved from the owed list into `prior art: <owner/repo>#N (closed)` and treated as prior art from here on. Each rewrites only the owed token and keeps the rest of the line. **Then every remaining product, from either input, gets `/vet-plan`'s case 2c conjunct 2 in full before anything else**, with "that session" read as THAT PRODUCT'S author: the ownership read, the death test with its successor void (`claude-successor.sh <sid>` for a death read on this device; across machines, "Case 2 across machines"), and the PARKED `resource:` probe (one whose `delivered_to` names only your own session id counts as PARKED). An author that now reads LIVE or UNKNOWN is a live peer: STOP and name it. **Sort every product's own state first.** A successor that is itself a product and sorts as routed around is decided before any predecessor it supersedes. A predecessor whose successor is so sorted skips **successor exists, PR half owed** and is handled only by the chained supersession at Step 4.5b. Then **a product that already has a successor is never routed around again**: when its `coord_pr_status` `superseded_by`, or a `--state all` search for a `supersedes <owner/repo>#N` title, names an open successor — whoever authored it — never open a second successor for that `#N` (the one exception is the chained supersession below), and judge the successor first. Authored by a LIVE or UNKNOWN session: STOP and name it. Authored by your own session or by a dead adopter (a dead adopter's successor is also a product in its own right, conjunct 5): the predecessor is **cite only** ONLY when its PR half is verifiably complete — it is parked (a draft, or `coord_pr_status` `hold` non-null), at least one LIVE close chain for it exists (a gate with `phase_name` `case-2c-close-predecessor <owner/repo>#N` whose continuation-free `pr_merged` gate is non-terminal and watches an open or merged PR), and no open gate is anchored to it or names it other than its close gates (`coord_gate_list` `open_only`, every page, `supersession.key` matched). Otherwise sort it **successor exists, PR half owed**, and in the adoption half below (the successor already exists, so nothing waits for Step 4.5b) run Step 4.5b item 5's PR half for it against that successor, idempotently: re-run its conjunct 2, park it only if it is not already parked, re-search and re-point its gates, and register the close gate only if no LIVE chain with that `phase_name` exists (a chain whose `pr_merged` gate went terminal counts as absent). It then counts toward item 5's transition rule; a run that opens no PR of its own publishes that transition from the adoption half, by the same rule. **A chained supersession:** when that existing successor #M is itself routed around (a dead adopter's red successor, named on the line either in its head `route-around opened as <owner/repo>#M` or, when not yet named, inserted below as `; owed for <owner/repo>#M`), the successor this run opens, #P, supersedes BOTH. This is the one exception to "never open a second successor for the same `#N`" and to **cite only**: #N is not cite only, and #P's title supersedes #N as well as #M. Step 4.5b items 3, 6 and 7 then put `supersedes` for #M and #N in #P's title, re-point #N's close chain from #M onto #P, and register a fresh close gate for #N on #P only when that chain is no longer live; Step 4.5b item 5 then records #M in the line's `; superseded successors:` segment. Every other product is sorted by `/vet-plan`'s "Case 2c — the conjuncts and the work products" (its state may have changed since whoever listed it). Conjuncts 3-5 are read for each input (b) product's author, and for input (a) for the plan as a whole. A failure STOPs as that table routes it (a pending delegated gate is named; work on disk is named with `/adopt-wip`). Then the rule below that matches the stamp writes it, keeping the owed `History:` line verbatim, in either form (single-stamp invariant item 4b), or adding the whole-list form when this run is the first to adopt and the block carries no route-around line yet (an inherited line is one, so it is never added beside that). An owed product this run found that the line does not list yet — an input (b) product, or a dead adopter's red successor — is INSERTED into the line as `; owed for <owner/repo>#M`, at its place in the segment order (Step 4.5b item 5), so the record names every owed product the run knows of; and this run carries out **"Case 2c route-around duties"**: its adoption half after the stamp lands and the nets are settled, its PR half at Step 4.5b item 5. When neither input makes the run an adopter, no case-2c work is owed and the rules below apply as written.
- **Release a hold-time park this run does not route around.** Whatever the route-around check decided, a STOP included: an open PR carrying a Step 0.47 step 7 park comment for this plan that this run will not route around — its author now reads LIVE, it sorts open healthy and is left to land, or the plan is being abandoned — is un-parked by the means that parked it (`gh pr ready <n> -R <owner/repo>`, or `coord_set_pr_hold {repo, pr_number, held: false}` — over coord's own `POST /mcp` on `WITHHELD`, as Step 0.47 step 7), read back, and reported as `predecessor park: released <owner/repo>#N (<why>)` in the closeout report, so no park outlives the plan run that decides against its route-around. A LIVE author's PR is released earlier, at Step 0.45 check 3.
- If the existing block is `Status: VETTED <date>` (and Step 0.45 check 1 did not find it HELD, and its headline carries no `IN PROGRESS` after that first token — guard rule 1; a `VETTED …, IN PROGRESS.` headline takes the `IN PROGRESS` rule below, and so does a `DRAFT` / legacy `PARTIAL` / legacy `NOT STARTED` first token whose headline carries `IN PROGRESS`), replace it with the IN PROGRESS line above and reference the vet date in the body (`Started from VETTED 2026-05-02.`). `VETTED (self) <date>` is the same state. `/vet-plan` writes it when it could not spawn its fresh-context reviewer. Keep the qualifier in the body (`Started from VETTED (self) 2026-05-02.`): dropping it turns a self-vet back into a stamp that cannot be told apart from an independent one. A lifted live-peer hold (Step 0.45's ``**HELD <date> behind <owner/repo#n>, resume gate `<id>`**`` run, every cited gate cleared) goes with the replaced block; keep its trail in `History:` (`Held <date> behind <owner/repo#n>; gate <id> cleared.`). This arm sees the run only on a direct resume. A `/vet-imp` resume re-vets first, and `/vet-plan` carries the same trail when its rewrite drops the hold.
- **Carry the vet's independence record forward, verbatim: every line from `> Vetted-by:` through `> Independence:`, inclusive, as the last lines of the new block.** `/vet-plan` §5 writes it under the VETTED headline. `Vetted-by:` is a paragraph wrapped over several lines carrying `Plan:`, `Read:`, `Checks:` and `Served policy`, so copy the whole range, not the one line that starts `Vetted-by:`. It is what a later attestation re-send rebuilds its `independence` declaration from (`/vet-plan` §5.4, the REFUSED arm), and a replace that drops it destroys the only durable copy outside git history. Step 6 carries it again into the SHIPPED block (single-stamp invariant item 4). It carries no `Depends-On:`, `**Area:` or `**Initiative-Item:` (`/vet-plan` §5 forbids all three), so the plan adapter parses nothing new out of it.
- If the existing block is `Status: DRAFT` or absent, add the IN PROGRESS block but warn the user in your first text turn that the plan was not vetted — give them a chance to abort and run `/vet-plan` first. One exception, to the warning only: a `Status: DRAFT <date> — partial: …` / `— not started …` stamp whose status block records a prior vet — a `History:` or `Previously:` line naming a `VETTED` stamp, or a `> Vetted-by:` line — gets no "not vetted" warning; say instead "previously vetted (<the cited line, verbatim, including any `(self)` qualifier, and its date>); re-vet optional". It never changes the stamp: `Started from` carries the `DRAFT` lead word as written (`Started from DRAFT 2026-05-02 — partial …`), and neither the stamp nor your message may say or imply the plan is VETTED — served `plan-discipline` forbids upgrading `DRAFT` to `VETTED` because its history mentions a vet. (The `<LW>` rule, `/verify-plan-status` §5, is how a vetted plan whose stamp led with a legacy `PARTIAL` came to read `DRAFT`.) A `— brainstorm` stamp keeps the warning.
- A partial / not-started verdict `/verify-plan-status` writes is appended to a lifecycle word, and the lifecycle word picks the arm: `Status: VETTED <date> — partial: …` / `— not started …` takes the VETTED arm above (including carrying its `> Vetted-by:` … `> Independence:` lines), and `Status: DRAFT <date> — partial: …` / `— not started …` / `— brainstorm …` takes the DRAFT arm above (its previously-vetted exception included). In both cases also capture the verdict in the body's `History:` line (`Verified partial 2026-05-02: Phase 3 open.`).
- If the existing block is a legacy `Status: PARTIAL` or `Status: NOT STARTED` (no writer emits these lead words now; older plans and other tenants' plan directories may still carry them), replace it with the IN PROGRESS block and capture the prior state in the body's `History:` line, including a lifted live-peer hold's trail as in the VETTED arm. Don't run `/vet-plan` first unless the user asks — `/verify-plan-status` doesn't supplant a vet pass, but a recent not-started verdict is also not a reason to re-vet.
- If the existing block is already `IN PROGRESS`, do NOT simply refresh the date and append your session marker. Apply the disposition in `/vet-plan`'s "`IN PROGRESS` is CONDITIONALLY overwritable" section (keep the two in sync) — including its **unidentified default**: a stamp carrying no session marker, or one you cannot positively attribute to your own current session, is a STOP, not an overwrite. A run that positively identifies the marker as its OWN current session id (a resume, or a Step 0.5 re-run) refreshes rather than takes over. Consult `coord_work_unit_list_citations(<plan-stem>).delivery` FIRST, applying that section's **full arm table in its stated order (4, 3, 2, 1, 5, then 6)**. The capture step here is Step 0.45 check 1, and unlike `/vet-plan` the stamp is still intact at this point — so read it and run the arms inline. In particular: arm 1 — `shipped: true` ∧ `evidence_complete: true` ∧ the three phase-corroboration conjuncts `/vet-plan` §0.25 arm 1 states (`phases_remaining` the LITERAL `[]`, never `null`; that `[]` corroborated by a non-empty `phases_declared_indices` and, beside it, either `phases_complete_scope` the literal `true` (never an absent field) or every declared index covered by `phases_delivered` or by a `phases_attested` entry for which `phase_attestations` carries an entry with that `phase_index` whose `resolution` is `"resolved"`, with at least one declared index in `phases_delivered` (`/vet-plan` §0.25 arm 1); no `NO PHASE ATTRIBUTION` gap) — means the work has landed, so **STOP and route to closeout** rather than re-running phase agents against `main`. **Do not stop on `shipped` ∧ `evidence_complete` alone**: that pair is reachable on a unit with phases outstanding (plan `2026-09-18-coord-fabricates-a-phase-declaration-and-silences-its-own-gap`), and a response short of the phase conjuncts falls to arm 6 — fall through to the stamp arms; **the two UNKNOWN arms that a degraded read makes look clean are 2 and 3, and neither is an error shape** — `evidence_complete: false` is **arm 2 regardless of `shipped`** (the two derive independently — `shipped` from the landed citations and the phase-coverage gate, `evidence_complete = evidence_gaps.is_empty()` computed before the phase gaps are appended — so `shipped: true` ∧ `evidence_complete: false` is reachable, and keying arm 2 on `shipped: false` lets it fall through to the permissive arm; a `DELIVERY CANDIDATE UNCONFIRMED` or `BODY CLAIMS DELIVERY UNCITED` gap names its own repair — apply `/vet-plan` §0.25 arm 2's action for it, then re-read `delivery` and apply the arm table again from the top), and a top-level `merged_degraded_reason` sitting BESIDE `delivery` is **arm 3**, evaluated ahead of every arm but 4 and **UNKNOWN whatever `delivery` says** — while it is set, every citation's `merged: false` is UNKNOWN rather than an observation. Both answer `200` with a parseable `delivery` and no `citations_error`, so neither is caught by arm 6; and **arm 6 is the DEFAULT** — any error other than `no work-unit with that slug` read under a `recon-tenant.sh` `MATCH`, or under a `MULTI` whose per-tenant answers folded `CLEAR` — every listed tenant answered a not-found body or a clean arm-5 body (Step 0.45 check 1, `/vet-plan` §0.25's per-tenant fold — otherwise that not-found is arm 6 too), any unparseable or non-2xx body, a `citations_error` / `delivery_error` key, an absent `delivery`, or the tool masked / absent / on a dead transport is **UNKNOWN, never "not delivered"**. On UNKNOWN do not treat the delivery read as evidence in either direction: run **`/coord-revive`** if the transport is dead, re-issue over the live door, and otherwise fall through to the stamp arms saying the read was inconclusive. Otherwise, an `IN PROGRESS` stamp carrying a session marker ≠ yours is a **live peer** unless you can positively verify the stamping session is dead (transcript tail shows death, and, for a death read on this device, no live successor carries its id — `/vet-plan`'s successor void rule: `claude-successor.sh <sid>` answers 1, and a 0 or 2 is a STOP) AND it falls in one of `/vet-plan`'s two death rows: **case 2, dead with zero work products** (worktrees clean and 0 ahead of `origin/main` — one that is not is a STOP naming it and `/adopt-wip`; no PRs and no branches for the plan), or **case 2c, dead and left pushed work products** (PRs or pushed branches exist, and all four of `/vet-plan`'s case 2c conjuncts hold: every OPEN PR's and bare pushed branch's owner is that session or another session whose death reads by the same test — a phase subagent is no exemption (a closed PR is prior art, whoever wrote it), and a `coord_send_message` to `resource:<a file the branch touches>` answers PARKED (a probe whose `delivered_to` names only your own session id counts as PARKED: the live holder it reached is you); no open gate with an armed continuation holds the plan, other than conjunct 3's three exceptions (the net that dispatched this run, any gate this same session registered, and any gate whose id is on the History line's `gates:` list); no `WIP` / `UNPUSHED` checkout or `refs/wip/*` leaf of that session — any hit is a STOP that names the item and `/adopt-wip`, and `scan-worktree-wip.sh` exit 3 is UNKNOWN, so a STOP; no successor owned by a LIVE or UNKNOWN session (a dead owner's successor becomes the product; your own is your own work), read from each predecessor's `coord_pr_status` `superseded_by` and a `--state all` search for a `supersedes <owner/repo>#N` title; a successor authored by your own current session id is your own work and never STOPs this conjunct). When that session's transcript is not on this box the death probe is UNKNOWN, and one of `/vet-plan`'s three positive signals ("Case 2 across machines") must stand in for the transcript-tail check — IN ADDITION to the case's other checks (for case 2: worktrees clean and 0 ahead, no PRs, no branches; for case 2c: its four conjuncts), never instead of them; without one the row is a STOP. The signals: an `ack_response` of "abandoned" read with `coord_message_status {message_id}` over the same door and tenant the message was sent over, `coord_send_message` to it answering `queued: false` + `refused_not_promptable` under the plan's tenant (ONLY when the next signal corroborates it: `waiting_human` is alive, and the refusal does not say which state it saw — its `reason` is one fixed string naming all three, so the words in it are never evidence), or coord's session row reading `finished` / `closed` (every row matching its `claudeCodeSessionId`, in every tenant; one open row means LIVE). Silence on the bus is never adoptable, and an empty `coord_orient` `session_activity` is UNKNOWN. **Case 2b, gate-delegated adoption**, is the other earned branch, and it waives the no-PRs/no-branches checks: `printenv QONTINUI_GATE_ID` (by name) names gate G, the block's LAST `Held behind gate` line is literally `Held behind gate <full gate_id> (<predicate>; anchor <work_unit_id>)` with G's full id (Step 6.5 writes it only at the owner's closeout), and a fresh `coord_gate_inspect {gate_id: G}` reads `verdict: cleared`, `continuation.consumed_by` equal to `$QONTINUI_GATE_DEVICE_ID` and to this device, and an `anchor.work_unit_id` equal to this plan's unit or the line's `anchor <work_unit_id>` (the last token before the closing `)`, parsed from the right) — any conjunct UNKNOWN is not 2b; the env var alone is a claim any shell can set. 2b → adopt, REPLACING that `Held behind gate` line (never keeping it) with `History: adopted from <prior session id> via consumed hold <G full id>`, a spelling that never satisfies 2b again. Verified-dead under case 2 → adopt and append your marker, keeping the trail. Verified-dead under **case 2c** → adopt, append `History: adopted from <prior sid> (case 2c, <death evidence>); work products: <owner/repo>#N[, …]; route-around owed[; prior art: <owner/repo>#N (closed) | <repo>:<branch>@<sha>[, …]]` (the adopting session is the stamp's own marker; with no open PR, only the `prior art:` part and no `route-around owed`) keeping the trail. When the block already carries a route-around `History:` line (whole-list, partial, finished or inherited), write no second line: insert the newly found open PRs into THAT line as `; owed for <owner/repo>#N[, …]` at their slot in the one segment order (Step 4.5b item 5; a PR the line already names in any segment is not added again), and record `adopted from <prior sid> (case 2c, <death evidence>)` in the takeover trail line (single-stamp item 4) only. Either way it keeps the trail, and the route-around check at the top of this list carries the products into **"Case 2c route-around duties"**. Neither verified → **STOP**; refreshing the date over a live peer is how PR #479 was built against work PR #468 had already merged.
- If the existing block is `SHIPPED` / `SUPERSEDED` / `OBSOLETE`, STOP — implementing a shipped plan is almost certainly a mistake. Confirm with the user before proceeding.

**Land the IN PROGRESS stamp with the helper — never by pushing "the branch".**
When the plans directory is inside a git repo, publish the stamped file with

```bash
bash <workspace-root>/qontinui-claude-config/scripts/land-plan-stamp.sh --based-on "<blob of the pre-stamp re-read>" \
  "<plans-repo-root>" "<repo-relative plan path>" "<local plan file>" "docs: stamp <plan-stem> IN PROGRESS"
```

**`--based-on` is required** (`_status-writers.md` → "Publishing a stamp — the compare-and-swap"): `<blob of the pre-stamp re-read>` is `git -C <plans checkout> rev-parse
refs/remotes/origin/main:plans/<stem>.md` (the full ref, which a local branch named
`origin/main` cannot shadow) from the same fetch as the pinned re-read above —
the version this step's guard judged. Edit THAT version: `cat-file -p` it into a
private scratch file (`mktemp -d`), edit that copy and pass it as
`<local plan file>` — never write it over a shared checkout's copy, which may
hold a peer's uncommitted edit [policy: `git-operations`
`shared-checkout-route-around`]. Keep the blob this publish prints on its
`LANDED` line (on `PROPOSED`, `git hash-object --no-filters` of the scratch file you
proposed): Step 6.5's Held re-land and Step 6's SHIPPED stamp pass it.
Exit 7 (STALE BASE) means a peer pushed
since the re-read: re-read, re-run the guard (a new foreign `IN PROGRESS` is a
STOP), then stamp again with the new blob.
It lands the one blob directly on the plans repo's default branch when that
branch's ruleset requires no PR, and otherwise cuts a FRESH branch and opens a
NEW PR; it never pushes to an existing branch, so the stamp cannot ride a branch
whose first PR coord already landed (plan
`2026-09-10-stamp-pushes-reuse-a-landed-branch-and-strand-the-first-pr-unobserved`).
Its single stdout line — `LANDED <commit|unchanged> <blob>` or
`PROPOSED <pr-url|branch> <branch>` — is the evidence the stamp is published.
A `PROPOSED` stamp that declares supersession (its title ends `(supersedes #…)`, including a suffix you appended from `SUPERSEDES_SUFFIX`, or its body carries the `Supersedes (earlier stamps of this plan by this session)` line) obliges you to park each named predecessor and register its close, per `git-operations` `park-the-predecessor-while-its-successor-is-in-flight`.
**A non-zero exit means the stamp is NOT published**: say so, with the failure
the helper names, rather than reporting the plan IN PROGRESS on `origin`.

> **Why the delivery read and not just the token list.** The stamp is an
> authoring-surface artifact that lags by construction: a session that correctly
> stops with a gate watching (coord is the sole merge authority, so it cannot land
> its own last PR) leaves the plan at `IN PROGRESS` *by design*, and that stamp
> stays stale until someone flips it. Meanwhile coord derives
> `work_unit.status = shipped` from merged PR citations and refuses a hand-written
> `shipped` (`422 status_is_derived`), so the derived delivery is the one signal
> that cannot lag. Measured 2026-08-26 on
> `2026-08-20-merge-status-review-required-conflates-two-causes`: five independent
> signals said *shipped* while the plan file said `IN PROGRESS 2026-08-25`.
> Read `verification-and-evidence` `unknown-must-not-render-as-a-default` before
> collapsing any UNKNOWN arm into "not shipped".

**Transition the work-unit registry directly when you stamp IN PROGRESS.** The
IN PROGRESS stamp drives `unit_status` gates, which watch the work unit's `status`
in coord's directly-writable work-unit registry. Set the status
with an explicit transition. **Two agent-side transports, one capability:**
`coord_work_unit_transition` `{slug, to_status}` is the native MCP tool and is the
shorter path when it is visible; `POST
$COORD_HTTP_URL/coord/work-units/<plan-stem>/transition`
`{to_status:"in_progress", by_actor}` is its REST twin (or an upsert carrying a new
`status`). A masked MCP tool is masking, not a closed path. **`shipped` is the
exception — do NOT transition to it by hand (see Step 6):** it is a DERIVED status
coord computes from the work unit's landing predicate, so a direct
`to_status:"shipped"` POST is rejected with `status_is_derived`. The plan `.md`
stamp (in place — Step 6) + any commit/push STAY (the operator-private artifact workflow), but
the coord `in_progress` transition is this explicit call, not a side effect of the
file push. (A repo that is NOT coord sole-authority lands its PRs via normal GitHub flow.)

> ⚠️ **That transition is NOT durable — it can be reverted, and was.** This step
> used to claim "there is no longer a plan-ingest worker mirroring the plan
> directory into the registry, so a direct transition is durable, not reverted by
> an ingest tick." **That is false.** The runner's plan/work-unit adapter
> (`qontinui-runner/src-tauri/src/plan_workunit_adapter/`, `push.rs` →
> `coord.work_units`) reconciles the plans directory into the registry on every
> cycle — measured at ~68 s — whenever a plans dir and a coord base both resolve.
> It writes as actor **`harness-markdown-adapter`** and overwrites the status with
> whatever it reads from the plan `.md` **copy it walks**.
>
> Measured 2026-08-26 on `2026-08-25-coord-console-intent-and-devops-sections` —
> one revert, not a flap:
>
> ```
> (none)      -> draft        by: harness-markdown-adapter   # initial create
> draft       -> in_progress  by: session 0000f4d9 (implement-plan)
> in_progress -> draft        by: harness-markdown-adapter   # the revert
> ```
>
> The adapter was not mis-parsing. It was reading a **different copy** — two stale
> `**Status: DRAFT` copies of the same plan sitting at an older commit in sibling
> worktrees the scanner walks. This is the divergent plan corpus *writing*, not
> merely confusing (CLAUDE.md → "Plan corpus authority").
>
> **What this costs you, precisely.** A `unit_status` gate anchored on
> `in_progress` — the very gate this paragraph exists to drive — **will not clear**
> over a reverted registry. Gates whose predicate does not read unit status
> (`pr_merged`, `commit_live`) are unaffected, and so is `shipped`, which coord
> derives from PR citations independently of the from-status. So a revert delays
> *status-anchored* dispatch and nothing else.
>
> **What to do about it — and what not to.** Read the status back after a full
> adapter cycle rather than assuming the POST held. If it reverted, the cause in
> the one measured case was a stale copy on disk; you can look for one with
> `grep -rl "^# <plan title>" <runner-workspace-root>/*/plans <runner-workspace-root>/**/plans`
> and compare stamps (here and below, `<runner-workspace-root>` is the runner's resolved workspace root: `data.resolved.workspace_root` from `GET http://127.0.0.1:9876/settings/paths`; when that is null or the runner does not answer, the parent directory of the repo's primary checkout (`dirname "$(dirname "$(git -C <repo> rev-parse --path-format=absolute --git-common-dir)")"`)). But **n=1 — do not assume that is always the cause**, and
> note that the copies were in **other sessions' worktrees**, which you must not
> edit (the worktree-claim guard exists for exactly that). If you cannot reach the
> stale copy, that is the expected outcome: **report the residual and carry on.**
> **Do NOT loop re-transitioning — the next scan wins again.**

**Then declare the plan's phases on the unit, best-effort:**
`bash <workspace-root>/qontinui-claude-config/scripts/declare-plan-phases.sh <plan-stem> <plan file>`.
A unit a session minted carries no `phases` (on a multi-bound device no scanner
writes them), and `coord_work_unit_attest_phase` refuses every phase of such a
unit ("no established phase declaration"). The script skips a plan-backed unit,
patches only on a difference, refuses any declaration that drops a phase coord
has established (a narrowing is patched by hand), and bounds its own run time;
its header is the contract. Quote its one verdict line in the report and
continue whatever it says: it never blocks the implementation. Until the runner
ships `qontinui-pr plan-phase-declaration` (that plan's Phase 1), the verdict is
`UNKNOWN` on every box: expected, not a fault. `/vet-plan` §5.4
step 1 runs the same script.

#### Retire the vet→implement safety net — withdraw it (do this AT the stamp)

The IN PROGRESS stamp is the moment this session provably took the work over, so
it is the moment to retire the net that was armed in case it didn't.

Since 2026-07-28 `/vet-plan` §5.4 arms a dispatching `continuation_spawn` under
`/vet-imp` — because the `/vet-imp` chain was observed to stall after vetting,
leaving plans stranded. That continuation exists solely to rescue a chain that
dropped. This session did not drop: it is stamping IN PROGRESS. So retire it, or
the runner will spawn a redundant terminal running `/implement-plan` on the plan
you are already implementing (the pending row survives up to **7 days** — the
window was widened from 24h on 2026-07-23 — and the runner's in-process dedupe
set is forgotten across restarts).

> ⚠️ **The 7 days is the UNDELIVERED-spawn lifetime, not your cancel window, and
> the real window is `deferred_count`-dependent — SECONDS to hours.** Both
> regimes are measured. **Deferred** (gate `d5970373`, 2026-08-22,
> `deferred_reason: "spawn_authorization_deny"`, `deferred_count: 1`): cleared
> 05:12:59Z, dispatched +442 ms, consumed **09:35 later** — a cancel lands
> comfortably. **Un-deferred** (gate `f5940b3f`, 2026-08-30,
> `continuation_deferred_count: 0`): created 21:35:10.527Z → cleared
> 21:35:34.320Z → dispatched 21:35:38.580Z → consumed 21:35:41.499Z,
> `consumed_outcome: "spawned"` — **register → spawned in 30.97 s, and the
> clear→consumption cancel window was 7.18 s.** An agent turn cannot reliably
> fire a write inside ~7 s, so **on an un-deferred gate the cancel will usually
> lose and a redundant terminal WILL spawn.**
>
> Read `continuation_deferred_count` on the gate row to know which regime you are
> in — it is the only tell, and the row read below already returns it. Do not
> promise yourself a comfortable window: act at the stamp, **withdraw regardless**
> of how the optional cancel below answers, and if the continuation was already
> consumed report that honestly instead of claiming a clean takeover. This is also
> why acting **pre-dispatch** is what matters: on an un-deferred gate it is very
> nearly the only reliable window.

**"Born cleared" = the predicate was satisfied at the DOOR — never a row
state.** The row is born `open`, the first sweep tick clears it, and a sibling
gate registered afterwards still pins it back `Open`. It is never terminal.
Canonical: `_gate-registration` → "Registration warnings" → *What "born
cleared" means*.

**The continuation is on the NET gate, not on `unit_ready` (changed 2026-08-30).**
Under `/vet-imp`, §5.4 registers **only** the
`{"kind":"time_elapsed","duration_secs":1800}` **net** gate, under the distinct
`phase_name` `"vet→implement safety net"` — it is the one carrying the
`continuation_spawn`, and since 2026-09-04 it is the **only** gate §5.4 writes on
this arm. (A standalone `/vet-plan` also registers the continuation-less
`unit_ready` **record** gate; under `/vet-imp` that gate is deliberately skipped,
because this step's own transition would strand it — see §5.4's caller table.)
Before the split, the record gate was born cleared (its
`ready_status` equalled the status §5.4 had just transitioned), so the 10 s
`run_gate_sweep` dispatched its continuation within one tick and this step
arrived tens of minutes later to a `409 already_consumed` on **every** completed
run. With the 30-minute net, the expected state here is **pre-dispatch** again.

> ⚠️ **This step's ORDERING is what made the record gate unclearable, and it is
> why that gate is no longer registered on this arm.** The work-unit transition
> above moves the unit to `in_progress` **before** the withdraw below removes the net
> from `open_siblings` — so a record gate still pinned by that sibling can never
> clear afterwards (`status != ready_status`), fails **OPEN** with no
> `gate_unclearable_terminal` alert, and is reaped by nothing until the 7-day
> stale smell. Measured 2026-09-04: **6 of 25 `unit_ready` gates (24%) ended
> unclearable this way.** Do not "fix" it by moving the withdraw above the
> transition — that only narrows the race to one sweep tick. The fix is that
> §5.4 does not register the gate under this caller.
>
> ⚠️ **Withdrawing a stranded record gate no longer FORECLOSES readiness — but
> it does not PRODUCE it either (verified 2026-09-18 against the serving
> build).** This block used to forbid withdrawal, and was right to: until
> qontinui-coord **`47014372`** (*"fix: stop a retired gate permanently barring
> its work unit from `ready`"*, an ancestor of the serving build `b826916e`) a
> `withdrawn` row stayed in `total` forever, so the unit could never reach
> `total == cleared` again even with a fresh cleared gate. That is gone.
>
> ⛔ **But `all_unit_gates_cleared` is `total > 0 && total == cleared`, and the
> first conjunct matters.** The query now excludes archived, muted AND withdrawn
> rows (`work_unit_derive_worker.rs:1077` — the old `:337-353` citation had
> drifted), so withdrawal REMOVES the row: withdraw the last counted gate and
> `total = 0`, which is **vacuously false**. Coord's own regression test only
> demonstrates the fix on a unit that keeps another cleared gate. So withdrawal
> is **cleanup, not repair** — it un-pins the unit; reaching `ready` still needs
> a counted gate driven to `cleared`. A unit that retains one promotes itself on
> the next derive tick with zero writes.
>
> Mute and withdrawal are now indistinguishable to this predicate, so neither
> helps a unit reach `ready` — the record gate must stay counted AND clear.
> `failed` / `misconfigured` deliberately still block.
>
> ⚠️ Verified for the **ready-derivation path only**; other predicates are
> UNVERIFIED. Record the `gate_id` either way. Canonical: `_gate-registration`.

**Retiring the net is ONE call: `coord_withdraw_gate` `{gate_id, reason}`**, or
its HTTP twin — the bare, device-authed
`POST $COORD_HTTP_URL/coord/gates/<gate_id>/withdraw` `{reason}` (there is **no**
`/agent/` infix for withdraw; it is bare-path like `attest`). Reason:
`safety net retired: implementation taken over by session <id>`. Verified against
qontinui-coord `origin/main` `089403222`: `withdraw_gate_core` (`gates.rs:9131`)
sets the terminal, non-clear verdict `withdrawn`, **cancels a
dispatched-but-unconsumed continuation itself** (a consumed one is left alone),
resolves the gate's alerts, and pages no one. A withdrawn gate never clears, so a
pre-dispatch continuation never dispatches. Measured live 2026-09-27: gate
`dd46ac4e` withdrawn from a device session came back `verdict: withdrawn` with
`continuation.cancelled_at` set, in one call.

**Why withdraw and not mute (changed 2026-09-27).** This step used to be *cancel,
then mute*. For every consumer that reads the net the two are identical —
`open_sibling_gates` (`gates.rs:17290-17306`) counts only
`verdict = 'open' AND NOT muted`, and `all_unit_gates_cleared`
(`work_unit_derive_worker.rs:1077-1095`) excludes muted AND withdrawn rows — so
either one un-pins a `unit_ready` record gate. The difference is the open set. A
MUTED gate is still `verdict = 'open'`, and `run_gate_sweep` (`gates.rs:20072`)
skips muted gates, so its `time_elapsed` predicate is never re-evaluated and the
row sits open **forever** (family A of plan
`2026-09-27-gate-backlog-is-unretired-gates-not-slow-spawns`). A
withdrawn gate leaves the open set in the same call. **Mute is for noise, not
retirement — a muted gate never clears.** A bare cancel is not a retirement
either: `cancel_continuation` writes only the `continuation_*` columns and leaves
the verdict `open`.

Withdraw the **net** only. **Never withdraw the `unit_ready` record gate you
still need cleared**: withdrawal removes a row from `all_unit_gates_cleared`'s
population, and withdrawing the last counted gate leaves `total = 0` — vacuously
NOT ready (the ⛔ block above). (Under `/vet-imp` there is no record gate on the
unit at all; the withdraw is purely about not leaving a dead net row open.)

**Optional race optimisation — the pre-dispatch cancel.** On an un-deferred gate
the window is seconds (above), so you MAY fire `coord_cancel_continuation`
`{gate_id, reason}`, or its `/agent/` infix REST twin
`POST $COORD_HTTP_URL/coord/gates/<gate_id>/agent/continuation-cancel` `{reason}`,
immediately before the withdraw. It is still legal pre-dispatch —
`cancel_continuation` deliberately omits the `continuation_dispatched_at IS NOT
NULL` guard (*"the pre-dispatch stamp is the whole point"*) — and idempotent, and
it is the one call that still reaches a continuation whose gate the sweep cleared
a moment ago (the withdraw accepts only `verdict = 'open'`). It is an
optimisation, not a step: the withdraw alone is a complete retirement, and
**whatever the cancel answers — `409 already_consumed` included — the withdraw
still follows.**

**Fallback — the withdraw answers `NotRegistrant`.** Withdraw authorizes by
registrant identity (`gates.rs::caller_is_registrant`); it is refused on a
different device, on the same device when both sides carry differing proven
sessions (qontinui-coord#4927; agent ids are no longer read), or on a NULL
registrant. You see the MCP error *"only the gate's registrant may
withdraw it; …"* or HTTP **403** — never the word `NotRegistrant` (full list:
`_gate-registration` → "Continuation cancel + refresh", point 2). Then, and only then, fall back to one call on the same
gate: the cancel above, and **never the mute** (served `coordination`
`gate-lifecycle-end`: a muted gate is skipped by the sweep and stays open for
ever, while a gate whose continuation is cancelled still clears on its own
predicate, inert, and dispatches nothing). **Write one line naming the gate id in
this session's closeout** (e.g. *"net `<gate_id>` cancelled, not withdrawn —
NotRegistrant; it clears inert"*). `plan-reserve-release.sh` takes the same
cancel-only fallback (plan
`2026-11-20-plan-reserve-release-routes-the-net-to-the-owning-tenant-and-withholds-an-unretired-release`
D4).

**Branch on the GATE ROW, not on an HTTP status.** Resolve the work unit for
this plan-stem, then `GET $COORD_HTTP_URL/coord/agent-gates?work_unit_id=<id>` and look
at each row's `verdict` / `continuation_spawn` / `continuation_dispatched_at` /
`continuation_consumed_at` / `continuation_cancelled_at` fields. The row to act on
is the **net** — the armed `time_elapsed` row under `phase_name`
`vet→implement safety net` (or a non-canonical name). Never act on any other
armed row: A gate that holds a vetted plan behind a live
trigger (`/vet-plan` §5.4 step 6's hold-gate skip) carries an armed
continuation BY DESIGN — it is that plan's real net, keyed on the real trigger.
Retire only the `vet→implement safety net` row (an armed `time_elapsed` gate,
under that `phase_name` or a non-canonical one) and any gate you are yourself
re-registering; cancelling, muting or withdrawing a hold gate strands the plan with no
trigger at all.
A run that reached this step is not implementing a held plan (Step 0.45 check
1 stopped it), so there is normally no live-peer hold gate on the unit. When Step 0.45 (d)
or Step 0.47's step 6 invokes this procedure instead, the hold's own gates ARE on
the unit: (b)'s resume gate, or Step 0.47's per-repo `repo_intake` gates or its
one `time_elapsed` fallback. Exclude each by `gate_id`, never by predicate kind.
Whoever invokes this procedure,
never retire a gate whose `phase_name` begins `repo_intake hold`: an intake
hold stamps and blocks nothing, so its gates stay on the unit even when a
later run proceeds. This procedure leaves them to the section after the
implement→ship net below,
"Retire the repo-intake holds this run supersedes",
which retires them by the work they carry once Step 0.5 has taken the plan
over; Step 0.45 (d) and Step 0.47's step 6 call this procedure for a held
plan, where that section does not run.
(`/coord/agent-gates`
is the **device-authed** read door — the operator `GET /coord/gates` is
`TenantId`-only and 403s this session's device JWT. **Every write here is
device-authed too**: the withdraw (`coord_withdraw_gate`, or the bare
`POST /coord/gates/<id>/withdraw`), and — for the optional cancel, which is
also the `NotRegistrant` fallback — `coord_cancel_continuation` natively, or its
`/agent/` infix REST twin `POST /coord/gates/<id>/agent/continuation-cancel`.
So this session does the whole loop
itself. A parenthetical here once said "the cancel below stays operator-only";
that was false, and it is what let gate `7902e457` spawn a redundant terminal on
2026-08-20.)

| Row state | What it means | What to do |
|---|---|---|
| `verdict: open` ∧ `continuation_spawn != null` ∧ `dispatched_at == null` ∧ **the net row, not a hold gate** | **PRE-DISPATCH — the net is ARMED. This is the EXPECTED state at this stamp**, and what the 30-minute `time_elapsed` net exists to produce. | **Withdraw.** `coord_withdraw_gate` `{gate_id, reason}`, or `POST $COORD_HTTP_URL/coord/gates/<gate_id>/withdraw` `{reason}`. A withdrawn gate never clears, so it never dispatches. (The optional pre-dispatch cancel may go first.) |
| `verdict: open` ∧ `dispatched_at != null` ∧ `consumed_at == null` ∧ `cancelled_at == null` | Dispatched, not yet consumed — a net older than its 30-minute window, or a gate registered by a coord that predates the split. **Read `continuation_deferred_count` on this row**: `> 0` means a deferral bought you hours; `0` means this window is measured in *seconds* and you are unlikely to still be in it. | **Withdraw — the same call.** `withdraw_gate_core` cancels a dispatched-but-unconsumed continuation itself; read the row back for `continuation_cancelled_at`. If the MCP tool is not visible that is masking, not absence, so fall through to the HTTP twin rather than concluding the path is closed. |
| `dispatched_at != null` ∧ `consumed_at != null` | The rescue spawn already fired. The honest fallback arm — reachable on gates registered by an older coord, where the continuation rode the born-cleared `unit_ready` gate. | **Do not** claim a clean takeover (see the responses below). If the verdict is still `open`, **still withdraw** — it leaves the consumed continuation alone and takes the row out of the open set. |
| no row carries a `continuation_spawn` | Genuinely nothing pending — e.g. a standalone `/implement-plan` whose gates were registered continuation-less. | Say so and proceed. **Do not withdraw or mute anything.** |

**Why the row and not the status code.** The row tells you which gate carries the
continuation and which window it is in; the status code alone conflates a gate
that was never armed with one you failed to reach. Read the row first, act
second. (This paragraph once said `continuation-cancel` governs the
"post-dispatch window only" and that a pre-dispatch POST 404s. **That was wrong**
— coord's `cancel_continuation` is deliberately unguarded on
`continuation_dispatched_at`. Canonical: `_gate-registration` → "Continuation
cancel + refresh".)

Responses:

- **Withdraw succeeded** — read the row back: `verdict: withdrawn`, and
  `continuation_cancelled_at` set unless the continuation was already consumed.
  Narrate the `gate_id`.
- **Withdraw refused as not-the-registrant** (MCP *"only the gate's registrant
  may withdraw it"* / HTTP 403 — another device or agent registered the net). Take
  the fallback above: cancel only, never mute, plus the closeout line.
- **Withdraw refused because the verdict is not `open`** — the net already
  reached a terminal verdict (it fired and cleared, or an earlier run withdrew
  it). It is out of the open set; nothing to withdraw. If it cleared with a
  dispatched-but-unconsumed continuation, fire the cancel — the one case only
  the cancel reaches — and report whether a spawn was consumed.
- **Optional cancel → `200 {cancelled:true}`** (or `{cancelled:true,
  already:true}`, idempotent) — fine; withdraw next.
- **Optional cancel → `409 already_consumed`** — the rescue spawn already fired.
  Say so honestly: a second session may now be working this plan, so reconcile
  before launching phase agents rather than claiming a clean takeover. **The
  withdraw still follows.**
- **401 `operator context missing; SSO required`** on the cancel —
  **you used the OPERATOR route.** A wrong door, not a permissions wall: call the
  `/agent/` infix twin named above (`cancelled_by` derives from the JWT and is
  not a body field). The withdraw has no operator route at all. Reporting "the
  net is still armed, a redundant terminal may still spawn" on the strength of
  this 401 is exactly the mistake that let gate `7902e457` spawn a redundant
  session against a SHIPPED plan on 2026-08-20.

**Best-effort throughout — this MUST NOT block the stamp or Step 1.** If none of
it lands, proceed and report the residual honestly, naming the `gate_id`: an
unretired net risks a redundant terminal when its 30 minutes elapse, and — on a
standalone-vetted unit — pins the `unit_ready` record gate `Open` as a sibling.

**Second line of defence, when the retirement does not land in time.** On a
**deferred** gate the withdraw normally lands before any spawn and this is a true
backstop; on an **un-deferred** gate that already dispatched, the seconds-scale
window means a consumed spawn is the expected outcome, so do not treat it as
rare. A continuation that spawns anyway
runs `/implement-plan` on a plan this session has already stamped IN PROGRESS, so
that run hits Step 0.45's concurrent-work reconnaissance and Step 0.6's
phase-claim conflict and should stand down. That is a real mitigation — but it is
a *behavioural* gate, not a mechanical one, so never treat it as a reason to skip
the withdraw, and never report "a redundant terminal may still spawn" without
having tried both withdraw doors.

**Run it once per run.** Doing it here means Step 0.6's copy is normally a no-op
second sweep; that is deliberate belt-and-braces, since Step 0.6 is skipped
entirely in non-coord environments and on the claim-conflict path. If you already
withdrew the net here, Step 0.6's sweep will find nothing open and pending — do
not report it as a second retirement.

(canonical spec: `_gate-registration` → "Continuation cancel + refresh" — keep in sync)

#### Arm the implement→ship net — right after the vet net is withdrawn

*(Plan `2026-10-02-no-net-covers-in-progress-to-shipped-when-the-implementer-dies`.)*
Withdrawing the vet net leaves IN PROGRESS → SHIPPED with **no net at all**. That
window is the longest one, and it is where sessions die of rate limits, crashes
and reboots. On 2026-09-10 a session stamped IN PROGRESS, retired its net at +99 s,
then died on a weekly limit with Phase 1 uncommitted. The plan sat for three days
and surfaced only by accident (gate `556a577e`; coord finding `8a65faee`; dossier
`vet-imp-safety-net-absent-where-the-chain-dies`). So arm a second net here, keyed
on the run's own liveness.

**The predicate is the plan reserve itself.** The heartbeat loop Step 0.48
started ties itself to the owning session. The owner is gone when the nearest `claude`
ancestor pid dies (or its start time changes), or when the session's transcript tree
goes idle: 4 h with no pid arm, 24 h beside a live pid. A session coord has closed or
finished is gone sooner even beside a live pid: 4 h of transcript idleness (4 h from
the first closed beat with no transcript arm), or 24 h of `closed=true` beats — the
COORD-CLOSED OWNER paragraph of the heartbeat loop's `--help`. When the owner is gone, the
loop **releases** every row it renews and `status` reads `OWNER_GONE` (exit 11).
coord's `claim_terminal` evaluator clears on that release, and also on the key's later
expiry. Measured 2026-10-02 on a throwaway unit (gate
`36953d57-378b-4a3a-a4e4-4ef0ab0ebdbd`; plan above, Phase 4): owner death → release
in 26 s, and release → gate `cleared` in 2 m 13 s (the sweep's cadence that day). Nothing new is needed from
coord. Register on THIS plan's work unit:

```
phase_name: implement→ship safety net
predicate:  {"kind": "claim_terminal", "claim_kind": "semantic_resource",
             "resource_key": "plan:<plan-stem>", "holder_device_id": "<device_id>"}
```

Omit `since`: coord stamps it at registration, which is what keeps an earlier
holder's release from clearing this gate. **A phase-scoped run (`--phase N`) arms
NO implement→ship net. Report it as `NO implement→ship net (phase-scoped)`.**
Its phase claim is acquired only at Step 0.6, after this step, so a net keyed on it
would be born `misconfigured`. Step 1 also releases that claim at every phase's end.
And the plan reserve it could key on may belong to a peer phase session.

**A run that holds no withdraw door arms NO implement→ship net
either. Report it as `NO implement→ship net (no withdraw door: <doors probed>)`.**
A `claim_terminal` net clears on this run's own deliberate release, so a net it
cannot withdraw first is a guaranteed duplicate dispatch at its deliberate
release (Step 6 item 5, or an outer `/vet-imp`'s Step 5 release) — the
same failure `/vet-plan` §5.4 step 6's **no-withdraw-door skip** prevents for
the vet net (plan
`2026-10-12-a-bootstrap-only-session-arms-a-vet-to-implement-net-it-cannot-withdraw`).
Use that skip's door test, not a looser one: the withdraw doors are exactly
`/gate`'s Withdraw cascade (native `coord_withdraw_gate`, a live proxy nonce, a
device JWT); `/gate`'s bootstrap-credential rung and its acting-bearer
residual (c) register but cannot withdraw; establish the door by READING the
transport that carried this run's own coord writes (the `in_progress`
transition above, the vet-net withdraw just made), never by tool visibility;
and an unprovable door is not a withdraw door. A vet-net withdraw that just succeeded IS
that read. This net is withdrawn hours later (Step 6 item 4a), and a static
device JWT lives ~4 h, so **re-make the door read before each deliberate
release**. If the door is gone by then, the net cannot be withdrawn, and the
release (or the reserve's later expiry — `claim_terminal` clears on both) WILL
dispatch a session onto finished work. Report the net's `gate_id` as unretired
and say a redundant session is expected; it should stand down at Step 0.45 on
the SHIPPED stamp or the open PRs. And when no net is armed, a run that dies
after the IN PROGRESS stamp is recovered by nothing automatic —
`/vet-imp-sweep` skips `IN PROGRESS` plans — only by a human or a later
`/vet-plan` reading the stale stamp; the `NO implement→ship net` line is what
makes that gap visible.

**Registering the net (a run that holds a withdraw door).** Use the
device-authed `POST $COORD_HTTP_URL/coord/work-units/<plan-stem>/register-gate`
with a `continuation_spawn` shaped exactly like `/vet-plan` §5.4 step 5's,
`repos` populated, and a brief that says what this gate is. When no device JWT is
held, use MCP `coord_register_gate` (`work_unit_id` + `phase_name`) with a typed
`run_skill` continuation instead, carrying the same brief as its `hint`:

```
run /implement-plan <absolute plan path>

Plan: <plan-stem>
Why: the implementing session <AGENT_SESSION_ID> stopped renewing plan:<plan-stem> (its owner process exited or its transcript went idle), so coord observed it gone mid-implementation.
Resource-keys: plan:<plan-stem>
Tried: session <AGENT_SESSION_ID> stamped IN PROGRESS and armed this net; it did not reach SHIPPED. This gate's clearance is a reason to probe that session's death (Step 0.5 case 2), not proof of it.
```

The brief MUST name `<AGENT_SESSION_ID>`, the same id the IN PROGRESS stamp's
session marker carries, because the dispatched run matches the two.

**Pin the continuation to the predicate's `<device_id>`, strictly:**
`target_device_id` = that id and `"pin": "strict"` beside it (canonical:
`_gate-registration` → "Device-local continuations"). Adoption needs this box:
the death evidence (transcript tail, ledger `.alert`), the successor scan that
voids it, and the worktrees it must find clean and 0 ahead live here only. Coord
honours `strict` from qontinui-coord `75ead791c` (plan
`2026-11-19-a-device-bound-continuation-holds-its-pin-and-a-misrouted-one-is-not-consumed`
Phase 1), and from `688b410cd` it refuses a wrong-device claim with
`409 wrong_device` and re-opens a `work_misrouted` row instead of consuming it.
On such a coord the net never leaves this box: if the box does not return
within 7 days the row expires undelivered, and the stall alert is then the only
signal. Which build is serving is a per-deploy fact: `git merge-base
--is-ancestor 688b410cd <build_sha>` against coord's `/health` `build_sha`
after a fetch (exit 128 is UNKNOWN, never "older build"). On an older coord
the pin is ignored and a load-deferred net can be moved to another device,
which happened to net `92e93ce3` on 2026-11-06 (deferred on its owner's device
for `thread_pressure`, moved, and the moved run stopped without work; coord
finding `2a71433e`). The cross-machine death signals below apply to a
net-dispatched run only where the pin did not hold (an older coord, or a runner
predating qontinui-runner `6083ad62b`, which spawns on the unknown 409 anyway),
and even then such a run can STOP and report `work_misrouted` but never adopt.

Read the row back: `predicate_kind: claim_terminal`, `armed && will_dispatch`.
Report the `gate_id` in full, or report **NO implement→ship net** with the reason.
If the heartbeat's `start` line said `owner_pid=none owner_transcript=none`, the net
can only fire when `--max-runtime` lapses, which is today's behaviour. Arm it
anyway and say so.

**Withdraw it BEFORE the reserve is released, on EVERY exit path.** A
`claim_terminal` gate clears on a clean release just as it does on a death. A
release with this net still open therefore dispatches a duplicate session. Withdraw
it with `plan-reserve-release.sh retire-net` at Step 6 item 4a, and release on
these paths only through its `release` verb (Step 0.48), which withdraws first
(reason `implement→ship net retired: <why>`):

- `blocked_no_pr` (Step 4.4 item 4);
- a Step 4.4b stop;
- a run that ends with the plan left IN PROGRESS on purpose and a Step 6.5 gate
  watching it;
- a conflict-flow **Abort**;
- a `/vet-imp` chain's Step 5 release.

Once the work is pushed and a gate watches it, the net has done its job. A death
after that point leaves PRs and branches behind. A dispatched session whose death
clause holds adopts them by `/vet-plan`'s case 2c (route-around, Step 0.5's 2c
duties); it still STOPs on work that exists only on disk, or on a pending
delegated gate.

**When THIS run was dispatched by such a net.** The cleared gate tells you to probe.
It does **not** prove death, because `claim_terminal` also clears on a key
**expiry**, and a LIVE session's reserve can expire in several ways:
- coord was unreachable for longer than the TTL;
- the loop reached its runtime bound (the `--max-runtime` cap while the owner's
  liveness was UNKNOWN — a demonstrably alive owner extends it — or the
  `--max-runtime-hard` ceiling);
- the box slept.

Case 2's death clause therefore still needs its own evidence. Any one of these is
enough:
- the stamping session's transcript tail shows it died;
- on the same device, that session's ledger `<ledger>.alert` records
  `OWNER_GONE … pid_dead` (the ledger is
  `~/.qontinui/claim-ledger/<session id>.ledger`).
- when that session's transcript and ledger are not on this box, one of
  `/vet-plan`'s three positive signals ("Case 2 across machines"). Silence on
  the bus, an empty `coord_orient` `session_activity` and a recon *clear* are
  never one.

**A live successor VOIDS every death signal on this device**, the ledger line
included (`/vet-plan` §5, "A live successor VOIDS every death signal on this
device"). Before you accept a death read on this device (the first two
bullets, or a coord row for a session that last ran here), run
`bash <workspace-root>/qontinui-claude-config/scripts/lib/claude-successor.sh <session id>`.
Exit 0 prints a live Claude process whose argv carries that id, typically the
`claude --resume <sid>` an account migration started under a new pid. The
session is then LIVE: STOP, whatever the `OWNER_GONE … pid_dead` / `pid_reused`
line, the transcript tail or a closed or finished coord session row says. Exit
2 is UNKNOWN, so the death clause is UNKNOWN: STOP. Only exit 1 lets a death
signal stand. On Git Bash the probe answers 2 (UNAVAILABLE), so a same-box
death clause there reads UNKNOWN and STOPs until a Windows successor source
exists. A substring `pgrep -af <sid>` or `ps … | grep <sid>` is never this
probe: it matches the probing shell. A session that ran on another machine
gets no scan here (its successor would run there): "Case 2 across machines"
decides it. Both nets measured on 2026-11-16 were
dispatched onto such a successor (findings `2a648c75` and `dd69d0ed`, dossier
`implement-ship-net-fires-on-a-live-session`, mechanism 4).

The other clauses are Step 0.5's, unchanged in kind. With no PRs and no branches
for the plan and its worktrees clean and 0 ahead of `origin/main`, it is case 2:
ADOPT (a worktree that is not clean is a STOP naming it and `/adopt-wip`). When
PRs or pushed branches exist, it is case 2c when all four of its conjuncts
hold (every open PR's and bare pushed branch's owner dead, no delegated successor pending, no on-disk-only
work, no successor owned by a LIVE or UNKNOWN session (a dead owner's successor becomes the product; your own is your own work)): ADOPT by route-around and carry out Step
0.5's 2c duties in this run. Conjunct 3 does not count the gate whose consumed
continuation dispatched this run, any gate this same session registered (its own
net, its own Step 6.5 hold gate), nor any gate whose id is on the History line's `gates:` list (the
gates a route-around registered or re-pointed about a case-2c product or its
successor). Work that exists only on disk (a
`WIP` / `UNPUSHED` checkout or a `refs/wip/*` leaf of that session) is a STOP that
names the item and `/adopt-wip`, and a pending delegated gate is a STOP that names
the gate. When the death clause is UNKNOWN or any other clause fails, STOP and
report what you found. You are running in a visible session, so that report is
the operator warning the dossier's exit criterion asks for.

**When the implementing session ITSELF reads `OWNER_GONE` (11), a lapse, or
`MAX_RUNTIME` at a phase boundary,** its reserve was released or expired. The
net has cleared, or will on the next sweep, and may dispatch a duplicate. Before
continuing:
1. Re-acquire the reserve as Step 1 says.
2. Read this unit's gates. Report any consumed net continuation, and coordinate
   with that session rather than racing it.
3. Branch on the old net row's verdict. While it is still `open` (release → clear
   took 2 m 13 s in the measurement above), WITHDRAW it. A sweep would otherwise
   clear it off your own lapse and dispatch a duplicate. Once it is `cleared`, it
   cannot be withdrawn; fire the continuation cancel if that continuation is
   dispatched but unconsumed (Step 0.5's "not `open`" arm). Either way, then arm
   a fresh net.

Otherwise the rest of the run has no net at all.

#### Retire the repo-intake holds this run supersedes

*(Plan `2026-12-01-a-proceeding-run-leaves-earlier-repo-intake-holds-armed`
D3.)* An intake hold stamps nothing and blocks nothing (Step 0.47), so its
gates stay on the unit after a later run of the same plan proceeds past Step
0.47: its repos now read `LAUNCH`, Step 0.47's exemption arm printed an `INTAKE_EXEMPT class=…`
line, or the run no longer reads the held repo because its phases commit nothing
there, or, where the script cannot run, Step 0.47's by-eye rule read one of the
five drain classes. Each such gate still re-runs work this run now holds: a
`repo_intake` gate on its repo's next `LAUNCH` (at once when this run read that
repo `LAUNCH`), a `time_elapsed` fallback on its own 24 h clock. That is the
case `_gate-registration` "Takeover rule" covers, for the same reason as the
vet net above: at the IN PROGRESS stamp this run has provably taken the plan
over. So retire the holds here too, but
retire only the holds whose work this run carries, and leave and name the rest.

**Read.** `GET $COORD_HTTP_URL/coord/agent-gates?work_unit_id=<id>`, every
verdict, with the device JWT the procedure above uses. This list door serves
the uncapped `continuation_spawn` and `continuation_cancel_reason`, while
`coord_gate_list` and `coord_gate_inspect` serve only a capped `args_head`
and no cancel reason. It answers newest first, `limit` rows at a time (100
by default, at most 500), so page it: repeat the read with
`&offset=<rows read so far>` until the envelope reads `truncated: false`.
The earlier runs' holds are the oldest rows, the first to fall off a page.
If the paging cannot finish, still act on the rows it read: each is selected
by its own continuation, so a missing page changes no decision about them.
Keep the rows whose `phase_name`
begins `repo_intake hold`, and drop each that carries no continuation
(`continuation_spawn` null): it dispatches nothing.

When the list door cannot be read (no device JWT, or no answer), classify
with `coord_gate_list {work_unit_id, open_only: false}` instead, paged until
`truncated: false`. Its row serves `anchor.phase_name`, `verdict` and, under
`continuation`, `armed` (drop a row reading `false`), `skill`, `args_head`,
`consumed_at`, `consumed_outcome` and `cancelled_at`,
but not the consuming device: a cancel's `409 already_consumed` names it
(`consumed_by`), and so does `coord_gate_inspect`. Read `<M>` from
`phase_name` for `repo_intake hold — Phase <M>` and
`repo_intake hold (phase M)`. For a bare-anchor row read it from `args_head`
by Step 0.47 step 6's rule:
`args_head` is the first `args` entry, cut at 200 characters with a trailing
`…`, and step 3 writes one entry, so a head that is not cut holds all of it.
A bare-anchor row whose head is cut cannot be classified. A whole-plan run
retires it anyway, since the table below retires both bare-anchor rows; any
other run reports `intake hold: UNKNOWN <gate_id> (args_head cut short)` and
leaves it.

**Select by the work the continuation carries, never by predicate kind.**
`<M>` is the hold's phase: for `repo_intake hold — Phase <M>` read it from
`phase_name` (the leading integer after `Phase`, whatever words follow it),
and for every other row from `--phase <M>` in `continuation_spawn.args`.

| Hold gate (`phase_name`, continuation) | Whole-plan `/implement-plan` run | `/implement-plan --phase N` run | Standalone `/implement-phase` run for phase N |
|---|---|---|---|
| `repo_intake hold`, `implement-plan` with no `--phase` | retire | leave: a whole-plan hold is the trigger for the other phases | leave |
| `repo_intake hold`, `implement-plan --phase M` (an older copy's phase hold) | retire | retire when M = N | retire when M = N |
| `repo_intake hold (phase M)`, `implement-plan --phase M` | retire | retire when M = N | retire when M = N |
| `repo_intake hold — Phase <M>`, `implement-phase` | retire | retire when M = N | retire when M = N |
| any other `repo_intake hold…` row, or a continuation re-running another skill | leave | leave | leave |

A whole-plan run carries every phase of the plan, so it carries a phase
hold's work too. Report each row the table leaves as
`intake hold: left <gate_id> (<phase_name>)`.

**Act on each row it retires**, by the verdict the read returned.

- **This run's own hold**, whatever its verdict: the row whose `gate_id` is
  `printenv QONTINUI_GATE_ID` (read by name) and whose continuation was
  consumed by `$QONTINUI_GATE_DEVICE_ID`, this device, as Step 0.5's case 2b
  identifies it (over the `coord_gate_list` fallback, read that row's
  `consumed_by` with `coord_gate_inspect`). It is the gate whose consumed
  continuation dispatched this run, so it is this run. Act on nothing and
  report `intake hold: this run's own <gate_id>`, never `already fired`, and
  never count it as a duplicate. With either variable absent, no row is this
  run's own.
- **Open, its continuation armed** (not consumed, not cancelled):
  `coord_withdraw_gate {gate_id, reason}`, or its bare device-authed twin
  `POST $COORD_HTTP_URL/coord/gates/<gate_id>/withdraw` `{reason}`, with the
  reason `intake hold retired: its work was taken over by session` followed by
  ` <session id>`: this run's own, the id its IN PROGRESS stamp carries (a
  standalone `/implement-phase`, which writes no stamp, names its session).
  Read the row back `withdrawn` and report `intake hold: withdrawn <gate_id>`.
- **No longer open** (the withdraw answers HTTP 409 with
  `{"error": "only an open gate can be withdrawn (verdict '<v>')"}`, or the
  MCP error *"gate is not open (verdict '<v>') — only an open gate can be
  withdrawn"*):
  the row stopped being open between the read and the withdraw, most often
  because its predicate cleared on the same `LAUNCH` this run read. Branch on
  the verdict `<v>` the refusal names. `cleared` takes the cleared-row arm
  below: coord does not guard the cancel on the verdict, and it is the one
  call that still reaches a cleared row's continuation. `withdrawn` needs
  nothing: report `intake hold: already withdrawn <gate_id>`. `failed` or
  `misconfigured` takes that arm's report below, and any other verdict the
  unnamed-verdict report below.
- **Not the registrant** (the withdraw answers *"only the gate's registrant
  may withdraw it"* or *"gate has no recorded registrant …"*, both texts of
  coord's not-the-registrant refusal, or HTTP 403): the cancel alone,
  `coord_cancel_continuation`
  `{gate_id, reason}` or `POST $COORD_HTTP_URL/coord/gates/<gate_id>/agent/continuation-cancel`
  with the same reason, and never the mute: a muted gate is never evaluated
  again, while a cancelled one still clears on its own predicate and
  dispatches nothing [policy: coordination/gate-lifecycle-end]. Read
  `continuation_cancelled_at` back, then report
  `intake hold: cancelled <gate_id> (not the registrant; it clears inert)`.
- **Cleared, its continuation not yet consumed** (held by `dispatch_held_by`,
  or published and not claimed): the cancel, read back the same way and
  reported as `intake hold: cancelled <gate_id> (cleared before the retire)`.
- **Consumed** (`continuation_consumed_at` set): nothing is left to retire.
  Report `intake hold: already fired <gate_id>`, naming the consuming device
  (`continuation_consumed_by`) and its outcome (`continuation_consumed_outcome`).
- **`failed` or `misconfigured`**: coord never dispatches this row's
  continuation, since it dispatches only a `cleared` row's and its sweep
  evaluates only `open` rows. A reopen would clone the row into a new open gate
  carrying the same continuation, cancelled or not, so a cancel would not stop
  that either. Report
  `intake hold: left <gate_id> (<verdict>; it can never dispatch)`
  and do not reopen it.
- A withdrawn row, or one whose continuation is already cancelled, needs
  nothing. A verdict this list does not name is left and reported
  `intake hold: UNKNOWN <gate_id> (verdict <verdict>)`.

Any cancel in this section that answers `409 already_consumed` (over MCP,
the tool error *"continuation already consumed (by … at …, outcome …)"*) found the
continuation already claimed: report `intake hold: already fired <gate_id>`
with the `consumed_by` and `consumed_outcome` that answer carries, never
`left armed`. Otherwise a read-back that shows neither `withdrawn` nor
`continuation_cancelled_at` leaves the hold armed: report
`intake hold: left armed <gate_id> (<why>)`.

**Why each resume matters.** An `/implement-plan` resume usually stands down
at Step 0.45, or at Step 0.48's reserve conflict. An `/implement-phase` resume
takes no plan reserve and no phase claim, so it re-implements its phase instead of standing down,
which is why its holds are retired too. One that already fired,
other than this run's own hold, is the same
phase being implemented twice, and Step 0.6's phase claim cannot see it, so
say so beside its `already fired` line. A hold's `repo_intake` predicate
clears on the same `LAUNCH` this run read, so an un-deferred dispatch can fire
before this step: the section narrows that window, it does not close it.

**No rows, or a failed read.** No hold row once a read reached
`truncated: false`: `intake hold: none found`. A gate read that failed on
both doors, or a paged read that could not finish (one line for the unread
rest, beside the rows it did act on):
`intake hold: UNKNOWN (<why>)`, never none found
[policy: verification-and-evidence/silent-empty-is-unknown].

**Scope.** Run it once per run, right after "Arm the implement→ship net",
so that net covers the held work before any hold is retired. It runs whether
or not that step armed a net: a phase-scoped run, a run with no withdraw door
and a run whose net did not register each report `NO implement→ship net …`
there, and every one of them still runs this section next. It is
best-effort: it never blocks the stamp or Step 1, and a write that does not
land is reported with its `gate_id`. Read and write
under the tenant that owns the plan's repo
[policy: coordination/repo-writes-go-to-the-owning-tenant]. A `--phase N` run
retires only phase N's holds ("Phase-scoped runs" point 6), and a standalone
`/implement-phase` that proceeds runs this section for its own phase (its Part
0.0). Step 0.45 (d) and Step 0.47's step 6 call the procedure above for a held
plan and never run this section: there the holds are the plan's trigger.

#### Case 2c route-around duties — the adoption half here, the PR half at Step 4.5b

Reached from the route-around check at the top of Step 0.5's rules, whichever
lifecycle word the stamp carried. The products it re-checked are sorted by
`/vet-plan`'s "Case 2c — the conjuncts and the work products": a merged one is
only cited; an open healthy one is left to land, cited, and gated on; a
closed-unmerged PR or a dead author's bare pushed branch is PRIOR ART — its diff
is read and what is still needed is taken onto the route-around branch, and it
is never owed, parked, superseded or closed. The duties apply only to OPEN PRs
that section sorts as route-around, each is read back,
and each points at the clause that governs it — read the clause, not this
paraphrase.

They are split by what exists. A successor PR does not exist until this run
opens one, and every PR this skill opens goes through Step 4.5b (door order,
read-back, the Step 4.4 review and the Step 4.4b arming record, plus the
`Plan:` marker on a PR for this plan's work). So nothing that needs the
successor runs here.

**Record every gate this sub-step touches.** Each gate it registers or
re-points about a case-2c product or its successor — item 2's re-anchors, item
6's re-points, item 7's close gates, and the land gate of an open healthy
predecessor left to land — goes on the `History:` line as `; gates: <id>[, …]`
(full ids), inserted at its place in the segment order (Step 4.5b item 5),
and published IMMEDIATELY: as soon as the adoption half has
re-anchored or recorded its gates, rewrite the line and land it with
`land-plan-stamp.sh --based-on "<blob of a fresh pinned re-read>"` (exit 7
STALE BASE: re-read, re-apply, land again) — never waiting for Step 4.5b.
Item 5 publishes the gates it adds the same way, with its transition. `/vet-plan`'s conjunct 3 exempts exactly the gates listed
there, so a later adopter does not STOP on the route-around's own gates.

**Adoption half — here, after the stamp lands and the nets are settled:**

1. Allocate a worktree with a branch fresh off current `origin/main` (`allocate-worktree.sh --repo <repo> --intent "<…>" --work-unit <the plan's work_unit_id> --intake-exempt "shepherd — supersedes <owner/repo>#<n>"`, naming every predecessor the PR half parks). That worktree and branch ARE the ones the phases build on — the phases reuse this allocation rather than allocating their own, so the plan still yields one PR per repo — and the predecessor's content is taken onto it as phase work, never pushing to, rebasing or deleting the predecessor branch [policy: `git-operations` `abandoned-pr-branch-is-adoptable-by-route-around`, `own-artifact-lifecycle`].
2. Find the gates anchored to each predecessor and the open gates whose predicate names it (page `coord_gate_list` `open_only` until `truncated: false`, and match `supersession.key`) [policy: `git-operations` `an-adoption-must-re-anchor-the-gates-watching-what-it-supersedes`, `a-predecessor's-gates-include-those-whose-predicate-names-it`]. Re-anchor or withdraw now any gate that can move without a successor, read it back, and RECORD the rest by full id for re-pointing at Step 4.5b; they cannot point at a PR that does not exist yet. Withdraw a gate only if the predecessor's verified-dead author or this session registered it; a gate any other registrant placed is re-pointed (where coord allows it) or reported, never withdrawn. One gate is not withdrawn here, whoever registered it: the continuation-free `pr_merged` gate on a routed-around successor #M that an earlier predecessor #N's `case-2c-close-predecessor <owner/repo>#N` gate rides. It is #N's close chain, so record it for re-pointing onto this run's successor at Step 4.5b (item 6 says what happens to it if that re-point is refused).

A predecessor the route-around check sorted **successor exists, PR half owed**
gets the PR half's items 5-7 here, against its EXISTING successor, idempotently
(park only if not already parked, as a draft or by a hold, re-point what still points at it, register the close
gate only if no LIVE close chain exists — one whose `pr_merged` gate is
non-terminal and watches an open or merged PR) — nothing waits for Step 4.5b, because the successor it
needs is already there.

**PR half — at Step 4.5b item 5: items 3 and 4 shape the PR this run opens there, and items 5-7 run once Step 4.5b item 2 has read it back:**

3. The successor PR's TITLE carries `supersedes <owner/repo>#N` for each routed-around predecessor, checked by reading that predecessor's `coord_pr_status` `superseded_by` [policy: `git-operations` `a-landed-adoption-closes-its-predecessor`]. In a chained supersession — a routed-around predecessor #M is itself a successor (its title carries `supersedes <owner/repo>#N`, or #N's `superseded_by` names #M) — the title carries `supersedes` for #N as well (`supersedes <repo>#M, <repo>#N`), unless Step 4.5b item 5's pre-create conjunct-2 re-check STOPped #M, in which case #N is left out with it. Read back `coord_pr_status` for both #M and #N, and confirm each serves this PR in `superseded_by`.
4. The PR body discloses the superseded PR(s), the case-2c death and ownership evidence, that the original branch is untouched, and credit [policy: `git-operations` `abandoned-pr-branch-is-adoptable-by-route-around`].
5. Park each routed-around predecessor. Parking waits for the successor to exist, because the comment names it: a park plus a comment naming the successor [policy: `git-operations` `park-the-predecessor-while-its-successor-is-in-flight`]. Park the way Step 0.47 step 7 does: draft first, `gh pr ready --undo <n> -R <owner/repo>`, read back `isDraft`; only when GitHub refuses the draft, and never in a repo whose own workflow lands its PRs (a coord hold stops nothing there; report that step's `FAILED` line for it), run `scripts/lib/coord-hold-served.sh` — `SERVED` → `coord_set_pr_hold {repo, pr_number, held: true, reason}`, `WITHHELD` → the same over coord's own `POST /mcp`, `NOT_SERVED` or `UNKNOWN` → not parked, reported `predecessor park: FAILED <owner/repo>#N (<draft refusal>; hold probe <verdict>)` — and read a hold back. A predecessor that already reads parked (`isDraft: true`, or `coord_pr_status` `hold` non-null) gets only the comment, `gh pr comment <n> -R <owner/repo>`, naming the successor.
6. Re-point each gate the adoption half recorded at the successor with `coord_repoint_gate`, read it back, and list every re-anchored or withdrawn gate in the PR body. Withdraw a gate only if the predecessor's verified-dead author or this session registered it; a gate any other registrant placed is re-pointed (where coord allows it) or reported, never withdrawn. In a chained supersession, the continuation-free `pr_merged` gate on #M that #N's `case-2c-close-predecessor <owner/repo>#N` gate rides is re-pointed onto this successor, unless Step 4.5b item 5's conjunct-2 re-check STOPped #M (then #N's chain stays on #M, and item 7 registers nothing for #N): #M's `superseded_by` naming this successor (a recorded `supersession_declared` row) is what authorizes that non-registrant `coord_repoint_gate`. Read it back watching this successor. If coord REFUSES that re-point, or the read-back does not show the gate non-terminal and watching this successor, #N's chain is not live: record the refusal and the gate ids, and item 7 handles it.
7. Register the predecessor's close as soon as the successor exists, unless a LIVE close chain for it already exists (a `case-2c-close-predecessor <owner/repo>#N` gate whose `pr_merged` gate is non-terminal and watches an open or merged PR; a chain gone terminal counts as absent). In a chained supersession that applies to #N too: item 6's re-point keeps #N's chain live, and only when it could not be re-pointed — it was already terminal, coord refused the re-point, or the re-point's read-back failed — is a fresh close gate for #N registered on this successor. Read that gate back; if its registration or read-back fails, STOP and report both failures with the gate ids. Once the fresh chain has read back, retire the stale pair (the old #N close gate and the `pr_merged` gate on #M it rides): withdraw each that this session or a verified-dead author registered; for any other, or one whose withdraw is refused, cancel its continuation (`coord_cancel_continuation`); read each back. If both the withdraw and the cancel are refused for a gate, do not continue silently: record a finding (`coord_post_finding`) naming the gate id, and report it in the closeout as unretired. Register each close as a `gate_cleared` gate with `phase_name` `case-2c-close-predecessor <owner/repo>#N` on a continuation-free `pr_merged` gate on the successor, whose `run_skill` continuation carries out `a-landed-adoption-closes-its-predecessor` steps 1-3 — including re-checking at close time that the predecessor has no live owner — and never as a second `pr_merged` continuation (`commit_live` only for a close registered after the land sha is known) [policy: `git-operations` `a-distinct-landing-follow-up-must-not-ride-a-pr-merged-continuation`].

The token moves at Step 4.5b item 5, right after the successor's read-back,
and is published there (not deferred to Step 6): to `route-around opened as …`
only when every routed-around predecessor has a successor and is parked, and
otherwise to the partial `route-around opened as …; owed for …`. Each
predecessor that leaves `owed for` moves into `work products:` (or, chained,
into `superseded successors:`), so the line keeps naming it.

#### Single-stamp invariant — applies to Step 0.5 and Step 6

A plan must have **exactly one** `> **Status:` blockquote between the H1
and the body. Before writing your stamp:

0. The invariant governs `> **Status:` blockquotes only. A bare
   `**Difficulty:** <level>` line is not a blockquote and not a status
   declaration: leave it exactly where it is, together with the reason clause
   it carries on the same line. (`/create-plan` and `/vet-plan` §5 write it
   above the first sub-H1 heading, and the difficulty rubric reads it only
   there — moving or deleting it silently reverts the plan to its computed
   rating.)
1. Read the top of the plan. Identify EVERY top-of-file blockquote that
   asserts a status, lifecycle state, or verification date — lines
   starting `> **Status:`, `> **Edit YYYY-MM-DD —`, or `> **Update:`
   all count.
2. Use `Edit` to **delete every existing status-adjacent blockquote** —
   even if a different skill wrote it (`/vet-plan` writes `VETTED`;
   `/verify-plan-status` writes `VETTED/DRAFT <date> — partial: …` /
   `— not started …`, and older runs left legacy `PARTIAL` / `NOT STARTED`). Yours
   replaces all of them.
3. Then `Edit` again to insert your single new `> **Status:` block.
4. If folding in history is useful (`Started from VETTED 2026-05-02`),
   put it in **one trailing line inside your new block**, prefixed
   `History:`, `Started from:`, or `Previously:`. Never as a sibling
   blockquote. The route-around `History:` line that item 4b carries is the one permitted
   second `History:` line: keep it verbatim beside your trailing line (a
   takeover trail included), never merged into it. The one exception: when the block you are replacing carries
   `/vet-plan`'s independence record (every line from `> Vetted-by:` through
   `> Independence:`), carry that range verbatim after the trailing line.
   This applies at Step 0.5 (VETTED → IN PROGRESS) and at Step 6
   (IN PROGRESS → SHIPPED). It is the durable home a later attestation
   re-send rebuilds from (`/vet-plan` §5.4), and it outlives the
   implementation.
4b. **Carry every route-around `History:` line verbatim**, whatever its head
   (`adopted from …; work products: …; route-around owed`, `[adopted from …;
   ][work products: …; ]route-around opened as <owner/repo>#P`, `inherited from <source stem>`,
   `route-around discharged: …` or `route-around transferred to <stem>: …`)
   and every segment it carries (`work products:`, `owed for`, `superseded successors:`,
   `inherited from`, `route-around discharged:`, `prior art:`, `gates:`).
   A plan carries at most one
   such line: an adopting run takes an inherited line as its own, and rule
   6's inherit exit inserts its segments into a line already there, each at
   its place in the segment order (Step 4.5b item 5). It is the case-2c hand-off Step 0.5's
   route-around check reads, so folding history is NOT optional for it:
   dropping it strands the route-around. It is changed only by `/implement-plan` (the route-around check's `; owed for` insertion, its `; gates:` record, Step 4.5b item 5's or the adoption half's transition, which rewrites the head and keeps every other segment, and Step 6's catch-up), by `/verify-plan-status` taking status-guard rule 6's exits, or retired by status-guard rule 6.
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

This stamp is mandatory before Step 1. It makes concurrent agents see
"another session is implementing this" via a quick `head -5 plan.md`
and avoids duplicate work.

### Step 0.6: Coord claim pre-flight (per-phase spawn coordination)

Before launching ANY phase agent in Step 1, acquire a Phase-kind claim from
the coord claims API so a second `/implement-plan` running on the same plan +
phase from another machine (or another shell) sees an immediate structured
conflict signal instead of silently double-spawning. This wires the
`/implement-plan` entrypoint into the L3(b) coordination layer shipped in
the agent-spawn-coordination plan.

This claim is **nested under Step 0.48's plan reserve**, which this run already
holds: the reserve excludes another session from moving the *document*, this
claim excludes another implementer from spawning an agent for the *same phase*.
Both are needed; neither substitutes for the other.

**Skip-and-warn for non-coord environments.** If neither
`QONTINUI_MACHINE_ID` nor `~/.qontinui/machine.json` is available (e.g.
running on a developer laptop that isn't a registered qontinui device),
emit a single-line warning to the user (`⚠️ coord pre-flight skipped: no
machine_id available — running without claim coordination`) and proceed
without claims. This skill MUST remain usable in non-coord environments.

**Why this branch skips and the next one stops.** A device with no machine UUID
**cannot participate in coordination at all** — there is no identity to key a
claim on, so permitting the run is a deliberate, stated trade. A registered device
that merely cannot *reach* coord right now is a full participant whose peers are
simply invisible — the case where proceeding is most dangerous. Same observable
("no claim acquired"), **opposite** correct response. Do not let the shared
observable collapse the two branches into one: that is the
`silent-empty-is-unknown` class (served policy `verification-and-evidence`)
applied to a mutex — *"I could not ask whether anyone holds this"* is being read
as *"nobody holds this."*

#### Resource key (identity is already resolved)

`machine_id`, `$AGENT_SESSION_ID`, the plan-stem and the coord HTTP base were all
resolved ONCE at **Step 0.48** and are reused verbatim here — do not re-resolve
them, and do not re-derive them per phase. Step 0.48 is the single implementation
of that chain (it is `/preflight`'s, with the owner-token fields `/preflight`'s
own HTTP fallback omits); this step adds exactly one thing on top of it:

- **Resource key.** `plan:<plan-stem>:phase:<phase-number>` — e.g.
  `plan:2026-05-18-agent-spawn-coordination:phase:3`. That is the Step 0.48
  reserve key with `:phase:<n>` appended. The phase claim is **nested under** the
  plan reserve, not an alternative to it: the reserve says "this document is mine
  to move", this claim says "this phase's agent is mine to spawn".

The owner token `<machine_id>:<agent_session_id>` Step 0.48 resolved is what makes
a SECOND `/implement-plan` on the SAME machine see a structured `held` conflict
instead of silently taking over this session's phase claim — plan
`2026-06-03-coord-session-scoped-claim-owner-plan` (SHIPPED 2026-06-03; coord
PR #271 + the client-side config change). Send it on every acquire, heartbeat and
release below, and omit the field entirely (never an empty string) if
`$AGENT_SESSION_ID` resolved empty.

#### Pre-flight call

For each phase, issue (via the Bash tool):

```bash
curl -fsS -X POST "$COORD_HTTP_URL/claims/acquire" \
  -H "Content-Type: application/json" \
  -d "$(cat <<EOF
{
  "kind": "phase",
  "resource_key": "plan:<plan-stem>:phase:<n>",
  "machine_id": "<machine_id>",
  "agent_session_id": "$AGENT_SESSION_ID",
  "metadata": {
    "plan": "<absolute-plan-path>",
    "phase": <n>,
    "skill": "implement-plan"
  }
}
EOF
)"
```

(Omit the `agent_session_id` line entirely if `$AGENT_SESSION_ID` resolved
empty — don't send an empty string.)

Per `coord/src/claims.rs` the response's `result` discriminator is
snake_case-tagged. Parse it:

- `"claimed"` / `"renewed"` → claim acquired. Capture the response's
  `correlation_id` if present (the spawned child agent will heartbeat
  against this claim via `/claims/heartbeat`). **Add the claim to the
  heartbeat ledger** — on `renewed` as well as `claimed`, because unlike
  the plan reserve a phase claim is only ever renewed by this same session,
  so there is no outer owner to defer to. Pass the response's `ttl_seconds`
  as `--ttl`: it is the TTL coord granted, the loop's cadence is derived
  from it, and `add` refuses without it — never substitute a guessed value:

  ```bash
  bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh add \
    --ledger "$CLAIM_LEDGER" \
    --kind phase \
    --key "plan:<plan-stem>:phase:<n>" \
    --ttl "<ttl_seconds>"
  ```

  `$CLAIM_LEDGER` is the path Step 0.48 resolved; the loop it started picks
  the new row up on its next tick, so no second `start` is needed (and if
  Step 0.48 returned `renewed` and started no loop, `add` is still correct —
  issue `start` once here so the phase rows are covered). **Then cancel any
  pending continuation for this plan (takeover — see below)**, and proceed
  to launch the phase agent for this phase.
- `"held"` → another agent already holds the claim. **DO NOT launch
  the phase agent.** Enter the conflict resolution flow below.
- `"topic_conflict"` / `"topic_unknown"` / `"invalid_topic"` → surface
  the error verbatim to the operator and abort the skill. These are
  not expected from the call shape above but handle defensively.
- **Anything that is not a parsed result at all** — connection error,
  timeout, non-2xx, or a body that does not parse — on a device that DID
  resolve a machine UUID:

  > This is **UNKNOWN, not free.** Do **not** launch the phase agent. Report
  > the transport failure verbatim, run `/coord-revive`, and re-issue over the
  > door it reports LIVE. If no door is live, surface to the operator via
  > `AskUserQuestion` (**Abort** / **Proceed uncoordinated**) — proceeding is a
  > decision someone makes, never a default reached by falling through an
  > undocumented branch.

  Before this arm existed, a `curl -fsS` that timed out, DNS-failed, 401'd,
  502'd or returned an unparseable body matched **none** of the documented
  outcomes, so the run simply continued — the same result as the deliberate
  `machine_id` skip above, reached by an undocumented path. That is failing
  OPEN. Step 0.48 states the identical arm for the plan reserve; it is one rule
  at two granularities.

#### Withdraw a pending continuation's gate on takeover

Taking the phase claim directly means THIS session is doing the work a
**vet→implement safety-net** gate's continuation may have queued as a fresh
runner-terminal spawn. Leaving that continuation alive means the runner spawns a
**redundant terminal** on its next WS reconnect (its in-process dedupe set is
forgotten across restarts, and the pending row survives up to **7 days** — the
window was widened from 24h on 2026-07-23).

**Normally Step 0.5 already did this** — it withdraws the net at the IN PROGRESS
stamp, which is earlier, and that earlier retirement is what makes `/vet-plan`
§5.4's `/vet-imp` safety net safe. This copy is the backstop for the paths
where Step 0.5 did not run or did not land: a non-coord environment, a
transport failure, or a gate that only became pending between the stamp and here.
If nothing is pending, say "no pending continuation to retire" — do not report a
second retirement of the same gate.

**Same call, same doors as Step 0.5: withdraw** — with the same optional
pre-dispatch cancel before it and the same `NotRegistrant` fallback. Since
2026-08-30 the continuation rides a separate `time_elapsed` net gate under
`phase_name` `"vet→implement safety net"`, not the `unit_ready` record gate, so
the row you act on is that net row (never a hold gate — see Step 0.5) — and it is
normally still **pre-dispatch**, where a withdrawn gate simply never clears and so
never dispatches. The withdraw is also what stops the retired net blocking
`unit_ready` as an open sibling, and — unlike the mute this step used to teach —
it takes the row out of the open set instead of leaving it open forever. **Mute
is for noise, not retirement — a muted gate never clears.**

So, **best-effort, right after the FIRST phase claim of this run succeeds** (do it
once per run, not per phase):

1. Resolve the `work_unit_id` for this plan-stem via
   `GET $COORD_HTTP_URL/coord/agent-work-units/<plan-stem>` (or the upsert used
   elsewhere). Take **`.work_unit.id`** — that response is
   `{work_unit, recent_history, citations}`, **not a bare unit**, so reading a
   top-level `id` yields nothing and the anchor silently comes out empty. Use the
   **`agent-`** path — the operator `GET /coord/work-units/<plan-stem>` is
   `TenantId`-only and answers this session's device JWT with
   **403 `tenant_not_resolved`**. The split is **by VERB, not by prefix**: the
   `POST` writes under `/coord/work-units/…` (`/upsert`, `/transition`,
   `/register-gate`, …) *are* device-authed — only the `GET`s moved to the
   `agent-` twins.
2. Query the work unit's gates for a live continuation:
   `GET $COORD_HTTP_URL/coord/agent-gates?work_unit_id=<id>` → **net** rows (the
   armed `time_elapsed` safety net; never a hold gate, per Step 0.5) carrying a
   `continuation_spawn` with `continuation_consumed_at == null ∧
   continuation_cancelled_at == null`. **Do not filter on
   `continuation_dispatched_at != null`** — that filter drops the pre-dispatch
   rows, which under the 30-minute net are the common case, and pre-dispatch is
   exactly the state the cancel was built to stamp.
3. For each such gate, **withdraw it**. **Two transports, one capability:**
   `coord_withdraw_gate` `{gate_id, reason}` is the native MCP tool and the
   shorter path when it is visible; the REST recipe below is its HTTP twin, the
   **bare** device-authed `POST /coord/gates/<gate_id>/withdraw` — there is no
   `/agent/` infix for withdraw, and no operator withdraw route either. A masked
   MCP tool is masking, not a closed path. The body carries `reason` alone; the
   caller's identity derives from the token:

   ```bash
   curl -fsS -X POST "$COORD_HTTP_URL/coord/gates/<gate_id>/withdraw" \
     -H "Content-Type: application/json" \
     -H @"$HDR_FILE" \
     -d "$(cat <<EOF
   { "reason": "safety net retired: implementation taken over by session $AGENT_SESSION_ID" }
   EOF
   )"
   ```

   `$HDR_FILE` is a private tempfile holding the `Authorization: Bearer <jwt>`
   line, written with the `printf` **builtin** so the token never reaches a child
   process's argv — every peer session on the machine can read a cmdline. Reach
   the route over the `/coord-mcp` proxy instead and no header is needed at all:
   the runner injects a live device JWT.

   One call is the whole retirement: `withdraw_gate_core` sets the terminal,
   non-clear, non-paging `withdrawn` verdict and cancels a
   dispatched-but-unconsumed continuation itself. The pre-dispatch cancel —
   `coord_cancel_continuation` `{gate_id, reason}`, or its `/agent/` infix twin
   `POST "$COORD_HTTP_URL/coord/gates/<gate_id>/agent/continuation-cancel"` with
   the same headers — MAY go first as a race optimisation (it is legal
   pre-dispatch); it never replaces the withdraw.
4. **On `NotRegistrant`, fall back — and say so in the closeout.** Withdraw is
   registrant-only (`caller_is_registrant`), so a net armed from another device
   or another proven session, or with no recorded registrant, refuses it (MCP error or HTTP 403;
   causes: `_gate-registration` → "Continuation cancel + refresh", point 2). Then fire that cancel alone and
   **never mute** the net: a muted gate is skipped by `run_gate_sweep` and stays
   open forever (`coordination` `gate-lifecycle-end`), while a net whose
   continuation is cancelled still clears on its own `time_elapsed` predicate,
   dispatching nothing. Write one line naming the gate id in the session
   closeout. Act on the gate that
   carried the continuation (the net — never a hold gate, see Step 0.5),
   **never on `unit_ready`**: withdrawing (or muting)
   the last counted gate on a unit leaves `all_unit_gates_cleared` with
   `total = 0`, which is vacuously not ready.

This is **best-effort and MUST NOT block** the phase launch: a non-2xx, a 404
(no such gate), or a network failure is fine —
narrate it and proceed. A **409 `already_consumed`** on the optional cancel means
a spawn already happened: report it honestly (do not claim a clean takeover),
still withdraw the gate, and still proceed with this session's work. Narrate the
outcome either way — "withdrew net gate `<gate_id>`" or "no pending continuation
to retire".

(canonical spec: `_gate-registration` → "Continuation cancel + refresh" — keep in sync)

#### Conflict resolution flow (on `"held"`)

Surface to the operator (text-mode UI — `/implement-plan` runs in the
terminal, no webview). The `held` response carries `current_holder` (the
holder's machine_id) and, when the holder is session-scoped,
`current_holder_session`. When `current_holder` equals THIS machine and
`current_holder_session` differs from `$AGENT_SESSION_ID`, the conflict is
**another session on THIS machine** — say so explicitly rather than
implying a different box:

```
Another session on THIS machine (session <current_holder_session>) is
already implementing plan:<plan-stem>:phase:<n>.
```

Otherwise (different machine, or a legacy holder with no session):

```
Another agent (machine <current_holder>) is already implementing
plan:<plan-stem>:phase:<n>.
```

Then, in both cases:

```
Options:
  (1) Abort — stop the implement-plan chain
  (2) Wait  — poll every 30s until the claim clears, then resume
              (default timeout 30 min; override with --wait-timeout=<Nm>)
  (3) Steal — revoke the other agent's claim (admin OR same-machine
              originator only)
```

Use `AskUserQuestion` with header `Claim conflict` and the three options.
Handle the selection:

- **Abort.** Stop the skill. Do not launch any further phase agents
  even for phases that DID acquire a claim — release those before
  exiting (see "Claim release" below).
- **Wait.** Poll the claims by-resource read every 30 seconds with
  `kind=phase&key=<rk>` (the query param is `key`, not `resource_key` —
  `routes.rs::ByResourceQuery`; URL-encode the `<rk>` value, which contains
  `:`). **Credential the read dual-shape** (claims-read-auth-hardening):
  read the workspace `.mcp.json` and branch on its `coord-mcp` entry —
  - *Proxy shape* (device-provisioned session: loopback
    `http://127.0.0.1:<port>/coord-mcp` url + a nonce under
    `X-Coord-Mcp-Proxy-Key` **or** `Authorization` — accept BOTH; the header
    moved in Phase 2 of plan
    `2026-08-20-coord-mcp-reconnect-dcr-and-restart-orphaning` and the legacy
    name stays accepted): `curl GET <proxy_base>/claims/by-resource?kind=phase&key=<rk>`
    with whichever of those two headers the config carries (the runner injects a
    live device JWT). A value written as `${QONTINUI_COORD_MCP_NONCE_<K>:-<nonce>}` is
    an env reference: expand it from your own environment first
    (`mcp_expand_env_ref_for_url <var> <door url> <value>`, `scripts/lib/mcp-env-ref.sh`,
    handed the SAME url you send to: it reads the environment only for `127.0.0.1:$QONTINUI_RUNNER_API_PORT` and gives every other door the file's own default (never the plain `mcp_expand_env_ref`, which reads it for any destination)), never send it literally.

    **Static-bearer detection:** an `Authorization` header alone no longer
    proves the static-bearer shape — a proxy nonce now travels there too. The
    discriminator is whether the token is JWT-shaped.
  - *Static-bearer shape* (agent-spawn session: real coord url +
    `Authorization` header): `curl GET
    $COORD_HTTP_URL/coord/claims/by-resource?...` with that
    `Authorization: Bearer` header. Never route an agent bearer through
    the device proxy (scope elevation).
  - *Neither shape / no `.mcp.json`*: today's anonymous
    `curl GET $COORD_HTTP_URL/coord/claims/by-resource?...` (works until
    `COORD_CLAIMS_READ_AUTH_REQUIRED` enforcement arms). On a failed
    credentialed call, fail open to the anonymous form once.

  The endpoint returns `Option<ClaimHolder>` (now including the
  holder's `session_id`); when it returns `null` / no holder, retry
  `/claims/acquire` once. If acquire succeeds, proceed. Bound the wait by `--wait-timeout=<Nm>` from
  `$ARGUMENTS` (default 30 min). On timeout, ask the operator again
  (abort/wait/steal).
- **Steal.** Ask for a free-text reason (default: `"operator initiated steal"`),
  then call:

  ```bash
  curl -fsS -X POST "$COORD_HTTP_URL/coord/claims/steal" \
    -H "Content-Type: application/json" \
    -d "$(cat <<'EOF'
  {
    "kind": "phase",
    "resource_key": "plan:<plan-stem>:phase:<n>",
    "machine_id": "<machine_id>",
    "reason": "<reason>"
  }
  EOF
  )"
  ```

  On success, retry `/claims/acquire` — it should return `"claimed"`.
  On 403 (not admin AND not originator), surface the error and ask
  again (abort/wait — steal is not available). The coord side emits
  `events.coord.claim.stolen.machine.<displaced_machine_id>` so the
  displaced agent's runner will surface a stolen-claim banner.

#### Claim release on phase completion

After each phase agent reports — whether success OR failure — **first drop
the row from the heartbeat ledger**, so the loop stops renewing a phase key
this run is finished with:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh remove \
  --ledger "$CLAIM_LEDGER" --kind phase --key "plan:<plan-stem>:phase:<n>"
```

Then release the claim:

```bash
curl -fsS -X POST "$COORD_HTTP_URL/claims/release" \
  -H "Content-Type: application/json" \
  -d "$(cat <<EOF
{
  "kind": "phase",
  "resource_key": "plan:<plan-stem>:phase:<n>",
  "machine_id": "<machine_id>",
  "agent_session_id": "$AGENT_SESSION_ID"
}
EOF
)"
```

Release MUST carry the SAME `agent_session_id` used at acquire — the
owner token is the match key, so a release that omits it (or sends a
different session) will not match a session-scoped claim and returns
`"not_held"` instead of `"released"`. (Omit the line if `$AGENT_SESSION_ID`
is empty, exactly as at acquire.) The same applies to any
`/claims/heartbeat` the spawned phase agent sends — it must reuse the
inherited `$AGENT_SESSION_ID`.

The release endpoint is idempotent, but **`"not_held"` is evidence the claim
LAPSED, not a clean no-op** — it used to be the expected answer for any phase
running past its TTL, because nothing heartbeated. With the ledger loop above
running, it no longer is: reaching it means the loop died, the claim was
stolen, the row lapsed (marked terminal — `status` exit 7, or 4 once no
renewable row is left), or the row was never added. Report it, and read
`bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh status --ledger "$CLAIM_LEDGER"` to say
since when. Treat release as
try/finally semantics: release MUST fire even on phase-agent failure,
even on `/implement-plan` skill abort. If the operator chose Abort in
the conflict-resolution flow, release every claim this session already
acquired for earlier phases before exiting.

Phase claims have a 7200s (2 hour) default TTL per `qontinui-coord/crates/coord/src/claims.rs` `default_ttl_for` (`ClaimKind::Phase => 7200`).

**This skill DOES auto-heartbeat between phase launches.** The ledger loop
started at Step 0.48 (`scripts/coord-claim-heartbeat.sh start`) covers every
row added to `$CLAIM_LEDGER` — the plan reserve and each phase claim alike —
re-heartbeating each row when it falls due, every min(max(its own TTL/3,
60 s), TTL/2), which for a 7200 s phase claim is one request per 2400 s.
The spawned phase
agent does not need to heartbeat its own claim, and a phase running longer
than 2 hours is no longer a special case. The loop replays the owner token
on every request; a hand heartbeat must too, or it will not match: coord
answers `stolen` and names your OWN machine and session as the holder, since
you are still the stored owner, and the claim ages out unrenewed. A token
mismatch is never `not_held` on this door. An EXPIRED claim is: a current coord
(qontinui/qontinui-coord#2206, deployed) answers `not_held`, while one predating
#2206 answered `stolen` with `current_holder: null`. The loop records either as
`lapsed`.

**Read `status` at every phase boundary.** The loop can die — a killed pid, a
box that slept. A single `stolen` or `lapsed` row no longer ends it: that row
is marked terminal and the loop keeps renewing the others. So before
launching the NEXT phase, run:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh status --ledger "$CLAIM_LEDGER"
```

`TRANSFERRED` (12) and `TRANSFER_UNKNOWN` (13) are an exception to what follows,
and they outrank every verdict below: `/resume-foreign` handed (or, on 13, may
have handed) this ledger's claims to a
successor session, so this run's work now belongs to that session. **Stop** —
do not re-acquire, re-`add` or `start` (that would set this run against its
successor), and report the successor the verdict line names.

`LIVE` (exit 0) is the only verdict that means the claims are held. `STALE`
(3), `DEAD` (4), `STOLEN` (5), `LAPSED` (7), `EMPTY` (8), `MAX_RUNTIME` (9
— the loop ended on its own runtime bound, not a coord verdict) and
`OWNER_GONE` (11 — the loop released everything; Step 0.5's implement→ship net
has fired, so follow its "reads `OWNER_GONE`" paragraph) each
mean the claim is **UNKNOWN, not held** (`STALE` usually self-heals on the next
beat; re-acquiring anyway is harmless — a held claim answers `renewed`)
— re-`acquire` the affected key, re-`add` it with `--ttl` set to the new
response's `ttl_seconds` (a terminal row is renewed again only once `add`
overwrites it), then run `start` (idempotent — `already-running` when the loop
lives — and required whenever the loop has ended (`DEAD`, `MAX_RUNTIME`, or
`STOLEN` with no live pid), since a ledger with no renewable row ends the loop),
then re-read
`status` and require `LIVE` before launching, treat a foreign `held` on
the re-acquire as the conflict flow above, and **say in the report which
verdict you saw and what you re-acquired**. Silence here is the
`silent-empty-is-unknown` failure: a dead loop looks exactly like a healthy
one to anything that does not ask.

**A `DEAD` loop may have been killed with its pane, and then the net may
already have fired.** `status` prints a `launch: posture=…` line for the loop
`start` last launched. Anything but `posture=scope` dies when its pane's systemd
scope is torn down (an account migration, a closed tab), and `<ledger>.alert`
`TERMINATED` records a trapped TERM from outside. In that case the plan reserve
may already have expired, and Step 0.5's implement→ship net may already have
dispatched a duplicate. So after re-acquiring, read
`coord_gate_list {work_unit_id}` for that net. If it has cleared or dispatched,
arm a fresh one exactly as Step 0.5 does, and say so in the report.

#### `/loop` gap (documented limitation)

`/loop` is built into Claude Code itself, NOT a user-editable slash
command in `~/.claude/skills/` or `.claude/commands/`. As of 2026-05-18
there is no way to inject this pre-flight into `/loop`-spawned phase
agents from the skill layer. Operators using `/loop` for plan-phase work
should either:

- Manually pre-flight via the same `curl` shape above before invoking
  `/loop`, and release on completion, OR
- Wait for a future Claude Code update that exposes `/loop` as an
  editable skill or adds a pre-flight hook mechanism, OR
- Use `/implement-plan` directly for plan-phase work (this skill is the
  canonical plan-driven entrypoint and IS pre-flight-coordinated).

The runner-side spawn flow (Phase 3 of the agent-spawn-coordination
plan) covers Tauri-IDE-initiated spawns through the same `/claims/acquire`
gate; `/loop` is the remaining un-coordinated entrypoint.

### Step 0.6.5: Publish activity to `coord.device_status`

After acquiring the phase claim, UPSERT a status row so the operator
dashboard's live "current activity" tile reflects what this agent is
doing right now. This is the read-side of Phase 1.1 + 1.3 of plan
`2026-05-21-coordination-improvements.md` — Phase 1.1 added the
`tenant_id` column on `coord.device_status`; Phase 1.3 wires the
dashboard's `MachineCard` to poll/subscribe `GET /coord/status?tenant_id=…`.
This step fills the rows the dashboard renders.

The UPSERT is keyed on `(device_id, tenant_id)`, so there is one row per
machine and tenant (coord falls back to `device_id` alone only against a
database without that composite key).
That's the correct shape — only one task can be "current" per row at a
time. The row's typed columns are `current_task`,
`current_repo`, `current_branch` and `free_text`; this skill never
writes `free_text`, so it never needs to clear it. Once coord keeps
omitted fields (plan
`2026-11-27-coord-status-upsert-blanks-omitted-typed-columns` Phase 4),
a post is a per-field write, not an overwrite: a typed field it omits
is left as stored, and only an explicit JSON `null` clears it. Until
then an omitted field is cleared. So every post below sends the three it
writes, as a value or as `null`, which is correct either way. If a skill
crashes without clearing, coord clears a typed column about an hour after
its last write.

**Skip-and-warn for non-coord environments.** Mirrors Step 0.6 — if
`device_id` is not resolvable (env `QONTINUI_MACHINE_ID` unset AND
`~/.qontinui/machine.json` missing or unreadable), emit a single-line
warning and proceed. Status publication is observability, not gating.

**Failure handling.** Any non-2xx response to the POST is logged as a
single-line warning (`⚠️ coord status publish failed: <status> <body>`)
and the skill continues. NEVER abort the implement-plan chain on a
status publication error — the dashboard tile is observability, not
a gate.

#### Resolution chain (same identity sources as Step 0.48)

1. **`device_id`.** Already resolved at Step 0.48 — env `QONTINUI_MACHINE_ID`
   first, else `~/.qontinui/machine.json` parsed for `"device_id"` (the
   canonical name post-unified-devices) with `"machine_id"` as the legacy
   fallback. Reuse that UUID; do not re-resolve. The coord wire-field name is
   `device_id` on THIS route and `machine_id` on `/claims/*` — same UUID, two
   field names, neither following the local key it came from.
2. **`current_repo`.** The MAIN repo's directory name, resolved from the
   worktree the skill is executing in —
   `basename "$(dirname "$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)")"`.
   NOT `basename` of `git rev-parse --show-toplevel`: from a linked git
   worktree that returns the WORKTREE's own directory name
   (`myrepo-wt-pr161-followup`, `myrepo-wt-lna`), so the
   dashboard tile groups this session under a repo that does not exist —
   and sessions run under `QONTINUI_AGENT_WORKTREE_MODE=1`, so that is the
   common path, not an edge case. `--git-common-dir` resolves to the main
   checkout's `.git` from a worktree and from the canonical checkout alike,
   and `--path-format=absolute` (git >= 2.31) keeps it from returning a
   relative `.git`. **If it prints nothing or `.`** — not a git tree — send
   `"current_repo": null` rather than what the expression then evaluates to
   (the parent directory's name, a wrong-but-plausible repo). Never omit the
   field: once coord keeps omitted fields, an omitted one keeps the PREVIOUS
   task's repo beside this one. (Inside a git submodule it yields `modules`;
   no submodules exist here.)
3. **`current_branch`.** `git symbolic-ref --short HEAD` from the same
   worktree. If it fails (a detached HEAD, or not a git tree), send
   `"current_branch": null`, for the same reason.
4. **`tenant_id`.** Env `QONTINUI_TENANT_ID` if set; otherwise omit
   the field entirely (coord then uses the device's sole binding, else its legacy
   `coord.devices.tenant_id` pointer; a `tenant_id` the device is not
   bound to is refused 422 `tenant_not_bound`).
5. **Coord HTTP base.** Env `COORD_HTTP_URL` first. Else
   `https://coord.qontinui.io` — same as Step 0.6.

#### Initial UPSERT (after the first phase claim acquires)

For the FIRST phase claim of this skill invocation, after the
`/claims/acquire` returned `"claimed"` or `"renewed"`, issue:

```bash
curl -fsS -X POST "$COORD_HTTP_URL/coord/status" \
  -H "Content-Type: application/json" \
  -d "$(cat <<EOF
{
  "device_id": "<device_id>",
  "current_task": "implement-plan: <plan-stem>",
  "current_repo": "<repo basename>",
  "current_branch": "<branch name>",
  "tenant_id": "<QONTINUI_TENANT_ID, omit field entirely if unset>",
  "details": {"phase": "<n>/<total>"}
}
EOF
)"
```

`<n>/<total>` reflects the FIRST phase number being launched and the
plan's total phase count from Step 0's checklist (e.g. `"1/14"`).

#### Phase-launch UPSERT (before each subsequent phase agent)

In Step 1, immediately BEFORE launching each phase agent (after that
phase's `/claims/acquire`), issue the same POST with `details.phase`
updated to that phase's `n/total`:

```bash
curl -fsS -X POST "$COORD_HTTP_URL/coord/status" \
  -H "Content-Type: application/json" \
  -d "$(cat <<EOF
{
  "device_id": "<device_id>",
  "current_task": "implement-plan: <plan-stem>",
  "current_repo": "<repo basename>",
  "current_branch": "<branch name>",
  "tenant_id": "<QONTINUI_TENANT_ID, omit field entirely if unset>",
  "details": {"phase": "<n>/<total>"}
}
EOF
)"
```

For parallel phase launches, fire one UPSERT per phase sequentially
just before each Agent call — the rows overwrite each other quickly,
but the "most recent" task is what the dashboard tile shows, and
that's the right semantic for a single-machine fan-out.

#### Final UPSERT — clear on completion (Step 6)

When Step 6 (SHIPPED stamp, in place) completes successfully, POST one
final upsert that clears `current_task`, `current_repo` and
`current_branch` so the dashboard tile stops showing this plan as
in-flight:

```bash
curl -fsS -X POST "$COORD_HTTP_URL/coord/status" \
  -H "Content-Type: application/json" \
  -d "$(cat <<EOF
{
  "device_id": "<device_id>",
  "current_task": null,
  "current_repo": null,
  "current_branch": null,
  "tenant_id": "<QONTINUI_TENANT_ID, omit field entirely if unset>",
  "details": {"phase": null}
}
EOF
)"
```

**The three typed fields this skill writes go as `null`, not their
values.** Re-sending `current_repo` and `current_branch` would keep a
finished task's repo and branch on the row, where coord's `repo_pull`
timing reads `current_repo` as a session still active on that repo. **`tenant_id` as the initial post
sent it:** without it coord resolves the tenant itself, and on a device
bound to more than one tenant that can be a different row from the one
this run wrote.

**The trade-off this clear makes.** It is unconditional, so if another
session of this tenant on this device posted after this run, the clear
nulls that session's later task too (on a database without the composite
key, any tenant's session on the device). Not clearing would instead
leave this run's finished task on the row for up to about an hour
(until coord keeps omitted fields, the next post to the row clears it
sooner). A coord-side conditional clear (null a column only while it
still holds this run's value) would remove the trade-off; until coord
offers one, this run clears.

**`"phase": null`, not `{}` — `details` is a per-key merge.** coord merges
`details` per top-level key: a writer owns only the keys it sends, and a key sent
as JSON `null` is removed. So `"details": {}` changes NOTHING (once coord's
per-key merge is serving; before that, details is replaced wholesale) — it would
leave this run's `phase` on the row indefinitely — and it must never be used to
"clear" (it cannot erase the runner's own `coord_credential` /
`wedge_incidents` / `capability` keys either, which is the point of the merge; plan
`2026-09-20-the-second-ratchet-domain-is-operations-and-its-cost-is-compared-to-the-first`
Phase 5). Never send `_coord_received_at`: it is coord's reserved receipt-stamp key
and a post carrying it is refused 400.

If the skill aborts before Step 6 (e.g. operator chose Abort in the
Step 0.6 conflict-resolution flow, or a phase agent fails fatally),
fire this clearing POST best-effort alongside the `/claims/release`
calls in the same try/finally. If even that fails, coord clears a
typed column about an hour after its last write.

#### `/loop` activity-publication gap

The same `/loop` limitation from Step 0.6 applies here: `/loop` has no
hook surface, so a `/loop`-spawned chain can't auto-publish its
activity. Operators driving plan-phase work via `/loop` should either
manually POST the same `/coord/status` shape above before invoking
`/loop` and clear it on completion, OR use `/implement-plan` directly
(this skill is status-instrumented end-to-end).

### Step 0.7: UI Bridge wire-through pre-flight

Before launching phase agents, scan the plan and the touched-files list for any of the SDK files below; if matched, include the reminder block in the agent prompt so the agent knows the SDK change has parallel runner layers it must wire through.

> **UI Bridge wire-through reminder.** If your changes touch any of:
> - `ui-bridge/packages/ui-bridge/src/server/handlers.ts`
> - `ui-bridge/packages/ui-bridge/src/server/types.ts` (especially `UI_BRIDGE_ROUTES`)
> - `ui-bridge/packages/ui-bridge/src/server/relay-handlers.ts`
> - `ui-bridge/packages/ui-bridge/src/react/commandHandlers.ts`
>
> …the change MUST also be wired through the runner's three parallel layers, or it will silently 404 / drop fields against a live runner:
> 1. **Direct HTTP handlers** in `qontinui-runner/src-tauri/src/mcp/ui_bridge/<family>.rs`. Register in the family's `routes()` AND `route_entries()` (per-family static manifest concatenated by `mod.rs::route_manifest()`).
> 2. **WS-transport outer wrappers** in `qontinui-runner/src-tauri/src/mcp/sdk_client.rs` for browser-based consumers under `/ui-bridge/sdk/*`.
> 3. **Frontend IPC bridge** in `qontinui-runner/src/hooks/ui-bridge-events/utils.ts` (and the family-specific `use*Events.ts` siblings) when the route depends on data only the React frontend has.
>
> Verify with: `cargo test manifest_matches_route_calls` (internal drift) AND `cargo test sdk_manifest_routes_are_exposed_by_runner` (SDK↔runner diff — Phase 2a). See `qontinui-runner/src-tauri/src/mcp/ui_bridge/CONTRACT.md` for the full per-route classification.
>
> For deeper assurance — query-param drops, field-stripping, status-code mismatches that the manifest diff can't see — run `pwsh qontinui-runner/scripts/contract-smoke.ps1` against a live dev supervisor, where your deployment runs one (on the maintainers' fleet, the supervisor on `127.0.0.1:9875`; it is a development-only process; without one this smoke cannot run, so the two `cargo test`s above are the whole verification and the report must say the smoke was not run). It spawns a temp runner, hits every `UI_BRIDGE_ROUTES` entry, asserts the three known shape contracts (`revealsAny=` filters, `scope` round-trips, `expect` returns 422 on timeout), and stops the runner cleanly. ~3-5 minutes; required if your changes alter response shape, query handling, or status-code mapping.

### Step 0.7.5: Semantic-resource reserve handshake (predict-then-reserve)

Before a phase agent **authors** a change to a known **shared semantic
resource** that cannot be mechanically re-pointed at land, it must reserve
that resource through coord first — so two concurrent sessions don't
hand-pick the same registry slot and fork `main`. This is the read-side of
the auto-reconcile + handshake layer (plan
`2026-06-02-coord-conflict-autoreconcile-and-agent-handshake`); it pairs
with the auto-rebase that re-points a loser when a fork *does* slip through.

**Migrations are NO LONGER mandatory-reserve** (plan
`2026-06-25-migration-ordering-land-time-repoint`). An alembic migration's
`down_revision` is a mechanical, conflict-free link that coord re-points to
the live merged head **at land time** (the land-time re-point engine), and
the `alembic-graph-pr.yml` CI check fails any PR that would fork the chain.
So a phase that authors a migration just chains off its **local head** and
pushes — no reserve-before-author handshake, no `down_revision` assignment,
no bind. `coord_migration_reserve` still exists as an **optional advisory**
call (returns a suggested `down_revision` + a "you're stacked behind #N"
heads-up); use it for the early signal if convenient, but it gates nothing.

**Mandatory-reserve scope.** A resource is mandatory-reserve iff coord has
a **registered `SemanticResource` grammar** for it AND it is NOT land-time
re-pointable. **Ask the registry — do not read a list here:**

```bash
curl -s "$COORD_HTTP_URL/coord/claims/semantic-resource-grammars"
```

Each entry carries `{class, key_shape, description, land_time_repointable}`,
and `mandatory_reserve` is that predicate evaluated — so a class becomes
mandatory the moment its grammar ships, with no edit to this file. The
reserve response echoes the same verdict under `grammar`.

> **This paragraph used to carry the list itself** — "Today that is exactly:
> the MCP tool registry", with enums and lockfiles called
> *tracked-but-not-yet-grammared* and therefore advisory — while also
> forbidding exactly such a hand-edited list. It could not do otherwise:
> **no `SemanticResource` grammar registry existed until 2026-08-25**
> (`git grep grammar -- crates/coord/src` found only `hot_file_grammars`,
> the unrelated merge-conflict file grammars). The classes lived in prose in
> a doc comment, in the tool description, and in a reject-list predicate. So
> "the registry is the single source of truth" named something unbuilt, and
> every mandatory-vs-advisory claim resting on it was UNKNOWN rather than
> false. The registry is now real and is the answer.

Registered today: `mcp-tool-registry` (`mcp-tool-registry:<mount>` — a
colliding tool slot cannot be re-pointed at merge, so pre-authoring
reservation is the only fork-prevention available), `enum`, `lockfile`,
`plan` (`plan:<plan-stem>` — see Step 0.48), and `migration-head`, which is
registered *and* land-time re-pointable, hence **not** mandatory and
additionally refused by reserve. Treat that sentence as a convenience gloss
with a shelf life; the route above is authoritative.

**Scan + inject.** Before launching each phase agent (alongside the
Step 0.7 UI-Bridge scan), check whether the phase's touched-files /
description authors a mandatory-reserve resource (the MCP tool registry /
enum / lockfile classes — NOT migrations). If so, include this block in the
agent prompt:

> **Reserve-before-author handshake.** Before you author this change,
> reserve the resource over MCP — the call differs by resource class:
>
> **Migration (alembic): NO reserve needed.** Just author your migration
> with `down_revision` = your **local** alembic head and push. coord
> re-points the `down_revision` to the live merged head at LAND time (the
> land-time re-point engine), and `alembic-graph-pr.yml` CI fails any PR
> that would fork the chain — those are the fork-prevention authority, not a
> reservation. OPTIONAL early signal only: `coord_migration_reserve(repo, revision)`
> (HTTP: `POST $COORD_HTTP_URL/coord/migrations/reserve`) returns an advisory
> suggested `down_revision` + queue position ("stacked behind #N") — handy to
> know if a sibling is in flight, but it binds nothing, expires nothing, and
> you never need to act on it. (The old `kind=alembic_revision` claim returns
> 410; the bind/withdraw flow is gone.)
> **Do NOT add a `coord:stacked-on` / `coord:upstream-of` label to order a
> migration stack.** coord derives the serialization edge
> (`EdgeKind::StackedOn`, `dep_graph.rs` `predict_migration_stacks`) from the
> `down_revision` chain automatically — the `down_revision` link IS the
> ordering. A hand-added label is redundant noise (and was a historical
> stale-block source); reserve `coord:stacked-on` / `coord:upstream-of` for
> genuine *code* stacks — one PR's source depends on another's, with no shared
> migration.
>
> **Tool registry / enum / lockfile:** call
> **`coord_reserve_resource(kind, name)`** — `kind` is the lowercase-kebab
> class (`mcp-tool-registry`, `enum`, `lockfile`); `name` is the instance
> (e.g. the mount `phase11`). coord keys a `semantic_resource` claim on
> `<kind>:<name>`. Give any `curl` fallback for this reserve
> **`--max-time 120`**, for the same reason Step 0.48 states: a budget under the
> reserve's cold cost turns a healthy coord into a fail-closed abort, and the
> MCP arm's own budget is not settable from a skill file.
>
> **Branch on the `coord_reserve_resource` result (tool-registry / enum /
> lockfile):**
> - **`Granted`** / **`claimed`** → you hold the reservation; proceed to author.
>   (Reserve answers **exclusion only** now — there is no `forking_siblings`
>   field to check here either; see the next bullet.)
> - **`renewed`** → your owner token already held it and coord extended it —
>   proceed to author, but whoever reserved it first owns the release. Read
>   the result's `owner_scope`: `"session"` means the owner token is your
>   verified session, so this `renewed` is yours. `"device"` — or no
>   `owner_scope` at all, on a coord predating qontinui-coord#2697 — means the
>   token is the bare DEVICE and this also answers a second session on the same
>   box; then, if you did not reserve this key earlier in THIS session, treat
>   `renewed` as `held` by a same-box peer and coordinate.
> - **`Held { holder }`** → another agent owns it. **Do NOT hand-pick a
>   value.** Wait for release (poll `coord_claim_check`) or coordinate with
>   the holder, then re-reserve.
> - **`ForkRisk { siblings }` / `forking_siblings` — no longer returned.** The
>   same collision scan was moved off the synchronous reserve path for every
>   `semantic_resource` class, not just `plan` (plan
>   `2026-08-26-mandatory-plan-reserve-cold-cost-trips-its-own-fail-closed-arm`
>   Phase 2). Do not branch on an outcome that can no longer fire. If you want
>   to know whether sibling PRs are racing this resource, ask
>   **`coord_predict_resource_collisions`** explicitly BEFORE picking a value —
>   and when it names siblings, do **not** pick a value off the old head: chain
>   off the current head or coordinate with them, so you don't author the fork.
>
> For the tool-registry path, heartbeat (`coord_claim_heartbeat`) if
> authoring takes a while; release (`coord_claim_release`) once your commit
> that claims the slot lands. (Migrations need none of this — there is no
> reservation lifecycle; land-time re-point handles chain order.)

The semantic-resource tools live on coord's `phase11` MCP mount
(`coord_claim_acquire/heartbeat/release/check`, `coord_reserve_resource`);
the advisory migration tools are `coord_migration_reserve` (optional early
signal) and `coord_migration_queue` (read the advisory queue) — the
`_bind_pr` / `_withdraw` tools were retired with the bind gate. If a phase
agent has no MCP access to coord, fall back to the HTTP API: the optional
migration advisory is `POST $COORD_HTTP_URL/coord/migrations/reserve`
(returns a suggested `down_revision`); other semantic resources use
`POST $COORD_HTTP_URL/claims/acquire` with
`kind: "semantic_resource", resource_key: "<class>:<name>"`.

**Skip-and-warn for non-coord environments.** Mirrors Step 0.6 — if no
`machine_id` / coord base is resolvable, emit a single-line warning
(`⚠️ reserve handshake skipped: no coord available`) and let the phase
proceed without a reservation. The reserve is coordination, not a hard
gate (the CI gate + auto-rebase are the backstops); never block authoring
on a reserve failure.

### Step 0.7.6: Edit-effect loop wire-through (predict → gate → verify)

Include this block in EVERY phase agent's prompt — it wires the phase
agent into coord's edit-effect D3 loop (plan
`2026-06-05-edit-effect-loop-adoption`). The gate is advisory: it never
blocks a phase, it informs the coordinator's decision.

> **Edit-effect loop — predict, gate, verify.** Run coord's edit-effect
> loop around your edits. Every call is **best-effort**: a failed or
> unreachable coord NEVER blocks the phase — warn once and proceed.
> `COORD_HTTP_URL` overrides the base (default `https://coord.qontinui.io`).
>
> **1. Pre-edit (after worktree allocation, before the first `Edit`):**
> call predict-and-check with `{repo: "<repo basename>", paths: <the
> phase's planned touched files>, head_sha: "<git rev-parse HEAD in the
> worktree>", declared_globs: <plan/work-plan globs when present>,
> declared_intent: "<plan-stem>: <phase title>"}`.
> - **MCP (preferred):** `coord_edit_predict_and_check(<same JSON>)`.
> - **HTTP fallback (universal):** `curl -fsS -X POST
>   "$COORD_HTTP_URL/coord/edits/predict-and-check" -H "Content-Type:
>   application/json" -d '<same JSON>'`.
>
> **2. Branch on the response envelope** (`{predicted_effect, resolution,
> risk_factors}`). Read `resolution.action`: anything that is **not**
> explicitly `escalate` (e.g. `proceed`) → continue silently. On
> `escalate` → list the `risk_factors` strings; proceed only when EVERY
> factor is blast-radius-shaped AND the plan's file inventory explicitly
> scopes that many files. Otherwise STOP and report the factors verbatim
> to the coordinator in your phase report — the coordinator applies the
> decision framework (the gate creates no `agent_questions` row; you
> never ask the operator directly).
>
> **3. Post-edit verify (after the phase commit):** call verify with
> `{repo, paths: <files actually touched>, head_sha: "<the new commit
> sha>", tests_predicted: <the predict response's `detail.affected_tests`,
> when present>}` — MCP `coord_edit_verify(<JSON>)`, or the HTTP door,
> which **requires a credential** once coord takes the tenant and machine
> from the verified principal (plan
> `2026-10-31-edit-verify-claim-overlap-reads-a-truncated-scan-as-no-overlap`
> Phase 2; until that lands an anonymous POST still answers, but use the
> credentialed form either way). Present a device JWT staged in a private
> tempfile, never on argv:
>
> ```bash
> JWT="${COORD_DEVICE_JWT:-}"
> [ -n "$JWT" ] || JWT=$(cat "$HOME/.qontinui/coord-device-jwt" 2>/dev/null)
> if [ -n "$JWT" ]; then
>   ( HDR=$(mktemp); trap 'rm -f "$HDR"' EXIT
>     printf 'Authorization: Bearer %s\n' "$JWT" > "$HDR"
>     curl -fsS -X POST "${COORD_HTTP_URL:-https://coord.qontinui.io}/coord/edits/verify" \
>       -H @"$HDR" -H 'Content-Type: application/json' -d '<same JSON>' )
> else
>   echo "edit-verify SKIPPED: no device credential"
> fi
> ```
>
> The file token lives about 4 h, so refresh it first with your deployment's
> device-credential refresher where one exists. `$COORD_DEVICE_JWT` is read
> first and the file is the fallback; nothing here checks either token's
> expiry. A `401`/`403` (an expired token, or a credential coord does not
> admit as a fleet principal, such as an `/agents/allocate` token) or no
> credential at all means verify was **skipped**: say so in your phase report,
> never read it as a clean verify. The predict door stays anonymous. Record the composed
> outcome (`composed_outcome` + the per-subspace summary) in your phase
> report. A `Contradiction`/`Failure` composed outcome is a phase-report
> **red flag**, NOT an automatic revert.

### Step 0.7.7: Subagent stall contract

Include this block in EVERY phase agent's prompt — it is the prompt-side
half of the subagent stall watchdog (plan
`2026-07-03-subagent-stall-watchdog`). The observed failure class it kills:
an agent backgrounds a long build, ends its turn "awaiting notification,"
the wake-up never fires, and the finished work sits uncollected.

> **Stall contract — never wait passively, always resume idempotently,
> check in when you can.**
>
> **1. Never end a turn purely "awaiting notification."** Any
> backgrounded or long-running step (builds, test runs) gets a
> work-type-appropriate fallback: re-check completion evidence (build
> artifacts, process state, output files) on a bounded timer and proceed
> on evidence. Completion notifications are an optimization, never a
> guarantee — the wake-up channel is at-most-once.
>
> **2. Idempotent resume.** On any nudge / system-reminder wake, FIRST
> re-check whether the awaited work already finished (evidence over
> memory), collect the result, and continue — never restart completed
> work.
>
> **3. Final report, not a progress note.** Your LAST message must begin
> with the sentinel line `FINAL-REPORT label=<your label> status=<STATUS>` —
> first line, plain text, nothing before it. Anything else is read as a
> progress note and you are resumed (by `SendMessage`, or from your checkpoint
> when your transcript is unreachable). If you end a turn
> waiting on an external event, hold a live watcher and name it in your
> checkpoint's `blocked_on.watcher`, or say there that you hold none.
>
> **4. Check in.** When a `coord_expectation_checkin` MCP tool is
> available in the session AND your prompt carries an `expectation_id`,
> call `coord_expectation_checkin(expectation_id, progress_seq=<bumped>)`
> at each phase boundary. `progress_seq` is any monotonically increasing
> number of your choosing (phases completed, files edited — anything that
> only goes up); a higher value resets the supervision ladder and pushes
> your deadline out. Any `status_ask` message you receive MUST be answered
> via the same call (bump `progress_seq`, optionally add a one-line
> `note`). If the tool or the `expectation_id` is absent, skip silently
> (fail-soft) — never block phase work on it.
>
> **4. Checkpoint.** You hold a worktree and will commit on a branch, so you
> are in the population that must checkpoint. After each MATERIAL step —
> the claim, each commit, each push, each PR opened, each gate registered —
> rewrite your checkpoint (label = `<plan-stem>--phase-<n>`; the label is a
> FILENAME on every platform, so not the claim key's `:` form):
>
> ```bash
> cat <<'JSON' | bash <workspace-root>/qontinui-claude-config/scripts/agent-checkpoint.sh write --label <label>
> {"assignment": "...", "position": "what I just finished / what I am about to do",
>  "artifacts": {"worktrees": [], "branches": [], "prs": [], "plans": []},
>  "verified": [], "next_action": "the single next step, executable by a stranger",
>  "blocked_on": null}
> JSON
> ```
>
> It is the only position GUARANTEED to survive a provider-limit kill (a `429`,
> "You've reached your Fable limit"): your transcript stays on disk, but a
> coordinator that is not your parent session — or is on another account —
> cannot resume it, and is then left with repo archaeology, which records what
> you DID and never what you were ABOUT TO DO. `knowledge-base/qontinui-specific/agent-checkpoints.md`.

**The coordinator's half of rule 4.** On EVERY phase-agent notification —
`failed` AND `completed` — read that agent's checkpoint BEFORE deciding
anything (`agent-checkpoint.sh read --label <label>`). A provider-limit
`failed` is not a verdict on the phase: once the limit has lifted (or this
session was migrated to a fresh account — after a migration on a runner without
plan `2026-10-12-account-migration-leaves-subagent-transcripts-behind` Phase 1,
copy `<sid>/subagents/` across first), `SendMessage` the same agent id first (the
transcript survives the kill), re-acquiring the phase claim (Step 0.6) before
you do, and only on `No transcript found` re-spawn with the checkpoint passed
back verbatim. A `SendMessage` resume and a booked resume gate are mutually
exclusive: cancel a booked `resume_gate_id`'s still-armed continuation first, and if you
cannot, the gate owns the resume (the recovery ladder in
`knowledge-base/qontinui-specific/agent-checkpoints.md`). If the message states a reset time, do not re-spawn into the
limit: register a coord `time_elapsed` gate for it via `/gate` (convert the
stated time against the zone the message names, never the box's), then
`annotate` the checkpoint with `--key resume_gate_id` so a second kill does
not double-book — and read `annotations.resume_gate_id` back (a
`rate-limit-reset.sh schedule` booking records the same key itself; a
top-level `resume_gate_id` is only a pre-2026-10-12 script booking), verifying
the gate's continuation is still armed, before booking another. Book it on every such kill
unless you resume now (just migrated to a fresh account); if you are still
alive at the reset, cancel it, then `SendMessage`. Put the checkpoint
reference (`--session <this session id> --label <label>`) on the hint's
`Tried:` line, or the continuation starts at archaeology.
The `schedule` recipe further down this step automates the conversion (the plan's Phase 2,
shipped). Exit `4` from
the read is UNKNOWN, not "nothing was done" —
fall back to inspection and say so. `status: completed` whose result is a
progress note rather than the structured summary is evidence the PROCESS
ended, not that the phase finished; treat it as unfinished.

### Step 0.8: Coordinator mode (when the plan scope is too large)

If you complained earlier that the plan scope is too large to implement directly,
**do not stop or hand back to the operator**. The main session pivots into
coordinator mode and ships the plan by orchestrating subagents. The coordinator
never writes feature code itself — its job is to spawn, review, decide, and
unblock.

#### Coordinator responsibilities

**Effort and ultracode for every Agent this section launches, follow-up
agents and re-spawns included:** read `agent_playbook/spawn-effort-profiles`
(`/policy get agent_playbook spawn-effort-profiles`, in the tenant that owns
the repo) and apply it. This file sets no level.

1. **Spawn.** For each phase (and, within a phase, each independently-buildable
   chunk if the phase itself is too large for one agent), launch an Agent with
   a self-contained prompt — full phase description from the plan, file paths,
   relevant context, and explicit instructions to implement fully (no stubs /
   TODOs), run type checks + lints, fix what it finds, and report a structured
   summary (files changed, decisions made, issues hit + how resolved, any
   remaining concerns). Launch independent phases / chunks in parallel via
   multiple Agent tool calls in a single message. Every spawned agent
   prompt MUST also contain the Step 0.7.7 stall-contract block (no
   passive waits, idempotent resume, fail-soft check-in) — the coordinator
   is the enforcement point for prompts it authors. At spawn time, if a
   `coord_expectation_register` MCP tool is available, call it once per
   spawned agent to register what you delegated:
   `coord_expectation_register(expected_kind='checkin_only',
   phase='<phase name>', note='<one line: what was delegated>')` — or
   `expected_kind='commit_on_branch'` with `expected_ref={repo, branch}`
   when the phase is expected to produce commits on a known branch. Keep
   the returned `expectation_id` and pass it to the phase agent in its
   prompt (its Step 0.7.7 check-ins reference it); when you collect that
   agent's result, call `coord_expectation_close(expectation_id)`
   (`status='met'` by default, `'cancelled'` if the phase was abandoned).
   If the tool is absent, skip silently — never block a spawn on it.
2. **Review.** When each agent returns, read its summary critically. Spot-check
   the actual diff with `git diff` / `Read` — don't trust the summary alone
   (see [[feedback_verify_function_exists_before_trusting_stamp]]). Confirm:
   the phase contract is met, no stubs were left behind, types/lints pass, no
   half-finished abstractions, no backward-compat shims, no dead code, no
   feature flags hiding incomplete work.
3. **Decide autonomously.** When an agent surfaces an ambiguity, conflict, or
   judgment call ("two ways to wire this — should I do A or B?"), DO NOT bounce
   it back to the operator. Resolve it using the decision framework below and
   issue the agent (or a follow-up agent) a concrete instruction. The operator
   asked for a coordinated implementation, not a stream of questions.
4. **Fix.** If an agent's output is wrong, incomplete, or violates the
   framework, fix it — either by editing directly in the main context (for
   small mechanical issues) or by spawning a follow-up agent with explicit
   instructions on what to change and why. Never accept "good enough" output
   that the framework would reject.
5. **Integrate.** After each wave of parallel agents, do a cross-phase
   integration pass in the main context: verify imports/exports line up,
   shared types are consistent across boundaries, no two agents introduced
   conflicting abstractions for the same concept. Reconcile divergences via
   direct edit or a targeted follow-up agent.

#### Decision framework

When weighing options as the coordinator — whether resolving an agent's
ambiguity, choosing between two implementation paths, or deciding whether to
accept an agent's output — optimize against these priorities, in order:

1. **Powerful features.** Prefer the option that unlocks more capability or
   composes better with planned future work. A more powerful primitive beats
   a narrower one even if the narrower one is "enough for now."
2. **Scalability.** Prefer the option that holds up as data volume, user
   count, concurrency, or call-site count grows. Reject choices that look
   fine at current scale but have a known cliff.
3. **Robustness.** Prefer the option that fails predictably, surfaces errors
   clearly, and recovers cleanly. Bias toward explicit invariants, structured
   errors, and verification at boundaries.
4. **Clean code.** Prefer the option that future readers will understand
   without archeology — clear names, focused functions, minimal indirection,
   no dead branches, no comments explaining what the code already says.

**Explicitly NOT factors:** programming effort (your time / token budget /
agent count is not a constraint here — ship the right thing), backward
compatibility (per CLAUDE.md, breaking changes are expected; delete-over-
deprecate; refactor fearlessly).

When two options tie on priorities 1–4, pick the one that leaves less
follow-up work for the next plan. If you genuinely cannot decide after
applying the framework, pick the option you'd defend in a code review and
note the trade-off in the phase commit message — do not stall the chain
asking the operator. (If priority-unresolvable decisions recur, propose
expanding the priority sets at wrap-up.)

#### Implementation priorities (execution)

The engineering priorities above — with the UX gates for user-facing
surfaces (memory: `ux-priorities-alongside-engineering`) — decide **what**
to build. A third orthogonal set, the **implementation priorities** (memory:
`implementation-priorities`), decides **how and when** the coordinator
executes, in order:

1. **Verified throughput.** Ship the most work that is built AND verified
   this session; unverified volume counts as zero. Verification is tiered
   by consumer: user-facing → goal observed on the page; consumer-free
   infra → green CI + the documented autonomous checks (CI still running
   at close is not waited for: report the local checks reached and gate
   the PR). Delegate the
   majority of the work to subagents to conserve coordinator context.
2. **Early risk retirement.** Sequence waves most-falsifiable-first — run
   the probe that can kill an assumption before the builds that depend on
   it.
3. **Autonomy with checks.** Proceed on checks, not permission. Merge,
   production deploy, migration, new security surfaces, cross-repo scope
   growth, and spend are all autonomous when their documented checks pass
   (no-live-users era; merge = no-reap + serialize, deploy = no-users,
   migrate = single head).
4. **Momentum through re-planning.** A falsified plan assumption never
   halts the session — see the escalation rules below.

#### When to escalate to the operator anyway

The coordinator is autonomous but not unconditional. Per the implementation
priorities, exactly two things justify an `AskUserQuestion`:

- **Operator-resource needs** — something only the operator can physically
  do: start the primary runner, unlock a phone, complete an interactive
  login, add a payment method.
- **Oversize-plan handoff** — a re-planned or combined plan too large even
  for coordinator-style orchestration: author it, vet it with a subagent,
  then present it for a fresh session.

Everything that used to be escalation-worthy is resolved in-session:

- **Falsified premise or goal-changing finding** (e.g., "the feature already
  exists under a different name") — re-evaluate against the priority sets
  and select the new correct path automatically. If it fits the original
  plan, incorporate it and keep building; if bigger, author a new/combined
  plan, vet it with a subagent, and execute it coordinator-style; only the
  oversize case above goes to the operator.
- **Production deploys / migrations / new security surfaces** — autonomous
  when the documented checks pass (see implementation priority 3).
- **Questions no priority set breaks** — decide yourself; by definition it
  is not important enough for the operator to have an opinion on. If this
  recurs, propose expanding the priority sets at wrap-up.

Destructive git and the rest of CLAUDE.md's "executing actions with care"
list still get care — prefer the reversible path — but care means checks,
not questions.

Routine implementation choices — library selection, API shape, file layout,
error-handling strategy, test structure — are NOT escalation triggers. Decide
and move on.

### Step 1: Implement All Phases (using subagents)

> **Lane mode (`--lane`):** phase agents work in the lane worktree L2's lease names, not in an allocation of their own, and their prompt carries L3's instruction: every commit carries `Plan: <plan-stem> phases: <n>`; never push, rebase or open a PR. A wait that appears mid-plan, or the hold box expiring, is L6's eviction.

For each phase in the approved plan, **launch an Agent** (not a Skill call). The agent prompt must include:

1. The full phase description from the plan
2. The relevant file paths and context the agent needs
3. Instructions to: implement fully (no stubs/TODOs), run type checks/lints after, fix any issues found, and report what was changed
3a. The line `/implement-plan launched you; its Step 0.47 already read the repo intake (<verdict per repo>)`, so an agent that follows `/implement-phase` skips that skill's Part 0.0 rather than re-reading the intake mid-plan
4. Instructions to **never end a turn while a command of the agent's own is still running**. Run long commands (builds, test suites, the lint runner) in the foreground, under a `timeout` sized to the Bash tool's cap. A command that cannot finish under the cap (the full lint runner, a whole test suite) is split. Or it is run with `run_in_background` and polled within the SAME turn until its output file shows the `[exited with code N]` line. An agent that ends its turn "waiting" on its own background task or Monitor is not reliably woken when that task exits. While the task is live, the parent gets no completion notice either, so both sessions idle (dossier `subagent-waiting-on-own-background-task-never-woken`). If a phase agent still goes quiet, message it rather than wait; `/next-move` C1 step 2 says when that wait is owed work.

**Coord claim pre-flight (per Step 0.6).** Immediately BEFORE launching
the Agent for a given phase, run the Step 0.6 pre-flight for THAT phase
(`POST /claims/acquire` with `kind=phase, resource_key=plan:<stem>:phase:<n>`),
and `add` the acquired key to the heartbeat ledger per Step 0.6.
If `"held"`, resolve the conflict (abort/wait/steal) before proceeding to
the Agent launch. When launching phases in parallel, pre-flight each
phase's claim sequentially first (parallel acquires against distinct
resource keys are safe but easier to surface conflicts on linearly),
then launch the surviving phase Agents in parallel.

**Heartbeat status read at the phase boundary (per Step 0.6).** Before that
pre-flight — i.e. at every phase boundary, not once per run — read the ledger:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh status --ledger "$CLAIM_LEDGER"
```

`TRANSFERRED` (12) and `TRANSFER_UNKNOWN` (13) are an exception to what follows,
and they outrank every verdict below: `/resume-foreign` handed (or, on 13, may
have handed) this ledger's claims to a
successor session, so this run's work now belongs to that session. **Stop** —
do not re-acquire, re-`add` or `start` (that would set this run against its
successor), and report the successor the verdict line names.

`LIVE` (exit 0) is the only verdict under which the claims this run already
holds — the Step 0.48 plan reserve included — are actually held. `STALE` (3),
`DEAD` (4), `STOLEN` (5), `LAPSED` (7), `EMPTY` (8), `MAX_RUNTIME` (9 — the
loop ended on its own runtime bound, not a coord verdict) and
`OWNER_GONE` (11 — the implement→ship net has fired; Step 0.5 says what to do)
each mean
those claims
are **UNKNOWN** (`STALE` usually self-heals on the next beat; re-acquiring
anyway is harmless — a held claim answers `renewed`), so
**re-`acquire` every key the ledger lists before launching this phase**
(`kind=semantic_resource, plan:<stem>` and each live `kind=phase` row; on
`EMPTY`, every key this run acquired), handle a
foreign `held` through the Step 0.6 conflict flow, **re-`add` each re-acquired
key** with `--ttl` set to that response's `ttl_seconds` (a `stolen` or `lapsed`
row stays terminal until `add` overwrites it — `start` alone does not),
restart the loop with `start` (idempotent, and required whenever the loop has
ended — `DEAD`, `MAX_RUNTIME`, or `STOLEN` with no live pid), then re-read `status` and require
`LIVE` before launching. **Say so
in the report**: which verdict was read, which keys were re-acquired, and what
the re-acquire answered. A re-acquire that is not reported
is indistinguishable from a claim that never lapsed.

**Agent token refresh (rule (b), per Step 0.48).** Also before each phase
launch, run `bash <workspace-root>/qontinui-claude-config/scripts/coord-agent-refresh.sh` and act on its one verdict
line. A `CREDENTIAL_ONLY` / `EXPIRED` / `REFUSED` verdict here means the phase
agent will inherit a bearer that cannot write to coord — surface it before
launching, never after.

**Coord activity UPSERT (per Step 0.6.5).** Immediately AFTER each
phase's `/claims/acquire` succeeds and BEFORE launching that phase's
Agent, fire the Step 0.6.5 phase-launch UPSERT with `details.phase`
set to that phase's `<n>/<total>`. Failure is non-fatal (warn-and-
continue per Step 0.6.5 rules). For parallel launches: fire the
UPSERTs sequentially in launch order, then launch the Agents in
parallel.

**Reserve handshake (per Step 0.7.5).** If a phase authors a
mandatory-reserve semantic resource (a tool-registry / enum / lockfile
change — NOT a migration), include the Step 0.7.5 reserve-before-author
block in that phase's Agent prompt so the agent reserves the resource
before authoring — never hand-picking a colliding value. Migrations need
no reserve: they author against the local head and coord re-points at land.

**Edit-effect loop (per Step 0.7.6).** Include the Step 0.7.6
predict→gate→verify block in EVERY phase Agent prompt so the agent
predicts before its first edit, surfaces any `escalate` risk_factors to
you, and verifies after its commit. Best-effort — never blocks a launch.

**Stall contract (per Step 0.7.7).** Include the Step 0.7.7 stall-contract
block in EVERY phase Agent prompt so the agent never ends a turn purely
"awaiting notification" on backgrounded work, resumes idempotently
(evidence over memory) on any nudge/wake, and checks in via
`coord_expectation_checkin(expectation_id, progress_seq=<bumped>)` at each
phase boundary when that tool is available (fail-soft when absent).

**Checkpoint (per Step 0.7.7 rule 4).** The same block carries the
checkpoint contract, so every phase agent writes
`~/.qontinui/agent-checkpoints/<this session>/<label>.json` after each
material step. When you collect an agent — `failed` OR `completed` — read
that checkpoint first (`agent-checkpoint.sh read --label <label>`); a
provider-limit kill is resumed by `SendMessage` first and re-spawned from it
only on `No transcript found`, never reconstructed from branches
and worktrees, and a stated reset time becomes a coord `time_elapsed` gate
recorded on the checkpoint with `annotate --key resume_gate_id`
(`knowledge-base/qontinui-specific/agent-checkpoints.md`).

**Expectation register (per Step 0.7.7).** At spawn time for each phase
Agent, if a `coord_expectation_register` MCP tool is available, call it
once per spawned agent:
`coord_expectation_register(expected_kind='checkin_only',
phase='<phase name>', note='<one line: what was delegated>')` — or
`expected_kind='commit_on_branch'` with `expected_ref={repo, branch}` when
the phase is expected to produce commits on a known branch. Keep the
returned `expectation_id` and pass it into that agent's prompt so its
Step 0.7.7 check-ins reference it. When you collect the agent's result,
call `coord_expectation_close(expectation_id)` (`status='met'` by default,
`'cancelled'` if the phase was abandoned). If the tool is absent, skip
silently — never block a spawn on it.

**Launch independent phases in parallel** using multiple Agent tool calls in a single message. Only serialize phases that have true dependencies on each other.

Effort and ultracode for every phase Agent, serial or parallel, and every
re-spawn: the playbook pointer under "Coordinator responsibilities".

Each agent should:
- Implement the phase completely
- Run type checks and lints (`cargo check --all-targets`, `npx tsc --noEmit`, `ruff check`, etc.)
- Fix any errors or warnings
- Report back: files changed, what was implemented, any issues found and fixed
- **Begin the final message with the sentinel line** `FINAL-REPORT
  label=<phase label> status=<STATUS>` — first line, plain text, nothing
  before it (`bash <workspace-root>/qontinui-claude-config/scripts/agent-report-verdict.sh template`
  prints the block to paste into the prompt). A terminal message that does
  not begin with it is UNFINISHED, never a verdict.

**Classify every phase agent's result before acting on it (Phase 3 of plan
`2026-09-03-provider-limit-kills-destroy-subagent-context-and-nothing-resumes`).**
`status: completed` is evidence the PROCESS ended, not that the phase
finished. On EVERY notification — `failed` and `completed` alike — run
`bash <workspace-root>/qontinui-claude-config/scripts/agent-report-verdict.sh classify --expect-label <phase label> --checkpoint <<'MSG'`
with the agent's final message verbatim on the heredoc's lines (a
single-quoted `--message` cannot carry the apostrophes every real message
has).
`FINAL_REPORT` (exit 0): review the diff and continue. `PROGRESS_NOTE` (exit
3) or `MISLABELLED` (exit 6): the phase is UNFINISHED — `SendMessage` the same
agent id first, and only on `No transcript found` re-spawn it with the
checkpoint at `RESUME_FROM` passed back verbatim rather than reconstructing
its state. `UNKNOWN` (exit 4): nothing to act on; say so. A `failed`
notification carrying a provider `429` with a stated reset is not retried
blind: run `scripts/rate-limit-reset.sh schedule` **with `--hint`** (see
`/vet-imp-sweep` Step 6 — without a brief the resumed agent gets
`run /<skill> <args>` and only what coord adds itself) so the resume is a
coord `time_elapsed` gate that survives this session, and quote its `gate_id`;
a `529`/"Overloaded" is
`TRANSIENT` — retry once.

**Claim release (per Step 0.6).** AFTER each phase Agent returns —
success OR failure — `remove` that phase's row from the heartbeat ledger
(`bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh remove --ledger "$CLAIM_LEDGER"
--kind phase --key "plan:<plan-stem>:phase:<n>"`) and THEN release that
phase's claim via `POST /claims/release`. The `remove` comes first so the
loop cannot renew a key between the release and the next tick. Treat both
as try/finally: they MUST fire even on agent failure or exception. On skill
abort, remove and release every claim this session acquired for any phase
before exiting.

After all phase agents complete, do a quick integration check in the main context:
- Verify cross-phase wiring (imports, exports, type consistency across boundaries)
- Run a combined type check/lint across affected repos
- Fix any integration issues directly

### Step 2: Manual Testing (if UI changes exist)

If the feature has UI or runner-facing changes, **invoke `/manual-test` using the Skill tool:**

```
Skill: manual-test
Args: <describe what to test based on the implemented features>
```

Fix any errors found. Re-invoke `/manual-test` after fixes. Repeat until passing.

Skip this step if the feature is purely backend/library code with no UI changes.

> **Runner UI changes — verify on a temp runner; NEVER the primary, NEVER stall, NEVER ask the operator.** This step is MANDATORY for a runner-facing UI change before the plan can be called done — a UX change is only verified by observing it rendered ([[feedback_verify_goal_on_page_not_inference]]). Do NOT leave the PR "pending on-device verification," do NOT propose that building+running the change "would disrupt the primary," and do NOT ask the operator to verify — all three are false and block autonomous development. Where your deployment runs a dev supervisor (on the maintainers' fleet, `127.0.0.1:9875`), it is INDEPENDENT of the primary on `127.0.0.1:9876`: its `POST /runners/spawn-test` builds the code into its own pool and spawns an isolated temp runner (port 9877+, own UI Bridge) with ZERO primary impact. Use `{"rebuild":true}` for origin/main, or slot-patch the worktree binary for PR/uncommitted code (`{"rebuild":false}`); drive the UI-Bridge visual check against the temp runner's port; `POST /runners/<id>/stop` when done. With no supervisor, build the change and run THAT BUILT BINARY directly as a secondary instance, with `QONTINUI_PORT=<a free port>` and `QONTINUI_INSTANCE_NAME=<a name>` in its environment (two of the variables the runner's own instance launcher sets); drive the UI-Bridge check against that port, then stop the process you started by its PID (and only it — never by image name, which on Windows also kills the primary) when done. Do NOT use the primary's `POST http://127.0.0.1:9876/instances/spawn` for this: it launches the PRIMARY's own executable, not the change's build, so it would "verify" code that lacks the change. Still never the primary, never stall, never ask the operator. Full mechanics: `/manual-test` skill + memory `feedback_any_verification_uses_temp_runner_never_stall`.

### Step 3: Write Specs (if UI pages affected)

If any UI pages were created or modified, **invoke `/update-spec` using the Skill tool** for each affected page.

### Step 4: Commit

> **Lane mode (`--lane`):** the `Plan: <plan-stem> phases: <n>` trailer (or `delivers: complete`) is MANDATORY on every commit — L3. `lane.sh release` refuses a range with a commit that lacks it.

Use `/clean-commit` or commit manually. Commit trailers follow the harness
attribution rule: end the message with the `Co-Authored-By: <model>` and
`Claude-Session:` lines the harness supplies and add no other attribution
(aligned 2026-09-09; the previous "do NOT include AI attribution" line
contradicted the harness rule and main's own history).

**Cooperative abort-report (commit-action effect signatures §6.2).** If a
`git commit` is REJECTED by a pre-commit hook (non-zero exit), forward the
reason to coord before fixing + retrying:
`bash <workspace-root>/.claude/scripts/report-commit-abort.sh "<captured hook output>"`,
where that script is present — best-effort, fail-open; it never edits git or blocks. `/clean-commit` Phase 4
does this automatically; do the same on a manual commit. On machines with the
commit-abort wrapper installed
(plan `2026-06-06-commit-abort-wrapper`) the rejected hook auto-reports when gated
on — the manual call is the fallback for unwrapped machines and stays harmless
everywhere (same match keys, best-effort oplog). Never `--no-verify` to bypass
the hook — that defeats both the hook and the supervision signal.

**Before every push that moves the head**, run the repository's pre-push stage
when this checkout does not — see "Run the repository's pre-push stage when this
checkout does not", beside Step 4.5's re-review rule.

#### Step 4.3: Fold in open follow-ups on the files this diff touches

*(Plan `2026-10-10-small-followups-are-recorded-but-nothing-burns-them-down`
Phase 6, D4.)* A follow-up is a one-ended `spawned_followup` edge that an
earlier session recorded through Step 4.6 because it did not do that work. Each
one now carries file anchors and a size class. This session already has the
anchored file open and understands its context, so this is the cheapest moment
the fleet will ever have to fix it. The step runs **here, after the commit and
before Step 4.4's pre-PR review**, so the review covers any folded hunks. Run it
once per repository that this run opens a PR in, from that repository's
worktree.

**1. Match the touched set — one read, through the runner's loopback door.**

```bash
# In the worktree the PR will come from. Fetch first: a stale origin/main
# widens the touched set with files that were never this diff's.
FT=$(mktemp -d)
# curl.exe and python.exe open these paths themselves: hand them a native one.
command -v cygpath >/dev/null 2>&1 && FT=$(cygpath -m "$FT")
# Resolve this session's runner door: the first PROXY-shaped coord-mcp entry
# (a 127.0.0.1 url) in a .mcp.json at or above this directory, then in the
# repo's primary checkout, which an allocated worktree sits BESIDE, not under.
# It prints the runner base; given a file, it also writes the proxy-nonce
# header there, never to argv or stdout. No proxy-shaped entry: the primary's
# port, and no header.
RUNNER=$(python3 - "${HDR:-}" <<'PY'
import json, os, pathlib, re, subprocess, sys
from urllib.parse import urlsplit
cwd = pathlib.Path.cwd()
dirs = [cwd, *cwd.parents]
try:
    # bytes, one strict decode: a misdecoded path takes the except arm, never a wrong dir
    common = subprocess.check_output(["git", "rev-parse", "--path-format=absolute", "--git-common-dir"]).decode("utf-8").strip()
    dirs.append(pathlib.Path(common).parent)
except Exception:
    pass
base, hdr = "http://127.0.0.1:9876", ""
for d in dirs:
    f = d / ".mcp.json"
    try:
        e = json.load(open(f, encoding="utf-8")).get("mcpServers", {}).get("coord-mcp", {})
    except Exception:
        continue
    u = urlsplit(e.get("url", ""))
    if u.hostname != "127.0.0.1" or not u.port:
        continue   # a stdio shim or a remote bearer: not this door's nonce
    base = f"http://127.0.0.1:{u.port}"
    if not isinstance(e.get("headers"), dict):
        break   # a proxy entry with no header map: no nonce to send
    for k in ("Authorization", "authorization", "X-Coord-Mcp-Proxy-Key", "x-coord-mcp-proxy-key"):
        v = re.sub(r"\$\{(\w+)(?::-([^}]*))?\}", lambda m: os.environ.get(m[1], m[2] or ""), e.get("headers", {}).get(k, ""))
        if v.strip():
            hdr = f"{k}: {v}\n"
            break
    break
if sys.argv[1:] and sys.argv[1] and hdr:
    open(sys.argv[1], "w", encoding="utf-8").write(hdr)
print(base)
PY
)
CODE=
git fetch -q origin +refs/heads/main:refs/remotes/origin/main || CODE=fetch-failed
BASE=$(git merge-base origin/main HEAD) || CODE=${CODE:-no-merge-base}
if [ -z "$CODE" ]; then
  REPO=$(gh repo view --json nameWithOwner --jq .nameWithOwner)   # owner/name
  git -c core.quotePath=false diff --name-only "$BASE"...HEAD > "$FT/paths"
  [ -s "$FT/paths" ] || CODE=empty-diff   # nothing touched: nothing to match
fi
if [ -z "$CODE" ]; then
  python3 -c 'import json,sys; print(json.dumps({"repo": sys.argv[1], "paths": [p for p in open(sys.argv[2], encoding="utf-8").read().splitlines() if p]}))' \
    "$REPO" "$FT/paths" > "$FT/req.json"
  CODE=$(curl -sS -m 30 -o "$FT/match.json" -w '%{http_code}' -X POST \
    -H 'Content-Type: application/json' --data @"$FT/req.json" \
    "$RUNNER/plan-library/followups/match") || CODE=000
fi
echo "match HTTP $CODE"
# envelope-ok: the bundle carries no envelope reader; the status is printed and anything but 200 is UNKNOWN by the rules below
[ "$CODE" = 200 ] && python3 - "$FT/match.json" <<'PY'
import json, sys
sys.stdout.reconfigure(encoding="utf-8", errors="replace")
body = json.load(open(sys.argv[1], encoding="utf-8"))  # envelope-ok: the runner's ApiResponse; a missing key raises, which is UNKNOWN, never zero
page = body["data"]
for f in page["items"]:
    a = f["matched_anchors"][0]   # one line per follow-up, at its first matched anchor
    line = f":{a['line_start']}" if a.get("line_start") else ""
    first = (f["note"].splitlines() or [""])[0]
    print(f"FOLLOWUP {f['edge_id']} {f.get('size_class') or 'unclassified'} {f['state']} {a['path']}{line} {first}")
    if f["state"] == "fixing":
        print(f"  held by {f.get('resolution_pr') or 'UNKNOWN'}")
print(f"matched_total {page['matched_total']} truncated {str(page['truncated']).lower()}")
print(f"repo_anchored_open_total {page['repo_anchored_open_total']}")
print(f"unanchored_open_total {page['unanchored_open_total']}")
PY
```

The route accepts at most 500 paths, and a larger set answers `422`. For a
larger diff, split `$FT/paths` into chunks of 500 and send the request once per
chunk. `CODE=empty-diff` means the diff touches no file, so there is nothing to
match. Say so in the report. Each matched follow-up prints one
`FOLLOWUP <edge_id> <size_class|unclassified> <state> <path>[:<line>] <first
line of note>` line, at its first matched anchor. The run ends with two counts.
`repo_anchored_open_total <n>` is the number of open follow-ups anchored
anywhere in this repo. `unanchored_open_total <n>` is the number that name no
file at all and so can never match any diff. Together they make a zero-match
answer self-describing.

**A non-2xx answer or an unreachable runner is UNKNOWN. It does not block the
PR.** That covers `fetch-failed` and `no-merge-base` (the touched set was not
measured), a `000` (no runner at `$RUNNER`), a `404` (a runner
build that predates the match proxy, qontinui-runner#2168), a `502`
`PLAN_LIBRARY_WEB_UNREACHABLE` (the runner could not reach the web backend) and
any other status. Write `follow-up match UNKNOWN: HTTP <code>` in the run
report and continue to Step 4.4 with nothing folded. Never report it as "no
follow-ups" (served policy `verification-and-evidence`
`unknown-must-not-render-as-a-default`). A `truncated true` page means some
matches were not listed. Say so in the report, because the unlisted ones were
not considered.

**2. Apply the fold-in rule by size class (D4).**

| `size_class` | rule |
|---|---|
| `trivial` | **fold it**, unless the fix would change behaviour outside the anchored file. A match is always on a file this diff already touches |
| `small` | **may** be folded, but only when every hunk of the fix stays inside files this PR already touches |
| `plan_sized`, or `unclassified` | **never** folded |

- A match whose `state` is `fixing` is **never** folded. Another PR already
  holds it, and folding it twice gives two PRs racing over one fix. **One
  exception: a superseding PR.** This covers `/babysit-prs`'s adoption path and
  Step 4.5's fresh-branch path. There, a `fixing` match whose `resolution_pr` is
  the PR being superseded is CARRIED, not skipped. Its fix is already in the
  content you took over, so it keeps its `Resolves-Followup:` line, and item 4
  moves it to the new PR.
- Before folding, read the note and the anchored lines against the current
  file. Lines are hints and they drift. If the thing the note describes is
  already gone, do not fold it. Report it as a candidate for `already_fixed`,
  which the follow-up sweep or the operator writes.
- A fold is a real fix. Commit it as its own commit, `fix: resolve follow-up
  <edge_id> — <summary>`, so Step 4.4 reviews it with the rest of the diff and
  a later reader can revert it on its own.
- **Every unfolded `open` match goes in the run report with its reason**: its
  size class, behaviour outside the anchored file, a hunk outside the touched
  set, or already gone. An unfolded match is not a failure. It stays open for
  the next session that touches the file.

**3. Mark each fold in the PR body.** Each folded follow-up gets one
line-anchored `Resolves-Followup: <edge_id>` line in the Step 4.5 trailer
block. This marker family is described under Step 4.5.

**4. After Step 4.5b's read-back, move each fold to `fixing`.** Use the PR
number from that read, never the create call's output:

```bash
# A fresh shell: nothing from item 1 survives, so resolve the door again.
# Writes through this door are nonce-gated; reads are not.
FT=$(mktemp -d)
# curl.exe and python.exe open these paths themselves: hand them a native one.
command -v cygpath >/dev/null 2>&1 && FT=$(cygpath -m "$FT")
HDR="$FT/hdr"; : > "$HDR"; chmod 600 "$HDR"
# Resolve this session's runner door: the first PROXY-shaped coord-mcp entry
# (a 127.0.0.1 url) in a .mcp.json at or above this directory, then in the
# repo's primary checkout, which an allocated worktree sits BESIDE, not under.
# It prints the runner base; given a file, it also writes the proxy-nonce
# header there, never to argv or stdout. No proxy-shaped entry: the primary's
# port, and no header.
RUNNER=$(python3 - "${HDR:-}" <<'PY'
import json, os, pathlib, re, subprocess, sys
from urllib.parse import urlsplit
cwd = pathlib.Path.cwd()
dirs = [cwd, *cwd.parents]
try:
    # bytes, one strict decode: a misdecoded path takes the except arm, never a wrong dir
    common = subprocess.check_output(["git", "rev-parse", "--path-format=absolute", "--git-common-dir"]).decode("utf-8").strip()
    dirs.append(pathlib.Path(common).parent)
except Exception:
    pass
base, hdr = "http://127.0.0.1:9876", ""
for d in dirs:
    f = d / ".mcp.json"
    try:
        e = json.load(open(f, encoding="utf-8")).get("mcpServers", {}).get("coord-mcp", {})
    except Exception:
        continue
    u = urlsplit(e.get("url", ""))
    if u.hostname != "127.0.0.1" or not u.port:
        continue   # a stdio shim or a remote bearer: not this door's nonce
    base = f"http://127.0.0.1:{u.port}"
    if not isinstance(e.get("headers"), dict):
        break   # a proxy entry with no header map: no nonce to send
    for k in ("Authorization", "authorization", "X-Coord-Mcp-Proxy-Key", "x-coord-mcp-proxy-key"):
        v = re.sub(r"\$\{(\w+)(?::-([^}]*))?\}", lambda m: os.environ.get(m[1], m[2] or ""), e.get("headers", {}).get(k, ""))
        if v.strip():
            hdr = f"{k}: {v}\n"
            break
    break
if sys.argv[1:] and sys.argv[1] and hdr:
    open(sys.argv[1], "w", encoding="utf-8").write(hdr)
print(base)
PY
)
if [ -s "$HDR" ]; then
  CODE=$(curl -sS -m 30 -o "$FT/res.json" -w '%{http_code}' -X POST \
    -H @"$HDR" -H 'Content-Type: application/json' \
    --data '{"resolution":"fixing","resolution_pr":"<owner/repo>#<n>"}' \
    "$RUNNER/plan-library/edges/<edge_id>/resolution") || CODE=000
  cat "$FT/res.json"
else
  CODE=no-nonce   # no proxy-shaped coord-mcp entry: the write cannot be made
fi
echo "resolution HTTP $CODE"
# Read it back: the edge must be on a fixing page, citing this PR. Append
# &cursor=<next_cursor> to walk further pages.
CODE=$(curl -sS -m 30 -o "$FT/fixing.json" -w '%{http_code}' \
  "$RUNNER/plan-library/followups?state=fixing&repo=<owner/repo>&limit=200") || CODE=000
echo "read-back HTTP $CODE"
# envelope-ok: the bundle carries no envelope reader; the status is printed and anything but 200 is UNKNOWN by the rules below
[ "$CODE" = 200 ] && python3 - "$FT/fixing.json" '<edge_id>' <<'PY'
import json, sys
sys.stdout.reconfigure(encoding="utf-8", errors="replace")
body = json.load(open(sys.argv[1], encoding="utf-8"))  # envelope-ok: the runner's ApiResponse; a missing key raises, which is UNKNOWN, never absence
page = body["data"]
rows = [f for f in page["items"] if f["edge_id"] == sys.argv[2]]
found = f"{rows[0].get('state', 'UNKNOWN')} {rows[0].get('resolution_pr', 'UNKNOWN')}" if rows else "not on this page"
print(f"{sys.argv[2]}: {found}; next_cursor {page.get('next_cursor')}")
PY
```

- The fold is recorded only when the read-back shows `<edge_id>` with
  `"state":"fixing"` and `"resolution_pr":"<owner/repo>#<n>"`. If the page
  carries a `next_cursor`, follow it until the edge is found or the walk ends.
  A `200` on the write is not the verdict.
- A `409` means another writer moved the follow-up between your match and now.
  The body names the current state, often `fixing` under another PR. Leave your
  fold and its body line in place, and name both PRs in the run report.
  **Except on a superseding PR:** when the conflicting `resolution_pr` is the
  PR this one supersedes (a carried follow-up, item 2), first POST
  `{"resolution":"open","resolution_note":"superseded by <owner/repo>#<n>"}` to
  the same door, then repeat the `fixing` write and its read-back.
- A non-2xx, a `000`, a `404` (a runner without the write proxy) or
  `no-nonce` is UNKNOWN. `no-nonce` is what a session whose coord-mcp entry
  is not proxy-shaped gets, for example a stdio shim, because it holds no nonce
  for this door. A nonce read from any `.mcp.json` other than this session's
  own workdir (a parent directory or the primary checkout) is not proven to be
  this session's. A `401` there is UNKNOWN as well, never a
  refusal of the fold.
  The follow-up stays `open` while your PR carries the fix. Report `fixing NOT
  written: HTTP <code>` for each edge, so a later session or the sweep can write
  it. The PR still opens.
- If the PR is later superseded by a new PR (the fresh-branch path in Step
  4.5's re-review rule, or `/babysit-prs`'s adoption path), move each carried
  follow-up back to `open` (`{"resolution":"open","resolution_note":"superseded
  by <owner/repo>#<new n>"}`) and then to `fixing` under the new PR.
  `fixing` → `fixing` under a different PR is a `409`.

Coord's land record moves `fixing` to `fixed`, through web's scheduled
reconcile (plan D5). A PR that closes unlanded reopens the follow-up. This step
never writes `fixed`.

#### Step 4.4: Pre-PR review — read the registry, take an arm, record it

*(Plan `2026-09-03-pre-pr-review-gate-is-on-the-pr-opening-path` Phase 2.)*

The commit exists and no PR is open yet: this is the moment served policy
`verification-and-evidence` `pre-pr-review` names. Run it **here**, not at
closeout. Every instruction in this skill that opens a PR sits below this step,
and a gate under the PR it gates is not a gate — that is the whole defect this
step exists for (dossier `pre-pr-review-arm-misread`, occurrence 6: four PRs
opened with no review in either arm, because nothing in the instruction stream
raised the subject).

**HOW you satisfy the clause is decided by one row, not by this file** —
`code-reviewer` in coord's effective agent registry. That row is mutable and
frequently served as a bare default, so this step never states its value: it
ATTEMPTS the read, branches on what actually came back, and DISCLOSES which arm
and which disposition put it there.

**The MAIN session performs this step and owns the artifact.** Step 1's phase
Agents implement; **phase agents do not open PRs**. PR creation stays in the
main session, below this step, and the artifact below is keyed on the session id
the main session resolves — a phase agent would key its own elsewhere, or write
none, and `/vet-imp`'s hand-off gate would then pass on an artifact covering none
of the PRs. The artifact's `prs[]` must cover **every** PR this run opened. If a
phase agent opened one anyway, that PR is UNCOVERED: say so in the Step 6 report
rather than letting the artifact imply a coverage it does not have.

**1. ATTEMPT the read — over a door that serves it.** Served policy
`verification-and-evidence` `registry-readability-is-probed-not-assumed`: the
degraded arm is claimable only after a real attempt, and only while naming the
failure you actually saw. Native tool first, then the cascade `/policy` runs,
stopping at the first door that answers:

- MCP `coord_agent_registry_effective`;
- the session's own `.mcp.json` nonce when that tool is masked from the tool
  list — `bash
  <session-workdir>/.claude/skills/coord-revive/coord-revive.sh
  call coord_agent_registry_effective '{}'` (`<session-workdir>` = where the runner
  provisioned this session's `.claude/`), spelled absolutely because a
  relative `.claude/skills/...` resolves only from a checkout that carries that
  tree — a masked tool is not a dead end. If that absolute path is ALSO
  absent (not provisioned into this session's workdir), this door hasn't answered either —
  it is not a boundary, just keep stopping at the first door that DOES;
- the device-authed HTTP twin `GET $COORD_HTTP_URL/coord/agent-registry/effective`
  (default `https://coord.qontinui.io`), reached over a held device JWT, the
  `/coord-mcp` proxy, or `scripts/coord-read.ps1 get`.

A `-32601` from the proxy is **not** a boundary until you have read the drift —
it reports the allowlist compiled into the RUNNING binary of the runner that
REFUSED. Read the refusal's own `error.data.buildDrift` first; a build too old
to carry it leaves `/health` on that refusing runner (`9876` below is the
primary — substitute the port your `.mcp.json` coord-mcp url names):

```bash
curl -s http://127.0.0.1:9876/health | grep -o '"buildDrift":{[^}]*}'
```

`"behind":true` makes that denial UNKNOWN rather than NO; a stale build is a
rebuild, not a policy, and you never restart the runner to clear it (served
policy `production-and-cost` `runner-lifecycle`). Fall through to the next door
instead.

**2. Read `user_scoped` before you trust any row.** The effective fold reports
whether it was resolved against THIS user's recorded preferences. When
`user_scoped` is false, every entry served is a bare registry default and
nobody has deselected anything — take the arm the row indicates, and say so in
the artifact (`user_scoped: false` on that read) and in the report, so a default
is never quoted back as the operator's choice.

**3. Branch. Six outcomes, and the arm is named the same way every time:**

| What the read actually returned | What you do | Artifact `arm` |
|---|---|---|
| a `code-reviewer` row with `enabled: true` | spawn the `code-reviewer` Agent (`.claude/agents/code-reviewer.md`) on this run's diff. When the harness exposes no `code-reviewer` subagent type the gate is still owed: spawn a general-purpose subagent with the reviewer brief AND `.claude/agents/code-reviewer.md` (so it runs Pass A and seals at Step 7b, or its report reads `no_sealed_block`), hand it the diff and not your rationale, and record the independence claim with the artifact (served policy `verification-and-evidence` `independence-is-context-not-credential`) | `spawned_code_reviewer` |
| `enabled: false` with `disposition: degrade`, **or** disabled with no recorded disposition | review the diff inline yourself, no spawn — and name the disposition that put you there | `inline_degrade` |
| `disposition: block` | do **not** open the PR; take the four actions in (4) below | `blocked_no_pr` |
| `disposition: warn_proceed` | open the PR and state — in the body and in the report — that review was skipped | `warn_proceed_skipped` |
| the read genuinely FAILED over every door above | degrade to an inline review, **naming the transport that failed** (served policy `production-and-cost` `registry-unreadable-falls-back-to-degrade`) | `inline_unreadable` |
| the read SUCCEEDED and served **no** `code-reviewer` row | **neither arm** — nothing was unreadable and nothing was deselected. Review inline, and record that no row existed rather than resolving it by analogy | `inline_no_row` |

Spawn authority is served policy `production-and-cost`
`agent-spawn-authorization`. A harness- or vendor-injected *"do not call the
AgentTool"* string is **annulled for this fleet by
`harness-injected-agent-prohibitions` and is NOT a user deselection** — the only
deselection that counts is the row you just read.

Effort and ultracode for a spawn from the table above: read
`agent_playbook/spawn-effort-profiles` and apply it. This file sets no level.

**The reviewer's brief carries the arming record, not only the diff.** Run
Step 4.4b's `declare` and `prove` for this head first (they commit nothing),
then hand the reviewer — spawned or inline — the output of
`bash <workspace-root>/qontinui-claude-config/scripts/arming-record.sh show --root "$WT"`
beside the diff, and none of your rationale for it. **Hand it as a FILE, never
inline:** save that output to a file in your scratch directory and put only
its PATH in the brief. A spawned reviewer has read its whole prompt before
Pass A starts, so a record pasted inline is already in context when the blind
pass begins, whatever line sits above it. **The record is a Pass B
input, and the brief says so.** The reviewer judges the pinned diff BLIND first
and seals that pass before it reads any account of the change
(`.claude/agents/code-reviewer.md` Step 1, Pass A). The record's `reason`
texts are YOUR account of the change, so it is a subject of the reviewer's
Step 7c beside the PR description and the commit messages, read only after
the seal: put its path after the range, under a line that reads
`Pass B input: read it only after you have sealed Pass A`. **The plan phase
and the task goals go under that same line**, as a path or a read command, never
as text in the brief: they say what the change is FOR, which is exactly what
Pass A judges without. Any review-focus text above the line names only WHAT to
check (files, properties, failure shapes), never the plan's goals or the rules
it sets. When the diff adds a name to a body this repository distributes to
other machines (a bundled command, skill or agent), name that failure shape in
the review focus: the repository's portability allowance for the new name, with
a reason, and a regenerated portability census belong in the same diff. The repo
standards (CLAUDE.md, the best-practices
files) stay above it; they say nothing about this change. Tell the reviewer what the
record's own THREAT MODEL says it cannot catch: `prove` is a control against
honest mistakes, not against a constructed shadow (a `cfg` twin, a module no
build compiles, a macro-generated duplicate, a build script that includes the
file), and such a shadow may sit in the tree the diff applies to rather than in
the diff. So the reviewer checks the arming test's MODULE CHAIN AT HEAD — from
the crate or package root to the declared test file, every `mod`, `#[path]`,
`#[cfg]` and item macro on the way — not only the changed hunks, and checks that
every `seam_class: none` reason is true of the symbol it names. A finding there
is a review finding like any other: fix, re-run 4.4b, re-review.

**4. `blocked_no_pr` must not fall through to a SHIPPED stamp.** "Do not open
the PR" is half an arm: left there, the run continues into Step 5, Step 6's
SHIPPED stamp, Step 6.5 and Step 7, and stamps a plan shipped with nothing
proposed — the "landed with no evidence" class this fleet's dossiers exist for.
So on `blocked_no_pr`, all four:

- do not open the PR;
- do **not** stamp SHIPPED — leave Step 0.5's IN PROGRESS block standing,
  changed only by the `Held behind gate` line the next bullet appends;
- register a coord gate for the blocked work (Step 6.5's mechanics, canonical
  spec `_gate-registration`, anchored to this plan's work unit) and **quote the
  returned `gate_id`** — served policy `coordination` `gate-read-back`: a gate
  you cannot cite by id is not a gate you registered — and, since this run is
  stopping, append it to the stamp exactly as Step 6.5's "Record the hold in
  the stamp" bullet says (including its re-read of the gate before citing it);
- report this run's status as `waiting`, never as complete (served policy
  `session-protocol` — stop only at zero or blocked-only, with a registered gate
  per blocked item).

Write the artifact anyway. `blocked_no_pr` with an empty `prs[]` is the honest
record, and it is exactly what distinguishes *blocked by a recorded disposition*
from *the step never ran*.

**5. Iterate, and never call `/code-review`.** Whichever arm reviewed — spawned
or inline — apply served policy `verification-and-evidence`
`code-review-iterate-inline`: fix what the review found, re-review, repeat until
clean, and count the rounds (they are `iterations` in the artifact).
**Never call `/code-review`** — it is operator-invocable only (served policy
`code-review-invocation-path`); an agent satisfies the clause with the
`code-reviewer` Agent or with its own inline read of the diff.

**6. Record the selected arm in the `review-arm.json` artifact** — spelled
`~/.qontinui/review-arm/<session-id>.json` on disk, which is the path `/vet-imp`
and any peer resolve it by. An arm nothing records is unfalsifiable: a PR body
that omits it is indistinguishable from one whose author reviewed and chose not
to say so. The file is session-keyed, not worktree-keyed — this skill allocates
many worktrees per run, so there is no single `$GIT_DIR` for a run and a `git
worktree prune` would destroy the record. It MERGES rather than overwrites, so a
second review round composes with the first, and it is written atomically. **No session id ⇒ write nothing at all** and say so in the
report; never invent a path.

⚠️ **The file is session-keyed and ONE SESSION MAY RUN SEVERAL PLANS**, so the
plan stem is a property of each ROW, never of the document. `/vet-imp` chains two
plans from one harness session routinely, and both halves write here under the
same session id. A single top-level `plan_stem` therefore records whichever chain
wrote LAST, and every row the other chain contributed is then attributed to a plan
it has nothing to do with — a confident, well-formed, wrong value, which is the
shape served policy `verification-and-evidence`
`unknown-must-not-render-as-a-default` exists to stop. So stamp `plan_stem` on
every `reviews[]` and `prs[]` row, and let the document-level `plan_stems` ACCUMULATE.
Measured 2026-09-03 on session `6e635a17`: one artifact carried PRs from two plans
under a single stem naming only one of them.

**Before you write a review round's row, check the reviewer's blind pass, and
never type its fields.** Save the report the reviewer returned to a file in
your scratch directory, verbatim, then:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/review-blind-pass.sh check <the saved report>
```

It re-hashes the report's `#### Pass A (sealed)` block with the normalisation
the reviewer sealed it with, and prints ONE JSON object: the four blind fields
(`blind_sealed_at`, `blind_digest`, `blind_digest_check`, `findings_raised_in`),
the two id lists `blind_findings_missing` and `blind_findings_unsealed`,
`blind_labels_agree`, and `blind_check_notes` when something needs a reader.
Exit `6` means the digest matched but the labels disagree with the seal (a
non-empty id list below, or a blind label count that differs from the sealed
count, as when a Pass B finding with no id is labelled blind): record it as printed (`blind_digest_check` still reads
`match`) and act on it like a mismatch. Exit `0` is `match`, `1` is
`blind_digest_mismatch` and `3` is `no_sealed_block`: each is a VERDICT to
record, never a tool failure to retry past. Exit `5` is an internal error in
the checker: no verdict and no JSON, so record it like exits `2` and `4` below,
never as a mismatch. Copy what it printed onto the
round's `reviews[]` row exactly as printed, and `blind_check_notes` with them
when it is present; a `null` `findings_raised_in` on exit `1` means the check
could not tell the block's end (no digest line), and the note says so. Exit
`2` (usage, an unreadable file) or `4` (no working Python 3) means the check did
not run: the four blind fields, both id lists and `blind_labels_agree` are
`null`, and the report says which exit it was. **`findings_count` is ALWAYS your own count** of the findings the report
raises — every finding once, LABELLED OR NOT, including a sealed finding Pass B
verified wrong, a confirmed FLAGGED unit and a STRUCK claim — on every exit — the check deliberately prints none. That is what makes
`review-arm-record.sh`'s sum check worth having: it compares the labels the
check counted with a number nobody derived from them, so an unlabelled or
double-labelled finding is marked `findings_raised_in_disagreement`.
**A non-empty `blind_findings_missing` is treated like a mismatch:** a sealed
finding no `raised_in: blind` line cites is a blind finding the report dropped,
which is the defect the split exists to stop. **So is a non-empty
`blind_findings_unsealed`**: an id labelled `raised_in: blind` that the seal
never listed (a Pass B finding mislabelled, or one added after sealing)
inflates the blind count while the digest still matches. For either list,
re-save the reply byte for byte and re-run `check`; if it survives, re-review.
A mismatch whose note says the block matches once HTML entities are unescaped
is a relay fault in your copy, not an edited block: re-save and re-check.
**On `no_sealed_block`** (exit `3`): re-request the review once when the
reviewer ran the current `.claude/agents/code-reviewer.md`, which seals at Step
7b, since its report should carry a block. When it ran an older copy (a runner
whose bundle predates the split), re-reviewing cannot help: proceed, and name
the verdict in the report and the PR body. An inline arm has no reviewer report and no blind pass
(an author reviewing its own diff already holds the rationale), so its row
carries the four blind fields, both id lists and `blind_labels_agree` as `null`.

```bash
# One patch per read / review round / PR, on STDIN. Arrays append (deduped);
# session_id is set; `plan_stem` is stamped PER ROW and ACCUMULATES into
# `plan_stems`, because one session may run several plans.
# The merge lives in scripts/review-arm-record.sh, which is on the guard roster
# (scripts/review-arm-record-test.sh, its cases + a mutation prover). It used to be
# embedded here, where run-guard-tests.sh could not host it -- it invokes every
# RUN entry as `bash "$suite"` -- so it carried two real defects with no suite:
# a cross-plan misattribution and a dedup that read the list `extend` was
# mutating. Plan: 2026-09-04-review-arm-merge-is-untestable-python-in-a-markdown-file.
cat <<'PATCH' | bash <workspace-root>/qontinui-claude-config/scripts/review-arm-record.sh --root <the worktree you reviewed>
{
  "plan_stem": "<plan-stem>",
  "reads": [{"read_at": "<UTC ISO-8601>", "transport": "<the door that answered, or every door that failed>",
             "user_scoped": <true|false|null>, "outcome": "<row_served|no_row|read_failed>",
             "row": <the served `code-reviewer` object VERBATIM, or a typed absence/failure>}],
  "reviews": [{"arm": "<one of the six>", "disposition_applied": "<the served disposition, or null>",
               "iterations": <n>, "findings_count": <n, YOUR OWN count of the report's findings, on every exit>,
               "blind_sealed_at": "<the blind check's, or null>", "blind_digest": "<the blind check's, or null>",
               "blind_digest_check": "<match|blind_digest_mismatch|no_sealed_block, the blind check's, or null>",
               "findings_raised_in": <{"blind": <n>, "context": <n>}, the blind check's, or null>,
               "blind_findings_missing": <the blind check's list, or null>,
               "blind_findings_unsealed": <the blind check's list, or null>,
               "blind_labels_agree": <the blind check's true|false, or null>,
               "blind_check_notes": <the blind check's list, when it printed one; omit otherwise>,
               "reviewed_head_sha": "<the head the REVIEWER states it read, from its own report>",
               "independent_of_author_context": <true|false>,
               "verified": "<what the reviewer read: the diff range, the files>",
               "against": "<what it was checked against: the plan phase, the task goals, the repo standards>"}],
  "prs": [{"repo": "<owner/repo>", "number": <n>, "url": "<url>",
           "reviewed_head_sha": "<the reviewed_head_sha of the reviews[] row that covered this PR>"}]
}
PATCH
```

**`reviewed_tree` and `measured_head_sha` are NOT in the template because the
script MEASURES them** *(plan
`2026-09-05-a-verification-report-never-states-the-tree-it-read` Phase 3)*. It
runs `scripts/lib/tree-identity.sh` over `--root` and stamps the resulting
`tree: root=… head=… dirty=… dirty_files=… measured=…` line onto every
`reviews[]` and `prs[]` row, beside the head. Do not type either one; a field
the caller types is a placeholder, and this one exists precisely because the
typed version could be — and was — the caller's *post-hoc* measurement rather
than the reviewer's. Pass `--root` when the worktree you reviewed is not the
current directory.

**What happens when the reviewer's head and the script's measurement
DISAGREE**: both are recorded (`reviewed_head_sha` keeps the reviewer's,
`measured_head_sha` carries the measurement) and the row gains
`head_sha_disagreement`. Neither is preferred, because each is the only
evidence for a different fact — the reviewer's is what was READ, the
measurement is what the checkout held when the record was written, and a gap
between them IS the drift. A disagreement is a signal to re-review, not a field
to tidy. When the measurement is UNRESOLVED (the root is not a git work tree,
or the producer could not run) nothing is marked: a probe that did not look
contradicts nothing.

The script resolves the session id itself from
`${QONTINUI_AGENT_SESSION_ID:-${CLAUDE_CODE_SESSION_ID:-}}`, writes
`~/.qontinui/review-arm/<session-id>.json` atomically, and **writes nothing at
all when no session id resolves** — saying so on stdout, which is the condition
Step 6 item 6 tells you to report. It stamps `plan_stem` onto each `reviews[]`
and `prs[]` row for you, so a session running two plans never relabels the rows
an earlier chain wrote. It is **not the only writer**:
`scripts/review-arm-corroborate.sh` adds `corroboration` and `coverage` to the
same file, and the merge preserves them (pinned by case 9 of the suite).

`row` carries the served object **verbatim** — never a paraphrase and never a
value copied from a document, this one included. The row is what a later reader
re-derives the verdict from; a prose arm beside a summarised row is the misread
that produced the dossier.

**Five fields on the `reviews[]` row name the ONE thing a later fact can
contradict, and record the ONE thing policy says must be stored** *(plan
`2026-09-03-every-verification-signal-is-written-by-the-implementer` Phase 3;
the fifth from `2026-09-05-a-verification-report-never-states-the-tree-it-read`
Phase 3)*:

- **`reviewed_head_sha`** — the head the reviewer states **it read, at read
  time**, taken from the reviewer's own report rather than from a `git
  rev-parse` you run afterwards. Every other field in this artifact is the
  reviewer's own word; this one is the only identity coord can later disagree
  with. Copy it onto the `prs[]` row when the PR opens (Step 4.5b, whose
  read-back supplies that row's `number` and `url`),
  and if you commit again after the review, **review again** and record the new
  head — a PR whose coord `head_sha` differs from the artifact's
  `reviewed_head_sha` carries code no review saw, and Step 4.7 fails it. The
  same value is written onto the PR body as `Coord-Reviewed-Head: <sha>` in
  Step 4.5, and it is that line — harvested into `coord.pr_labels` — not this
  artifact, that coord's `require_review` gate reads.
- **`reviewed_tree`** — the tree-identity line the recorder MEASURED, and the
  doctrine sentence above gains its missing half from it: *if the tree moves at
  all, committed or not, review again.* `git rev-parse HEAD` does not move when
  a tracked file is edited and never committed, so a commit-only identity is
  blind **by construction** to the case that produced this plan — the worktree
  edited during the review window, the reviewer's findings true of a tree that
  no longer exists, and both shas unchanged because neither *can* change. The
  digest moves. Step 4.7 compares the recorded line against a fresh measurement
  and fails a `contradiction_tree_moved` exactly as it fails head drift.
- **`independent_of_author_context`**, **`verified`**, **`against`** — the
  independence declaration served policy `verification-and-evidence`
  `independence-is-context-not-credential` makes mandatory: *"the independence
  claim MUST BE RECORDED with the artifact, together with what was verified and
  against what"*. `true` on the `spawned_code_reviewer` arm (a fresh context that
  received the diff and not your reasoning); `false` on every inline arm — an
  author reviewing their own diff shares the author's blind spots, and saying so
  is the disclosure `code-review-invocation-path` asks for. Neither value is
  checkable by coord; the clause is explicit that STORING the declaration is the
  control, so store it honestly rather than favourably.

**Eight fields record the reviewer's BLIND pass** *(plan
`2026-11-06-independent-verification-counts-the-verdicts-it-can-prove-and-drains-its-queue`
Phase 6)*. The reviewer judges the diff before it reads any account of the
change and seals what it found (`.claude/agents/code-reviewer.md` Step 1, Pass
A); all eight come from `review-blind-pass.sh check` over its report,
never from your own reading of it:

- **`blind_sealed_at`** and **`blind_digest`** — copied from the reviewer's
  `#### Pass A (sealed)` block: when the sealer ran, and the sha256 it printed
  over the block's normalised bytes.
- **`blind_digest_check`** — the re-hash of those same normalised bytes:
  `match`, or `blind_digest_mismatch` when they differ (an edited block, a
  missing digest line, a report carrying two blocks), or `no_sealed_block` when
  the report carries none. A mismatch is recorded, never smoothed over, and it
  is a reason to look before you re-review. Suspect YOUR copy of the report
  first: in the Phase 6 measurement every mismatch came from the parent's copy
  of the reply, HTML-escaping `<` or `>`, never from the reviewer's own report
  (plan-library diagnostic `63a7598e-1b85-4c9d-ba8c-53dcdcfcf96f`, export
  `X-Content-Sha256: 72996261596bff43dc3bbe02e626a1d59c5d4e66279056e952aa76300c5f2ec1`, version 3). Re-save the returned text byte for byte and
  run `check` again. Only a mismatch that survives a faithful copy means the
  blind findings in the report are no longer the ones the reviewer sealed, and
  that one is a reason to re-review.
- **`findings_raised_in`** — `{"blind": <n>, "context": <n>}` (or `null`, see
  the exit codes above), the reviewer's
  per-finding `raised_in` labels counted outside the block: a finding the
  sealed block lists is `blind`, one Pass B raised first is `context`. The two
  counts sum to `findings_count` (your own count), and `review-arm-record.sh`
  marks a row whose counts do not (`findings_raised_in_disagreement`), keeping
  both values.
- **`blind_findings_missing`** — the sealed `A<n>` ids that no
  `raised_in: blind` line cites (`[]` when every sealed finding is carried,
  `null` when the check could not tell the block's end). Compared by id, not by
  count, so a report that drops A2 and labels A1 twice is still named.
- **`blind_findings_unsealed`** — the ids a `raised_in: blind` line cites that
  the seal never listed (`[]`, or `null` as above). A label counts only as the
  LAST token of its line (code-reviewer.md Step 8), one per line, so prose
  quoting the grammar is neither a finding nor a citation.
- **`blind_labels_agree`** — `true` when the labels agree with the seal, `false`
  when they do not (a non-empty id list, or a blind count that differs from the
  sealed count), `null` when it could not tell. A `false` row exited `6` if the
  digest matched and `1` if it did not. It is the row's
  record of what exit `6` said: a count-only disagreement leaves both id lists
  empty, so without it nothing in the row would show one.
- **`blind_check_notes`** — present only when the check printed it: a list of
  sentences naming whatever needs a reader (the re-hash on a mismatch, a relay
  fault, a dropped or unsealed id, a near-miss label, a withheld count). Copy
  it as printed; it is prose for a reader, never a field to branch on.

What `match` does not prove is that the reviewer judged blind. One that read
the PR description before it sealed produces a matching digest too: the seal
attests that the blind findings were not edited afterwards, not the order in
which anything was read. The behavioural measure is the harness-probe suite
`evals/harness/code-review-blind-first/`, and it is a weak one today: its v1
graders pass on any line inside a window around the defect, not on the review
naming the defect (its README's Blind spots; coord finding `c77629c7`), so it
cannot yet tell a persuaded reviewer from an unpersuaded one.

#### Step 4.4b: Arming record — observe the change reach its population, before any PR opens

*(Plan `2026-09-20-a-landed-change-is-never-observed-to-run-on-the-population-it-was-written-for`
Phase 3; dossier `shipped-fix-inert-on-its-population`.)*

Step 4.4 asks whether the CODE is right. Nothing on this path asked whether the
change RUNS on the population it was written for, and the dossier records the
cost: a change lands, reads as correct at its call site, and never fires,
because its tests enter through the changed function instead of the entry point
the population uses. This step records one proposition per changed production
symbol — *an assertion that enters where the population enters was observed
GREEN with this change and RED without it* — as a head-keyed artifact,
`~/.qontinui/arming/<session-id>/<tree-key>.json` (schema `arming-arm/1`), the third
member beside the review record and the handoff record.

**One record per session AND tree, once per PR, before that PR opens.** Each
tree (`--root`) has its own record, keyed by git's canonical top level, and it
holds ONE head at a time — `declare` re-keys only its own tree's record — so two
agents of one session (subagents inherit the session id) working on two trees no
longer overwrite each other's record. For each PR: declare, prove, then render
that PR's trailers (Step 4.5) into its body file. Two PRs cut from ONE tree still
share that tree's record, so finish one before declaring the next there. Each
PR's own evidence is the trailer block in its body. It commits nothing, so it
runs before Step 4.4's reviewer is briefed (the brief carries the record) and
again for any new head a review round causes — `prove` refuses a record
declared for another head, and `trailers` refuses a stale one.

Resolve the base once per PR and pass the SAME value to every call below —
`prove` refuses a `--base` other than the one `declare` read the diff from:

```bash
WT=<the worktree this PR is cut from>
BASE="$(git -C "$WT" merge-base origin/main HEAD)"   # the repo's default branch
```

**1. Read the advisory signal.** `seam-reach.py` lists every changed production
symbol whose only test coverage in this diff enters through the symbol itself
(a real caller exists, no test enters through it). It is ADVISORY: Phase 0
measured it flagging 45% of control PRs, so a flag never stops a run by itself
— it obliges you to SPEAK about the symbol in step 2.

```bash
python3 <workspace-root>/qontinui-claude-config/scripts/seam-reach.py --repo "$WT" --base "$BASE" --head "$(git -C "$WT" rev-parse HEAD)"
```

Exit 0 is a report (read `summary.flagged_symbols`, `summary.unknown_symbols`,
`summary.changed_symbols`); 3 is UNKNOWN (the analysis could not run — say so,
never read it as no flag); 4 is usage.

**2. Declare.** One entry per symbol you arm, and every flagged symbol either
armed or acknowledged as `seam_class: none` with a reason naming it. The patch
arrives on STDIN, never in argv. `seam_class` is one of `gate`, `sentinel`,
`detect_deliver` (proved by a RUN: `arming_test` `<path>::<name>` plus
`enters_via`, the entry point the population calls -- for a hook that GitHub
Actions, systemd or cron runs through a copy an installer wrote, declare
`<repo-script>@<installed-abs-path>`, proved by a reach run; the contract is in
the header of the script the `declare` call below runs), `sweep_narrowing` (a
`count` probe, `expect_n: 0`), `convention` (an `absent_outside` probe),
`counter` (two `metric-delta.sh` readings), `library` (a change to a sourced
bash library that only roster suites call: `arming_test` is a PRE-EXISTING
roster consumer suite, armed by file, and `enters_via` is exactly
`scripts/run-guard-tests.sh`; prefer a consumer the PR does not change) or
`none` (a reason). A diff that
changes no production symbol declares `{"symbols": [], "reason": "<why>"}`,
which renders as the typed `Coord-Arming-None:` discharge.

```bash
cat <<'PATCH' | bash <workspace-root>/qontinui-claude-config/scripts/arming-record.sh declare --root "$WT" --base "$BASE"
{"symbols": [
   {"symbol": "<changed symbol>", "seam_class": "gate",
    "arming_test": "<repo-relative test path>::<exact test name>", "enters_via": "<the entry point>"},
   {"symbol": "<flagged symbol you do not arm>", "seam_class": "none", "reason": "<why, naming it>"}
 ]}
PATCH
```

| `declare` exit | Meaning | What you do |
|---|---|---|
| `0` | recorded — or no session id resolved, and it says "NOT written" | continue; with no session id there is no record, so every later verb has nothing to read — report `arming ABSENT: no session id` |
| `2` | REFUSED: a flagged symbol is neither armed nor acknowledged, or a declared symbol is not one the diff changes | **stop — no PR opens.** Arm the symbol or acknowledge it by name and declare again; if you cannot, take the **stop** below (Step 4.4 item 4's four actions) |
| `3` | cannot measure: HEAD unresolved, the existing record corrupt, the write failed, or no working Python 3 | **skip `prove` and `trailers`** — there is no record for this head to prove or render. The PR carries NO `Coord-Arming` lines and says `arming UNKNOWN: <detail>` in prose (body and report); never armed. Do not loop on declare |
| `4` | usage: a malformed patch or declaration | fix the patch and declare again |

**3. Prove.** In a throwaway worktree of the head it runs each armed test by
NAME at head (must be GREEN), with the PR's production hunks reverted to the
base (must be RED, and not `RED_BY_COMPILE` — a test that no longer compiles
names the changed symbol, which is the bypass), and at head again. For a cargo
test the revert tree also removes the WHOLE test items the PR added in full
and nothing else reads — an added `tests/<name>.rs` target, a fully added
`#[cfg(test)] mod` (top-level or nested in a production `mod`) or a fully
added `mod` inside one, or a fully added `#[test]` fn in any of them (a crate
with no `[lib]` builds every `#[cfg(test)] mod` into one binary, so a sibling
unit test of a new type would otherwise fail the build; a `#[test]` fn the PR
modified is removed like one it added; a helper, a const or any other partial
item stays) — after a control run with only those removals has kept the armed
test GREEN, else it falls back to keeping them. A `RED_BY_COMPILE` is D4 only
when every located break in the armed test's file lies in the armed test's
own module or its own code: a same-file free fn, or a method of a type it
names, in its module or one around it, not shadowed by a closer same-named
definition, that it reaches (by name through `use super::*` or `use super::x`,
grouped uses included, or by a `super::` path); or an enclosing `use`
whose binding reaches it that way and is named there. A break elsewhere in that
file reads UNKNOWN `cause not isolated`.
When the revert build still
breaks in ANOTHER production file's inline tests, two further tiers act on
the files the compiler names: tier d removes each such file's whole
`#[cfg(test)] mod` from both trees (again behind a GREEN control run), and
where tier d cannot (an attribute above the cfg, a path into the module, an
impl inside it) tier e restores the items the PR changed there to their base
text, or removes ones it added, in the revert tree only, each proven
unreachable from the armed test. Neither tier touches the armed test's own
file. The proof lists every edit under
`test_isolation.reverted_test_regions` (a removed modified fn as kind
`test_fn_modified`); tier d and e entries carry a `tier`
(`d_dependent_inline`, `e_restored_to_base`, `e_added_removed`). The
`arming-record.sh` header, "TEST ISOLATION", is the contract.
Probe classes run their probe at head and at the base. A
`library` symbol runs its consumer suite through the roster runner
(`--platform <p> --only-suites`) at head, with ONLY the library reverted, and at
head again; a red the revert run explains only by a function or variable the
change added reads `red_kind: reach`, or `reach_added` when the PR also wrote
every such name into the consumer -- it proves the consumer reaches the new
code, not that an assertion judges it (the header's PROVE, `library`).

```bash
bash <workspace-root>/qontinui-claude-config/scripts/arming-record.sh prove --root "$WT" --base "$BASE"
```

| `prove` exit | Verdict | What you do |
|---|---|---|
| `0` | ARMED — every armed symbol observed | continue to step 4 |
| `2` | INERT_OR_VACUOUS — green with the change reverted, red at head, `RED_BY_COMPILE`, or a static bypass (the test never enters through `enters_via`, or `enters_via` has no caller of its own) | **stop — no PR opens.** The change is not observed to reach its population. Fix the test so it enters where the population enters (a new commit: re-run Step 4.4 on the new head, then this step), or re-declare the symbol honestly — and a re-declare after an INERT verdict REQUIRES a re-review (Step 4.4 items 3–6) handed the fresh `show` output before any PR opens. If neither is possible, take the **stop** below |
| `3` | UNKNOWN — a toolchain unreachable, the prover's own scripts lost mid-run (`tooling:`), a run that did not execute exactly one test, a flaky red, a timeout, a caller census TRUNCATED at its cap, or an `enters_via` defined in several files with no call site attributable to the declared one; or `nothing armed to prove` for a record whose symbols are all `none` | `nothing armed to prove` is the expected answer for a none-only record: go to step 4. A `census TRUNCATED` UNKNOWN is cleared by re-running `prove` with a larger `--census-limit N` (default 500); an `enters_via` name defined in several files is cleared by declaring it path-qualified, `<path>::<symbol>` or `<path>::<Type>::<method>`. A `tooling:` UNKNOWN is the prover's own scripts, never the PR: re-run `prove`. Any other UNKNOWN is reported as `arming UNKNOWN: <detail>` in the PR body and in your report — **never rendered as armed** — and the PR may still open |
| `4` | USAGE — declared for another head, another session's record without `--trust-artifact`, a `--base` other than declare's, or a record that no longer validates | fix the invocation (declare again for this head) and prove again |

The exit-2 row says `stop — no PR opens` and the exit-3 row says `never
rendered as armed` VERBATIM: those two phrases are the convention check #74
reads (it does not parse prose), so keep them exact in any copy of this step.

**A stop is Step 4.4 item 4's four actions, not a pause.** When `declare` exit
`2` or `prove` exit `2` cannot be resolved in this run: do **not** open the PR;
do **not** stamp SHIPPED (Step 0.5's IN PROGRESS block stands); register a coord
gate for the blocked work (Step 6.5's mechanics, spec `_gate-registration`) and
**quote the returned `gate_id`**; report the run as `waiting`, never complete.
The arming record is already written by `declare` and `prove` — leave it: an
INERT proof on file is the honest record, and it is what distinguishes *stopped
by an observed inert change* from *the step never ran*.

**4. Render the trailers — never type them.** Step 4.5's trailer block carries
exactly what `trailers` prints, verbatim:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/arming-record.sh trailers --root "$WT"
```

It prints `Coord-Arming-Head: <head>` and then one `Coord-Arming:
<seam_class>|<test>|<enters_via>` per armed symbol, or one `Coord-Arming-None:
<reason>` when nothing is armed — and it prints them only for what is on file
for the CURRENT head with a passing proof. Exit `2` (refused: a stale head, an
armed symbol whose last proof is not ARMED — including one that proved
UNKNOWN) or `3` (no record) means the PR carries **no** arming lines: quote the
refusal as `arming UNKNOWN: <detail>` (or `arming ABSENT`) in the body and the
report. Never add a `Coord-Arming-None:` by hand to fill the gap — a
hand-written discharge is exactly the unobserved claim this step exists to end.

#### Step 4.5: This plan's PR bodies MUST carry a line-anchored `Plan:` marker

> **Lane mode (`--lane`):** this step, Step 4.5b and Step 4.8 do not run for the lane repo — L4's release replaces them, and they run once for the lane PR at batch close (L5). Step 4.7 records that no PR was opened.

*(Plan `2026-08-16-plan-corpus-authority-and-run-provenance` Phase 3.)*

When you open a PR for this plan's work, the body **must contain a line whose
FIRST non-whitespace text is the marker**:

```
Plan: <plan-stem>
```

(`Work-Unit: <slug>` is the equivalent spelling for a non-plan work unit; either
one is harvested.) Put it on its own line — conventionally in a trailer block at
the end of the body, beside `Session-Id:`. A `Plan:` line also carries the
delivery scope described under **DECLARE THE PHASES THIS PR DELIVERS** below, a
one-phase plan included (a `Work-Unit:` line has no scope grammar).
A PR this run opens for other work, such as a fix found on the way, carries no
marker line naming this plan, in its body or in any commit message.

**A case-2c successor carries more than the trailers.** When Step 0.5's
route-around check made this run a case-2c adopter, the PR's TITLE also carries
`supersedes <owner/repo>#N` for each routed-around predecessor, and the body
discloses the adoption — Step 4.5b item 5 says where, and Step 0.5's "Case 2c
route-around duties" PR half says what.

**A prose mention does NOT count, and this is the single most common way the
citation index goes empty.** coord's harvester is line-anchored:
`parse_plan_citations_scoped` and `scan_citation_lines`, in
`qontinui-coord/crates/coord/src/data/repo_branches.rs`, trim each line and
strip a leading `plan:` / `work-unit:` / `unit:` **prefix**, so only a line
that *starts* with the marker yields a slug. coord reads a body on one of
two paths, and both parse it with these functions: `markers_of`, in
`qontinui-coord/crates/coord/src/pr_body_citation_rederive.rs`, once its
retraction ledger is ready, and `ingest_pull_request`, in
`repo_branches.rs`, before that. So a body with no marker line yields no
citation.

Diagnosed live on 2026-08-16: `qontinui-web#994` and `qontinui-runner#1044` both
opened with the slug in prose on line 1 — *"Implements the qontinui-web half of
plan `2026-08-10-plan-and-prompt-library-in-web` — …"* — and recorded **zero**
citations, while the work unit existed and the webhook fired normally on
`opened`. Neither the hard FK nor backticks were involved (the normalizer strips
backticks; test `normalize_slug_backtick_wrapped`). The only thing missing was
a marker line, and this skill had no instruction to write one.

**Why it matters beyond tidiness.** `shipped` is a DERIVED work-unit status:
coord derives it from the unit's PR citations (`reduce_delivery_inputs`, in
`delivery_view.rs`). No citation means no evidence, which means the unit can
**never** derive `shipped` no matter how completely the work landed — and
`shipped` is what Step 6.5's gates, the dashboards, and the reclaim engine's
`work_unit_shipped` signal all read.

**What the marker claims, and what it does not.** `Plan:` says *this PR is
ABOUT plan X* — the indexability and the durable plan→PR edge above. It does
**not** say *this PR DELIVERS plan X*, and coord tells the two apart from the
PR's own changed-file set: a webhook-captured citation (`pr_body` /
`commit_message`) whose changed paths are all plan documents — a `plans` path
segment with a `.md` suffix — is classified as a *document citation* and
excluded from the delivery derivation, so it neither derives nor blocks
`shipped`, while a `manual_backfill` citation always counts as delivery. So
carrying the marker on a docs-only PR — one that merely re-stamps the plan file
`VETTED` — is correct and cannot forge `shipped`, and a real delivery PR is
unaffected.

*(Plan `2026-09-04-docs-only-plan-marker-prs-derive-shipped` Phase 1 —
qontinui-coord#1924, `483659578` on `origin/main`; the plan is stamped SHIPPED
2026-09-07. Before it, a docs-only PR's citation DID derive `shipped` — measured
2026-09-04, 10 units affected, 9 reading `delivery.shipped: true`, 8 off a SOLE
docs-only citation. That defect is repaired; it was never a reason to omit the
marker, which every lifecycle skill still requires.)*

**DECLARE THE PHASES THIS PR DELIVERS.** The marker line of a PR that implements
plan work always takes a delivery scope after the stem, a one-phase plan included
(a docs-only plan-stamp PR keeps the bare marker):

```
Plan: <plan-stem> phases: 2,3
Plan: <plan-stem> delivers: complete
Plan: <plan-stem> delivers: partial
```

Write the phases **this PR actually implements** — not the phases the plan has.
`delivers: complete` is for a single PR that lands the whole plan;
`delivers: partial` is for one that delivers less than all of it without a clean
phase list.

**A lettered plan's PR writes its labels.** When the plan's phases are headed by
labels (`A1`, `B5`), the scope names them: `Plan: <plan-stem> phases: B5` (or
`phases: B5,B6`). Never map a label onto an integer index, and never write
`delivers: partial` in its place — a Done-when link `#B5` lands only once a
landed citation scopes `B5` AND the unit's phase declaration carries `B5`, or
once any landed citation declares `delivers: complete` (`addressing_entry` and
`unit_delivery` in qontinui-coord `crates/coord/src/prompt_document_claims.rs`).
A body edited AFTER the PR lands rescopes nothing (`pr_body_citation_rederive.rs`),
so a landed PR that went out without the label scope is credited through
`coord_work_unit_add_citation` with `delivery_scope: {"phase_labels": ["B5"]}`.
That call writes the PR-level citation row (no commit sha): it attaches to that
row when it has no scope, unions into it when it holds labels only, inserts it
when the PR has none, and answers `already_set`, changing nothing, when that row
already holds an attributed scope (a body marker's `delivers: partial` or
numeric `phases:` list).

**A one-phase plan's PR takes the scope too.** Write `delivers: complete` on the
one PR that lands the phase. When the phase spans several PRs, each PR that
leaves it unfinished carries `delivers: partial`, and only the PR that finishes
it carries `phases: 1`: a `phases: 1` on an earlier PR reads phase 1 delivered
once it lands, so the plan's `#1` Done-when link lands before the work does.
The reason is `/create-plan`'s Done-when probe template, which offers each claim
an `addressed_by: <stem>#<phase>` link, one-phase plans included. coord's
`addressing_entry` (qontinui-coord `crates/coord/src/prompt_document_claims.rs`)
reads a `#<n>` link as landed only when a landed, non-document citation
attributed phase `n` or declared `complete`. Under a bare marker the link reads `unlanded`, and
only `landed_unconfirmed` fires the verification-failure detector, so the claim
stops guarding the change it was written for. Measured 2026-11-12: a one-phase
plan landed under a bare marker, and both of its Done-when claims read
`addressing_status: unlanded` on a `shipped` unit until a session attached the
scope by hand (plan
`2026-11-12-a-single-phase-plans-pr-carries-no-delivery-scope-so-its-done-when-links-never-land`).

*(Plan `2026-09-13-coord-delivery-cannot-express-partial-delivery`, Phases 2b and
5.)* **The scope is what stops a multi-phase plan being marked delivered off one
landed phase.** coord's `shipped` is *"≥1 cited PR landed ∧ none blocking"* — it
was never *"all phases done"* — so a genuine, correct, multi-file Phase-1 PR
derives `shipped` for a plan with six phases open, the unit drops out of
`/vet-imp-sweep`'s eligible set, and the remaining work is never dispatched
again. Measured 2026-09-15 corpus-wide: **295 units** read `shipped` while their
own `origin/main` stamp names remaining work, **277** of them with stated or
structural residue.

**A bare `Plan:` line is UNKNOWN, not "complete", and that is deliberate** — it
is what every marker written before this convention means, and coord leaves those
verdicts exactly as they are. So omitting the scope changes no recorded verdict.
It does leave the phase axis asleep for your PR, and your PR lands none of the
plan's `#<n>` Done-when links. Adding it is the only thing that makes the
plan's remaining phases visible to the sweep.

Mechanics worth knowing: the scope must be the FIRST thing after the stem
(`Plan: <stem> phases: 1` — a `phases:` later in the line, or in prose, is
ignored by design, because *"Phases 2 and 3 REMAIN"* would otherwise read as an
attribution). Editing a PR body to ADD a scope works — coord attaches it to the
existing citation on the `edited` webhook — but it never REPLACES a scope already
recorded.

**A citation whose scope stays NULL is filled by the delivery-scope backfill,
and an agent runs it — this is not an operator step.** *(Plan
`2026-09-23-delivery-scope-backfill-write-is-operator-only-so-a-mechanical-reconcile-needs-a-human`,
Phase 3.)* This covers a PR that merged before it carried a scope, and a body
edit that coord never attached. The backfill re-parses PR bodies and titles
and writes ONLY `delivery_scope IS NULL` rows, so it is idempotent. It then
re-derives every unit it touched. A live pass can therefore DEMOTE `shipped`
units whose coverage now reads partial, which makes them dispatchable and
spends quota; that cost is why a dial gates it. Read `report.demoted`. The first door is the
agent-authed `POST /coord/citations/backfill-delivery-scope` (qontinui-coord#2449).
It takes your device or agent JWT and your own tenant only, and the tenant's
`citation_scope_backfill_write` fleet dial (`off | dry_run | live`, default
`dry_run`) decides whether it writes. **Read the dial before you rely on a
write, and quote it.** Make one `?dry_run=true&limit=1` call; that writes
nothing and returns `dial`, and an `off` dial answers `403
backfill_write_dial_off`. An UNREADABLE dial also resolves `off`, so that 403
does not prove the operator chose `off`; say so in any gate you register. A
live write can also answer `409` while another pass is running.
- **At `live`:** page `?limit=80&after=<report.next_cursor>` until
  `report.truncated: false`. Loop on `truncated`, never on whether a cursor is
  present. A page reading `report.paced: 1` is re-issued with the
  `next_cursor` it RETURNED, not the one you sent, once the pacer refills. A
  paced page's cursor points at the last unit it finished. If none finished,
  it echoes the cursor you sent, and `null` there means "resume at the head",
  not "done".
- **Read `writes_performed`, not `would_write`.** These and `dial`,
  `dry_run` and `write_requested` are top-level; the pass's own counters sit
  under `report`. `write_requested: true` beside `dry_run: true` means the dial
  downgraded your write to a plan, so a loop that ends at
  `report.truncated: false` has reconciled nothing.
- **After a live pass that wrote anything, verify the EFFECT and record it.**
  This is served policy `production-and-cost`
  `shipped-repair-routes-are-pipeline-behavior`'s procedure; read the clause
  there, not here. The pass's own counters are not the verification. Before the
  pass, read one known-complete control (`shipped: true`, `phases_remaining: []`
  — not `null`, which is UNKNOWN) through `coord_work_unit_list_citations`.
  After it, read the control again, plus the units the pass demoted:
  `report.demoted` counts them and `report.demoted_units` names them. Each
  should read `shipped: false`; a demoted unit reading `shipped: true` is the
  contradiction. Its `phases_remaining` is context, not a verdict. On a build
  with no `demoted_units`, page the dry run (`?dry_run=true`, same `limit`) to
  `truncated: false` BEFORE the live loop, read every unit in its
  `report.planned`, and note those reading `shipped: true`. After the pass, the
  units it actually wrote are each live page's own `report.planned`, minus any
  `report.errors` names as `scope write rolled back`. Read the noted units that
  are also in that live set, until one reads `shipped: false`. A noted unit the
  live pass did not write, or a planned unit that was never shipped, proves
  nothing. If `report.demoted` is above `0` and none reads `shipped: false`,
  that is the contradiction only when every live-planned unit was noted
  beforehand; otherwise a demotion may have landed on a unit that was not noted
  (one unshipped at the dry run, or new to the selection), so record UNKNOWN,
  not agreement. If `report.demoted` is `0`, read one unit from that written set
  instead. Then post ONE `status` finding. Put in it the summed counters, those
  reads, and the serving build sha (`build_sha` from coord's `/health`). Also
  put in each writing page's top-level `notification_id` and `notification`. The
  second is the door's own word for what happened to the operator notice
  (`recorded`, `capped`, `failed` …), so quote it when the id is `null`. A build
  predating the notice (plan
  `2026-09-21-operational-backfill-doors-make-the-operator-do-operational-work`
  Phase 2) returns neither field, so say so rather than inventing one. Reads
  that contradict the counters are the clause's ESCALATE arm: report a defect in
  the pass with a recommendation. This command adds one rule of its own there:
  do not re-run the pass to make the numbers agree.
- **At `dry_run` or `off`, no agent write is possible.** Register an
  `operator_approval` gate recommending the dial be set, a decision made once,
  rather than asking the operator to press the SSO door
  (`POST /admin/coord/citations/backfill-delivery-scope`) for this pass. The
  SSO door stays the operator's lever, and it is the only door that can run
  fleet-wide, from the system tenant.

The backfill cannot correct a scope that is already recorded but wrong. That
is plan
`2026-09-20-a-recorded-delivery-scope-is-permanent-so-a-mis-declared-phase-is-uncorrectable`.

**If a PR for this plan's work is already open without the marker**, do not
force-push a body edit — add the citation instead
(`coord_work_unit_add_citation`, not the delivery-scope backfill above), which
is the door built for exactly this case:

```
coord_work_unit_add_citation(slug=<plan-stem>, repo=<owner/repo>, pr_number=<n>)
```

(HTTP twin: `POST $COORD_HTTP_URL/coord/work-units/<slug>/citations`
`{repo, pr_number, source}`.) It is safe to repeat (`ON CONFLICT DO NOTHING`),
carries no `merged` field to race — coord re-verifies merged-ness at read time,
so it cannot forge `shipped` — and reserved sources (`pr_body`,
`commit_message`, `legacy_backfill`) are rejected so agent-written rows stay
distinguishable from coord's own webhook captures. It requires the work unit to
already exist in your tenant: the door resolves the slug there before it
writes, and refuses one it cannot resolve ("no work-unit with that slug in
your tenant", which the tool's handler in `mcp/tools.rs` and the HTTP twin's,
`post_add_citation` in `work_unit_registry.rs`, return when
`record_work_unit_citation` finds no unit).

**A second line-anchored trailer, in the same block: `Review-Arm:`.**
*(Same plan, Phase 2.)* Beside `Session-Id:` (and `Plan:`, on a PR for this
plan's work), every PR body this run opens **must** carry one line whose first
non-whitespace text is:

```
Review-Arm: <arm> (<disposition>) ~/.qontinui/review-arm/<session-id>.json
```

`<arm>` is one of Step 4.4's six values and `<disposition>` is **quoted from the
served row** — `null` where the read served none, and the failure class where the
read failed. Not a prose arm, and not a disposition inferred from what you did:
the point of the line is that a reader can compare the arm against the row it was
served without re-running the read. A PR body that omits it is exactly the
unfalsifiable shape Step 4.4 exists to end — indistinguishable from a body whose
author reviewed and chose not to say so.

**A third line-anchored trailer, in the same block: `Coord-Reviewed-Head:`.**
*(Plan `2026-09-09-require-review-consumer-is-an-agent-review-gate` Phase 2;
decision record `decision_record/review-consumer-is-an-agent`.)* Beside
`Session-Id:` and `Review-Arm:` (and `Plan:`, on a PR for this plan's work),
every PR body this run opens **must** carry one line whose first
non-whitespace text is:

```
Coord-Reviewed-Head: <reviewed_head_sha>
```

The value is the `prs[]` row's `reviewed_head_sha` for THIS PR, copied from the
review-arm artifact — the exact `git rev-parse HEAD` Step 4.4 item 6 recorded at
the moment the review ran — as the **full 40-hex sha**. An abbreviation is not
evidence: coord's read-side normalizer strips surrounding backticks and
whitespace and lowercases, then requires exactly 40 hex characters, and anything
else is logged at debug and ignored — so a 7-char short sha fails the
normalizer, and a full sha from the wrong worktree simply never equals the
head; both read as no record, never as a pass by prefix.

**Why this line and nothing else.** coord's `require_review` merge gate reads
ONLY this trailer. `parse_coord_trailers`
(`qontinui-coord/crates/coord/src/pr_merge/trailers.rs`) harvests it like every
other `Coord-*` trailer, the webhook ingest upserts it into `coord.pr_labels` as
`coord:reviewed-head=<sha>` with `source='coord_trailer'`
(`qontinui-coord/crates/coord/src/data/repo_branches.rs`), snapshot hydration
puts that label in `PrSnapshot.labels`, and the predicate arm asks one question
of that vector: *is there a recorded sha equal to the PR's CURRENT `head_sha`?*
It never reads the artifact on disk — a file the implementer wrote, on a machine
coord cannot see — and never reads GitHub's `review_decision`, which the
decision record rules out. The label is inert everywhere else in coord: it holds
nothing, schedules nothing, and on a repo where `require_review` is off it only
feeds the shadow counter (`pr_merge_review_gate_shadow_total`) the operator reads
before flipping the setting. A PR body that omits it is, to that gate, a PR
nobody reviewed — however complete `~/.qontinui/review-arm/<session-id>.json`
is — and lands `not-reviewed` the day the tenant opts in. Read it back the way
coord sees it — and note `coord_pr_status` does NOT carry labels (its
label-derived field is `dep_edges`, dependency keys only): while the gate is
OFF, the row is `SELECT label, source FROM coord.pr_labels WHERE repo =
'<owner/repo>' AND pr_number = <n>` (`source = 'coord_trailer'`) on the coord
database; once it is ON and holding a PR, the Check Run summary and the
`not-reviewed` block reason's remedy list the recorded heads themselves.

**A fourth group, in the same block: the arming trailers.** *(Plan
`2026-09-20-a-landed-change-is-never-observed-to-run-on-the-population-it-was-written-for`
Phase 3.)* Beside `Coord-Reviewed-Head:`, every PR body this run opens carries
the lines Step 4.4b item 4 rendered for THIS PR's head — pasted verbatim from
`arming-record.sh trailers`, never typed:

```
Coord-Arming-Head: <40-hex head>
Coord-Arming: <seam_class>|<arming_test>|<enters_via>
```

(one `Coord-Arming:` line per armed symbol, or a single `Coord-Arming-None:
<reason>` in their place when nothing is armed). Once the qontinui-coord Phase 1
change of plan `2026-09-20-a-landed-change-is-never-observed-to-run-on-the-population-it-was-written-for` lands, coord harvests all three keys into `coord.pr_labels`
exactly as it harvests `Coord-Reviewed-Head:`, serves them as the
`arming_coverage` read, and reads them against the PR's CURRENT head. **Until
that change lands the trailers are inert text** — nothing reads them yet — so
write them anyway (they are the record the harvest will read) but never cite
them as observed by coord. The re-review rule below applies to them
too: a push that moves the head needs Step 4.4b re-run and a new rendered block
added by the same body edit. When `trailers` refused or found no record, the
body carries NO arming lines and says `arming UNKNOWN: <detail>` (or `arming
ABSENT`) in prose instead — an absent line reads as absent, which is honest; a
hand-typed one reads as observed, which is not.

**A fifth block, in the same body: the HANDOFF RECORD (`Coord-Handoff-*`).**
*(Plan `2026-09-10-the-fixer-contract-authority-context-and-provenance-on-a-pr-you-did-not-author`
Phase 1; the same shape as `Coord-Reviewed-Head:` by the same decision record.)*
You are the only party who knows what in this diff must NOT be silently
changed. A session that inherits this PR — a coord-dispatched fixer, a
route-around adopter — sees the diff and nothing else, and coord#1815's rescue
shows what that costs: it re-litigated a fork the author had settled and nearly
removed the measurement the PR existed to make. So, **after the last push you
intend to make and before `gh pr create`**, render the record and put it in the
body:

```bash
# WORKTREE = the worktree whose HEAD the PR will carry; PR_BODY = the body file
# you will hand to `gh pr create --body-file`.
cat <<'ITEMS' | bash <workspace-root>/qontinui-claude-config/scripts/handoff-arm-record.sh --repo-dir "$WORKTREE" --append-to "$PR_BODY"
# Replace every <...> line below with real items (or delete the section). A
# `# ` line is a comment; `#328 before x#9` is an item -- PR numbers count.
[load-bearing]
<what must not be silently changed, and WHY — one line each>
[rejected]
<alternative considered, and the reason it lost — so nobody re-litigates it>
[fragile]
<a seam known to break under replay / rebase>
[deploy-order]
<repo#N before repo#M>
ITEMS
```

It writes `Coord-Handoff-Head: <full 40-hex HEAD>` plus one
`Coord-Handoff-Load-Bearing:` / `-Rejected:` / `-Fragile:` / `-Deploy-Order:`
line per item. ~20 lines of *what must not change*, never a transcript; an
empty section is written as nothing, and a record with no items is refused
(an empty record is indistinguishable from an absent one, and absent reads as
UNKNOWN). coord harvests the lines into `coord.pr_labels` on the webhook and
serves them on `coord_pr_status` as `handoff.state: present|stale|absent`
against the PR's CURRENT head — so **a later push makes the record `stale`**;
re-run the command for the new head (it replaces every earlier record in the
body, whatever head it named, because coord pools items across recorded heads
and a retracted item would otherwise linger) and push the edited body over REST,
then read it back:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/pr-body-publish.sh <owner>/<repo> <n> "$PR_BODY"   # refuses an empty/collapsed body, reads it back
gh api repos/<owner>/<repo>/pulls/<n> --jq .body | grep -F "Coord-Handoff-Head: $(git -C "$WORKTREE" rev-parse HEAD)"   # read back the NEW head
```

Not `gh pr edit --body-file`, which exits 1 before writing on the retired
`projectCards` GraphQL prefetch (coord finding `6338f8d4`; the "Re-review rule"
below has the detail). coord harvests the body on the `edited` webhook. The record gates nothing and
prompts nobody; it is read by whoever
inherits the PR. Adopters read it through
`scripts/handoff-arm-check.sh <owner/repo#N>` or the card
(`/babysit-prs` Step 6 → "Adopting a foreign branch").

**A sixth line, in the same block: `Resolves-Followup:`.** *(Plan
`2026-10-10-small-followups-are-recorded-but-nothing-burns-them-down` Phase 6,
D4.)* For each follow-up that Step 4.3 folded into THIS PR, the body carries
one line whose first non-whitespace text is:

```
Resolves-Followup: <edge_id>
```

That is one line per folded edge, using the full UUID from the match. A body
with no fold carries no such line. The line records what the PR claims to fix.
The follow-up itself moves only through Step 4.3 item 4's `fixing` write, made
after Step 4.5b's read-back. **Nothing harvests this line yet**, so never cite
it as observed by coord or web. The read-back of that write is the evidence.
When the PR moves to a new PR (the fresh-branch path below), carry the lines
into the new body.

**Run the repository's pre-push stage when this checkout does not.** Before every
push that moves the branch's head, when the repo's `.pre-commit-config.yaml` puts
hooks in its pre-push stage (a hook whose `stages:` names `pre-push`, or one with
no `stages:` key at all, which runs at every stage) and this checkout's pre-push
does not run each of them (no `$(git rev-parse --git-path hooks)/pre-push`, or one
that does not name every such hook id and is not a hook manager's generated file),
run each such `repo: local` hook whose `entry` is `bash <script>`, from the repo
root over the head, feeding it the line git would, and name any other hook in the
stage as not run. A non-zero exit is a red to fix before pushing. The line git
would feed is:

```bash
printf 'HEAD %s refs/heads/%s 0000000000000000000000000000000000000000\n' "$(git rev-parse HEAD)" "<branch>"
```

**Re-review rule — every push that moves the head needs a new line.** The gate
compares against the CURRENT head, so the moment you push again the recorded sha
stops matching and the PR reads `not-reviewed` until the new head is reviewed.
**Before each such push, and again after it, apply
`knowledge-base/qontinui-specific/coord-ff-lands.md` → "Pushing to a branch
whose PR may already have landed"** (`gh pr view <n> --json state,headRefOid`,
or `coord_pr_status`). coord can land a PR while review runs and leave it
CLOSED, MERGED or even OPEN. A push to its branch then succeeds while nothing
carries it toward `main`. When that section says the PR no longer carries the
push, take its fresh-branch path, and add these steps here:
1. Re-run Step 4.4 items 3–6, then Step 4.4b, on the new branch's head.
2. Push the new branch.
3. Open the new PR through Step 4.5b below — the served door order, then the
   read-back — with the Step 4.5 trailer block, its `Plan:` line only on a
   PR for this plan's work. Its first `Coord-Reviewed-Head:` line is this
   new head's review.
4. Record its `prs[]` row through `scripts/review-arm-record.sh`, using the
   PR number and URL Step 4.5b's READ returned, never the create call's
   output. coord's `mine=true` coverage will not
   attribute a hand-cut branch to this session, so that row is the only thing
   that covers it.

After any push to a PR that still carries it (per the `coord-ff-lands.md`
section): re-run Step 4.4 items 3–6 on the new head (a new
`reviewed_head_sha`, recorded through `scripts/review-arm-record.sh` as before),
then EDIT the PR body to add a second `Coord-Reviewed-Head:` line for it:

```
bash <workspace-root>/qontinui-claude-config/scripts/pr-body-publish.sh <owner>/<repo> <n> "<file>"
gh api repos/<owner>/<repo>/pulls/<n> --jq .body | grep 'Coord-Reviewed-Head'   # read it back
```

`<file>` lives in a private `mktemp -d` dir, never a fixed name in the shared scratchpad
(`knowledge-base/qontinui-specific/common-pitfalls.md` §17).

Not `gh pr edit --body-file`: on this fleet's gh 2.46.0 it exits 1 on the retired
`repository.pullRequest.projectCards` GraphQL prefetch **before** writing, and
its only output reads like a deprecation warning, so a caller that trusts the
printed line believes it edited a body it never touched. The REST route does not
touch projects. Read the body back either way.

coord re-reads the body on every `pull_request.*` webhook including `edited`,
so the edit is harvested; a `pr-merge hydrate` sweep heals a missed one.
Multiple lines, one per reviewed head, are allowed and expected — the older ones
are harmless history that no longer match, and they are the evidence trail, so
never delete them to tidy the body. Never force-push to change a body. Step 4.7
catches the ARTIFACT half of this drift (`contradiction_head_drift`); this
trailer is the half coord's gate reads, and the two agree only when both are
re-written for the same head — a re-review that re-records the artifact and
forgets the body edit leaves a PR that corroborates locally and is refused by
coord. A **base-sync** corroboration is the second way to land there: when coord
(e.g. `qontinui-merge-orchestrator[bot]`) pushes a clean merge of main onto the
PR, Step 4.7 reads the row `corroborated` with `head_relation: base_sync`, but
coord's `require_review` compares this trailer with the PR's current head by
EQUALITY, so the old trailer no longer matches. Step 4.7's script does not
rewrite the trailer; when `require_review` is on, the new head needs its own
reviewed record.

#### Step 4.5b: Open the PR in the served door order — then READ it back before anything uses its number

> **Lane mode (`--lane`):** no PR is opened per plan — this step becomes `lane.sh release` (L4). The batch closer opens the ONE lane PR through this step's door order with the body `lane.sh close` wrote (L5).

*(Plan `2026-09-27-qontinui-pr-zero-byte-sidecar-placeholder-published-as-session-cli`
Phase 2.)* This is the canonical PR-opening step: every instruction in this skill
that opens a PR routes here, and every other command that opens one points here.
It adds no doctrine of its own — the order is served policy and the read-back is
the served rule that a status signal must observe the state it names.

**0. Re-read the plan's status block off `origin/main` first** — the same
pinned read as Step 0.5's pre-stamp re-read, immediately before the PR opens
(D4 of plan `2026-09-17-a-sender-cannot-see-its-ack-and-recon-reads-answer-for-the-credentials-tenant`):

```bash
# The full refspec, exit code read UNPIPED: a bare `fetch origin` in a clone
# whose refspec does not cover main exits 0 and leaves origin/main stale, and a
# failed fetch would let the pinned read below answer exit 0 off an OLD ref.
if ! git -C <plans checkout> fetch -q origin +refs/heads/main:refs/remotes/origin/main; then
  echo "STOP: the fetch of origin/main failed, so the re-read below would read a stale ref"
  exit 1
fi
bash <workspace-root>/qontinui-claude-config/scripts/lib/pinned-read.sh --root <plans checkout> cat origin/main plans/<stem>.md
```

A fetch that fails is a **STOP** — report it; never fall through to the read.

A foreign `COLLISION` / `IN PROGRESS` marker that appeared since the Step 0.45
check-1 capture is a **STOP** — do not open the PR; coordinate with that session.
Exit `2` (UNKNOWN) is a STOP as well, not a pass, and so is exit `1` (the plan is
not on `origin/main`).

**1. The door order is served policy; read it there, not from this line.**
`git-operations` `pr-create-preference-order`, as extended by
`git-operations` `masked-is-not-missing-and-the-loopback-door-precedes-the-fallback`
(`/policy get policy git-operations`). The doors those clauses name, and how each
is reached from here:

- `coord_create_pr` (MCP) or its HTTP twin;
- the runner's loopback door, `POST http://127.0.0.1:9876/vcs/pull-requests`,
  a JSON body with `repo` (`owner/name`), `head` and `title` required, and
  `base` and `body` optional. ⚠️ **Transitional:** on a runner build that
  carries plan `2026-10-04-coord-pr-hold-without-github-drafts` Phase 5 the door
  also takes `hold` (`{reason, kind?}`), refuses a `draft` key with 422, and
  reports a requested hold the response does not echo as UNHELD, and
  `qontinui-pr create` takes `--hold <reason>`. An older build still takes
  `draft` (`--draft`) and knows no `hold`, so hold per
  `knowledge-base/qontinui-specific/coord-merge-train.md` → "Holding a PR" and
  read the PR back rather than assuming either field took.
  `qontinui-pr create --title <t> --body-file <f>`
  is its client and finds the nonce and the port in the session `.mcp.json`
  itself. Write `<f>` in a private `mktemp -d` dir, never as a fixed name in
  the scratchpad every subagent shares (`knowledge-base/qontinui-specific/common-pitfalls.md` §17). To call the door directly, take the nonce header and the port from
  that file's coord-mcp entry (the port is 9876 only on the primary runner),
  stage the header in a private file and pass `curl -H @file` — never on argv,
  where every peer session on the box can read it;
- `gh pr create`, which attributes the PR to the operator's GitHub account, so
  say so in the report.

Never `gh pr merge`, never `--admin` — coord is the sole merge authority.

**2. READ IT BACK. The PR exists only when a read shows it**, whichever door
answered and whatever it printed or exited:

```bash
PUSHED_HEAD="$(git rev-parse HEAD)"   # in the worktree you pushed from
gh pr list --repo <owner/repo> --head <branch> --state all \
  --json number,url,state,headRefOid \
  --jq ".[] | select(.headRefOid == \"$PUSHED_HEAD\") | \"\(.number) \(.state) \(.url)\""
```

or, when a door did return a number, `coord_pr_status(repo, number)`, whose
`head_sha` must be that same head. The PR exists only when a row's `headRefOid`
is the head you pushed. `--state all`, because coord can land and close a PR
within seconds of its creation, and an open-only read then reports it as never
proposed. A row carrying a DIFFERENT head is an earlier push, not this one —
`knowledge-base/qontinui-specific/coord-ff-lands.md` → "Pushing to a branch
whose PR may already have landed" decides whether it still carries yours.

- **An empty read right after a create is UNKNOWN, not absent**: GitHub's list
  can trail the create. Re-read about 10 s later.
- **Two empty reads = no PR.** Do not report one opened; take the next door in
  the order above, and read back again after it.

**3. Every downstream use of a PR number in this skill takes it from THIS
read**, never from the create call's output: the review-arm `prs[]` row
(`number`, `url`) Step 4.4's recorder writes, Step 4.3 item 4's `fixing`
write (run it now, for every fold), the Step 4.5 trailer edits
(`pr-body-publish.sh <owner>/<repo> <n> <file>`), Step 4.7's corroboration,
and Step 6.5's gates. A number no
read returned is a number nothing verified.

**4. Why the create call's word is not enough.** `qontinui-pr create` prints
the PR URL on success, but prints the raw response body when that body has no
`url` field — so its stdout is a hint, never the proof. Empty stdout from a
create that exited 0 is the signature of dossier
`qontinui-pr-shim-zero-byte-opens-no-pr` (findings
`1f68e51b-2eb5-4ca9-a635-bf0400689cba`, `a67bac1f-081b-433a-8fb8-06482eea0b89`):
a zero-length `qontinui-pr.exe` on PATH runs under Git Bash as an empty script,
exits 0, prints nothing and opens no PR. Read the hint as a reason to expect an
empty read — the read is still the verdict, whichever way the hint points. That
is served policy `ux-priorities` `a-status-signal-must-observe-the-state-it-names`
applied to your own tool: a create's exit status observes a process, not a PR.

**5. A case-2c successor: the route-around PR half.** When Step 0.5's
route-around check made this run a case-2c adopter, this PR IS the successor,
and Step 0.5's "Case 2c route-around duties" PR half runs here.
**IMMEDIATELY BEFORE the create call, re-run `/vet-plan`'s case 2c conjunct 2
for every predecessor** (its author's census row, `claude-successor.sh <sid>`,
the PARKED `resource:` probe). A predecessor whose author now reads LIVE or
UNKNOWN is left out of the `supersedes` title and out of the adoption
disclosure: STOP that predecessor, name it, and report it. In a chained
supersession, a STOP on #M STOPs the #N handled only through it as well:
leave #N out of the `supersedes` title too, and leave its close chain on #M.
Every predecessor below is an OPEN PR: prior art (a closed-unmerged PR, a dead
author's bare branch) is never superseded, parked, re-pointed or closed, and is
only credited in the body. The title
carries `supersedes <owner/repo>#N` for each routed-around predecessor and the
body carries the disclosure (items 3 and 4, written before the create call);
then, after item 2's read-back has shown the PR, park each predecessor with a
comment naming this PR, re-point the gates the adoption half recorded, and
register each predecessor's close (items 5-7). **Again after the create, before
parking a predecessor and before re-pointing its gates, re-run `/vet-plan`'s case 2c conjunct 2 for
it** — its author's census row, `claude-successor.sh <sid>` for a death read
on this device, and the PARKED `resource:` probe (a probe whose `delivered_to` names only your own session id counts as PARKED: the live holder it reached is you) — because time has passed
since adoption. LIVE or UNKNOWN STOPs that predecessor: name it, leave it
unparked and its gates where they are, and report it; in a chained
supersession a STOP on #M STOPs its #N too, leaving #N unparked and its close
chain on #M. Parking and re-pointing never
run before the read-back, because before it there is no successor to name.
Then, still here, rewrite the stamp's `History:` line — and only as far as the
work actually went, over EVERY owed product this run knows of — the line's
own and any it inserted at Step 0.5. When every one of them has an
opened successor and is parked, `route-around owed` (or a previous partial
record) becomes `route-around opened as <owner/repo>#P[, …]`. When any is
still owed — its conjunct-2 re-check STOPped it, it belongs to a later PR of
a multi-repo plan, or it is an open healthy predecessor left to land (owed
until it merges, when status-guard rule 6 discharges it) — write the partial form `route-around opened as
<owner/repo>#P; owed for <owner/repo>#N[, …]`, which the next run's
route-around check reads as owing exactly those. The transition rewrites only
the head, the `owed for` segment and the `work products:` segment, and keeps
every other segment. **A PR the transition takes out of `owed for` — it now
has an opened successor and is parked — is MOVED into `work products:`, never
dropped.** Status-guard rule 6's open-PR hold and its Close exit read only the
PRs the line names (`work products:`, `owed for`, `route-around opened as`,
`superseded successors:`), so a parked predecessor that left `owed for` and
sat in no other segment would stop being named, and an `OBSOLETE` close would
then leave that parked draft open with its close chain withdrawn. That is the
case for every PR on an inherited line (`inherited from <source stem>; owed
for …` carries no `work products:` segment) and for every input (b) product
inserted into an existing line. Append it to the line's `work products:` list,
or create that segment in its slot in the order below when the line has none;
never list a PR twice (one the list already names is not added again, and a PR
the chained supersession below moves to `superseded successors:` goes there
instead). A `work products:` segment ahead of the head does not make its PRs
owed: the line's products are still only its `owed for` items (Step 0.5). The
one segment order is:
`History: [adopted from …; ][work products: …; ]route-around opened as <owner/repo>#P[; owed for …][; superseded successors: …][; inherited from <source stem>][; route-around discharged: …][; prior art: …][; gates: …]`.
An inherited line (head `inherited from <source stem>`) is this run's
route-around line: its head becomes the `; inherited from <source stem>`
segment, and no second line is added. A line whose head is a
`route-around discharged: …` record keeps that record verbatim: it moves to
its `; route-around discharged: …` slot above, and `route-around opened as
<owner/repo>#P` is inserted at its place as the head. In a chained supersession (#P
supersedes a routed-around successor #M), #M leaves wherever the line named
it (`owed for`, or a finished head `route-around opened as <owner/repo>#M`,
which `route-around opened as <owner/repo>#P` replaces) and is added
to `; superseded successors: <owner/repo>#M[, …]` (not to `work products:`),
which is then kept
verbatim, so #M stays named on the line while it is open and status-guard
rule 6 still reads it. Publish it with `land-plan-stamp.sh --based-on "<blob of a fresh pinned
re-read>"`, exactly as Step 0.5 lands its stamp (exit 7 STALE BASE: re-read,
re-apply, land again). Step 6's SHIPPED stamp carries that line forward as it
stands.

#### Step 4.6: Record every identified-but-unowned follow-up as an edge

*(Plan `2026-08-16-plan-corpus-authority-and-run-provenance` Phase 7.)*

Implementation routinely surfaces work this plan deliberately will not do — an
out-of-scope defect, a premise that turned out false, a fix whose blast radius
belongs elsewhere. Writing *"worth its own plan"* into the plan body is
necessary but **not sufficient**: the plan is about to be stamped SHIPPED and
stop being read, and the sentence becomes unrecoverable from the data.

**For each one, record it against the plan's work unit:**

```
POST $WEB_API/api/v1/plan-library/{artifact_id}/edges
{ "relation": "spawned_followup", "note": "<what was found, in one or two sentences>", "to_id": null,
  "anchors": [ { "repo": "<owner/name>", "path": "<repo-relative/file.py>", "line_start": 17 } ],
  "size_class": "trivial" }
```

**Every new follow-up carries `size_class` and either `anchors` or
`unanchored_reason`.** *(Plan
`2026-10-10-small-followups-are-recorded-but-nothing-burns-them-down` Phase 6,
D2/D3.)* These fields are what let Step 4.3 of a later session match the
follow-up to its diff, and what the follow-up sweep batches on. Without them,
the follow-up can be read but never matched.

- **`anchors`**: one entry per file the fix touches, up to 100. `repo` is
  `owner/name`. `path` is repo-relative with forward slashes, no leading `/` and
  no `.` or `..` segment. A path in any other form is refused with the reason,
  not rewritten. `line_start` / `line_end` / `symbol` are optional hints. Lines
  drift, so matching uses only `(repo, path)`. Name the file that will CHANGE,
  not the file where you noticed the problem.
- **`unanchored_reason`**: send this INSTEAD of `anchors` only when the
  follow-up names no file you can point at, for example a missing capability
  whose home is not decided. Write it as a non-blank sentence saying why. It
  contradicts a non-empty `anchors`.
- **`size_class`**: pick one of the three classes below. Omitting it records
  the follow-up as UNCLASSIFIED, and Step 4.3 never folds an unclassified one.

| `size_class` | the expected fix |
|---|---|
| `trivial` | is **non-executable**, by the definition the follow-up sweep's checker proves per file (plan Phase 2, D7). It changes no executable token: a comment, the TEXT of an existing docstring or statement string (adding or removing one is executable), or a file outside the repo's declared code paths. A doc comment or docstring that adds or changes a code fence or a `>>>` example is executable, because doctests run |
| `small` | is one PR-sized change within about three files, and raises no design question |
| `plan_sized` | needs design, touches several repos, or needs a plan of its own |

When unsure between two classes, pick the larger one. A follow-up classed too
small gets folded into a PR whose review never expected it, while one classed
too large only waits longer.

Web accepts the three fields as optional today, so a note-only follow-up is not
refused. That changes when plan Phase 6 step 6's refusal deploys: from then on
a follow-up with no `size_class`, or with neither `anchors` nor
`unanchored_reason`, answers `422`. Send all of them now.

- `artifact_id` is the plan's own `agent.work_artifacts` row. Resolve it
  through the doors in the plan-corpus preamble's order, **never with
  `?q=<stem>`** — `q` is full-text over **title and body only**, so a by-stem
  `q` probe returns a false negative for a plan that is present (measured
  2026-08-22; `CLAUDE.md` -> "Plan corpus authority"). First the runner door,
  `GET http://127.0.0.1:9876/plan-library/search?kind=plan&slug=<stem>` (no
  credential — the runner attaches its own device JWT; a non-2xx names the
  host the runner dialled, an observation about that base and nothing else);
  then the deployed door,
  `https://api.qontinui.io/api/v1/plan-library?kind=plan&slug=<stem>` with a
  device JWT. On either, check that the returned `slug` equals the stem — a
  backend predating the `slug` filter ignores the parameter and returns an
  unfiltered page — and fall back to `?kind=plan&work_unit_slug=<stem>`, the
  older exact column the adapter writes for scanner-written plans only
  (`body_push.rs`, `kind == Plan`). If both return nothing, page
  `?kind=plan&limit=200` and match the `slug` field yourself.
- **A zero-result resolution is UNKNOWN, and it does NOT license skipping this
  step.** The plan-library body sync is a property of each writing device's
  runner build (opt-in under `QONTINUI_PLAN_LIBRARY_SYNC=1` before plan
  `2026-09-03-plan-library-write-door-nonce-authorized-and-body-sync-on-by-default`
  Phase 3, on by default after it) plus the tenant's `plan_capture` dial, so on
  a tenant where it has never run there is no artifact row to hang an edge on
  — and this step, whose entire purpose is that the follow-up not be lost,
  would lose it silently. When the artifact cannot be resolved: keep the
  follow-up in the plan body, say in the session report that the edge was NOT
  written, and record `corpus_health` from the list result (or, where the
  backend serves none, the served `plan_count` against
  `git ls-tree --name-only origin/main plans/` in your plans repository) beside
  the zero — the observation, never a cause. **Naming a cause for any door
  that failed still requires the second-instance probe below.** Without it you
  have not observed a cause, you have guessed one. Do **not** report this step
  as done.
- **`to_id` is null on purpose** — that is what makes it *unowned*. It is claimed
  later, when someone actually writes the plan, with
  `PATCH /api/v1/plan-library/edges/{edge_id}` `{"to_id": "<new artifact uuid>"}`.
  A follow-up too small for a plan closes another way, through its own closure
  state, `POST /api/v1/plan-library/edges/{edge_id}/resolution`. A later
  session's Step 4.3 fold moves it to `fixing`, and coord's land record moves it
  to `fixed`. The sweep writes `already_fixed`, and the operator page writes
  `dismissed`.
- **`note` is required, and it is the only free text.** Write what a stranger needs to
  act: the symptom, the file:line if you have it, and why this plan did not fix
  it. "Out of scope" alone is useless six weeks later.
- Repeating an identical note is a no-op (a partial unique index keys on
  `(from_id, relation, trimmed note)` for null-target rows), so a re-run of this
  step is safe. Re-posting the note of a follow-up that was already resolved
  returns that resolved row, and its `state` says so.

> ⚠️ **Probe a second, independent instance before you name a cause.** Before
> asserting *why* any door in this step failed — the plan-library 404s, the
> corpus is frozen, the backend is down, this build predates the route — you
> must first ask a **second, independent instance of that same door**. For
> `$WEB_API` that second instance is prod:
>
> ```bash
> curl -sS -o /dev/null -w '%{http_code}\n' \
>   'https://api.qontinui.io/api/v1/plan-library?kind=plan&limit=1'
> ```
>
> (`https://api.qontinui.io` is the production backend — a single environment,
> despite the `qontinui-staging-*` resource names;
> `knowledge-base/qontinui-specific/service-architecture.md` -> "Production
> topology".)
>
> **This rung is unconditional.** It needs no coord, no MCP tool, no gate, no
> credential and no plan-library device token — a bare status code is enough to
> falsify a mechanism, and even a `401` proves the route is *served*, which is
> exactly the claim a local `404` was about to be used to deny. There is
> therefore no environment, and no degraded transport, that excuses skipping it:
> one `curl` satisfies this clause in full.
>
> **It gates the CAUSE, never the OBSERVATION.** "`$WEB_API` 404s on
> `/api/v1/plan-library`" is a measurement and is *always* reportable, probe or
> no probe. "the surface isn't served", "the backend is down", "the running
> build predates the route", "the corpus is frozen" are *causes* — none of them
> is reportable, and none may be written into the run report or a follow-up
> note, until the second instance has been asked.
>
> **If the second instance cannot be reached either, that is UNKNOWN** — it is
> *not* confirmation of the local mechanism. Two silent doors are two silent
> doors. Say UNKNOWN, and name both probes you actually ran.
>
> **Why this clause exists.** The defect was measured five times — four of them
> dated 2026-08-25 through 2026-08-28 — and **every one landed at this step**
> (plan `2026-08-28-probe-first-belongs-in-the-diagnosing-commands` §2–§3). The
> fifth is the one that settles the rule. It named a *correct* local mechanism,
> "the running process predates the code on disk", measured with two independent
> signals per served policy `verification-and-evidence`
> `deployed-liveness-independent-signals` — and **still recorded the wrong
> remedy**, because it never asked prod. The corpus was FROZEN behind the
> `QONTINUI_PLAN_LIBRARY_SYNC` dial named in the bullet above, so the backend
> restart it prescribed would not have made the edge writable either. More
> careful *local* diagnosis is therefore not the fix: the half a session sees
> from its own box answers only "why does MY localhost 404", while the half that
> determines the remedy is visible only from a second instance.

**Read them back** with `GET /api/v1/plan-library/followups` (open only, oldest
first); they also ride on `GET /plan-library/candidates` as `open_followups`, so
"what should I pick up next" includes work that has no plan yet.

**Why this step exists at all.** Sibling Step 4.5 was added because the same
class of omission had already happened once — the marker line nobody wrote, so
the citation index sat empty. This is that failure one level out. Demonstrated
on 2026-08-16: `2026-08-10-plan-and-prompt-library-in-web` shipped having
surfaced two real follow-ups, both written into its body, and afterwards coord
could answer nothing about them —

```
status        : shipped
metadata keys : depends_on, phases, source_path
citations     : 2
body          : NOT STORED — coord.work_units has no content column
```

Recovering them took reading the markdown and running a corpus-wide search per
candidate. Neither was owned by any plan; both had to be re-derived by hand.

**Do not** use this for work this session is going to finish — that is
"finish to zero", not a follow-up. And do not use it for a dependency on another
work unit, which is a DAG edge (`metadata.depends_on`), not a follow-up: the
distinction is whether the work **exists yet**.

Best-effort: a failure here never blocks the commit or the PR. But say plainly in
the run report which follow-ups you recorded and which you could not, so an
unrecorded one is visible rather than lost.

#### Step 4.7: Corroborate the review-arm artifact against coord — AFTER the PRs open

*(Plan `2026-09-03-every-verification-signal-is-written-by-the-implementer`
Phase 3.)*

Every field Step 4.4 wrote into `~/.qontinui/review-arm/<session-id>.json` was
written by the session that performed the review, so nothing in that file can
contradict it. coord's PR status card can: it is twin-derived, no session wrote
it, and it names the commit actually at the PR's head. This step reads that card
for every PR this run opened and turns a disagreement into a **failure**, not a
note.

**It runs here, after Step 4.5, and not inside Step 4.4 — by necessity, not
choice.** Step 4.4 sits above PR creation, and at that moment coord holds no
PR-scoped observation of the diff at all: `coord_pr_status` is keyed on a PR
number that does not exist yet. So the artifact is written in two stages — the
review's own claim before the PR opens, coord's observation after — and this is
the second stage.

```bash
bash <workspace-root>/qontinui-claude-config/scripts/review-arm-corroborate.sh --tree-root <a live worktree of the repo named like the reviewed checkout>
```

**Run it in the background.** Door calls and tree re-measures are serial, each bounded by `REVIEW_ARM_CORROBORATE_TIMEOUT` (default 600 s), so a run can take up to (N+1+T) × that budget (N PRs, the coverage call, T checkouts re-measured). Start it with the Bash tool's `run_in_background` (or watch it with Monitor) and read the verdict line when it exits — a foreground call under the tool's 120 s / 600 s timeout is killed with no verdict.

**Run the peer-land probe here too, and before every rebase** *(plan
`2026-09-05-a-verification-report-never-states-the-tree-it-read` Phase 5)*:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/landed-since.sh check
```

With no globs it re-uses every glob this session recorded — the union of
`/preflight` step 4b's and Step 0.45's, since a second `record` merges rather
than overwrites. Pass globs explicitly only to NARROW the question: given globs
replace the stored ones, and a repo with no recorded baseline reads `3`, never
a false clean. Exit `1` names the
commits, the files and the PR numbers that landed into your paths since you
started — **read them before you rebase**, because the work may already be
done and a conflict is a much worse way to find out. Exit `3` is INCOMPLETE (a
failed fetch, a glob that reached no checkout, a missing baseline) and is never
an all-clear. It answers a question no coord surface does: served policy
`coordination` `concurrent-duplicate-discovered-at-write-time` says the
advisory surfaces answer *"who has DECLARED this"*, not *"has this already been
DONE"*.

`--tree-root` names a checkout of the repo to RE-MEASURE (default: the current
directory). It is matched against each row's recorded `root=` by directory
NAME, so pass a checkout's top directory (not a subdirectory) named like the
checkout the review measured — under the usual `agent-worktrees/<id>/<repo>`
layout, the repo name. **One `--tree-root` per repo is
enough** — repeat the flag once per repo the artifact's `prs[]` spans; a row
whose repo no `--tree-root` covers is UNKNOWN (plan
`2026-09-19-review-arm-corroborate-multi-worktree-false-tree-moved`). The
script lists every live worktree of that repo with that name and binds each row to the
worktree(s) that stood at the row's own recorded head, at the row's own
recorded time — you do not need to offer the specific worktree a row was
reviewed in, and a same-named worktree is never treated as a substitute for
one that is missing or cannot answer. A row that cannot be bound, or whose tree cannot
otherwise be compared, is reported as `unknown_tree`, which is UNKNOWN rather
than a false contradiction, but it establishes nothing.

It resolves the artifact from the same
`${QONTINUI_AGENT_SESSION_ID:-${CLAUDE_CODE_SESSION_ID:-}}` Step 4.4 keyed it
on, reads `coord_pr_status(repo, number)` for every `prs[]` entry through the
session's own coord-mcp nonce
(`<session-workdir>/.claude/skills/coord-revive/coord-revive.sh call`
— so it needs no MCP client), reads `coord_pr_status(mine=true)` for the PRs
coord attributes to this session, appends one `corroboration[]` row per PR plus a
`coverage` row to the artifact (merged, atomic — nothing Step 4.4 wrote is
touched), and exits on the **worst** verdict:

| exit | verdict | what it means | what you do |
|---|---|---|---|
| `0` | **CORROBORATED** | every PR's coord `head_sha` equals the artifact's `reviewed_head_sha` — or differs from it only by **proven base-sync steps** (`head_relation: base_sync`: clean merges of the base branch, or empty commits, after the reviewed head; counted by the verdict line's `base_sync=K` token) — the re-measured tree equals the artifact's `reviewed_tree` (or, on a `base_sync` row, advanced clean onto one of its proven steps from a tree recorded clean at the reviewed head), and the coverage read found no PR coord holds for this session that `prs[]` omits | proceed — but read the `coverage=` half of the verdict line too, below; a `base_sync` row does NOT satisfy coord's equality-based `require_review` gate (Step 4.5's trailer paragraph) |
| `2` | **CONTRADICTION** | `contradiction_head_drift` — the PR carries code the review did not see, and the row's `head_relation` names the measured fault: `new_commit` (a commit after the review changes the tree), `conflicted_merge` (a merge whose conflict resolution no review saw), `evil_merge` (a merge carrying content beyond the mechanical merge), `foreign_merge` (a merge of something not on the base) or `rewritten` (a force-push or rebase: the reviewed commit is not in the PR's history); `contradiction_tree_moved` — the **working tree** moved since the review measured it, committed or not; or `contradiction_uncovered_pr` — coord attributes a PR to this session that the artifact omits | **this is a failure of the review gate, not a note.** Re-review the head that is actually on the PR and the tree that is actually on disk (Step 4.4 items 3–6 again, which re-measures `reviewed_head_sha` and `reviewed_tree`), or cover the omitted PR; then add the new head's `Coord-Reviewed-Head:` line to the PR body (`pr-body-publish.sh <owner>/<repo> <n> <file>`, Step 4.5 — coord harvests it on `edited`) so the trailer coord's `require_review` gate reads and the artifact agree; then re-run this step. Do not proceed to Step 6 with a contradiction standing, and never edit the `corroboration[]` row by hand |
| `3` | **UNKNOWN** | the card door did not answer — `unknown_door` (it refused or answered garbage), `unknown_door_timeout` (the door's curl gave up with exit 28 — its connect bound or its `COORD_REVIVE_CALL_TIMEOUT` total bound; the detail quotes the bound the door named, or says UNKNOWN-bound when the door's line names none) or `unknown_budget_expired` (this script's `REVIEW_ARM_CORROBORATE_TIMEOUT`, default 600 s, expired before the door exited; *most likely* local starvation only when the inner budget sits below it), each detail naming the budgets involved and the elapsed wall time — the card reads `confidence: unknown` or carries no `head_sha`, the artifact predates `reviewed_head_sha` (`unknown_no_reviewed_head`) or `reviewed_tree` (`unknown_no_reviewed_tree`), a head that differs could not be classified (`unknown_head_relation` — `head_relation: unmeasured` or `unrecognised`; the detail names the read that failed, e.g. no `--tree-root` whose origin names the repo, a shallow or partial-clone store, a commit absent after the bounded fetch, a git too old for the read), coord's card is **behind** the review (`unknown_card_behind_review` — its head is a strict ancestor of the reviewed one, so it cannot show what the PR carries), or the tree could not be compared (`unknown_tree`), for example: no `--tree-root` covers the row's repo; no worktree stood at the reviewed head at the recorded time (reaped, or never offered — a same-named checkout is never a substitute); ANY candidate worktree's HEAD reflog cannot answer (logging off, an unreadable or gapped log, a gc-emptied log on a worktree standing at the reviewed head or a newer commit, a review older than the reflog expiry) or a root git could not list, which blocks the row even when the reviewed worktree is intact; the row's `measured=` time or its `reviewed_tree` line cannot be parsed; two or more worktrees were bound and now disagree; the producer refused or timed out; or a line carries the unresolved sentinel (two unresolved measurements never compare SAME). The row's detail names which | UNKNOWN is never a pass and never a contradiction. Say so in the Step 6 report — *"corroboration UNKNOWN: <the detail the row carries>"* — and never report the review as corroborated |
| `4` | **USAGE** | no artifact, no session id | the same finding Step 6 item 6 names: the review gate never wrote its record |
| any other | **UNKNOWN** | any other exit (1, 129/130/143, …): the run did not complete — a crash, or a HUP / INT / TERM, e.g. a foreground Bash-tool timeout — and the artifact may or may not have been rewritten | report *"corroboration UNKNOWN: the run did not complete (exit <n>)"*; never corroborated |

**The verdict line carries TWO halves — `heads=<n>/<m>` and `coverage=<…>` —
and only the first decides the exit code.** `heads=` counts the corroborated
rows, base-sync ones included; when K > 0 of them corroborated only by proven
base-sync steps, a separate ` base_sync=K` token follows it
(`CORROBORATED heads=2/2 base_sync=1 coverage=…`), and an all-equal-head run's
line carries no such token. The coverage read
(`coord_pr_status(mine=true)`) requires a **session-scoped identity**, and the
ordinary runner-provisioned session holds a device JWT: measured 2026-09-03, that
door answers `mine=true requires a session-scoped identity (no
caller_session_id)`. Folding that structural refusal into the exit code would
render every real run UNKNOWN and bury the head verdict, so a coverage UNKNOWN
is instead printed on the verdict line and stored as the artifact's `coverage`
row (`verdict: unknown_door`, with the door's own words — or
`unknown_door_timeout` / `unknown_budget_expired` when a budget expired, as on
the card rows), while a coverage
**contradiction** still exits `2`. Read `CORROBORATED heads=2/2
coverage=UNKNOWN` as exactly that — heads proven, coverage not established — and
carry both halves into the Step 6 report. Never write it up as "coverage
checked".

**What a corroborated row does and does not assert.** For an `equal` row it
proves the reviewed commit is the commit on the PR. For a `base_sync` row it
proves the PR differs from the reviewed commit only by the recorded clean
base-sync steps (`head_relation_steps`: each merge's second parent, author and
subject), and the row's recorded `checks` ran on the PR's head — the merge —
not on the reviewed commit. Either way it records what CI concluded on the
card's head — with `coord_query_ci_state`'s own posture copied onto every row as
`checks_credibility: "inherits-underlying-test"`. A green check on the reviewed
head corroborates that CI **ran** and what it **concluded**; it never
corroborates that the review was right. `findings_count` and `iterations` stay
the implementer's word: nothing coord observes can reach them, and this step does
not pretend to.

`/vet-imp` Step 5 runs the same script as its hand-off gate and reports the
chain **INCOMPLETE** on exit `2` — the same status it already uses for a missing
artifact — so a contradiction left standing here is not a private failure.

#### Step 4.8: Clear every PR's agent-clearable escalate hit — before any gate or closeout

*(Plan `2026-11-07-implement-plan-never-clears-its-own-prs-agent-escalate-hits`
Phase 1; served authority `finished-criteria`
`an-agent-clearable-escalate-hit-is-owed-not-watched` and
`an-authored-prs-review-hold-is-the-authors-to-clear`.)* A PR that changes a
file on an escalate path carries an `escalate-path-matched` hit, and a hit whose
disposition is `agent:` is **this session's to clear**: no lane acts on it, so a
`pr_merged` gate registered over it waits for a land that nobody is assigned to
produce. This step runs after Step 4.7 (Step 4.5b has opened and read back every
PR, Step 4.5 wrote each body's `Coord-Reviewed-Head:` line, and Step 4.7 has
corroborated it against the head coord observes) and before Step 6 or Step 6.5
registers any gate and before Step 7's `/unattended` classifies anything. Read
`/policy get policy finished-criteria` for the clauses; this step only applies them.

For every PR this run opened (numbers from Step 4.5b's read-back):

1. **Read the escalate line.** `coord_pr_status(repo, number)`; look in
   `blockers` for the entry naming `escalate-path hits`, **even while CI is
   pending** — the hit is listed "(pending behind `<code>`)" and is agent work,
   not a wait. The decider is that entry's `agent:` / `operator:` dispositions,
   never `rebase_block_disposition` (it reads `none` here, which is exactly how a
   green, escalate-held PR gets misread as watched). No entry: nothing to do for
   this PR. A current coord never renders the line beside a passing verdict
   (`none`); a card that still reads "pending behind `none`" comes from a build
   with the display defect `/babysit-prs` describes: re-evaluate once
   (`coord_reevaluate`) and treat the hits as owed only if the fresh code is
   `escalate-path-matched`.
2. **Submit evidence for every `agent:` path, one submission per head.** First
   read which arm Step 4.4 took: under `inline_degrade` or `warn_proceed_skipped`
   (below) submit nothing by either route, because `/submit-evidence` spawns a
   reviewer that nothing licenses there. Otherwise run
   `/submit-evidence <owner/repo> <pr>`, which reviews, submits and reads back:
   once it has submitted, go to item 3 and do NOT also make the call below, which
   would be a second submission. If it stops with `OPERATOR_ONLY_HITS`, submit
   nothing for this head by either route: the operator has to act on it anyway,
   and their override covers every hit on the head, the `agent:` ones included,
   so the whole head goes to item 5. **Only where that command is not installed, or it
   stops with `cause=needs_read_absent`**, submit by hand (recipe:
   `knowledge-base/qontinui-specific/coord-merge-train.md`, "Submitting
   escalate evidence by hand" — cite
   it, do not copy it: its quote-grounding rules change with coord builds). Call
   `coord_submit_escalate_evidence` (HTTP twin
   `POST /pr-merge/repos/:repo/pulls/:number/agent/escalate-evidence`) with
   `head_sha` = the PR's current head (the full 40-hex sha), one `hits[]` entry
   per `agent:` path (evidence is all-or-nothing per head; take the held paths
   from the PR's file list matched against the repo's escalate paths, not only
   the first path coord names), each `disclosure` quoting a changed line from
   that file's diff at this head. `review` names the head's review-arm record:
   coord refuses `review_not_for_head` unless a review for that head is recorded
   (`review-arm-record.sh`, Step 4.4 item 6) AND the PR **body** carries
   `Coord-Reviewed-Head: <the full head sha>` (a PR comment does not count).
   Confirm the card's `labels` carry `coord:reviewed-head=<head>` first, and
   re-read once after a short wait if the webhook has not harvested it yet. The
   credential must be holder-issued and carry the `introspect` scope —
   `knowledge-base/qontinui-specific/coord-merge-train.md` "Submitting escalate evidence by hand"'s credential paragraph after its numbered items names the two
   mints that are refused; read the claims before submitting. `independence` names Step 4.4's reviewer **when Step 4.4 took the
   `spawned_code_reviewer` arm** (a fresh context given the diff and not the
   author's reasoning: the property `independence-is-context-not-credential`
   asks for). Where Step 4.4 took `inline_unreadable` or `inline_no_row` there is no
   independent reviewer yet: spawn a fresh-context subagent on this head (diff
   only, no rationale), record its round through `review-arm-record.sh` as a
   `reviews[]` row that keeps the arm Step 4.4 took and adds
   `"escalate_independence": {"claim": …, "verified": …, "against": …}` (the arm
   records what the registry read found; the new key records who judged), and
   name it. Where it took `inline_degrade` (the registry row says no spawn) or
   `warn_proceed_skipped` (no review exists), no independence claim can be made
   honestly and nothing licenses a spawn: never submit evidence with a
   non-independent claim. The PR is `IMPEDED (operator_reserved)` (item 4): the
   reserving record is the registry's `code-reviewer` row (quote `enabled`,
   `disposition` and `source`) under served `verification-and-evidence`
   `pre-pr-review`, which makes the user's recorded disposition govern review,
   and the recommendation is that the operator enable the reviewer or clear the
   hold. Retry a refusal only when coord marks it retryable (the HTTP body's
   `retryable: true`, or the word in the MCP message) — `knowledge-base/qontinui-specific/coord-merge-train.md` "Submitting escalate evidence by hand" (its
   refusal-cause bullets) decides retryability by cause, and `no_quotable_lines` opens with the same
   "could not be obtained" wording as a transient fetch failure: on a bounded
   schedule (3 attempts, 2 minutes apart) for a retryable one. The rest are
   never resubmitted UNCHANGED: apply the fix item 4 names and resubmit; only a
   refusal that survives its fix is final (item 4).
3. **Record the receipt in the review-arm artifact, through the recorder.** Write
   a row only for an ACCEPTED submission that returned a non-empty `evidence_ref`
   (evidence is all-or-nothing per head; a refusal returns none, and a response
   that reports any hit path uncleared is a refusal under item 4 — neither gets
   a row), one per submission, with `review-arm-record.sh` — the same
   script and file Step 4.4 uses. It keys `escalate_evidence[]` on the PR, so a
   later submission replaces the earlier row, and `review-arm-corroborate.sh`
   rewrites only `corroboration[]` and `coverage` (and seeds `schema`), so the
   array survives:

```bash
cat <<'PATCH' | bash <workspace-root>/qontinui-claude-config/scripts/review-arm-record.sh --root <the worktree you reviewed>
{"plan_stem": "<plan-stem>",
 "escalate_evidence": [{"repo": "<owner/repo>", "number": <n>, "head_sha": "<the head submitted for>",
                        "evidence_ref": "<returned, non-empty>", "cleared": [<paths>],
                        "not_cleared": [], "submitted_at": "<UTC ISO-8601>"}]}
PATCH
```

   Keep the heredoc terminator at column 0 when you paste it. When no session id
   resolves the recorder prints "artifact NOT written" and exits 0, and on any
   non-zero exit (2: the patch is not valid JSON; 3: no usable Python or the
   artifact cannot be written) nothing was kept either. Then there is nowhere to
   keep the receipt, so the PR can never be shown clear in this session. Say so,
   treat it as owed (UNKNOWN, never cleared), and expect it to end DROPPED at
   close rather than inventing a proof. After a receipt is written, run
   `coord_reevaluate` and read the verdict back: `block_reason_code` should no
   longer be `escalate-path-matched`. The artifact row is still the proof for
   the head, because the card's hit line is built from the head's changed files,
   not from the evidence marker: while another tier masks the escalate one, the
   line keeps listing the cleared hits "(pending behind `<that code>`)".
4. **Classify what is left — this item is the one place that does it; `/unattended`
   and `/vet-imp` point here.** First fix whatever the refusal says an agent can
   fix and resubmit: an ungrounded disclosure, a review that is not for this
   head, a `not_agent_clearable` caused by naming an `operator:` path in
   `hits[]` (drop it and resubmit; the path is item 5's), a `head_absent` or
   other re-groundable cause (that KB section's refusal-cause and `mirror` bullets name which causes
   are which, and say never to ask the operator for `head_absent`). A refusal that
   survives is classified by that KB section's own causes, not by a
   list copied here: a shared environmental condition (a retryable fetch failure that outlived
   the schedule; `reversal_gate_not_green` only when a pristine-`main` control
   fails the same way or the gate's runner pool is refused — otherwise it is
   this PR's own check, which `/babysit-prs` says to fix) is `IMPEDED
   (environment)`;
   a cause that leaves no disclosure able to ground the hit and needs an
   operator override is `IMPEDED (operator_reserved)` under closed-list item 2.
   **Each IMPEDED needs the evidence `/unattended` Step 1 requires of that
   cause** [policy: `finished-criteria`
   `an-agent-clearable-escalate-hit-is-owed-not-watched`]: for `operator_reserved`
   the reserving clause quoted as `<doc>@<version> <clause>`, the door-test
   verdict (`escalation-door-test.py search`; a missing agent door is owed agent
   work, not IMPEDED) and a `question_id` or hand-off `finding_id`; for
   `environment`, the shared condition with its probe and a returned
   `finding_id`, without which the row is DROPPED. Either way the `finding_id`
   quotes the refusal verbatim and says what could not be established (do not guess which state a refusal hit; it is UNKNOWN), and leave
   the session unfinished. Anything an agent can still do, including failing to
   spawn the independent reviewer in item 2, is owed and DROPPED if unfixed at
   close; it is never IMPEDED.
5. **`operator:` hits are not agent work.** Do not submit evidence for them.
   A PR whose uncleared hits are all `operator:`, or whose head holds both kinds
   (item 2's `OPERATOR_ONLY_HITS`), is `IMPEDED (operator_reserved)`
   under closed-list item 2, with a recommendation and the evidence item 4 lists
   — not WATCHED, since a gate
   whose clearance is an operator doing the step does not count — and gets no
   `pr_merged` gate from Step 6 or Step 6.5.
6. **Re-run after every head change — including one the author did not make.** A
   push invalidates the evidence, and coord's own
   `qontinui-merge-orchestrator[bot]` back-merge does too, with no author push
   (the card then reads `repair_cause_evidence.reason: "decision_for_other_head"`).
   Re-run this step after every push this session makes, and when the card's
   `coord:reviewed-head=` label does not match the new head, redo Step 4.4 items
   3-6 and the Step 4.5 trailer edit and re-run Step 4.7 *before* submitting:
   evidence for a head whose `review` is not for that head is refused. `/unattended` and
   `/vet-imp` Step 5 compare the recorded `head_sha` to the card's current
   `head_sha`; a mismatch means the PR is not clear of the hit.

A PR is **clear of the hit** when its card carries no `agent:` escalate-hit entry,
or when `escalate_evidence[]` holds a row for that PR whose `head_sha` equals the
card's current `head_sha`, whose `evidence_ref` and `cleared` are non-empty, and
whose `not_cleared` is empty or absent.

### Step 5: UI Bridge Improvement Plan (if manual testing was performed)

If manual testing was performed in Step 2, create a plan (using EnterPlanMode) for UI Bridge improvements based on friction encountered during testing. This plan is for a future session — do not implement it now.

### Step 6: Mark the plan done (stamp where it lives)

> **Lane mode (`--lane`):** a released plan is NOT stamped SHIPPED and its work unit is not transitioned: it stays `IN PROGRESS` with L4 item 5's `> Lane:` header line. In place of this step's per-PR `pr_merged` gate, L5 reads `lane.sh status`, reads back the batch's close and backstop gates and records them with `lane.sh record-gates` (or, after close, reads back the lane PR's `pr_merged` gate naming the plan).

**Do not wait for the land.** When the PRs are pushed but not yet landed — checks
still running, queued, or awaiting merge — this session does not poll CI or stay
alive for them: the plan stays `IN PROGRESS`, every open PR for this plan's
work gets a citation on the work unit, and each open PR, whatever its work,
that Step 4.8 left clear of its agent escalate hit (and whose uncleared hits
are not all `operator:`) gets a `pr_merged` gate registered via `/gate`
and read back (no offer needed — this is not Step 6.5's deferred-phase case),
and you go to Step 7
(operator decision 2026-10-17; served policy `finished-criteria`). A check your
own push already turned red for a code reason is still fixed first. The stamp
below applies once Steps 1–5 have landed cleanly:

**A case-2c run's stamp carries the route-around trail.** Step 4.5b item 5 has
already rewritten the `History:` line — to `route-around opened as …` when every
predecessor was routed around and parked, else to the partial `…; owed for …` —
and published it; the stamp below carries that line forward verbatim. If it
still reads `route-around owed` here although item 5 ran, its publish did not
happen: make the transition item 5 would have made (by the same rule), and
report that item 5 missed it. A plan whose line still owes work (`owed for …`)
is not SHIPPED while those predecessors are unrouted: stamp it as Step 6.5's
deferred-phase case and say which predecessors are owed. Before deciding that,
apply status-guard rule 6's two exits here as the route-around check does: an
owed predecessor that MERGED (or CLOSED after its successor merged) is
discharged, and one CLOSED with no merged successor is reclassified to
`prior art: <owner/repo>#N (closed)`.

⚠️ **"Land cleanly" is not established by `gh pr checks` output alone.** `gh
pr checks` enumerates checks that EXIST on the head — a required status-check
context that never produced a check run at all (its workflow died at
`startup_failure`, or the workflow simply never triggered on this branch)
contributes NO ROW, not a red one, so the command is systematically biased
toward looking green. Before stamping SHIPPED, also consult coord's PR-status
surface (`coord_pr_status` / `/pr-status` skill), which distinguishes a
genuinely satisfied required-check state from one that has simply never been
established — a clean `gh pr checks` read is not proof of the latter.

1. **Stamp a status block at the top of the plan .md** (just below the H1 title) summarizing what shipped — applying the single-stamp invariant from Step 0.5 (delete the existing IN PROGRESS block, write SHIPPED in its place, carrying its `Vetted-by:` … `Independence:` range forward per item 4, and any `**Area:**`, `Initiative-Item:` and `Depends-On:` declarations per item 5):
   ```markdown
   > **Status: SHIPPED <YYYY-MM-DD>.** <one-paragraph summary of what's
   > live and where to find it — repo + key commit SHAs at minimum>.
   ```
   Keep it short — 3–6 lines. List the canonical commit SHAs (one per repo touched). If there's a follow-up plan with open items, name it.

   **Read the plan's `## Done when` before choosing the word** (roster rule:
   `.claude/commands/_status-writers.md` → "The `Done when` rule"). Read every
   claim it names — cited `domain_spec/<name>#<claim_id>` and the `claim:` ids of any
   appended probe blocks — from the served `claims[]`
   (`coord_get_prompt_document`). All `confirmed` → `SHIPPED`, listing each claim
   with its `observed_at`. Any `unknown` / `contradicted` / absent from the served
   array / unreadable → stamp `> **Status: SHIPPED — UNCONFIRMED (<those claim
   ids>) <YYYY-MM-DD>.**` instead: the code landed, and nothing has yet shown it
   does what the plan was for. The escape line (`Done when: no claim — …`) or a
   plan with no such section (predating the template) → bare `SHIPPED`, quoting
   the escape or saying `no Done-when section`. A section that is present but
   unparseable — no claim bullet and no escape line → `SHIPPED — UNCONFIRMED
   (done-when-unparseable)`. The runner normalises the
   qualified stamp to `shipped`; the qualifier is for the human reader, and it is
   still a `SHIPPED` stamp for every rule in this step, including `work_completed`
   below.

2. **Stamp the plan where it lives.** The stamp — not the file's location — is what
   marks a plan done.

   - **`$QONTINUI_PLANS_DIR/<name>.md`** → leave it there, stamped, and commit the
     stamp (item 3).
   - **`$QONTINUI_PLANS_DIR/../<plan-dir>/NN-<name>.md`** (suite dir) → leave it
     there, stamped; **if that directory has an `00-index.md`**, flip the plan's
     row from `DRAFT` to `SHIPPED <YYYY-MM-DD>` and bump the top-level status
     header if the whole suite is now closed. Commit both (item 3).

   **Never `mv`/`git mv` a plan, and never invent an `archive/` or `done/`
   subfolder.** Shipped and unshipped plans sit side by side in one directory,
   distinguished only by their stamps. Relocating by hand splits "where the plan
   was authored" from "where it now lives" — churn this project avoids, and the
   cause of the incident below. There is no archive directory: git history is
   what preserves a finished plan.

   > **Why the in-place default is spelled out** (operator incident, 2026-07-21).
   > This step once mandated a `mv` out of an untracked working directory into a
   > git-tracked one. A later cleanup commit deleted five plans; three had already
   > been removed from the untracked source by that `mv`, so those records existed
   > nowhere on disk until they were recovered by hand. The general rule that
   > prevents a repeat: **a plan only ever moves into a location at least as
   > durable as the one it left, and the move never precedes the stamp+commit.**
   > When the plan directory is a git repo, a deleted plan is always recoverable:
   > ```bash
   > cd "$QONTINUI_PLANS_DIR"
   > # newest deletion first — a plan may have been deleted and re-added
   > # more than once, so take the top SHA:
   > git log --diff-filter=D --oneline -1 -- <name>.md   # -> <del-commit>
   > git checkout <del-commit>^ -- <name>.md             # atomic restore
   > ```
   > For a suite-dir plan, swap the path for `../<plan-dir>/NN-<name>.md`.

3. **Commit the stamp, and LAND IT ON `main` — if, and only if, the plan directory is inside a git repo.**

   ⚠️ **A bare `git push` does not make a plan durable, and this step used to end
   in one.** `git push` sends the commit to whatever branch the plan checkout
   happens to be on — and a plans checkout is very often sitting on a peer's
   feature branch (`docs/…`, `agent/…/vet-imp-of-plan-…`, `merge-candidate/…`),
   never on `main`. Nothing in this skill, and nothing in coord, then opens a PR
   for that branch or lands it. The stamp is committed, pushed, and invisible.
   That contradicts item 2's own durability claim — *"there is no archive
   directory: git history is what preserves a finished plan"* — because the
   history that preserves anything is `origin/main`'s, not an abandoned branch's.
   **Measured 2026-09-02 on one plans repository: 45 plan files reachable only
   from unlanded remote branches, the oldest ~4 months stale, plus 383 more whose
   newest version sits on a branch while `origin/main` carries an older one.**

   Land it with the shared helper — one implementation, not a recipe each
   command re-types:

   ```bash
   TOP="<plans-repo-root>"               # the plans checkout's top level
   REL="<repo-relative plan path>"       # e.g. plans/<stem>.md
   if git -C "$TOP" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
     # The version you are replacing is the stamp THIS run last published
     # (Step 0.5's IN PROGRESS, or Step 6.5's Held re-land) -- never a fresh read
     # of origin, which would compare origin with itself.
     BASED_ON="<blob this run's last stamp publish printed>"
     git -C "$TOP" fetch -q origin +refs/heads/main:refs/remotes/origin/main
     WORK="$(mktemp -d)"
     # Build SHIPPED on that version, in a private copy -- never in the shared
     # checkout's file, which may be stale or hold a peer's uncommitted edit.
     git -C "$TOP" cat-file -p "$BASED_ON" > "$WORK/plan.md"
     if ! grep -q "<your session id>" "$WORK/plan.md"; then
       echo "STOP: the stamp being replaced does not carry this session's marker" >&2
     else
       # ...write the SHIPPED block into "$WORK/plan.md" (single-stamp invariant)...
       bash <workspace-root>/qontinui-claude-config/scripts/land-plan-stamp.sh --based-on "$BASED_ON" \
         "$TOP" "$REL" "$WORK/plan.md" "docs(plans): mark <plan> SHIPPED — <summary>"
     fi
     # Suite dir: publish the flipped 00-index.md with ITS OWN compare -- one
     # blob per call. After the fetch above:
     #   IDX_BASED_ON="$(git -C "$TOP" rev-parse -q --verify "refs/remotes/origin/main:<suite dir>/00-index.md")"
     # copy that blob into "$WORK/00-index.md", flip the row there, and publish it
     # with --based-on "$IDX_BASED_ON" (no session-marker check: an index carries none).
   else
     : # a plain folder: stamp the plan file itself; there is nothing to publish
   fi
   ```

   What the helper does, so its verdict can be read rather than trusted blind:
   it fetches the plans repo's default branch with an explicit refspec, probes
   that branch's ruleset, and — when no rule requires a PR — builds the commit
   by plumbing (lib/plumbing-commit.sh) on a private index against a base
   resolved ONCE, so it never
   commits onto, rebases, or pushes the branch this checkout is on (routinely a
   peer's [policy: shared-checkout-route-around]). It pushes that commit to the
   default branch without force, rebuilding on a non-fast-forward. Then it reads
   the path back off the freshly fetched default branch and compares CONTENT,
   not existence — after a stranded push an earlier, unstamped version of the
   plan is already at this path, and an existence check passes on it. An
   identical blob already there is success, not an error. It prints exactly one
   line: `LANDED <commit|unchanged> <blob>` on the direct arm, or
   `PROPOSED <pr-url|branch> <branch>` on the PR arm. Any non-zero exit
   (3 read-back failed, 4 push failed after retries, 5 refused, 6 fetch failed,
   7 stale base, 2 usage) means the stamp is **not** published. `--based-on` is
   the blob of the stamp this run last published — its `LANDED` line's blob, or for a `PROPOSED` publish the `git hash-object --no-filters` of the file it proposed (exit 7 then means that stamp PR has not landed yet: wait for it rather than cut a second stamp PR on the same file). **Exit 7** means
   origin does not hold that version — this run's `PROPOSED` stamp PR has not
   landed yet, or a peer edited the plan after this run's stamp. Re-read it off origin and re-run Step 0.5's guard
   against what is there (`_status-writers.md` → "Publishing a stamp — the
   compare-and-swap"); never re-run with the new blob unread.

   **The read-back is not optional and its failure is not cosmetic.** Until
   the helper prints its verdict line, the plan is in exactly the state
   this step exists to prevent, and the run has not shipped its record. Report
   the failure rather than the stamp, and do not report SHIPPED
   [policy: unknown-must-not-render-as-a-default].

   This is standing authority, not an escalation: `git-operations`
   `closeout-push` grants committing and pushing docs/plans diffs to
   the notes repository that clause names or a `plans/` dir for a session-owned closeout, and its
   *"verify branch == origin after"* bound is what the read-back discharges.
   `merge-authority` is not in tension — coord is sole merge authority for
   `qontinui/*` **application** repos. Whether a given plans repo needs a PR is
   not asserted here: the helper's ruleset probe decides it per repo, and an
   unreadable probe takes the PR arm. On that arm coord lands the PR; the
   content read-back above is still what closes the step.

   If the `rev-parse --is-inside-work-tree` check fails, the plan directory is a plain folder: the
   stamped file on disk **is** the record, there is nothing to commit, push or
   read back, and you must not create a repo to hold it.

   **FALLBACK ARM — the helper's PR arm handles it.** When the plans repo's
   default branch requires a PR, or the probe cannot tell, the helper cuts a
   FRESH branch from the current default branch, pushes only this stamp's delta,
   and opens a NEW PR with `gh pr create` (the only opener it runs), with the
   line-anchored `Plan: <stem>` marker Step 4.5 specifies. A caller holding
   coord's MCP door that wants `coord_create_pr` runs the helper with
   `LAND_PLAN_STAMP_NO_PR=1` — it then pushes and reads back the branch, prints
   it, and opens nothing — and opens the PR itself through **Step 4.5b** — the
   served door order, then the read-back its number comes from. When stderr carries a `SUPERSEDES_SUFFIX` line, append its value (it begins with a space; keep it) to the title you open the PR with; when it carries a `SUPERSEDES_BODY_LINE` line, put that line's value on its own paragraph just above the body's `Plan:` line. It never pushes to
   an existing branch, so a stamp cannot ride a branch whose PR coord already
   landed and strand there (plan
   `2026-09-10-stamp-pushes-reuse-a-landed-branch-and-strand-the-first-pr-unobserved`).
   On `PROPOSED`, confirm the PR the line names with
   `gh pr list --repo <owner/repo> --head <branch> --state all --json number,state,headRefOid,url`,
   taking its number only from a row whose `headRefOid` is the head the helper
   pushed (read it with `git -C <plans-repo-root> rev-parse origin/<branch>`, the ref the helper's own fetch leaves; its `PROPOSED` line names the branch, not the sha). `--state all`, not `--state open`: an empty open-only answer cannot
   tell "never proposed" from "closed under you".
   A `PROPOSED` stamp that declares supersession (its title ends `(supersedes #…)`, including a suffix you appended from `SUPERSEDES_SUFFIX`, or its body carries the `Supersedes (earlier stamps of this plan by this session)` line) obliges you to park each named predecessor and register its close, per `git-operations` `park-the-predecessor-while-its-successor-is-in-flight`.
   **Never `gh pr merge`, never `--admin`**: coord is the sole merge authority
   and that spelling is denied to agents fleet-wide. Any NON-stamp push to an
   existing branch — the implementation PR's own branch included — is still
   governed by `knowledge-base/qontinui-specific/coord-ff-lands.md` → "Pushing
   to a branch whose PR may already have landed", re-checked before and after
   EACH push: coord can land a PR mid-chain and leave it CLOSED, MERGED or even
   OPEN. Runbook:
   `knowledge-base/qontinui-specific/bodyless-work-units-and-stranded-plans.md`.

   **Do NOT POST a `shipped` work-unit transition:**
   unlike `in_progress` (Step 0.5), `shipped` is a DERIVED status — coord
   computes it from the work unit's landing predicate, so a direct
   `to_status:"shipped"` POST is rejected with `status_is_derived`. Coord flips
   the unit to `shipped` itself once the landing gate clears; your job is only
   to ensure that gate exists/clears (Step 6.5 — a `pr_merged` or `commit_live`
   gate anchored to the plan's work unit), not to set the status by hand.

4. **Clear coord activity status (per Step 0.6.5).** Fire the final
   clearing `POST /coord/status` documented in Step 0.6.5 with
   `current_task`, `current_repo` and `current_branch` all `null` so the
   dashboard tile stops showing this plan as in-flight. Failure is
   non-fatal — coord clears a typed column about an hour after its last
   write.

4a. **Withdraw the implement→ship net (Step 0.5) — on EVERY arm, `renewed`
   included, and before item 5.** Run the release door's `retire-net` verb:

   ```bash
   bash <workspace-root>/qontinui-claude-config/scripts/plan-reserve-release.sh retire-net \
     --stem "<plan-stem>" --repo "<owner/name>" --net-gate "<net gate_id>" --reason "SHIPPED"
   ```

   It withdraws the net (reason `implement→ship net retired: SHIPPED`) under the
   tenant proven to own `--repo`, reads it back as `withdrawn`, and takes the
   `NotRegistrant` fallback (cancel only, never mute) itself. The net
   is `claim_terminal` on the plan reserve, so the release in item 5, or an outer
   `/vet-imp`'s release, would otherwise clear it and dispatch a duplicate session
   onto a shipped plan. It runs at most about 60 s. Quote its final line:
   `RETIRED` is clean, and every `NET_UNRETIRED` (3) id goes in the closeout,
   as does a `NET_CANCELLED` id the final line's `--` note names (cancelled,
   not withdrawn; it stays open until the release, which clears it inert). A
   `NET_UNRETIRED` here makes item 5's release WITHHOLD (exit 7), so resolve
   it first. `NET_FIRED` (6): the
   named net had already fired, so report the duplicate it dispatched.
   `UNKNOWN` (2) and a usage error (64) did nothing: fix the cause and run it
   again before item 5. Drop `--net-gate`
   when Step 0.5 armed no net; the plan-wide read still finds a net it missed.

5. **Release the plan reserve (per Step 0.48) — only if THIS run acquired it.**
   Run Step 0.48's `plan-reserve-release.sh release` with `--repo` and
   `--reason "SHIPPED"`, in the same try/finally as the phase releases. On exit
   7 (`RELEASE_WITHHELD`) the reserve is still held: do not `stop` the loop
   (item 7), and follow Step 0.48's exit-7 remedy. It re-checks the net first (a
   no-op after item 4a), then POSTs `/claims/release` with the same
   `agent_session_id` used at acquire. **Skip it if Step 0.48 returned `renewed`** — an outer `/vet-imp`
   acquired the reserve and owns the release; dropping it here would unreserve
   the plan while that chain is still running.

6. **Cite the review arm — and read its ABSENCE as the failure signal.** The
   closeout report names, per PR opened, the arm Step 4.4 took, the disposition
   it quoted, and the artifact it read them out of
   (`~/.qontinui/review-arm/<session-id>.json`, resolved from the same
   `${QONTINUI_AGENT_SESSION_ID:-${CLAUDE_CODE_SESSION_ID:-}}`). **If the file is
   not there, that is the finding, not a formatting gap**: either this run opened
   PRs without ever raising the gate, or Step 4.4 resolved no session id and
   wrote nothing. Report which of the two you observed and name the path you
   looked at — an absent artifact reads exactly like a run that reviewed
   silently, and narrating past it is how occurrence 6 reached closeout with four
   PRs and no arm. An artifact whose `prs[]` does not cover every PR this run
   opened is reported the same way: name the uncovered PRs. **Cite Step 4.7's
   verdict beside the arm**, per PR: `corroborated`, or the contradiction /
   UNKNOWN row it left — a report that names an arm and no corroboration is
   reporting only the half the implementer wrote.

7. **Stop the heartbeat loop (per Step 0.48).** After the releases above, in the
   same try/finally (item 5's script has already `remove`d the plan row), run:

   ```bash
   bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh stop --ledger "$CLAIM_LEDGER"
   ```

   `stop` is idempotent and safe to run **once the `remove`s above have emptied
   the ledger** — which is the whole point of doing them first, and `remove` of
   the last row already ends the loop by itself.

   ⚠️ **`stop` now REFUSES (exit 6) while the ledger still holds rows, and that
   refusal is information, not a failure to route around.** This ledger is keyed
   on `$CLAUDE_CODE_SESSION_ID`, which a subagent **inherits** from its parent, so
   one file is shared by every context under one harness session and the loop
   `stop` kills is the sole renewer of *all* of it. Rows left at this point mean
   either a `remove` above did not run, or a sibling context is still holding
   claims — report which, by name, and do **not** reach for `--force` to get past
   it. Skip the `remove`/`stop` pair on `renewed` exactly as the release is
   skipped — the outer `/vet-imp` owns that loop. **And do not read `renewed` as
   covering the subagent case:** a subagent working its *own* plan re-reserves a
   key its parent never took and gets `granted`, so this guard is silent in
   exactly the case it looks like it should catch (measured 2026-09-04). A loop
   left running past this point is a background process renewing claims nobody
   holds, until its runtime bound ends it: `--max-runtime` if the owner's
   liveness is UNKNOWN, otherwise the owner's death or idleness, or at the
   latest the `--max-runtime-hard` ceiling (default 7 days). That is strictly better
   than stopping one a peer still needs. Exits `9` (the loop outlived KILL, or
   the signal was refused) and `10` (UNKNOWN) are not "stopped" either. Step
   0.48's release block says how to report them, and the releases above still
   stand.

**Rule (c) applies to every write in this list.** Run
`bash <workspace-root>/qontinui-claude-config/scripts/coord-agent-refresh.sh` once before these closeout writes — the
work-unit transition, the gate attestations, any finding, and both claim
releases — and act on the verdict line. This is the point in the run where the
token is oldest, and a `REFUSED`/`EXPIRED` here silently drops the closeout
writes that make the work visible to every other session.

This step is mandatory. Plans without a status stamp lose context within weeks — and the stamp, not the file's location, is what tells a future agent whether work is still pending. A stamped plan sitting next to unstamped ones is the intended end state, not clutter.

#### Report the continuation work outcome — only when this run actually shipped

If this session was spawned as a **coord gate continuation**, the gate is still
carrying the runner's `spawned` — a value written the instant the terminal
appeared, which answers *"did a process start?"* and never *"did the work
happen?"*. This session is the only actor that can answer the second question,
and the SHIPPED stamp above is the moment it can honestly answer
**`work_completed`**.

**Be strict about what "completed" means here, or the value stops meaning
anything.** Post `work_completed` **only** when this run stamped SHIPPED at
item 1 with every phase landed. A run that stamped anything else, that
registered a Step 6.5 gate for a deferred or blocked phase, or that handed its
remaining work to a continuation of its own has **not** completed the work — it
deferred it, and `work_completed` would suppress the very detector
(`consumed_continuation_no_work`) that exists to notice. Post nothing here in
that case; `/blocked` owns the `work_abandoned` arm, and the runner's PTY-exit
fallback owns the silence.

**The precondition is two environment variables, and you read them BY NAME:**

```bash
GATE_ID="$(printenv QONTINUI_GATE_ID)"
GATE_DEVICE_ID="$(printenv QONTINUI_GATE_DEVICE_ID)"
```

Never an `env` dump — the session environment carries plaintext passwords and
the habitual `JWT|KEY|TOKEN|SECRET` redaction filter matches no variable named
`PASSWORD`. The runner injects both **only for a genuine gate continuation**:
coord's payload slot is overloaded, and a work-unit DAG dispatch reuses the same
frame with a `dispatch_id` and no `coord.gates` row at all. **Either variable
absent means there is no gate to report to — skip this silently**, never guess a
gate id, and never substitute a device id from elsewhere (the outcome UPDATE
carries `AND continuation_consumed_by = $3`, so a wrong device id writes nothing
and says nothing).

**The call** — coord's unauthenticated device-keyed data-plane ack, so no bearer
(`$COORD_HTTP_URL` defaults to `https://coord.qontinui.io`):

```bash
curl -sS -X POST \
  "$COORD_HTTP_URL/coord/gates/$GATE_ID/continuation-consumed" \
  -H 'Content-Type: application/json' \
  -d "{\"device_id\":\"$GATE_DEVICE_ID\",\"outcome\":\"work_completed\"}"
```

No `detail`: coord persists `work_completed` **bare**, deliberately, so the
transition guard can compare it exactly. Sending one is discarded.

**Read the response — the 200 is not the answer, `outcome_recorded` is.** coord
echoes what it actually persisted; anything other than a bare `work_completed`
back, a non-2xx, or a missing field is **a failure to report**, and you say so
in your closing report rather than counting the write. A producer that reads a
200 as success reproduces exactly the silent-success defect this route was fixed
to expose. coord permits one `spawned → work_*` transition and refuses
`work_* → work_*`, so a refusal means an outcome already stands — name the value
that stands instead of claiming yours landed.

**Best-effort, never blocking.** A missing variable, an unreachable coord or a
refused write never blocks the stamp, the commit, the release, or Step 6.5. It
is reported, not swallowed: one line naming the `gate_id` and the
`outcome_recorded` coord echoed, or the failure you actually saw.

### Step 6.5: Offer to register a coord gate for any deferred/blocked phase

*(canonical spec: `_gate-registration` — keep copies in sync)*

This fires whenever a phase is **deferred or blocked on an observable condition**
— a phase agent failed/aborted on something coord can watch (a PR must merge, a
deploy must go healthy, CI must go green, a metric must cross a threshold, a time
window must elapse, an operator must approve), OR Step 6 records a "follow-up
plan with open items" that waits on such a condition. A deferral with no
observable trigger (open-ended TODO) is NOT a gate — skip those.

**Never register a `pr_merged` gate over a PR that is not clear of its agent
escalate hit** (Step 4.8's definition), or whose remaining uncleared hits are all
`operator:`: the
gate would watch a land that nothing is assigned to produce. Clear the hit
first; a PR that Step 4.8 left IMPEDED is reported as IMPEDED, not gated.

**Prefer a work-unit dependency over a `unit_ready` gate for "phase N+1 waits on
phase N."** A deferral that is *purely* an in-graph dependency on another
work-unit reaching a terminal status is NOT a gate case: declare the edge to
coord (`POST /coord/work-units/:slug/deps {"depends_on":[<upstream-slug>...]}`, or
`metadata_patch: {"depends_on": [...]}` on upsert if it 503s pre-migration) and
set the unit's `metadata.dispatch` payload, also by `metadata_patch` — coord's
DAG scheduler auto-dispatches it when the upstream reaches terminal status.
⚠️ On a unit the runner's plan adapter scans, `depends_on` is not yours to
hold: it is in qontinui-runner `src-tauri/src/plan_workunit_adapter/metadata.rs`
`SCANNER_OWNED_KEYS` (always sent), re-asserted every scan from the plan
file's `Depends-On:` line (`[]` where the file has none), so a hand-written
value is reverted within one cycle. **For a scanned plan the durable write is
the plan file's own `Depends-On:` line.** A `metadata.dispatch` payload and its
`dispatched_at` claim persist on such a unit only on runner builds containing
qontinui-runner `f0cb511f1`; to replace a stored payload, patch it to `null`
first, because a patch merges key by key and coord validates the dispatch as
merged since `12591ee50` (2026-10-31; nothing is written: HTTP 422, or a `coord_work_unit_upsert` tool error, with a message beginning `invalid metadata.dispatch`). Reserve gates
below for *out-of-graph* observable conditions (PR merge, deploy/CI, metric,
time window, operator approval). (canonical spec: `_gate-registration` →
"DAG-dependency dispatch supersedes unit_ready for the dependency-gated case".)

- **Default = explicit offer.** Ask via `AskUserQuestion` (header `Register
  gate?`, options Register / Skip), showing the derived anchor, predicate kind,
  and human-readable condition. Under opt-in auto mode (env `QONTINUI_AUTO_GATE=1`)
  register WITHOUT asking and report what was registered (gate_id + predicate).
- **Anchor (zero user input):** `work_unit_id` (a UUID) from the MCP tool
  **`coord_work_unit_upsert`**, or its REST twin
  `POST $COORD_HTTP_URL/coord/work-units/upsert`, with the plan stem as `slug`
  (capture the returned `work_unit_id`; or the device-authed
  `GET /coord/agent-work-units/<slug>` — the operator `GET /coord/work-units/<slug>`
  403s a device JWT);
  `phase_name` from the phase heading. Anchor = (work_unit_id, phase_name). The
  `unit_ready`/`unit_status` predicates carry this UUID, not the slug. Claim-bound
  deferrals use the claim-anchored shape (`claim_kind`+`resource_key`) instead.
  **Omit `metadata` on this upsert — that is safe; sending it is not.** Since
  coord `9368af3d` an upsert that OMITS `metadata` (or sends JSON `null`) leaves
  the stored object byte-identical (plan
  `2026-09-16-work-unit-upsert-without-metadata-wipes-the-phase-list`; before
  it, this very call erased `metadata.phases`). A `metadata` object you DO send
  REPLACES the stored one whole — every key you left out is dropped EXCEPT
  `attestations`, which coord carries forward from the stored row when the
  object you send omits that key (qontinui-coord#2574, `d9f525e92`, read as the
  serving build 2026-10-09; an `attestations` key you DO send must equal the stored ledger: a clear, `null`, a patch-deleted key or an edit is REFUSED (HTTP 422 `attestations_not_writable`, MCP `ToolError`), as is a ledger sent for a row that has none, since qontinui-coord#3715; resending it unchanged is admitted. The ledger is appended only by the transition and phase-attestation doors); `{}`
  clears the rest — so add no defensive read-merge-write here.
  To set a key, send `metadata_patch` (an RFC 7396 merge) naming only that
  key, never a read-modify-write: a concurrent writer's key is lost between
  your read and your write. On a plan-backed unit (`metadata.source_path`
  set) the keys in qontinui-runner
  `src-tauri/src/plan_workunit_adapter/metadata.rs` `SCANNER_OWNED_KEYS`
  belong to the plan file, which the runner's plan adapter re-asserts from the plan per each key's absent-rule in that roster (read 2026-11-04 at qontinui-runner `86ea6da7f`: `source_path`, `depends_on`, `area`, `initiative_item`, `archive_path`, `phases`; a scan that detects no phases leaves `phases` alone), so edit those in the plan itself, its `Area:`, `Initiative-Item:`
  and `Depends-On:` lines, not on the unit. Every other key persists across
  scans on runner builds containing qontinui-runner `f0cb511f1`; a build containing `3a8408558` but not `f0cb511f1` still erases it on a plan with detected phases, and an older one on every plan. A patch merges an
  object-valued key recursively, so to replace one whole (e.g.
  `metadata.dispatch`), patch it to `null` first; an array is replaced
  whole, so per-item records belong in an object keyed by item. For
  `metadata.dispatch` the null-first step also avoids a refused hybrid:
  coord validates the stored dispatch as merged since `12591ee50`
  (2026-10-31; nothing is written: HTTP 422, or a `coord_work_unit_upsert` tool error, with a message beginning `invalid metadata.dispatch`). Separately, VERIFIED against
  the serving build's source: an upsert that carries NO vet manifest and does
  not TRANSITION the unit into `vetted` never retires the stored vet manifest
  (coord `f1400f2d8`, an ancestor of serving build `601c2bda` as of 2026-10-07:
  `is_vet_transition` / `vet_work_needed` key retirement on an actual transition
  into `vetted`, so a manifest-less metadata-only or same-status upsert keeps
  the live generation; a transition into `vetted`, or ANY submitted manifest —
  including an explicit empty `[]`, on any status — retires the prior
  generation).
  With the UUID captured, also record it where the WIP-custody Stop hook reads
  it — this is the only step of this run that holds a real one, so without it the
  custody record's `work_unit_id` stays `null`:
  `bash qontinui-claude-config/scripts/custody-intent-write.sh <this worktree>
  work_unit_id=<uuid> plan_slug=<plan-stem>`. It merges rather than replaces, so
  it does not erase the `plan_slug` / `intent` `/preflight` Step 5 wrote, and it
  exits 0 on every path.
- **Register:** prefer MCP `coord_register_gate` (kinds: `pr_merged`,
  `deploy_healthy`, `claim_terminal`, `operator_approval`, `ci_green`, `pr_ci_green`,
  `pr_ci_red`, `pr_conflicting`,
  `release_in_sync`, `branch_reapable`,
  `ref_exists`, `metric_threshold`, `time_elapsed`, `unit_ready`,
  `migration_at_head`, `infra_drift_clear`, `file_exists`, `content_matches`, `sql_count`,
  `unit_status`, `gate_cleared`, `commit_live`, `runner_served_sha`, `allocation_available`,
  `schema_object_exists`, `alert_open`, `repo_intake`; plus — **exception cases only,
  see the Continuation bullet below** — an optional typed `continuation` or legacy
  `continuation_prompt` e.g. `run /implement-phase <stem> "Phase N"` for
  auto-resume). **HTTP fallback** when MCP is unavailable — for a plan-anchored gate
  it is now TWO device-authed calls on coord's `require_jwt` sub-router
  (device/agent/service JWT all work): (1)
  `POST $COORD_HTTP_URL/coord/work-units/upsert {slug, title?, status?}` →
  **capture `work_unit_id`**; (2)
  `POST $COORD_HTTP_URL/coord/work-units/<slug>/register-gate`
  `{predicate, phase_name (required), continuation_spawn?, clearance_audience?, gate_class?}` —
  `register-gate` does NOT upsert (404s `work_unit_not_found` if you skip step 1).
  Reach the two routes over a held device JWT, the `/coord-mcp` proxy (injects a
  device JWT), or the acting-user-service token (`coord-acting-bearer.sh`); MCP
  `coord_register_gate` now works from a device session too. A claim-anchored gate
  (no slug) uses MCP or `POST $COORD_HTTP_URL/coord/gates/register` (default
  `https://coord.qontinui.io`). Tenant derives server-side — never pass it.
- **Continuation = OFF by default.** Register the gate, but **omit the
  continuation ENTIRELY — no `continuation` and no `continuation_prompt` (MCP
  `coord_register_gate`), and no `continuation_spawn` (HTTP `register-gate`)**.
  All three spellings are the SAME knob: coord materializes both MCP fields into
  the DB's `continuation_spawn` column and both spawn, so passing
  `continuation_prompt` while faithfully "omitting `continuation_spawn`" still
  produces the duplicate run. The default is **omission** (`continuation_spawn`
  NULL) — *not* the typed `{"action":"notify_only"}`, which STORES a payload and
  is a different DB state (use that only for a deliberate typed no-op). Under
  charter rule 10 ("Finish to zero") this session finishes its own follow-ups, so
  a redundant continuation queues a duplicate, parallel run of the same work (the
  concurrent-WIP clobber the coordination layer exists to prevent). Attach one
  only when the follow-up will **outlive** this session: a follow-up that can
  only run after the watched event (a session never stays alive to wait —
  operator decision 2026-10-17 — so every such follow-up outlives it); this
  session ending WITHOUT dispatching the follow-up
  itself; an `operator_approval` / human-decision gate (unbounded in time;
  sensitive subject matter changes nothing here); or a cross-session chain
  owned by a different work unit or device (**out-of-graph only** — a purely
  in-graph dependency on another work unit is a DAG edge + `metadata.dispatch`,
  not a gate). **And never arm one on a gate whose predicate is already satisfied
  at registration** — a born-cleared gate dispatches on the next 10 s sweep tick,
  so its continuation is a net for nothing; coord drops it and warns
  `continuation_dropped_born_cleared:` (keep the gate — that warning is NOT the
  registered-but-not-usable signal). **"Born cleared" describes the PREDICATE at
  the door, never the row**: the row is born `open` and the first sweep tick
  clears it, so such a gate is not terminal and a later sibling still pins it
  back `Open` (canonical: `_gate-registration` → "Registration warnings" →
  *What "born cleared" means*). Put the dispatch on a separate gate whose
  predicate is genuinely unsatisfied. Sessions also die exogenously (usage limit,
  crash, reboot) — if
  you are *stopping* incomplete-because-WAITING, that is `/blocked`'s
  session-close protocol and it DOES take a continuation. **Clearance stays
  record-only:** a continuation-less gate produces no dispatch and no
  `coord.alerts` row on clear — the gate row + dashboard + `all_cleared` event
  are the clear-time signal. **Failure now alerts regardless of continuation:**
  a gate going `failed`/`misconfigured` raises a `gate_unclearable_terminal`
  alert (`misconfigured` pages critical immediately; `failed` pages warning
  after a 15-min grace), and a gate rotting open past ~7 days surfaces via the
  gate doctor / info-level non-paging alerts. And if you DO
  rely on a spawn, delivery is a live defect — continuations are being dispatched
  but never consumed, and coord's pending window (**7 days** since 2026-07-23,
  widened from 24h) drops them permanently — so
  treat it as best-effort and read the gate's `continuation_consumed_outcome`
  (a **null** outcome means never claimed, which is worse than a recorded
  `spawn_failed`). (Canonical: `_gate-registration` → "Continuation policy".)
  - *Which half of this section's trigger you are in matters.* The
    **phase-abort** half — a phase agent failed/aborted on an observable
    condition — **is exception 2**: this session is not going to dispatch the
    follow-up, so **continuation ON** there, exactly as `/implement-phase`'s
    blocked-exit path says. The OFF-by-default headline above governs the other
    half: a Step 6 "follow-up plan with open items" that this session is still
    carrying.
  - **Name an invocation the dispatched run can execute.** A continuation that
    resumes a deferred phase runs `/implement-phase`, which accepts any plan
    (standalone it takes no plan reserve and no phase claim):
    `{"action":"run_skill","skill":"implement-phase","args":["<plan-stem>","Phase N"],"repos":["<owner/name of each repo the phase touches>"]}`.
    It can instead run `/implement-plan` with the bare `<plan-stem>` when that
    phase is all the plan has left. Write `/implement-plan <plan-stem> --phase N`
    only when the plan is phase-claimable (`/preflight` §0c's parsed
    declaration, never inferred). On any other plan this skill's Arguments
    section makes `--phase N` a usage error, so the run the gate dispatches
    either stops and strands the phase it was sent for, or deviates from the
    skill to do it. Measured 2026-12-16: deferred-phase gate
    `918a028a-9547-414d-9b80-2105c4232482` (`gate_cleared`, anchor `Phase 5`)
    spawned a session whose prompt began
    `run /implement-plan 2026-10-23-prompt-document-write-stamps-an-unproven-caller-session-as-author --phase 5`
    on a plan with no phase-claimable declaration, and that session had to run
    it as the whole plan's remaining work (coord finding
    `b09b9598-ebc1-4f83-aec4-1ee99325d0f8`).
  - **When it IS on, populate `hint` — it is the only field that can carry
    *why*.** coord flattens the continuation to `run /<skill> <args>` and appends
    `\n\n<hint>` only if a hint is present; coord's own dispatch-time `brief`
    beside it holds only references coord can resolve (the work unit's slug, the
    PR the predicate names, its block reason, finding ids) and a fixed
    end-of-session step, never a plan body, a PR body or what this session
    tried, so a hintless continuation spawns an agent that knows the command
    line and those references, not why it was sent. Six labelled lines,
    **references before bodies**, **≤2000 characters**:
    `Plan: <plan-stem>` / `Why: <≤2 sentences>` / `PR: <owner/repo#N>` /
    `Blocked: <block_reason_code>[ ×N since <ISO8601>]` /
    `Resource-keys: <keys a peer's coord_recent_findings would match>` /
    `Tried: <what this session did, and what it deliberately did NOT do>`. Omit
    a line you have no value for; never write `unknown`. Nothing enforces the
    cap and nothing truncates for you — cut prose, keep references, and end a
    cut brief with
    `[hint truncated at 2000 chars -- full context: <plan-stem> / <owner/repo#N>]`,
    because a silent truncation is the failure mode. `continuation_prompt` has
    no hint field: append the brief to the prompt after a blank line. (Canonical:
    `_gate-registration` → "The brief — a continuation with no `hint` is a fresh
    agent with no context" — keep copies in sync.)
  - **`target_device_id` alone is a PREFERENCE.** If that device is drained,
    offline, unbound or lacks capabilities, coord re-targets the continuation to
    another device. A **device-local** follow-up must add a top-level
    `"pin": "strict"` beside `target_device_id`. Device-local means it reads
    that device's own files, logs, scheduled tasks or disk. Under `strict` coord
    never moves it: it holds a drained or offline pin (for up to 7 days), and
    refuses or notifies on an unbound or incapable one, or one whose binding
    cannot be confirmed. Strict without an
    explicit `target_device_id` is refused. Coord honours it from
    qontinui-coord `75ead791c` and refuses a wrong-device claim with
    `409 wrong_device` from `688b410cd`; an older coord ignores `pin` and
    serves no `pin_disposition` (absent is UNKNOWN). Check the serving build
    with `git merge-base --is-ancestor <commit> <build_sha>` against coord's
    `/health` (exit 128 is UNKNOWN), read `pin_disposition` back, and have the
    dispatched work confirm its device anyway: a runner predating
    qontinui-runner `6083ad62b` spawns on the unknown 409, and the misrouted
    run reports `work_misrouted`, never `work_abandoned`. (Canonical:
    `_gate-registration` → "Device-local continuations — `target_device_id`
    alone is a PREFERENCE".)
- **`clearance_audience`:** set `agent` for agent-verifiable facts ("/vet-plan
  was run", "crate exists + tests green", "a dual run emitted evidence") so the
  session that completes the work can attest the gate itself; set `operator` for
  a genuine closed-list decision (product/strategy, an item-2 resource) or
  on-page human verification. Default is
  `operator` if omitted. Sensitivity alone never forces `operator`
  (`_gate-registration` → "Sensitive-work rule").
- **`gate_class`:** classify the gate so coord's per-tenant `gate_clearance`
  matrix can resolve who may clear it. `security-surface` when the deferred work
  this gate guards would itself fire a `security-and-autonomy` glob or content
  trigger (name the trigger in `phase_name` so it stays auditable — a
  CLAIM-anchored gate has no `phase_name`, so name it in the plan or report
  instead);
  `ops-confirm` for deploy/sweep/migration/config confirmations;
  `routine-review` for mechanical follow-ups. **Omit when none applies** —
  omitting is safe and never a loophole, and a guessed class is worse than none.
  ⚠️ **The old "`agent_non_author` means nobody may attest — this is a ONE-DEVICE
  fleet" warning is SUPERSEDED (re-verified 2026-08-30).** Both premises changed:
  a tenant's fleet can have **several** device ids (this device's is in
  `~/.qontinui/machine.json`), and the ladder — `gates_authority.rs::non_author_verdict`, formerly
  `non_author_allows_identities` — runs tiers 0–7, and its doc comment is the
  authority. **Tier 0** refuses first, before any identity comparison, when the
  caller's credential is not `sod_actor_admitted`
  (`Claims::admits_as_sod_actor`: an anonymously minted credential is refused;
  admission is NOT proof that the caller holds the device — only an
  `AllocatedAuthenticated` mint proves that, so read the field's doc). Tiers 1 (an internal-producer caller), 2 (a device absent on either
  side), 4 (same device, EQUAL agent pair) and 5 (same device, EQUAL proven
  session pair) refuse too; 4 and 5 refuse even with a declaration, and a
  DIFFERING pair at either decides nothing, because both ids are caller-mintable.
  Only **tier 3 (a different device)** admits by identity. Since
  qontinui-coord#4928 (the successor of #2627, rebase-landed as `ba0fc8dbec`; plan
  `2026-09-26-gate-ladder-session-rung-is-caller-mintable-so-tier-5-proves-a-session-not-an-actor`)
  differing VERIFIED sessions no longer admit at tier 5: on the same device the
  only admission is **tier 6**, a well-formed `independence` declaration
  (`{verified, against, context}` on `coord_attest_gate` / `coord_reject_gate` /
  `coord_force_clear_gate` / `coord_set_gate_audience`), stored in
  `coord.gates.clear_independence`, and tier 7 refuses everything else. So
  `agent_non_author` IS usable when the clearer is a different device, or a
  same-device context that declares its independence. ⚠️ **The sentence that used to follow — "the work-unit
  attestation check now routes through this SAME ladder" — is FALSE and was
  removed 2026-09-03.** Re-verified on qontinui-coord `origin/main` 2026-10-03 at
  `f32fb04ad`: `work_unit_registry::authorize_target_transition` takes the two
  actor keys **plus an optional `independence` declaration**
  (`{verified, against, context}`), and does the device-grain `owner == attester`
  compare **only when no declaration is sent** — a well-formed one authorizes an
  Attested transition without that compare, while still refusing
  `attester_unresolved` when the caller's token derives no actor key;
  `non_author_verdict` is called only from `gates.rs`. The ladder is
  real for GATES and fictional for work-unit attestation — do not carry it
  across. ⚠️ **Whether the coord instance serving YOU advertises that field is a
  READ — and NOT the one your own tool list answers.** Measured 2026-09-23: the
  authoring session's advertised `coord_work_unit_transition` schema carried
  four properties while the door carried six, so a session trusting its own tool
  list would have recorded "not served" when the door said otherwise. Read the
  door — `coord-revive.sh tools`, then look for `independence` in that tool's
  `inputSchema` — and take the worked declaration from `/vet-plan` →
  `self_attestation_forbidden`; if your own tool list is the stale one, send it
  with `coord-revive.sh call coord_work_unit_transition '<json>'` rather than
  the tool your session advertises, and verify by read — a zero exit is not
  evidence the write landed. ⚠️ **Never re-allocate to get past
  `self_attestation_forbidden`**: a re-allocate no longer changes the verdict by itself (qontinui-coord#2561 — the refusal now says in its own words that the compare reads the device, not the agent id). A different hole — in GATE clearance, not this refusal: the `agent_non_author` ladder's caller-mintable session rung — was closed by qontinui-coord#4928 (plan `2026-09-26-gate-ladder-session-rung-is-caller-mintable-so-tier-5-proves-a-session-not-an-actor`): a differing session pair no longer admits, so minting one gets you nothing. The re-allocate prohibition is that refusal's
  alone — `attester_unresolved` wants a caller coord admits as an SoD actor,
  which is a credential remedy rather than a route around a control. For the work-unit rule read policy live rather than restating it:
  `/policy get policy plan-discipline` and `verification-and-evidence`
  [policy: never-pin-a-mutable-policy-value]. (Canonical for gates:
  `_gate-registration` → "`gate_class`".)
- **Predicate choice:** wait-on-PR (non-coord repo) → `pr_merged`; work landing
  on a **coord-orchestrated repo** → `commit_live` `{repo, commit_sha}` with a
  **post-land main SHA** (NEVER a pre-land branch-head SHA — rebase-land rewrites
  SHAs so the gate rots open, gate `c14d103c` 2026-07-11; or anchor `unit_status`
  instead — **NOT `file_exists`, which is broken, see below**); wait-on-deploy →
  `deploy_healthy`; wait-on-CI → `ci_green`; burn-in / wait-N-days →
  `time_elapsed`;
  an isolation `wait` on allocate or `coord_explain_isolation_decision` →
  `allocation_available` `{device_id, repo, build_required?, build_target?,
  footprint?, footprint_confidence?, placement_dir?, settle_secs?, backstop_at?}`
  replaying the refused request, continuation `target_device_id` = that device with `pin: "strict"` —
  NEVER a bare `time_elapsed` re-check (procedure: `/implement-plan`'s
  `isolation.mode` … `wait` arm); metric condition → `metric_threshold` (explicit `labels` — e.g.
  `coord_ci_runner_count` MUST filter `{status:"idle"}`); a vetted plan that is
  ready, dispatchable work → `unit_ready` `{work_unit_id, ready_status}` —
  transition the unit FIRST (one `→ vetted` call carrying an `independence`
  declaration) and key `ready_status` on `vetted`; never on the status a
  REFUSED transition left, which on a fresh unit is `""` and clears at once;
  on a refused transition register no `unit_ready` gate (canonical:
  `_gate-registration`). (**NOT**
  `operator_approval` — `operator_approval` is for genuine human decisions, not a
  work queue); the whole alembic chain applied → `migration_at_head`
  `{schema: "coord"}` (database-wide; born cleared if registered before coord
  observes the new head — see `_gate-registration`, What "born cleared" means);
  one table/column existing on the serving DB → `schema_object_exists`
  `{schema, object, column?}`; infra drift
  cleared → `infra_drift_clear`; a repo file/workflow existing → ⛔ `file_exists`
  `{repo, path, on_ref?}` — **usable again; the 2026-08-05 fleet-wide 403 was FIXED
  by coord `e6f486b8` (2026-08-15) and that fix is deployed** (ancestor of the
  serving build, re-probed live 2026-08-31: registered `201`, `verdict: cleared`).
  Residual: that probe was one PUBLIC repo, so re-probe before relying on it
  against a private one;
  a coord data count crossing a bound
  → `sql_count` `{query_id,op,n}` (whitelisted `query_id`, never raw SQL); an
  umbrella plan reaching a status → `unit_status` `{work_unit_id,status}`; another
  cross-anchor gate clearing → `gate_cleared` `{gate_id}`;
  a genuine closed-list human decision → `operator_approval` (prefer an
  observable predicate on the result of the operator's action). Security /
  credential / billing subject matter is **not** a predicate choice: gate on the
  observable you wait on, proceed, and notify
  (`_gate-registration` → "Sensitive-work rule").
- **Masked-tool honesty:** per-agent MCP allow-set curation can mask
  `coord_register_gate` as unknown (coord `mcp/mod.rs`). If the call fails as
  unknown/method-not-found, report **"gate NOT registered — coord_register_gate
  not in this session's tool allow-set"** and fall back to HTTP (or surface to the
  operator). NEVER report a gate registered without a returned `gate_id`.
- **Warnings honesty — a `gate_id` is necessary, NOT sufficient**
  [policy: `coordination` `gate-warnings-mean-not-usable`]. **Branch on the
  VERDICT, never on `warnings[].is_empty()`.** The gate is
  **REGISTERED-BUT-NOT-USABLE** when `initial_verdict_reason` says the predicate
  **cannot be evaluated**, or when `initial_verdict` is a terminal state it can
  never clear from (`misconfigured` / `failed`) — the row was written and the
  gate can never clear. **A non-empty `warnings[]` is NOT that signal:** most
  warnings are informational — every `pr_merged` gate on a coord-orchestrated
  repo carries one, and `continuation_dropped_born_cleared:` drops only the
  continuation while leaving a healthy gate. Read the warning text; do not count
  warnings. When the verdict test DOES fire, do NOT report the deferred item gated:
  re-check with `coord_check_gate_predicate {predicate}` **against a control
  whose answer you already know** (identical output on the control proves the
  predicate is dead, not your anchor), re-register on a predicate coord can
  evaluate, withdraw the unusable one (`coord_withdraw_gate`), and quote the NEW
  `gate_id`. Canonical: `_gate-registration` → "Registration warnings".
- **Dead-transport honesty (the OTHER mask):** a call that returns **`"Command
  failed with no output"`** is a *dead cached transport*, not a masked tool — the
  tool is present and listed, so the fallback above never fires. Presume the
  registration **LOST** (8 of 8 prod-adjudicable "no output" writes were adjudicated
  lost on 2026-07-26, four of them `coord_register_gate`), run **`/coord-revive`**
  for a typed verdict naming the door that is live right now, re-issue there, then
  **verify by read** (`coord_gate_inspect(gate_id)`, or the anchor filter
  `GET .../coord/agent-gates?work_unit_id=<uuid>&phase_name=<name>`). A retry's success is
  never evidence the original landed. The same applies to `coord_attest_gate` below.
  Canonical: `_gate-registration` → "Dead-transport honesty".
- **Record the hold in the stamp — ONLY at this run's closeout.** When the run
  is stopping with the remainder held behind the registered gate (a deferred or
  blocked phase, `blocked_no_pr`) and **no phase of this run is still in
  flight**, append `Held behind gate <full gate_id> (<predicate>; anchor <work_unit_id>)` as a line **inside Step 0.5's single `IN
  PROGRESS` block** — never a second blockquote (single-stamp invariant) — and
  re-land the block with `land-plan-stamp.sh --based-on <blob>` (as Step 0.5
  does; `<blob>` is the blob of the stamp this run last published — its `LANDED` line's blob, or for a `PROPOSED` publish the `git hash-object --no-filters` of the file it proposed (exit 7 then means that stamp PR has not landed yet: wait for it rather than cut a second stamp PR on the same file)), quoting its
  `LANDED`/`PROPOSED` line. **Re-read G first** (`coord_gate_inspect`) and
  split on its state:
  1. **`verdict: cleared`** — the hold is over: register no G′ and write no
     Held line. Implement the held phase in this run if it is in scope; else
     leave the plan `IN PROGRESS` with no Held line and report the phase as
     **ready and owed**.
  2. **Retired without clearing** — cancelled, expired, withdrawn or failed
     with its predicate still false, or its continuation retired
     (`continuation.dispatched_at` / `consumed_at` set, or `will_dispatch`
     false) — register a fresh hold gate G′ (same predicate, armed
     continuation back to `/vet-imp` on this plan), read it back by `gate_id`,
     and cite G′; if G′ cannot be registered and read back, write no Held
     line and report the held phase as **stranded — owed**.
  3. **`verdict: open` and armed** — cite G.

  A `PROPOSED` answer from `land-plan-stamp.sh` means the hold is NOT yet
  published on `origin/main`: a continuation that fires before the stamp PR
  lands reads the old stamp and may STOP at case 3. Say so, and report the
  published hold as owed. A `PROPOSED` stamp that declares supersession (its title ends `(supersedes #…)`, including a suffix you appended from `SUPERSEDES_SUFFIX`, or its body carries the `Supersedes (earlier stamps of this plan by this session)` line) obliges you to park each named predecessor and register its close, per `git-operations` `park-the-predecessor-while-its-successor-is-in-flight`. A gate registered mid-run while other phases
  continue gets the line at closeout, not at registration: case 2b does not
  probe whether the owner is gone, so the line's timing is what asserts it.
  The line is what lets the gate's own continuation adopt the stamp
  (`/vet-plan` arm table, case 2b); without it the continuation meets a
  foreign marker with PRs and STOPs.
- The optional plan-file `## Gates` block is a **local convenience mirror only** —
  coord is the source of truth; never require it, never read it back as
  authoritative.

**Attest-on-completion (close the loop).** When this run instead COMPLETES work
that a registered gate was watching (e.g. a deferred phase that an earlier
session gated now finishes), it MUST attest that gate — otherwise an agent-fact
gate rots open until a human clicks it.

- **Find the gate:** by the `gate_id` recorded at registration, or by lookup
  `GET $COORD_HTTP_URL/coord/agent-gates?work_unit_id=<id>&phase_name=<name>` — the OPEN
  gate whose condition the completed work satisfies. That is the **device-authed**
  read door; the operator `GET /coord/gates` is `TenantId`-only and 403s a device
  JWT (a wrong-door 403, not a missing gate).
- **Attest (unchanged — keyed by `gate_id`):** prefer MCP `coord_attest_gate` (pass
  `gate_id` — works from a device session since attest takes no upsert); fall back to
  the device loopback forwarder `POST http://127.0.0.1:{runner_port}/coord-mcp/gates/{gate_id}/attest`
  (header `X-Coord-Mcp-Proxy-Key`, or `Authorization: Bearer <nonce>` on configs
  written after the Phase 2 header move — no body bearer; maskless fallback), then the
  direct device-authed `POST $COORD_HTTP_URL/coord/gates/:gate_id/attest`. Tenant
  derives server-side — never pass it. Legal only on an OPEN `operator_approval`
  gate with `clearance_audience = 'agent'` in the caller's own tenant; coord flips
  it to `cleared` and fires the same fanout as operator approve.
- **Masked-tool honesty:** if `coord_attest_gate` is unknown/METHOD_NOT_FOUND it
  isn't in this session's allow-set → fall back to the HTTP attest route. NEVER
  claim a gate attested without a returned cleared `gate_id`.
  A **`"Command failed with no output"`** attest is the *dead-transport* failure, not
  allow-set masking — the tool was present, so that fallback never fires: presume the attest
  **LOST**, run **`/coord-revive`**, re-issue over the live door, and read the gate
  back to confirm `cleared`. A lost attest is the quiet one — the gate rots open
  while this run reports the item done. Canonical: `_gate-registration` →
  "Dead-transport honesty".
- **Honesty:** NEVER report a deferred item as done without EITHER a cleared
  `gate_id` OR an explicit "gate not found" note.

**Continuation retirement — withdraw (refresh + takeover).** A continuation-carrying gate
— since 2026-08-30 that is the `time_elapsed` **net** gate beside the `unit_ready`
record gate, not `unit_ready` itself — may have a queued runner-terminal spawn. If
you **re-register** a gate for the same plan/anchor, or this run **directly takes
over** the work that continuation was queued for (the active takeover wiring lives
in Step 0.6), retire it so the runner does not spawn a redundant terminal: find it
via `GET $COORD_HTTP_URL/coord/agent-gates?work_unit_id=<id>` (the net row, or the
gate you are re-registering, carrying a
`continuation_spawn` with `continuation_consumed_at == null ∧
continuation_cancelled_at == null` — **pre-dispatch rows included**; never a hold
gate), then
**withdraw it**: `coord_withdraw_gate` `{gate_id, reason}`, or its HTTP twin, the
bare device-authed `POST $COORD_HTTP_URL/coord/gates/:gate_id/withdraw` `{reason}`
(no `/agent/` infix exists for withdraw). One call sets the terminal, non-clear,
non-paging `withdrawn` verdict, cancels a dispatched-but-unconsumed continuation,
and takes the row out of the open set — which a mute never does: a muted gate is
still `open` and the sweep skips it, so it never clears. **Mute is for noise, not
retirement.** The pre-dispatch cancel — `coord_cancel_continuation`
`{gate_id, reason}`, or its REST twin
`POST $COORD_HTTP_URL/coord/gates/:gate_id/agent/continuation-cancel` `{reason}` —
MAY precede the withdraw as a race optimisation. If the withdraw answers
`NotRegistrant` (not the registrant — MCP error or HTTP 403; causes: `_gate-registration` → "Continuation cancel + refresh", point 2), fall back to that cancel
alone — **never mute**: a cancelled gate dispatches nothing and stays open until
its own predicate clears; one that can never clear takes `_gate-registration` → "Continuation cancel + refresh" point 2's never-clear arm (`coord_retire_gate` where coord serves it, else leave it for coord's terminal-anchor retirement and record a finding naming the gate id and the evidence) — and name the gate id in the session closeout. Never
withdraw the `unit_ready` record gate you still need cleared. (The unprefixed
cancel route is the operator's and answers an agent 401.) Best-effort, never
blocking: 404 = no such gate; **409 `already_consumed` on the cancel = a spawn
already happened, report it honestly** rather than claiming the cancel landed —
and withdraw regardless. Narrate the withdrawn `gate_id` (on the `NotRegistrant`
arm, the cancelled one, still open unless point 2's never-clear arm retired it). (canonical spec:
`_gate-registration` → "Continuation cancel + refresh".)

### Step 7: Run `/unattended` (mandatory, last action)

Once every other step is done — Steps 1–6 landed or handed to coord gated, and Step 6.5's
gate/attest handling is resolved for any deferred or blocked phase; or Step
0.45 check 1 stopped on a HELD plan, which owes nothing from Steps 0.48–6.5;
or Step 0.45 held the plan behind a live peer, whose (a)–(d) and its Step
0.48 release (none on `renewed`) are its only writes;
or Step 0.47 held the plan behind the repo-intake cap, whose work-unit upsert
(step 1), hold gates, blocker finding (step 3) and step 6's net retirement are
its only writes —
  invoke
the **`/unattended`** skill as the final action of this session, before
ending it. Not conditional on how the plan went: run it after a clean finish
exactly as after a partial one, and unconditionally on whether Step 6.5 found
anything to register — a plan with no deferred phase still gets Step 7.

`/unattended` answers one question this skill cannot answer about itself: if
no operator ever reads this session's transcript, does the work this session
just did still reach complete and correct? It reclassifies everything this
run produced (LANDED / WATCHED / RECORDED / RECEIPTED-UNVERIFIED / IMPEDED / DROPPED) and converts
anything that exists only in the transcript — an unregistered gate, a
follow-up nobody will see, a deferred item this session assumed someone would
notice — into a durable store. That is a distinct check from Steps 1–6.5:
those steps land and gate the plan's own work; `/unattended` audits whether
this *session*, as a whole, survives going unread.

`/unattended` also holds Step 4.8's line: a PR not clear of its agent
escalate hit is classified per Step 4.8 items 4 and 5 (owed, DROPPED if still
unfixed, or IMPEDED with that cause's evidence), never WATCHED.

Do not fold this into Step 6 or skip it because Step 6 already stamped the
plan SHIPPED — the stamp records the plan's outcome, not the session's. Let
`/unattended` run to its own completion (it acts, then reports) rather than
treating it as optional closeout narration.

⚠️ **Reaching this step and invoking the Skill tool happen in the SAME
assistant turn, with the Skill call LAST.** This is the identical failure
class `/vet-imp`'s Step 3→4 handoff guards against — reproduced live there
2026-07-28: the agent wrote a closing summary and ended the turn without ever
calling the tool. Step 6's SHIPPED stamp is a natural-feeling stopping point
for exactly the same reason Step 3's VETTED confirmation was — it reads as
"the job is done". It is not: Step 7 is not a suggestion appended after the
report, it is the report's last line being a tool call, not a sentence. If
you have just finished Step 6 (or Step 6.5), the very next thing you emit is
the `Skill: unattended` call — never a summary, a "this plan is now
complete" sentence, or a hand-off line promising it runs next. **Never
narrate this step.** Do not write "next, running `/unattended`", "closing out
with the unattended audit", or any equivalent — narration is not action, and
writing that sentence is how this step gets skipped. If you find yourself
about to write it, call the tool instead; the tool call IS the sentence. This
applies whether `/implement-plan` was invoked directly or as `/vet-imp`
Step 4's nested call — the orchestrator's own Step 5 (final session name,
corroboration, report, reserve release) runs after this step returns, not
instead of it.

## Rules

- **Never narrate the close-out.** Do not write "now running `/unattended`", "closing out with the unattended audit", or any equivalent as the last text of a turn once Step 6 (and Step 6.5, if applicable) are done. Narration is not action: the SHIPPED stamp is a stop cue, exactly like `/vet-imp`'s VETTED stamp, and this is the same diagnosed failure (2026-07-28) applied to Step 7 instead of a hand-off — the agent writes the closing sentence and ends the turn without ever calling `Skill: unattended`. **Step 6/6.5 completing and the `Skill: unattended` call MUST occur in the SAME assistant turn, with the Skill call LAST.** If you find yourself about to write that sentence — call the tool instead. The tool call IS the sentence.
- **Phases run as Agents, not Skill calls** — this keeps implementation work out of the main context
- **Never stop between phases** — the entire plan executes in one session
- **Complete ALL work** — never skip tasks due to size or complexity
- **Fix, don't report** — fix issues immediately, don't just list them
- **Parallel by default** — launch independent phases concurrently; only serialize when there are true data dependencies
- **Edit work runs in an allocated worktree, never the primary checkout** (in lane mode, the lane worktree under L2's lease, and the run allocates none of its own) — before launching a phase Agent that will `Edit` / `Write` / run `git` against a coord-registered repo, the coordinator allocates an isolated git worktree for that repo and passes that path as the Agent's working directory. The Agent treats that path as its repo root; every edit lands there, never in the operator's primary checkout. Sibling to the `/manual-test` "never touch the primary runner" rule — same shape (don't share the primary), different substrate (git worktree vs supervisor temp runner). Remove the worktree (and its isolated CARGO_TARGET_DIR, kept OUTSIDE the worktree) after the work ships. **Why:** see `plans/2026-05-28-isolate-session-edit-work-in-worktrees.md` — the proximate cause was two concurrent skill chains editing the same primary checkout simultaneously.

  **Allocate THROUGH coord, and declare the plan** *(plan `2026-08-16-plan-corpus-authority-and-run-provenance` Phase 1)*. Do not open with a bare `git worktree add`. Run the fleet's one command first:

  ```bash
  # Only for a plan Step 0.47 exempted:
  IE="$(python3 -I <workspace-root>/qontinui-claude-config/scripts/sweep-token-budget.py intake-exempt --plan <the plan file> --declaration)"
  bash <workspace-root>/qontinui-claude-config/scripts/allocate-worktree.sh \
    --repo <repo> --intent "<plan-stem>: <phase title>" --work-unit <plan-work-unit-uuid> [--build-required] \
    [--intake-exempt "$IE"]
  ```

  **Forward the plan's intake class, and for the plan's own work only the plan's.** Pass `--intake-exempt` exactly when Step 0.47's exemption arm printed an `INTAKE_EXEMPT class=…` line, or its by-eye rule read a drain class. Take the text through `--declaration` as above, in one command with the allocation, and never paste it into the command: a backtick or `$(` in a header would run. Where the script cannot run, write the text to a file with the Write tool and use `IE="$(cat <that file>)"`. A plan that declares nothing sends nothing, except the adoption half's own `shepherd` declaration above: never invent a class to get past a hold. **Exit 13 is `repo_intake_hold`**: coord holds new work on that repo. For a repo the plan's phases commit to, hold that phase and every phase that depends on it, and finish the rest. Then register Step 0.47's hold gate, with two changes, because this run has already reserved and stamped the plan: `Tried:` names the phases done and the phase held, not "nothing reserved or stamped", and the continuation re-runs only the held phases: its `args` stay the plan's stem and this run's flags, because once the rest is finished the held phases are all the plan has left, and the hint, never `args`, names them. Leave the stamp `IN PROGRESS` naming that gate, and release the reserve through `plan-reserve-release.sh release` (Step 0.48), which withdraws the implement→ship net first. For side work in a repo Step 0.47 did not read, hold that work alone behind its own `repo_intake` gate and finish the rest [policy: planning-and-scope/every-run-is-bound-at-run-time-to-the-repos-its-intake-read-covered], which also says to read that repo's cap before the first commit there and when side work may declare a class of its own. Either way it is never an allocation fault to retry or route around with a bare `git worktree add`.

  It POSTs the LITERAL `https://coord.qontinui.io/agents/allocate` — an ANONYMOUS route: no runner, no mint, no cached credential, no `$COORD_HTTP_URL` (unset is an absent override, not a missing door; never substitute `127.0.0.1:9876`, which has no allocate route). `device_id` is a claim it reads from `$QONTINUI_MACHINE_ID` first, then `~/.qontinui/machine.json`, then any device JWT's payload, expired or not. It materialises every `worktrees[]` row (declared siblings included) at the RELATIVE path under the workspace root on the reserved branch, and refuses a STALE allocation whose branch already exists on origin (exit 9 — re-run, **and hand the leaked row back with `--done --branch <the reserved branch> --abandon` first**, since every real call mints a `coord.agent_worktrees` row the caller has to hand back and a bare retry loop leaks one per attempt; file it against `dossier:coord-allocate-returns-a-stale-allocation`). It **never switches the primary checkout's branch, on any answer** — the narrow claim, not "never touches it": `git worktree add` necessarily writes a branch ref and `.git/worktrees/<name>/` metadata into the primary's git dir, it fetches there, and a linked `node_modules` (below) makes the primary the write target for anything the worktree later installs. Output is six line kinds, not one: `agent_id <uuid>`; `<repo> <abs path> <branch>` per worktree, followed directly by `stacked_on <repo> <pr> <sha>` when coord cut that worktree from an overlapping peer's OPEN PR head instead of main (the body sends `accepts_stacked_parent: true`; the script fetches `refs/pull/<pr>/head` and never falls back to main — an unfetchable base is exit 8 with that worktree not created; plan `2026-10-01-hub-conflicts-are-prevented-at-intent-time` Phase 1); `node_modules <link> -> <target>`, interleaved after a worktree that got a link (or `node_modules <abs path> (own, pnpm)` after a pnpm worktree that got its OWN store-backed install instead -- off on Windows; plan `2026-10-06-a-junctioned-node-modules-install-is-refused-by-every-harness-and-noticed-at-boot` Phase 4b); then -- only when the config is actually written -- one `sibling_store <abs path>` per SHA-keyed store entry it uses (`agent-worktrees/.siblings/<repo>@<sha>/`); and a trailing `cargo_config <path>`. When coord also recorded the stack edge for a stacked worktree, its PR is ordered behind the peer's and coord's cascade re-signals it when the peer lands; coord logs when that edge write failed, and then neither holds. What it sends (plan `2026-09-03-worktree-allocation-is-one-command-and-the-reflex-is-the-script`):

  ```
  POST https://coord.qontinui.io/agents/allocate         // no Authorization header
  {
    "device_id":        "<this machine's device_id>",
    "repos":            [{"repo": "<repo>"}],      // parent_sha omitted → coord branches off clean origin/main
    "intent":           "<plan-stem>: <phase title>",
    "work_unit_id":     "<the plan's work_unit_id UUID>",
    "agent_session_id": "<$CLAUDE_CODE_SESSION_ID, else $CLAUDE_SESSION_ID>",  // omitted unless a lowercase uuid
    "build_required":   true,                      // for a Rust/src-tauri/Cargo.toml footprint
    "tenant_id":        "<the tenant PROVEN to own every repo>",   // or --tenant / $ALLOCATE_WORKTREE_TENANT; a real allocate refuses to send without one (a --dry-run body omits it unless --tenant / $ALLOCATE_WORKTREE_TENANT names one)
    "materializes_sibling_store": true,            // always sent: a coord that honours it emits cargo_config only to a caller that sends it
    "accepts_stacked_parent": true                 // the script fetches refs/pull/<n>/head for a stacked row
    // NOTE: deliberately NO "build_target" line. It is optional, coord's own default
    // is `shared`, and a copy-paste that pinned it would pin a value coord may change.
  }
  ```

  **`build_required` is TRUE whenever the phase compiles, and that is now cheap.** The flag means "this work RUNS A BUILD", not "this work creates a target directory" — a build takes a build slot, holds the shared target's build lock (serialising every worktree sharing that target) and grows that target, whether or not it mints a directory. **Declaring `false` to get past a disk refusal is the exploit coord finding `17a091e6` records**, and it is not even a reliable dodge: coord's `needs_build` fires on any footprint path containing `.rs`, `cargo.toml`, `src-tauri` or `target/` whatever the flag says, and an absent footprint is derived from the `intent` text. What made the truthful answer expensive was the PRICE coord put on it — a flat 340 GB reserve (more free space than an ordinary laptop has) plus a whole accumulated `target/` — and plan `2026-09-13-coord-worktree-reserve-is-absolute-so-ordinary-disks-never-build` fixes both: the reserve is 10% of the binding volume (floored at the tenant disk floor, capped at 340 GB) and a shared-target build is charged what it writes. **`build_target` says WHERE the bytes land, and you normally OMIT it** — where your project's build tooling builds a linked worktree into the PRIMARY checkout's shared target, coord's `"shared"` default is the truthful value. Otherwise — where the tooling does NOT build a linked worktree into the primary's shared target (plain `cargo` in a worktree writes a per-worktree `target/`) — pass `--build-target dedicated`, so the allocation declares the cold target it will actually pay for. Pass `--build-target dedicated` likewise when you deliberately opt out of the shared target (your build tooling's own target override, or an explicit fresh `CARGO_TARGET_DIR`); that allocation is charged a whole cold target. **A `wait` verdict is still honoured either way** — "never force a worktree past a `wait`" remains the rule, and re-running without `--build-required` is not a way round it.

  `agent_session_id` is what binds the `coord.agent_worktrees` row to THIS session — the author address `handoff-stuck-pr` resolves a conflicting PR to, and it moves the row onto the worktree sweep's bound (session-liveness) arm. Without it the row is born session-less (plan `2026-09-19-stuck-pr-handoff-reaches-no-author-on-54-of-54` P1). Like `device_id` it is a claim; an fkey refusal on it is retried once without the field, never an allocation failure.

  `work_unit_id` is the UUID from the MCP tool `coord_work_unit_upsert`, or equivalently from its REST twin `POST /coord/work-units/upsert` (the same one Step 0.5 transitions) — **not** the slug. Either transport returns the same UUID; a session with no coord bearer may still hold the tool, so try whichever answers rather than skipping the hint. It is the first thing that has ever written `coord.agent_worktrees.work_unit_id`, and it is what lets cleanup reap by *plan* instead of by disk heuristics. A `work_unit_id` coord cannot resolve is dropped with a warning, never an allocation failure, so a stale hint degrades to today's behaviour rather than blocking the phase.

  **Why through coord and not by hand:** an agent *cannot* register a worktree it already created — `AllocateRepoSpec` is `{repo, parent_sha?}` only, the path is computed server-side by `suggest_worktree_path` and the branch by `decide_branch`, and `POST /agents/allocate-local` was removed as dead code in runner #443. There is no adopt-an-existing-path door. So a hand-rolled worktree is **undeclared**, and an undeclared worktree can be neither attributed to a session, nor pinned (`POST /coord/worktrees/:id/retention` is keyed on a ledger ROW id, which it does not have), nor drained by policy. It accumulates instead.

  **What this used to say, and why it changed** *(plan `2026-08-18-undeclared-worktree-exposure-and-classification`, Phase 2, 2026-08-19)*: this paragraph warned that undeclared worktrees were eligible for **automated deletion** at up to 25 removals per device per tick. That was true and it was the hazard — a clean, commit-less worktree passed every gate, because the one protection designed for it (the retention pin) was reachable only through the ledger row it lacks. `TriggerSignal::Undeclared` has since been withdrawn from the `remove` allowlist in `worktree_reclaim.rs::is_remove_trigger`, so an unattributable worktree is no longer destructively reapable at all. **The reason to allocate through coord is now a leak, not a loss** — a real cost, and the honest one. The env flags remain set and deliberately inert.

  **Two things the response can say that are NOT "here is your path" — handle both:**

  1. **`worktrees[].worktree_path` is RELATIVE**, e.g. `agent-worktrees/<agent_id>/<repo>`. This is deliberate: coord runs on Linux/ECS and a host-absolute path would be meaningless to a Windows runner, so the consumer re-roots it. Re-root it under the runner's workspace root — `<runner-workspace-root>/<worktree_path>`, where `<runner-workspace-root>` is `data.resolved.workspace_root` from `GET http://127.0.0.1:9876/settings/paths`, falling back to the parent directory of the repo's primary checkout (from `git rev-parse --path-format=absolute --git-common-dir`) when that is null or the runner does not answer — and create the checkout there with the **branch coord reserved**: `git -C <repo> worktree add -b <worktrees[].branch> <absolute-path> <worktrees[].parent_sha>`. Use coord's branch verbatim — after `git ls-remote --heads origin 'refs/heads/<branch>'` prints no stdout line whose second field is string-equal to `refs/heads/<branch>` (read stdout only — stderr noise is not an answer — and compare exactly, since the query matches by path suffix and also returns `refs/heads/<anything>/refs/heads/<branch>`; a non-zero `ls-remote` exit or a stdout line that is not a ref line is UNKNOWN — do not materialise — never empty); an exact match is a STALE allocation whose branch holds someone's live work (do not materialise, re-POST, never `--force-with-lease` onto it). It was arbitrated against the `BranchName` claim so two agents declaring the same intent get distinct names.
  2. **`isolation.mode` may be `shared_branch` or `wait`, not `worktree`.** That field is coord's disk/build-slot budget decision (`policies::isolation`). On `wait`, do not force a worktree — report the `reason` / `blocking_resource` (typically `build_slot` or `disk_or_slot`) and retry, or fall back to a single serialized phase. **When the phase cannot run now and you hold it for later, the hold gate is `allocation_available`, never a bare `time_elapsed`** (plan `2026-11-05-coord-a-build-held-plan-re-gates-on-a-blind-timer-because-no-gate-predicate-watches-allocation-headroom`): a timer clears on the clock, so every clearance spawns a session that replays the same `wait`, writes no code, restamps the plan and re-gates — eleven in a row on 2026-11-05 — while a long timer adds hours of latency once a slot does free. Register ONE gate on this phase's anchor (`work_unit_id` + `phase_name`) whose predicate REPLAYS the refused request: `{"kind":"allocation_available","device_id":"<the device the allocate or coord_explain_isolation_decision answered wait for — this machine's>","repo":"<owner/name>","build_required":<as sent; omitted = false>,"build_target":"<as sent; omit for coord's shared default>","footprint":[<as sent, if any>],"footprint_confidence":"<as sent, if any>","placement_dir":"<as sent, if any>"}`. The wait arm of `allocate-worktree.sh` does NOT print the body it sent (coord's `request_echo` carries only `device_id`, `repos` and `intent`), so read the fields off the SAME command re-run with `--dry-run`, which prints `POST <url>` and the exact body and sends nothing — `placement_dir` above all: the script sends one on every run outside MSYS / Git Bash / Cygwin (the data-volume directory, else the resolved `agent-worktrees` directory), so copy it whatever volume it names, and an omitted `placement_dir` grades the workspace-root volume instead of the one that refused. The predicate names ONE `repo`; for a multi-repo allocate register one gate per requested repo on the same anchor — coord releases the continuation only once every one has cleared. Optionally add `settle_secs` (default 60, floored at 10: headroom must be read continuously that long, so a slot that frees for seconds during reclaim churn dispatches nothing) and `backstop_at` (RFC 3339; omitted, the register door fills now + 24 h; one in the past or more than seven days out is refused, and so is a `settle_secs` that cannot elapse before it). Send exactly what the refused request carried — `build_target`, `footprint` and `placement_dir` change which volume and which charge coord grades, so a replay that differs watches a different allocation than the one that will be retried. Attach the same `run_skill` continuation the hold would otherwise carry, with `target_device_id` = the predicate's `device_id` AND `pin: "strict"`: `target_device_id` alone is only a preference, and coord retargets it to a device the gate never graded, which then meets its own `wait` — the no-op session this gate exists to stop. A strict pin on a drained or offline device is held and delivered when the device returns, within the 7-day pending window. Do NOT pair it with a `time_elapsed` sibling on the same anchor — coord dispatches a continuation only once every blocking gate on the anchor has cleared, so a 24 h sibling would hold the release for 24 h; the backstop lives inside the predicate instead. What the verdicts mean: `open` while the replayed decision is `wait`; `cleared` once it has been anything else for `settle_secs`, or unconditionally at `backstop_at` (reason `backstop elapsed; headroom not observed` — the continuation then retries and may meet `wait` again, which is a lost race, not a regression); an unreadable or stale twin, a device that stopped reporting, or a host-memory read coord cannot grade yet stays `open` with an indeterminate reason and is **waited through to `backstop_at`** — the backstop, not an escalation, is what bounds the wait, so a device asleep overnight does not fail the gate. A `failed` `allocation_available` gate means a structural fault coord cannot heal by waiting (no device row, an undecodable device tenant): fix that, then register a fresh gate. A cleared gate reserves nothing — coord's dispatch makes only a best-effort no-build allocation for the continuation's repos — so the resumed run still allocates and still honours a `wait`. Pre-flight the predicate with `coord_check_gate_predicate` when unsure; `valid: false` naming an unrecognized kind means the coord answering you predates qontinui-coord#5058 and only then is a `time_elapsed` hold the fallback. **Never honor `shared_branch` from a session**: it means "put this branch in the primary checkout", which only the runner's lease-taking materializer can do safely; coord now answers it only to a request carrying `accepts_shared_branch: true`, which no recipe here sends (plan `2026-09-10-coord-allocate-answers-shared-branch-to-callers-that-cannot-honor-it`, claude-config #874). If an older coord still answers it, create the ISOLATED worktree exactly as in item 1 and leave the primary checkout alone — the script does. Treating every `wait` as `worktree` re-creates the disk pressure the budget exists to prevent.

  **Sibling build-dependency worktrees count.** The `qontinui-schemas` checkout a Rust phase needs to satisfy Cargo path deps must be allocated the same way, with the same `work_unit_id`. It is the nastiest class precisely because it belongs to *none* of the plan's declared repos — so even a "worktrees for this plan's repos" query misses it, and only the work-unit link reaches it.

  **Known residual, stated so nobody reads silence as coverage:** this rule governs the worktrees *this skill* creates. `/manual-test`, `/manual-test-loop` and `/update-spec` were migrated to `POST /agents/allocate` alongside it (plan `2026-08-18-undeclared-worktree-exposure-and-classification`, Phase 3); what remains uncovered is a **human at a shell** running `git worktree add`, which no skill-layer rule can reach.

  **Correction, 2026-08-19:** this paragraph used to name the harness's own `WorktreeCreate` hook (a `worktree-create.sh` in the hooks directory, deleted 2026-08-19) as a generator of undeclared worktrees, "which branches `agent/<short-id>` in every sub-repo for every isolated subagent". **That was false and the hook is now deleted.** It was never registered in any settings file, so it never fired once: `.claude/settings.json` declares exactly four hook events (`SessionStart`, `Stop`, `PreToolUse`, `PostToolUse`), and the `.claude/worktrees/` directory it would have populated contained only hand-made single-repo checkouts, none matching its `agent-<short-id>/<repo>` shape. The claim originated here, was read as fact by a later session, and was shipped onward in a plan and a PR body before anyone checked — which is why the hook was deleted rather than left unregistered. **The Agent tool runs without worktree isolation, at the workspace root**; see `knowledge-base/qontinui-specific/guard-hooks.md`.

## Implementation Notes

$ARGUMENTS
