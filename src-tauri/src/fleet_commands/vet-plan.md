# Vet Plan

Read a plan, research the codebase to validate its claims, and edit the plan in place to fix anything wrong, missing, or out-of-date. The plan is the deliverable — leave it stronger than you found it.

## Decision priorities

When the plan's choices need to be evaluated — pattern selection, abstraction boundaries, scope, sequencing, migration approach — judge them against the project's priorities, in this order:

1. **Powerful features** — does the design unlock real capability, or settle for a thin shim?
2. **Scalability** — does it hold up as data, concurrency, or surface area grows?
3. **Robustness** — does it fail safely, handle edge cases, and stay correct under adversarial conditions?
4. **Clean code** — is the structure clear, small, and consistent with how the codebase already solves similar problems?

These four are the **engineering priorities** — they decide *what* gets built. Two sibling sets bind alongside them:

- **UX priorities** (ordered: predictability → discoverability without clutter → no-surprise reversibility → honesty about uncertainty) — gates for any user-facing surface: an option that fails one is rejected even if it wins on power. Engineering breaks ties within UX. (Memory: `ux-priorities-alongside-engineering`.)
- **Implementation priorities** (ordered: verified throughput → early risk retirement → autonomy with checks → momentum through re-planning) — govern *how and when* work executes, orthogonal to the other two sets. (Memory: `implementation-priorities`.) For vetting they bind in three places: **sequence phases most-falsifiable-first** (assumption-killing probes before the builds that depend on them); **size the plan against `/implement-plan` coordinator orchestration** — a plan too large even for subagent-delegated execution must be split or explicitly flagged for a fresh-session handoff; and the **escalation rule** in the Decision policy below.

**Programming effort and backward compatibility are NOT factors.** Do not preserve a worse design because rewriting it would be more work, and do not flag a defect just because the fix is invasive. Do not endorse an awkward shape because it avoids breaking existing callers — breaking changes are expected in this project. If a plan's design is justified primarily by "less work" or "doesn't break X," that is itself a defect worth flagging.

## Arguments

- `$ARGUMENTS` — Path to the plan file (absolute or relative). If omitted, look for the most recently modified `*.md` under `$QONTINUI_PLANS_DIR` (see below) and the working tree root, and ask the user to confirm before editing.
- `--phase N` — Optional. Vet only phase N of a **phase-claimable** plan
  (`/preflight` §0c's parsed declaration, never inferred) rather than the whole
  document — see "§0.21. `--phase N`: vet only that phase" below for the full
  narrowing (reserve, edit scope, and which coord writes are skipped).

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
  path from another machine.
- **Suite directories** — a multi-plan suite lives in its own directory *beside*
  `$QONTINUI_PLANS_DIR` (`$QONTINUI_PLANS_DIR/../<plan-dir>/`).

The plans directory does not have to be inside a git repo. Where this skill commits a plan edit it
first checks `git -C "<dir>" rev-parse --is-inside-work-tree`; if that fails, the edit
on disk is the whole ritual.

**Precondition — if the plan you are about to vet is untracked, publish it
first**, stamped `DRAFT`, with the helper below (it builds the commit on a separate
index, so it never touches the primary/shared checkout); then vet. This is mechanical, not hygiene: an untracked plan is invisible to coord's
`conflict_check`, unreadable by any peer, and outside the durable record. Plans are
supposed to be authored at `DRAFT` and committed at creation; committing one here is
repairing that, not replacing it.

**And a push is not the publication — land the DRAFT with the helper.** Publish
the committed plan with

```bash
bash <workspace-root>/qontinui-claude-config/scripts/land-plan-stamp.sh --based-on new \
  "<plans-repo-root>" "<repo-relative plan path>" "<local plan file>" "docs: add <plan-stem> (DRAFT)"
```

— the same helper §5 uses (`--based-on new`: the file must not be on origin
yet; exit 7 means it is, so vet the origin copy) — rather than pushing a branch by hand. Whether the
plans repo needs a pull request is decided by the helper's ruleset probe of that
repo's default branch, never by a sentence in a command: with no PR-requiring
rule it lands the blob directly and prints `LANDED …`; with one, or when the
probe cannot tell, it cuts a fresh branch, opens a new PR with `gh pr create`
(the only opener it runs; a line-anchored `Plan: <stem>` marker ends the body)
and prints `PROPOSED …`. A caller holding coord's MCP door that wants
`coord_create_pr` sets `LAND_PLAN_STAMP_NO_PR=1` — the helper then pushes and
reads back the branch, prints it, and opens nothing — and opens the PR itself
in `/implement-plan` Step 4.5b's served door order (the runner's loopback door
sits between the coord door and the `gh` fallback). When stderr carries a `SUPERSEDES_SUFFIX` line, append its value (it begins with a space; keep it) to the title you open the PR with; when it carries a `SUPERSEDES_BODY_LINE` line, put that line's value on its own paragraph just above the body's `Plan:` line. A non-zero exit means the plan is NOT published. The failure this
guards is real: a branch pushed with no pull request, onto a repo that needs one,
never reaches the default branch, so the plan is on `origin` and still unreadable
to every peer who reads `origin/main` — which defeats the same attestation this
precondition exists to enable. Measured 2026-09-02, **9** plan stems were pushed to `origin`
and never proposed at all — no PR in any state, on any branch carrying the stem.
**On the `PROPOSED` arm**, read
`gh pr list --repo <owner/repo> --head <branch> --state all --json number,url,state,headRefOid`
for the branch the line names. `--state all` matters for two reasons:
an empty open-only answer cannot tell never-proposed from closed-under-you, and
a CLOSED or MERGED PR carries nothing pushed after its close. Take the PR number
only from a row whose `headRefOid` is the head the helper pushed (read it with `git -C <plans-repo-root> rev-parse origin/<branch>`, the ref the helper's own fetch leaves; its `PROPOSED` line names the branch, not the sha), never from the
create call's exit status or output. Any later stamp goes through the helper
again, which cuts its own fresh branch; a NON-stamp push to an existing branch
stays governed by
`knowledge-base/qontinui-specific/coord-ff-lands.md` → "Pushing to a
branch whose PR may already have landed". **Never `gh pr merge`, never `--admin`.**
That marker is an **indexability** claim, not a delivery one: now that plan
`2026-09-04-docs-only-plan-marker-prs-derive-shipped` Phase 1 is deployed
(qontinui-coord#1924, `483659578` on `origin/main`; the plan is stamped SHIPPED
2026-09-07), coord classifies a citation whose PR changed only plan documents as
a *document citation* (`document_citation: true` on
`coord_work_unit_list_citations`), which neither derives nor blocks `shipped` —
so stamping this PR is safe.
Runbook: `knowledge-base/qontinui-specific/bodyless-work-units-and-stranded-plans.md`.

Committing it does **not**, however, by itself make the coord work unit attestable.

**Read the attestation rule live; do not restate it here or in the plan.**
`/policy get policy plan-discipline` (the Attested bullet and
`vetting-independence-is-context-independence`) and
`/policy get policy verification-and-evidence`
(`independence-is-context-not-credential`) are the authority
[policy: never-pin-a-mutable-policy-value].

Two things this file previously got wrong, both corrected 2026-09-03, recorded
so the next author does not reintroduce them:

- It described a six-tier `non_author_allows_identities` ladder over
  `{device, agent, session}` for the work-unit check. **That is not the code.**
  On qontinui-coord `origin/main`,
  `work_unit_registry::authorize_target_transition` takes the two actor keys
  **plus an optional `independence` declaration**, and does an
  `owner == attester` compare **when no declaration is sent** — on the DEVICE
  half of each key since qontinui-coord#2561 (`parse_actor_key`, landed
  2026-09-28, after the correction above), so a same-device agent JWT, however
  freshly allocated, is the same actor;
  the gate ladder (`non_author_verdict` since qontinui-coord#4928, formerly
  `non_author_allows_identities`) is called only from `gates.rs`.
- It said *"a subagent never qualifies"*. The operator ruled the opposite on
  2026-09-03, and **that ruling stands unchanged**: independence means the
  attester did not hold the AUTHOR'S CONTEXT, a subagent with a fresh context
  window QUALIFIES, and it needs no distinct session id, credential or device.

**LANDED is not SERVED. They AGREE here today — read 2026-09-23 — but that is a
read you re-take, not a fact this file can hold for you.**

*Landed.* qontinui-coord `origin/main` HAS caught up (verified 2026-09-23
against `origin/main` tip `037fc1a8f` — the ref that was READ, not the commit
that landed the arm): a transition to an ATTESTED target (`vetted` / `superseded` /
`obsolete`) takes an optional `independence` object —
`work_unit_registry::IndependenceDeclaration` (qontinui-coord
`crates/coord/src/work_unit_registry.rs`), the three required non-blank strings
`verified` / `against` / `context`, `deny_unknown_fields`, each bounded by
`work_unit_registry::INDEPENDENCE_FIELD_MAX` (a BYTE bound) — consumed by
`policies::lifecycle_autonomy::authorize_target_transition_graduated` and STORED
at `metadata.attestations`, with the transition FAILING if it cannot be stored.
Only that DECLARATION ARM landed: the plan's own status block still reads
*"Phases 2-4 are NOT delivered"*, so do not cite it as delivered.

*Served — and REACHABLE here.* **Whether the coord instance serving YOU exposes
that field is a fact you READ — and NOT the one your own tool list answers.**
Read 2026-09-23 over the loopback coord-mcp door (`coord-revive.sh tools`),
`coord_work_unit_transition` advertised `independence` alongside `slug`,
`to_status`, `from_status`, `reason` and `vet_evidence` — and a real transition
carrying a declaration was **accepted by the schema rather than refused by
name**, reaching the CAS guard (`from_status mismatch`).

⚠️ **That settles SERVED and nothing more — do not over-read it.** The CAS is
checked BEFORE the attestation authz (§5.4 Step B), so **no authorization
verdict was obtained**, and the declaration's well-formedness — evaluated inside
`authorize_target_transition`, which never ran — was never tested. What the
probe establishes is exactly one thing: the field was not refused by name, and
an unknown argument IS refused by name.

⚠️ **The read that said otherwise was the authoring session's OWN advertised
tool list rather than the door, and that is what put a "NOT served" verdict in
this file in the first place.** On that same day that list carried four
properties while the door carried six. WHICH of the two moved is not
established — a boot-time capture going stale and a coord-mcp build change
between the two reads produce the identical observation — and it does not change
the remedy: read the door. The mistake also manufactured its own corroboration:
the `self_attestation_forbidden` refusal recorded beside it was sent WITHOUT a
declaration, because the session's own tool had no field for one — a consequence
of the first reading, not a second signal. Coord finding
`b69e906d-2316-4ba2-9164-eaa08e647a42`, superseding `0ca3a132`.

So read the DOOR: `coord-revive.sh tools`, then look for `independence` in that
tool's `inputSchema`. If your own tool list is the stale one, send the
declaration with `coord-revive.sh call coord_work_unit_transition '<json>'`
rather than the tool your session advertises, and verify by read — a zero exit
is not evidence the write landed. The worked call, declaration included, is
§5.4 Step B.

Caveats, all live. A well-formed declaration is still refused
`attester_unresolved` when your token derives no SoD actor key — a declaration
waives the owner comparison, not the witness. It does NOT waive that, and §5.4's
credential remedy is what applies there. Conversely it DOES clear
`owner_unresolved`, deliberately. And where a refusal IS what you meet, it stays
waivable bookkeeping [policy: bookkeeping-writes-waivable-at-the-floor]: never
report the work as blocked because a status string could not be written.
Publishing the plan buys reviewability; it does not by itself supply an
attester. §5.4 covers what to write when the check actually refuses.

⚠️ **Do NOT re-allocate to get past `self_attestation_forbidden`.** A re-allocate no longer changes the verdict by itself (qontinui-coord#2561 — the refusal now says in its own words that the compare reads the device, not the agent id). A different hole — in GATE clearance, not this refusal: the `agent_non_author` ladder's caller-mintable session rung — was closed by qontinui-coord#4928 (plan `2026-09-26-gate-ladder-session-rung-is-caller-mintable-so-tier-5-proves-a-session-not-an-actor`): a differing session pair no longer admits, so minting one gets you nothing. A `vetted` stamp obtained by any route around the compare is indistinguishable
from a real review forever after. (The re-allocate prohibition is that refusal's alone;
`attester_unresolved` wants a caller coord admits as an SoD actor, which is
§5.4's remedy, not a route around anything.)

## Decision policy (binding)

When vetting surfaces a question, a fork in the road, or an unresolved trade-off, **answer it yourself** using these priorities, in order:

1. **Powerful features** — does this unlock capability the alternative cannot?
2. **Scalability** — does this hold up across many runners, many users, many specs, many tenants?
3. **Robustness** — fewer failure modes, clearer invariants, less silent drift?
4. **Clean code** — simpler model, fewer special cases, better separation of concerns?

**Explicitly NOT factors:**
- Programming effort, implementation time, lines of code, refactor cost
- Backward compatibility, migration burden, "would break existing callers"
- "More conservative" or "smaller blast radius" as a tiebreaker

If two options tie on the priorities above, prefer the one that **deletes more code** (delete over deprecate) and the one that **avoids new abstractions** when an existing one fits.

Do not escalate questions to the user. If the priority sets (engineering, plus the UX gates for user-facing surfaces) genuinely don't resolve a question, it is by definition not important enough for the operator to have an opinion on — pick the option you'd defend in review and justify it in the plan edit. If priority-unresolvable questions recur, note in the vet summary that the priority sets should be expanded. The only things worth surfacing to the operator are **operator-resource needs** (something only they can physically do) and a plan **too large even for coordinator-style orchestration** (per the implementation priorities).

When you resolve a question this way, write the decision into the plan with one sentence of rationale that names the priority that decided it (e.g. "**Resolved.** Use the registry-backed lookup — scales to N tenants without per-app caches.").

## Instructions

### 0. Publish activity to `coord.device_status`

Before reading the plan, UPSERT a status row so the operator dashboard
shows this session as vetting. This is the read-side of Phase 1.1 + 1.3
of plan `2026-05-21-coordination-improvements.md` — Phase 1.1 added the
`tenant_id` column on `coord.device_status`; Phase 1.3 wires the
dashboard's `MachineCard` to render it. This step fills the row.

The UPSERT is keyed on `(device_id, tenant_id)`, so there is one row per
machine and tenant (coord falls back to `device_id` alone only against a
database without that composite key). The
row's typed columns are `current_task`, `current_repo`, `current_branch`
and `free_text`; this skill never writes `free_text`, so it never needs
to clear it. Once coord keeps omitted fields (plan
`2026-11-27-coord-status-upsert-blanks-omitted-typed-columns` Phase 4),
a post is a per-field write, not an overwrite: a typed field it omits is
left as stored, and only an explicit JSON `null` clears it. Until then an
omitted field is cleared. So both posts below send the three they write,
as a value or as `null`, which is correct either way. Skip-and-warn if
`device_id` cannot be resolved — status publication is observability,
not gating.

**Resolution chain:**

1. **`device_id`.** Env `QONTINUI_MACHINE_ID` first. Else read
   `~/.qontinui/machine.json` and parse the `"device_id"` field; fall
   back to `"machine_id"` if present (legacy shape). If neither
   source supplies a UUID, emit a single-line warning and skip the
   UPSERT (proceed to Step 1).
2. **`current_repo`.** The MAIN repo's directory name —
   `basename "$(dirname "$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)")"`.
   NOT `basename` of `git rev-parse --show-toplevel`: from a linked git worktree
   that returns the WORKTREE's own directory name (`myrepo-wt-pr161-followup`,
   `myrepo-wt-lna`), so the dashboard tile groups this session
   under a repo that does not exist — and sessions run under
   `QONTINUI_AGENT_WORKTREE_MODE=1`, so that is the common path, not an edge case.
   `--git-common-dir` resolves to the main checkout's `.git` from a worktree and
   from the canonical checkout alike, and `--path-format=absolute` (git >= 2.31)
   keeps it from returning a relative `.git`. **If it prints nothing or `.`** —
   not a git tree — send `"current_repo": null` rather than what the expression
   then evaluates to (the parent directory's name, a wrong-but-plausible repo).
   Never omit the field: once coord keeps omitted fields, an omitted one keeps
   the PREVIOUS task's repo beside this one. (Inside a git submodule it yields
   `modules`; no submodules exist here.)
3. **`current_branch`.** `git symbolic-ref --short HEAD`. If it fails (a
   detached HEAD, or not a git tree), send `"current_branch": null`, for the
   same reason.
4. **`tenant_id`.** Env `QONTINUI_TENANT_ID` if set; otherwise omit
   the field (coord then uses the device's sole binding, else its legacy
   `coord.devices.tenant_id` pointer; a `tenant_id` the device is not
   bound to is refused 422 `tenant_not_bound`).
5. **Coord HTTP base.** Env `COORD_HTTP_URL` first, else
   `https://coord.qontinui.io`.

**`<plan-stem>`** is the plan filename without `.md` extension or
directory prefix (e.g. `2026-05-21-coordination-improvements`).

**Initial UPSERT** (fire before reading the plan):

```bash
curl -fsS -X POST "$COORD_HTTP_URL/coord/status" \
  -H "Content-Type: application/json" \
  -d "$(cat <<EOF
{
  "device_id": "<device_id>",
  "current_task": "vet-plan: <plan-stem>",
  "current_repo": "<repo basename>",
  "current_branch": "<branch name>",
  "tenant_id": "<QONTINUI_TENANT_ID, omit field entirely if unset>",
  "details": {}
}
EOF
)"
```

**Failure handling.** Any non-2xx response is logged as a single-line
warning (`⚠️ coord status publish failed: <status> <body>`) and the
skill continues. NEVER abort vetting on a status publication error.

**Clear on completion (Step 6).** After Step 5 stamps the plan as
VETTED, fire a clearing UPSERT with `current_task`, `current_repo` and
`current_branch` all `null` so the dashboard tile stops showing this vet
session as in-flight:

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
  "details": {}
}
EOF
)"
```

The three typed fields this skill writes go as `null`, not their
values: re-sending `current_repo` and `current_branch` would keep a
finished session's repo and branch on the row, where coord's
`repo_pull` timing reads `current_repo` as a session still active on
that repo. `tenant_id` goes
as the initial post sent it: without it coord resolves the tenant
itself, and on a device bound to more than one tenant that can be a
different row from the one this run wrote.

**The trade-off this clear makes.** It is unconditional, so if another
session of this tenant on this device posted after this run, the clear
nulls that session's later task too (on a database without the composite
key, any tenant's session on the device). Not clearing would instead
leave this run's finished task on the row for up to about an hour
(until coord keeps omitted fields, the next post to the row clears it
sooner). A coord-side conditional clear (null a column only while it
still holds this run's value) would remove the trade-off; until coord
offers one, this run clears.

If the skill aborts before Step 5 (e.g. the plan was already SHIPPED
and the user declined to overwrite), fire the clearing POST
best-effort. If that also fails, coord clears a typed column about an
hour after its last write.

### 0.2. Reserve the PLAN in coord (before the first edit)

**`/vet-plan` writes the plan file in place — Step 4's `Edit` calls are
mutations, and this command's own contract calls the plan "the deliverable."**
Until 2026-08-25 this command took **no** claim, reserve, or conflict check of
any kind: its only coord write was the Step 0 status UPSERT (observability,
explicitly non-gating) and the §5.4 work-unit upsert, which fires at the END,
after every edit has already landed on disk. Two sessions vetting the same plan,
or a vetter and an implementer on the same plan, shared **no key at all** and so
could never collide — the filesystem's last-writer-wins was the entire
mutual-exclusion mechanism. That is the hole this step closes.

This is the same reserve `/preflight` step 0 specifies
(`.claude/skills/preflight/SKILL.md` → "0. Reserve the plan (free today — do this
FIRST)"), on the same key, and `/implement-plan` Step 0.48 and `/vet-imp`
Step 1.1 issue the identical call. Wiring all three lifecycle commands to one
protocol makes **`/preflight` load-bearing for the entire plan lifecycle** — the
accepted trade: one implementation to keep correct beats four that drift.

**Granularity.** The reserve key is the **plan**, not a phase:
`plan:<plan-stem>` means *"this document is mine to move."* `/implement-plan`
Step 0.6's `plan:<plan-stem>:phase:<n>` claim is a strictly nested second
granularity meaning *"this phase's agent is mine to spawn."* A vetter and an
implementer share no phase number, so only the plan key can ever see them
collide.

#### Resolution

1. **`<plan-stem>`** — the plan filename without `.md` or directory prefix; the
   same stem Step 0 computed. This is the canonical cross-agent key that
   `coord.plans`, `coord.sessions.plan_slug`, `unit_ready` gates, the
   `Plan: <stem>` PR marker and `Depends-On:` all use.
2. **Machine UUID** — the UUID Step 0 resolved (`QONTINUI_MACHINE_ID`, else
   `~/.qontinui/machine.json` `"device_id"`, else the legacy `"machine_id"`).
   Reuse it; do not re-resolve. **The wire field does not follow the local key:**
   `/claims/*` takes `machine_id`, `POST /coord/status` takes `device_id`.
3. **`AGENT_SESSION_ID`** — resolve once and reuse for acquire and release:

   ```bash
   AGENT_SESSION_ID="${QONTINUI_AGENT_SESSION_ID:-${CLAUDE_CODE_SESSION_ID:-}}"
   ```

   `CLAUDE_CODE_SESSION_ID` is the harness session UUID — per-session-unique. If
   both are empty (older Claude Code), omit the field; never send an empty
   string.
4. **Coord HTTP base** — `COORD_HTTP_URL`, else `https://coord.qontinui.io`
   (Step 0's base).

#### The reserve call

Preferred — over MCP, which also scans sibling open PRs for the same slot:

```
coord_reserve_resource(kind="plan", name="<plan-stem>")
```

Fallback that survives a dead MCP transport — and this fallback is the *point*,
not a courtesy. `POST /claims/acquire` is **unauthenticated** (verified
422-on-empty-body 2026-08-21 and again 2026-08-25: *"missing field `kind`"*, not
a 401), while `coord_reserve_resource` has **no HTTP route at all**:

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
    "skill": "vet-plan"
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
measured **0.33 s**. If it ever again takes tens of seconds, the cost has
regressed: report the measured number, do not quietly raise the floor.

**Send the owner token.** `/preflight`'s written HTTP fallback omits both
`machine_id` and `agent_session_id`; this call must carry them. Without
`<machine_id>:<agent_session_id>` a second session **on this same box** silently
takes over the first's reservation — the identical bug that plan
`2026-06-03-coord-session-scoped-claim-owner-plan` (SHIPPED 2026-06-03; coord
PR #271 makes `acquire` SET/compare the owner token and the heartbeat/release Lua
match on it, and the client-side config change sends it) fixed for phase claims.

#### Branch on the result

- **`granted` / `claimed`** — a fresh reservation. **This run is the OWNER and
  therefore the releaser** (Step 5, after the VETTED stamp). Proceed to Step 0.9.
- **`renewed`**, or a **`held` whose `current_holder_session` equals your own
  `$AGENT_SESSION_ID`** — this session already holds the reserve. This is the
  normal outcome under `/vet-imp`, which reserved at its Step 1.1 and then
  invoked this skill inside the same harness session. **A re-reserve by the same
  owner token is a renewal, not a conflict** — proceed, and do **not** release at
  the end of this run; the acquirer releases.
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
- **`held` by a DIFFERENT owner — STOP.** Do not edit the plan and do not stamp
  it. Report the holder and surface to the operator via `AskUserQuestion`
  (header `Plan reserved`, options **Abort** / **Wait** — poll every 30 s, then
  re-acquire). When `holder` equals THIS machine and
  `current_holder_session` differs, say so explicitly rather than implying a
  different box:

  ```
  Another session on THIS machine (session <current_holder_session>) already
  holds plan:<plan-stem>.
  ```

  It is a STOP, not a warning. The reason the reserve sits ahead of every `Edit`
  is precisely that stopping here leaves no trail in the plan file.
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
  do and it names siblings, name them in the Step 6 report and read them before
  deciding the plan's claims are current. If an older coord build still answers
  `fork_risk` or a non-empty `forking_siblings`, read it as the advisory overlay
  it always was — name the siblings in the Step 6 report — never as a hard
  holder.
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
> not edit the plan. Report the transport failure verbatim, run `/coord-revive`,
> and re-issue over the door it reports LIVE. If no door is live, surface to the
> operator via `AskUserQuestion` (**Abort** / **Proceed uncoordinated**) —
> proceeding is a decision someone makes, never a default reached by falling
> through an undocumented branch.

**Skip-and-warn only when there is no machine UUID at all.** If neither
`QONTINUI_MACHINE_ID` nor `~/.qontinui/machine.json` supplies one, emit a
single-line warning (`⚠️ plan reserve skipped: no machine_id available —
vetting without reserve coordination`) and proceed. This is the *only* branch
that proceeds without a reserve, and the asymmetry is deliberate: a device with
no machine UUID **cannot participate in coordination at all** (permitting it is a
stated trade), whereas a registered device that merely cannot *reach* coord is a
full participant whose peers are invisible — the case where proceeding is most
dangerous. Same observable ("no reserve acquired"), **opposite** correct
response. Collapsing them is the `silent-empty-is-unknown` class (served policy
`verification-and-evidence`) applied to a mutex.

#### Is a plan reserve MANDATORY? Ask the grammar registry, not this file

`/implement-plan` Step 0.7.5 owns the rule: *a resource is mandatory-reserve iff
coord has a **registered `SemanticResource` grammar** for it AND it is NOT
land-time re-pointable*, with the grammar registry as the single source of truth
and an explicit prohibition on hand-maintained lists in the skills. A plan
document satisfies the second half — a plan is never land-time re-pointable.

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

### 0.21. `--phase N`: vet only that phase, on a phase-claimable plan

*(Plan `2026-09-06-multi-phase-plans-have-no-per-phase-lifecycle-in-vet-plan-preflight-and-coord`
Phase 1 — canonical spec; `/preflight` §0c defines the phase key and the
reserve mechanics this section reuses rather than re-deriving.)*

When invoked as `/vet-plan --phase N <plan path>` on a plan that is
**phase-claimable** (`How to take a phase` / `independently claimable` /
`Phase-Claimable: yes` — parsed, not inferred), this run's scope narrows in
three ways relative to a whole-plan vet:

1. **Reserve the phase key, not just the plan key.** After §0.2's whole-plan
   reserve (which still runs — this is a NESTED reserve, never a substitute),
   also reserve `plan:<plan-stem>:phase:<n>` per `/preflight` §0c: same
   `kind: "phase"` primitive `/implement-plan` Step 0.6 already uses, same
   owner token. **A foreign `held` on the plan key is advisory here** — name
   the holder and continue, since a peer vetting or implementing a different
   phase is expected concurrency, not a collision. **STOP only on a foreign
   `held` of the phase key itself** — someone else is already vetting or
   implementing this exact phase.
2. **Edit only that phase's section, plus ONE scoped two-line entry in the
   status block.** Do not touch other phases' sections, and do not run the
   single-stamp-invariant full-block replace §5 describes for a whole-plan
   vet. Instead, splice that scoped entry into the existing status
   blockquote and publish it with
   `bash <workspace-root>/qontinui-claude-config/scripts/plumbing-push.sh --root <plans checkout> --branch main --put plans/<stem>.md=<edited file> --based-on plans/<stem>.md=<blob> --message "<subject>"`,
   where `<blob>` is the `git rev-parse refs/remotes/origin/main:plans/<stem>.md`
   you read (right after a fetch; the full ref, which a local branch named
   `origin/main` cannot shadow) before splicing (its header carries the why: a
   private index, a base pinned once, no empty sha ever pushed, the blob you
   read compared with origin on every attempt, read-back), so a concurrent
   phase session's own scoped edit is never clobbered by a full-block rewrite.
   Exit 7 `CONFLICT` means origin no longer holds the blob you read — a peer
   edited the plan after your read: re-read it, re-splice, re-run with the new
   `--based-on`. Exit 5 `REFUSED` on `main` is a ruleset that requires a PR (push
   a new branch with `--create` and open a PR) or a ruleset probe GitHub did not
   answer — a rate limit or a transport failure (retry once the GitHub budget
   resets or the network answers, or publish this single plan file through
   `scripts/land-plan-stamp.sh`, which rides both). Exit 8 `SHAPE` means the
   file you staged is not an edit of the blob you read — a different first H1
   (another plan: re-stage at a unique `mktemp` path and re-read), an EOL-only
   rewrite, or a collapse; pass `--allow-retitle plans/<stem>.md` only when
   the vet deliberately retitles the plan. The
   scoped entry reads:
   ```
   Phase N: VETTED <date> (session <short-id>) — see § Phase N.
   Vetted-by: <as §5>. Independence: context — <as §5>.
   ```
   When Step 1.5 could not spawn, its first line reads `Phase N: VETTED (self)
   <date> …` and its second ends `Independence: NONE — vetted in the invoking
   session's context` — the qualification §5 requires of a whole-plan stamp,
   with `VETTED` still first. Either form is appended after the existing
   status paragraph, never replacing it and never producing a second
   top-level `> **Status:` blockquote.
3. **Skip the coord registry transition and BOTH §5.4 gates.** §5.4's
   `→ vetted` registry transition and its `unit_ready` / `time_elapsed` gate
   registrations are whole-plan primitives — they answer "is THE PLAN ready,
   dispatchable work", which a single phase's vet cannot answer on a
   multi-phase, partially-vetted document. Registering either against a
   phase-scoped vet would misrepresent five-sixths-DRAFT work as ready. Skip
   both, and **say which arm skipped them** — "phase-scoped vet: registry
   transition and both §5.4 gates skipped by design (Phase 1 of
   `2026-09-06-…`)" — in the report, so a reader sees a sanctioned skip rather
   than an omission.
4. **Record the scoped verdict on the work unit's `metadata.phase_vets`**, an
   object keyed by phase index:
   `metadata.phase_vets.<N> = {verdict, date, session, pr}`, written ONLY as
   `coord_work_unit_upsert`'s `metadata_patch: {"phase_vets": {"<N>": {…}}}`
   (coord has served `metadata_patch` since `f244a754e`). Send all four
   fields, with `pr: null` when there is no PR: the patch deletes a null key, so
   an earlier entry's `pr` is cleared and an absent `pr` means no PR. Never read the stored value and merge it yourself, and never send
   `phase_vets` as an array: a patch replaces an array whole, so it would
   erase the other phases' verdicts, while object keys merge, so concurrent
   phase sessions each land their own entry with no read. `phase_vets` is
   outside the runner plan adapter's `SCANNER_OWNED_KEYS`, so it survives the
   adapter's scans on runner builds containing qontinui-runner `f0cb511f1`; a build containing `3a8408558` but not `f0cb511f1` still erases it on a plan with detected phases, and an older one on every plan. A later `/implement-plan` shipped entry for the same phase replaces this one by design: one verdict per phase, the latest.

A whole-plan `/vet-plan` (no `--phase` flag) is unaffected by any of this —
every rule above applies only to the `--phase N` invocation on a
phase-claimable plan.

### 0.25. Capture the status block and read delivery — BEFORE any edit

Two facts this run depends on are destroyed by its own later steps, so capture
them **here**, while the plan on disk is still untouched and nothing has been
written.

**0. Read the plan from `origin`, and edit a scratch copy of THAT.** When the
plans directory is inside a git repo, fetch
(`git -C <plans-repo-root> fetch -q origin +refs/heads/main:refs/remotes/origin/main`,
exit status read unpiped — a failed fetch is a STOP), record
`BASED_ON=$(git -C <plans-repo-root> rev-parse -q --verify refs/remotes/origin/main:<repo-relative plan path>)`
(the full ref, which a local branch named `origin/main` cannot shadow; empty:
the plan is not on origin — publish it with `--based-on new` first, per
the precondition above), and write `git -C <plans-repo-root> cat-file -p "$BASED_ON"`
into a private scratch file (`mktemp -d`). **That scratch file is "the plan on
disk" for every later step of this run** — the capture below, Step 1's `Read`,
§4's `Edit`s and §5's stamp — and §5 publishes it with `--based-on "$BASED_ON"`.
A shared checkout's copy may be far behind origin (a guard judging it never
sees a peer's newer `IN PROGRESS`) and may hold a peer's uncommitted edit, so
it is neither read nor written [policy: `git-operations`
`shared-checkout-route-around`]. A plans directory that is a plain folder has
no origin: there the local file is the plan.

**1. The existing status block, verbatim** — its lifecycle token, its date, and
any session marker, plus whether its HEADLINE carries `IN PROGRESS` after a
non-terminal first token (guard rule 1 below — such a stamp is `IN PROGRESS`
for every rule in this section, whatever its first token says). §5's single-stamp invariant instructs you to DELETE every
status-adjacent blockquote before writing yours, so a rule that reads the marker
*after* that point cannot discriminate anything. Hold these values.

**2. Coord's derived delivery for this plan.** The stamp is an authoring-surface
artifact that lags by construction; coord derives `work_unit.status = shipped`
from merged PR citations and refuses a hand-written `shipped`
(`422 status_is_derived`), so delivery is the one signal that cannot lag.

```
coord_work_unit_list_citations(<plan-stem>) -> .delivery
```

HTTP twin: `GET $COORD_HTTP_URL/coord/agent-work-units/<plan-stem>/citations`,
which **refuses** on an unreadable citation surface. Do **not** substitute
`GET $COORD_HTTP_URL/coord/agent-work-units/<plan-stem>` — that superset route
deliberately answers `200` with `citations: []` plus a `citations_error` /
`delivery_error` key and no `delivery`, so reading its status line instead of
those keys turns a degraded read into a confident "no citations".

**Evaluate the arms in this order — 4, 3, 2, 1, 5, then 6. The order is
load-bearing** (several responses match more than one row, and 1/5 are the
conclusive ones). **Arm 6 is the DEFAULT**: anything not positively matched by
4, 3, 2, 1 or 5 is arm 6, so no response can fall off the end of the table:

| # | Response | Reading | Do |
|---|---|---|---|
| 4 | the error `no work-unit with that slug` (the MCP tool appends ` in your tenant`; the HTTP twin's 404 body deliberately does not, so it cannot leak whether the slug belongs to another tenant — match on the short form) — **and** `recon-tenant.sh` answered `MATCH`, or `MULTI` with every listed tenant folded `clear` (below the table) | The unit does not exist **in any tenant this device is bound to**. **The COMMONEST case** — a first-time vet of a `DRAFT` plan has no work unit, because §5.4 upserts it at the *end* of this run. | **Proceed to vet, and SAY the read was not-found.** An absent unit and an uncited-but-present unit are different facts; do not fold one into the other. |
| 3 | a top-level `merged_degraded_reason` is present | **UNKNOWN, whatever `delivery` says.** The field sits BESIDE `delivery` and is present even when the verdict could not be derived at all; while it is set, every citation's `merged: false` is UNKNOWN rather than an observation. | Treat as arm 2. |
| 2 | `evidence_complete: false` — **regardless of `shipped`** | **UNKNOWN — never "undelivered".** `evidence_gaps` names each gap. | Fall through to the stamp arms and **say the read was inconclusive**, per `verification-and-evidence` `unknown-must-not-render-as-a-default`. Two gaps name their own repair (plan `2026-09-20-coord-reads-a-clean-not-delivered-for-work-that-landed-without-a-plan-trailer`): `DELIVERY CANDIDATE UNCONFIRMED: <repo>#<n> (<source>)` → check that PR against `origin/main` of its repo with `/plan-steward` Step 1.7's land test, then `coord_work_unit_resolve_citation_candidate` — `confirmed` only when the land test passes and its diff implements this plan's work, `dismissed` only when its diff delivers something else or `/plan-steward` Step 1.7 A.2's closed-and-`NONE` arm holds, and otherwise left unresolved and reported UNKNOWN — never a `delivery_scope` the PR body does not declare; `BODY CLAIMS DELIVERY UNCITED` → take the PRs the plan's SHIPPED stamp names as leads, not proof, because the stamp is the claim under test and a `manual_backfill` citation counts as delivery. Cite one with `coord_work_unit_add_citation` (`commit_sha` + source `landed_commit` for a PR-less land) only after `/plan-steward` Step 1.7's land test puts its content on `origin/main` and its diff implements this plan. A lead that fails either test is not cited. For both gaps, the land test is never GitHub's `merged` flag alone. After any such write, re-read `coord_work_unit_list_citations(<plan-stem>).delivery` and apply this table again from the top: a repair that makes the unit arm 1 routes to arm 1, not to the stamp arms. |
| 1 | `shipped: true` ∧ `evidence_complete: true` ∧ the phase axis CORROBORATES it — a non-empty `phases_declared_indices`, and **either** `phases_complete_scope` the literal `true` **or** every declared phase covered by `phases_delivered` or a resolved `phases_attested` entry, with at least one declared index in `phases_delivered` (the three extra conjuncts below the table — do not apply this arm without them) | The plan is closed **in substance**. | **Do NOT vet** (see "Act here" below). Route to closeout. |
| 5 | `delivery` present ∧ no `merged_degraded_reason` ∧ `evidence_complete: true` ∧ `shipped: false` — **and** `recon-tenant.sh` answered `MATCH`, or `MULTI` with every listed tenant folded `clear` (below the table) | A clean, complete observation of *not delivered* **in every tenant this device is bound to** — including the zero-citation case. | Proceed to vet. |
| 6 | **DEFAULT — anything not positively matched above.** Any error other than arm 4's, any unparseable or non-2xx body, a `citations_error` / `delivery_error` key, an absent `delivery`, or the tool masked / absent / on a dead transport (`"Command failed with no output"`) | **UNKNOWN.** Includes coord's `citation surface unavailable for work-unit …` (whose own text says it is NOT "this unit has no citations") and its generic `citation list failed: …`. | Treat as arm 2. On a dead transport run **`/coord-revive`** and re-issue over the live door before concluding anything. |

**Arm 4's not-found is TENANT-RELATIVE, so run the tenant check before you
trust it.** The read is tenant-scoped: on a device bound to several tenants the
session's MCP credential resolves the DEFAULT binding, and `no work-unit with that
slug` is then a true answer about ONE tenant, while the unit may have been
written under any tenant this device is bound to (the writer's credential picks
it, not the repo's owner). From the same cwd whose `.mcp.json` serves this
session's coord tools:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/recon-tenant.sh <owner/repo>...   # every one of the plan's Repo(s)
```

`MATCH <tenant>` lets the table run on the one answer, as written. **Under
`MULTI read=<t> plan=<t> tenants=<…> set=<h>` the delivery read is re-issued in
EVERY listed tenant** — not only arm 4: a clean arm-5 "not delivered" from the
session's tenant says nothing about a `shipped` unit with its citations sitting
in another bound tenant. Re-issue it under each printed `bearer <tenant>=<path>`
over `POST https://coord.qontinui.io/mcp` (`-H "@<path>"`), classify each
tenant's answer **by its RESPONSE SHAPE alone**, and fold with
`bash <workspace-root>/qontinui-claude-config/scripts/recon-tenant.sh --union --tenants <…> --set <h>`
(`tenants=` and `set=` copied off the MULTI line):

| That tenant's answer (its SHAPE) | Fold it as |
|---|---|
| the error `no work-unit with that slug` (arm 4's body) | `clear` |
| `delivery` present ∧ no `merged_degraded_reason` ∧ `evidence_complete: true` ∧ `shipped: false` (arm 5's body) | `clear` |
| arm 1's body, all seven conjuncts — `shipped: true` ∧ `evidence_complete: true` ∧ no top-level `merged_degraded_reason` ∧ `phases_declared` not `null` ∧ `phases_remaining` the LITERAL `[]` ∧ that `[]` corroborated by the same response (a non-empty `phases_declared_indices`, and either `phases_complete_scope` the literal `true` or every declared index in `phases_delivered` or in a resolved `phases_attested` entry, with at least one declared index in `phases_delivered`) ∧ no `NO PHASE ATTRIBUTION` gap (the corroboration rule is arm 1's, below this table) | `found` |
| **any** body carrying a top-level `merged_degraded_reason`, whatever else it says (arm 3's rule, which shape-classification would otherwise bypass) | `unknown` |
| anything else, or no answer at all | `unknown` |

**The per-tenant classification is by shape, NOT by the arm table's rows.** Arms
4 and 5 carry a recon conjunct (MATCH, or MULTI folded `clear`), and applying it
to ONE tenant's answer would be circular: that tenant's not-found would fail it,
fold `unknown`, and `CLEAR` would be unreachable on any multi-bound device. So
the shape table above classifies each answer, and the recon conjunct is applied
ONCE, to the FOLDED result below.

- **`FOUND in=<t,...>`** — arm 1 applies (it wins over any UNKNOWN beside it):
  **do NOT vet; STOP and route to closeout**, naming the tenant that holds the
  delivered unit.
- **`CLEAR`** — this satisfies arms 4 and 5's recon conjunct: proceed, as arm
  5 if any tenant answered the arm-5 shape, else as arm 4.
- **`UNKNOWN`** — arm 6.

`recon-tenant.sh` exiting `2` (a usage error, e.g. a plan whose `Repo(s)` line
names bare repos instead of `owner/repo`) prints no verdict line at all. That is
a recon UNKNOWN, so it is arm 6 too, and the report says the recon call itself
was malformed. Fix the argument and re-run; never read the missing verdict as
`MATCH`.

Until every listed tenant has answered — and under a recon `UNKNOWN <why>` —
a not-found is **arm 6 (UNKNOWN), never "the unit does not exist"**, and a clean
arm 5 from one tenant is **arm 6 too, never "not delivered"**, because another
bound tenant may hold the `shipped` unit and its citations. That is the ordinary
arm 6, with its ordinary meaning: the delivery read gives NO permission to
proceed and is not evidence in either direction, the run falls through to the
stamp arms only, and the report says the delivery read was inconclusive across
tenants and names each tenant that could not be read (or that the tenant set
itself could not be established). A false STOP is the outcome these readers are
built to avoid, so a recon UNKNOWN never becomes one. Record every tenant
consulted beside the delivery verdict, then delete the bearers (`rm -rf` the
directory the printed bearer paths sit in — recon-tenant.sh's own per-run
directory, so this never touches anything else).

Arm 5 is stated as a **positive predicate on purpose.** It was written as
"anything else" and that was a fail-open default: every shape in arm 6 — coord
down, transport dead, degraded HTTP 200 — landed on *"a clean, complete
observation of not delivered → proceed"*, which is the exact inversion of the
clause this section cites, applied to the highest-base-rate failure in the
fleet. If a response does not positively satisfy arm 5, it is not arm 5.

Arm 2 drops any condition on `shipped` for the same reason. `shipped` and
`evidence_complete` are derived independently (`delivery_view::derive_delivery_from`:
`shipped` from the landed citations and the phase-coverage gate,
`evidence_complete = evidence_gaps.is_empty()` computed before any phase gap is
appended),
and the "merged predicate degraded" gap is **unit-independent** — it fires for
every unit during a pre-migration window. So `shipped: true ∧
evidence_complete: false` is reachable, and keying arm 2 on `shipped: false`
let it fall through to the permissive arm.

**Arm 1 carries a PHASE conjunct, because `evidence_complete: true` is not
enough on its own.** `shipped` has never meant *"all phases done"* — it is
*"≥1 cited PR landed ∧ none blocking"*, narrowed by coord's phase gate only when a
landed citation carries a phase attribution on a declaration of two or more
phases — so a genuine Phase-1 PR carrying no phase scope on a five-phase plan
derives it. And the gap that would disclose the difference cannot be read
off the flag: coord appends the phase gap to `evidence_gaps` **after**
`evidence_complete` is computed (`evidence_complete = evidence_gaps.is_empty()`,
and only then is the gap pushed), deliberately, so that it discloses without
dropping the flag. `evidence_complete: true` beside a NON-EMPTY `evidence_gaps`
is therefore reachable **by design**, and the identity restated in the paragraph
above — like the serving build's coord docstring, *"Empty iff `evidence_complete`"*
(a build carrying plan `2026-09-18-coord-fabricates-a-phase-declaration-and-silences-its-own-gap` says "NOT 'empty iff'") — describes
the pre-push moment, not the object in front of you. **Read the gap LIST itself
for the `NO PHASE ATTRIBUTION` entry; a `true` flag does not rule it out.** So
arm 1 additionally requires all three of:

- `phases_remaining == []` — the LITERAL empty list. `null` is UNKNOWN on the
  phase axis and is **not** empty; test `null` before you test emptiness, and
  never collapse the two when serialising the read (a `jq` `// []` default or a
  Python `or []` does exactly that);
- **that `[]` corroborated by the same response**: `phases_declared_indices` is
  non-empty, and **either** `phases_complete_scope` is the literal `true`
  **or** `phases_delivered` names at least one declared index and every declared index is
  **covered** — it appears in `phases_delivered`, **or** it appears in
  `phases_attested` **and** `phase_attestations` carries an entry with that
  `phase_index` whose `resolution` is `"resolved"`. When `phases_complete_scope`
  is not `true` and
  `phases_declared_indices` is non-empty and that union does not cover it, `[]`
  contradicts its own neighbours — coord is claiming nothing remains while
  neither a landed attribution nor a live attestation covers every declared
  phase — so read it as UNKNOWN and fall through. An
  EMPTY `phases_declared_indices` is not corroboration either, and neither is a
  `null` one — the spelling the nullable contract (plan
  `2026-09-18-coord-fabricates-a-phase-declaration-and-silences-its-own-gap`
  Phase 3) gives a declaration coord could not establish; and
- no `NO PHASE ATTRIBUTION` entry in `evidence_gaps`.

**A phase can be delivered by an ATTESTATION as well as a PR, and the
corroboration counts both.** A phase whose correct output is not a PR — an
evidence record, a measurement, a decision — is closed by
`coord_work_unit_attest_phase`, pointing at the durable artifact that carries
it. coord serves the result beside `phases_delivered`: `phases_attested` (the
phases with a live, re-resolved attestation, never `null`) and
`phase_attestations` (one row per attestation, `{phase_index, evidence_kind,
evidence_ref, version, resolution}`, where only `resolution: "resolved"` rows
reach `phases_attested`). coord unions that set into `phases_remaining` and
`shipped` itself, so `phases_remaining: []` beside a `phases_delivered` short
of the declaration, with the attested set covering the difference, is
consistent, not a contradiction — and served policy `finished-criteria`
`finished-is-per-element` says a phase is finished when its PRs merged *"or it
is attested"*. Before this rule counted attestations, such a plan could never
reach arm 1, `/verify-plan-status` §5 case 1 could never close it, and an
`IN PROGRESS` stamp from a gone owner stayed forever (coord finding
`426553fc`; read again 2026-10-31 with `coord_work_unit_list_citations` on unit
`b9074f69`: declared `[0,1]`, `phases_delivered:
[1]`, `phases_attested: [0]` with a resolved row, `phases_remaining: []`). What
still holds, and why:

- **Only a RESOLVED attestation covers.** An index in `phases_attested` with no
  `phase_attestations` row for it whose `resolution` is `"resolved"` is not
  counted. A `retracted`, `vanished` or `unreadable` row does not cover by
  itself (one `resolved` row for that index suffices: a phase may carry one
  attestation row per distinct `(evidence_kind, evidence_ref)`, so a retracted
  or vanished row can sit beside a resolved one), and neither does an absent or
  malformed `phase_attestations` or an attested index outside the declaration.
  Each of those leaves the phase uncovered, which is UNKNOWN — never
  permission.
- **A coord that serves no `phases_attested`** (one predating plan
  `2026-09-20-coord-delivery-has-no-verb-for-a-phase-that-ships-no-pr`
  Phase 3) contributes nothing, and the test falls back to the PR-only reading.
  That is the old, stricter answer, so an older build can only make arm 1
  harder to reach, never easier.
- **At least one DECLARED index must appear in `phases_delivered`** — at least
  one declared phase PR-attributed, so a stop never rests on attestations
  alone. "Non-empty" is not enough: coord does not clip `phases_delivered` to
  the declaration (`delivery_view.rs`, *"Not clipped to the declaration"*), so a
  landed PR scoped to an undeclared phase — an off-by-one between 0- and 1-based
  numbering — leaves it non-empty while every declared phase is covered only by
  attestation, and coord can then serve `shipped: true` with
  `phases_remaining: []` and no `NO PHASE ATTRIBUTION` gap. Requiring a declared
  index refuses that stop. A false negative here falls through to the stamp
  arms, which still guard, while a false STOP has no guard after it.
- **`phases_complete_scope: true` satisfies the coverage half by itself** (a
  non-empty `phases_declared_indices` is still required). coord (qontinui-coord#3873,
  landed in `fa8e64d8b`) serves it `true` only when a LANDED, non-document citation's `Plan:`
  marker declared `delivers: complete` — a landed PR attributed the whole plan,
  so the stop still rests on a PR, not on attestations. Its residue — an author
  over-declaring `complete` — is the same trust as a wrongly scoped `phases:`
  marker, and "Corroboration is a bound, not a proof" below covers it. Only the
  literal `true` counts: a coord that serves no `phases_complete_scope` (one
  predating that field) keeps the stricter reading above, so an ABSENT field is
  never read as `true`.
- **`PHASE ATTESTED WITHOUT A PR` is a disclosure, not a blocker.** coord
  appends it whenever an attested phase sits under `shipped: true`, after
  `evidence_complete` is computed. Arm 1 keys on the `NO PHASE ATTRIBUTION`
  entry alone, never on an empty gap list, so this gap does not stop it.

A response failing any of those **is not arm 1**: it falls to arm 6, the
DEFAULT, whose action is arm 2's — fall through to the stamp
arms and say the read was inconclusive on the phase axis. **One sub-case is not
inconclusive:** a NON-EMPTY `phases_remaining` beside `shipped: true` is a clean
reading of PARTIAL delivery — report it as *"partially delivered, phases <list>
remain — proceed"*; the action is the same. The PR-only half of the
corroboration test is deliberately **build-independent**:
`phases_declared_indices` and `phases_delivered` are served beside
`phases_remaining` by every coord build this test meets, so it needs no
deployment tell and returns the same verdict before and after the nullable
contract lands. The attested half is **additive**: only builds carrying plan
`2026-09-20-coord-delivery-has-no-verb-for-a-phase-that-ships-no-pr` Phase 3
serve `phases_attested`, and on a build that serves none the union is just
`phases_delivered` — the old, stricter answer — so the test still needs no
deployment tell. The complete-scope branch is additive the same way: on a coord
serving no `phases_complete_scope` it never fires, and the test reduces to its
prior reading. Note the field names are close
enough to mislead — `phases_declared` is a **count** (`Option<usize>`, `null`
when coord never knew the plan's phase shape); the declared INDICES are the
separate field used above.

**Three conjuncts here against `/vet-imp` Step 3's seven, and every difference
is deliberate — do not "reconcile" it by deleting one.** Two of `/vet-imp`'s
seven are carried here by something other than a conjunct:

- `phases_declared` is not `null` — **corroboration subsumes it**, because
  `phases_declared_indices` and `phases_declared` are projections of the same
  declaration value (`Option<DeclaredPhases>` before that plan's Phase 5,
  `PhaseDeclaration` after it), so a non-empty indices list cannot sit beside a
  null count.
- no top-level `merged_degraded_reason` — **arm ORDER subsumes it**, because
  arm 3 is evaluated before arm 1 and answers UNKNOWN whatever `delivery` says.
  `/vet-imp` Step 3 reads through this same arm order and ALSO names the term,
  so its seven conjuncts read correctly on their own; this arm must not delete
  arm 3 and rely on a conjunct instead.

The remaining two of `/vet-imp`'s seven are `shipped` and `evidence_complete`,
which this arm's own row already carries. The two arms therefore accept exactly
the same responses; if you ever change one, change the other, because they are
one contract read three times — the third reading is `/implement-plan`'s
`IN PROGRESS` rule (Step 0.5), which defers to this arm's conjuncts.

The cost is a **false negative**: a genuinely complete unit whose completeness
was asserted some OTHER way falls through to the stamp arms. (A phase closed by
a resolved attestation is no longer one of those ways — the corroboration above
counts it — and nor is a landed citation declaring `complete`, which
`phases_complete_scope` now carries.) One spelling remains: landed citations carrying **no
phase scope at all**, which leaves `phases_delivered` empty — for
a declaration of two or more phases that costs nothing new, because the
`NO PHASE ATTRIBUTION` gap fires there and the third conjunct already blocked
the arm; it bites on a **single-phase declaration**, where coord withholds that
gap on the build serving today (its Gap-5 arm requires `d.len() > 1` until that
plan's Phase 2) and arm 1 therefore used to fire. That is likely a large share of
genuinely-complete one-phase plans on today's fleet (unmeasured — phase
attribution is rare), not an edge case.

**That false negative is not free — say what actually catches it.** The stamp
arms read the status block captured from disk at item 1, a stamp that lags by
construction (see above). A `SHIPPED`, `SUPERSEDED` or `OBSOLETE` stamp, or a
foreign `IN PROGRESS` whose session left PRs (unless it is case 2b's
gate-delegated stamp and this run is that hold gate's continuation, or case 2c
adopts a verified-dead owner's pushed work by route-around), still
stops there; a complete plan
still stamped `VETTED` or `DRAFT` (including the `— partial` / `— not started` forms, or a legacy `PARTIAL` / `NOT STARTED`) is re-vetted, and under `/vet-imp` the only
remaining MECHANICAL guard is `/implement-plan` Step 0.45 check 2 — a `git log
origin/main -20` grep that misses anything older — though §2's claim
verification may also notice the plan's premises are already met. It is accepted because a false *"do NOT
vet"* is worse and has no guard after it at all: it abandons live work on a read
where every field looked healthy. That is not hypothetical — on unit `cf9ae0b2`
a single-entry `[{"index":0}]` declaration was parsed as a phantom `{1}`, the
length-1 exemption silenced the `NO PHASE ATTRIBUTION` gap, and
`phases_remaining: []` rendered *"nothing remains"* on a plan with four phases
outstanding. A defence keyed on a gap that the defect itself suppresses is not a
defence, which is why this arm turns on corroboration rather than on the gap
alone.

**Corroboration is a bound, not a proof — do not overstate it.** It catches that
defect only *from silence*: it tests coord's own numbers against each other, not
the declaration against the plan, so a declaration that is wrong *and* covered
still corroborates. The same phantom `{1}` beside one landed citation whose
marker carries `phases: 1` gives `phases_declared_indices: [1]` ⊆
`phases_delivered: [1]`, `phases_remaining: []` and no gap — **corroborated, so
arm 1 fires**, on a plan with phases outstanding. An attestation widens the same
residue: the attest door requires `phase_index` to be one of
`phases_declared_indices`, so an attestation on a wrong-but-declared index
corroborates exactly as a wrongly scoped citation does. That residue is closed by no
single phase and not by this arm: plan
`2026-09-18-coord-fabricates-a-phase-declaration-and-silences-its-own-gap`'s
Phase 1 closes only the present-but-rejected-index arm of the positional
fallback, and a thin but correctly numbered parse (the runner-side under-read,
plan `2026-09-19-runner-detect-phases-misses-plans-that-list-phases-in-a-table-or-prose`)
corroborates the same way and is invisible to coord; it is rare today only because phase attribution is rare, and
the direction of travel is to make attribution common.

*(Plan `2026-09-18-coord-fabricates-a-phase-declaration-and-silences-its-own-gap`.
Its §3 deliberately excluded `/vet-plan` on the grounds that this skill "does not
read the field at all" — true, and precisely **why** the hazard lives here rather
than a reason it is safe. `/vet-imp` Step 2 runs this skill to completion, so an
unhardened arm 1 STOPs the chain before `/vet-imp` Step 3 ever reads
`phases_remaining` and its own hardened arm is unreachable. This conjunct is a
deliberate addition beyond that plan's stated scope.)*

**Do NOT invent a "no citations ⇒ UNKNOWN" arm.** Coord already treats an empty
`citations` array as a complete observation
(`{shipped: false, evidence_complete: true, evidence_gaps: []}`), and
second-guessing it would send every unvetted plan down the UNKNOWN path. Where a
*missing citation marker* is the real cause, the remedy is the backfill door
(`coord_work_unit_add_citation`), not a further verdict.

#### Act on the STOP cases HERE, not at §5

**"Do NOT vet" is unreachable from §5** — §4 *Edit the plan in place* has already
rewritten the plan on disk by then, so a refusal written there refuses nothing.
If, on the values captured above:

- delivery resolves to **arm 1** (the work has landed), or
- the status block reads `IN PROGRESS` and its session marker is **not
  positively identifiable as your own current session id** — absent, foreign, or
  unattributable — and it resolves to **case 3 or the unidentified default** of
  §5's disposition table (a live peer, an unmarked stamp, or one you cannot
  positively attribute). **Run case 2's probes HERE to decide that** — they are
  the only thing separating "adopt" from "a peer is mid-flight", and every one of
  them is read-only: does the stamping session's transcript tail show it died;
  for a death read on this device, does no live successor carry its id (§5's
  void rule: `claude-successor.sh <sid>` must answer 1, and a 0 or 2 is a
  STOP); are its worktrees clean and 0 ahead of `origin/main` (one that is not
  is a STOP naming it and `/adopt-wip`); do any PRs or pushed branches
  exist for the plan. If all of them hold this is case 2 (**adopt**) and you
  proceed — do not STOP. **Evaluate case 2b HERE too, before taking any STOP**:
  when `printenv QONTINUI_GATE_ID` names the gate in the captured block's last
  `Held behind gate` line, run case 2b's fresh `coord_gate_inspect` read (also read-only); if every
  2b conjunct holds you **adopt** and proceed. **And evaluate case 2c HERE**:
  when the death test holds but PRs or pushed branches exist, run §5's case 2c
  conjuncts 2-5 (each open PR's and bare pushed branch's owner dead, no delegated successor pending,
  no on-disk-only work, no successor owned by a LIVE or UNKNOWN session (a dead owner's successor becomes the product; your own is your own work) — all read-only except
  conjunct 2's `resource:` probe message, which is a measurement and allowed
  before any edit); if
  every one holds you **adopt** and proceed, recording the `work products:`
  History line §5's case 2c row names. If none of case 2, case 2b or case 2c
  holds, STOP — and when a failing conjunct is on-disk work (case 2's unclean
  worktree or case 2c's conjunct 4), name the item and `/adopt-wip` in the STOP.

  **An ABSENT marker cannot reach case 2 at all**, because case 2's probes are
  keyed on "the marker is a session id ≠ yours" and there is no session to probe.
  So an unmarked `IN PROGRESS` stamp is an unconditional STOP here, exactly as
  §5's default row says — and it must be caught HERE, since §5's refusal runs
  after §4 has already rewritten the plan.

- the captured status block reads `SHIPPED`, `SUPERSEDED` or `OBSOLETE`. The
  do-not-overwrite paragraph in §5 states this rule, but by its own argument a
  refusal written there refuses nothing — §4 has already rewritten the plan, so
  §5 would be asking the operator to confirm a rewrite that is on disk. Catch it
  here instead. Note delivery arm 1 does NOT cover this case: a plan whose file
  says `SHIPPED` while its work unit carries no citations (PRs landed without the
  `Plan:` marker — the same failure `coord_work_unit_add_citation` exists to
  repair) reads **arm 5** and would otherwise proceed to vet,

then **STOP NOW**: report it with the evidence and make **no edit**. Release the
plan reserve only if THIS run acquired it — skip the release when the reserve
came back `renewed` (under `/vet-imp` the orchestrator holds it), and skip it
entirely in a copy of this command that has no reserve step of its own. Nothing has been written yet, which is the whole reason this
step sits ahead of §4 rather than inside §5.

Carry both captured results forward. §5's "`IN PROGRESS` is CONDITIONALLY
overwritable" **consumes** them — it never re-reads a stamp it is about to
delete, and never re-issues the delivery read.

### 0.9. Name this session + terminal after the plan

Derive a human name from the plan filename and use it to title the session
and the terminal window. The rule: take the plan **stem** (filename without
`.md` or directory), strip a leading `YYYY-MM-DD-` date prefix, and strip a
trailing ` plan` / `-plan` / `_plan` word if present.
(e.g. `2026-05-21-coordination-improvements` → `coordination-improvements`;
`2026-06-02-fleet-auth-plan` → `fleet-auth`.)

> ⚠️ **FIRST: are you a SUBAGENT? If so, write NO title-hint file — report a
> `/rename` line instead.**
>
> A Claude Code subagent inherits its parent's `$CLAUDE_CODE_SESSION_ID` — it is
> a context inside one harness session, not a session of its own — so the
> hint file the snippet below writes, `~/.qontinui/session-titles/<id>`, is the
> **parent's**. A `/vet-plan` run inside a batch subagent (`/vet-imp` calls it in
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

Run this once, substituting `<plan-stem>` (the same stem Step 0 computed):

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
continue — naming never blocks vetting.

### 1. Read the plan in full

Use `Read` on the path — Step 0.25 item 0's scratch copy of the `origin` blob when the plans directory is a git repo. Don't skim — note every concrete claim:
- File paths, function names, line numbers
- "There is no X" / "we'll need to add Y" assertions
- Architectural decisions presented as locked
- Estimates and phase breakdowns

A plan written by someone else (or by past-you) usually has 2–4 things that look right but aren't. Your job is to find them.

### 1.5. Hand the JUDGEMENT to a fresh-context subagent — always

**The vet is performed by a subagent that received the artifact and not the
reasoning.** Spawn exactly one `general-purpose` subagent (the `Agent` tool)
and give it the work of Steps 2 and 3 — verify every claim, record each as a
§2a manifest entry, classify the defects, resolve the open questions under the
Decision policy. It is the authority for that judgement; this session is not.
The property is served policy `verification-and-evidence`
`independence-is-context-not-credential` — read the clause live, do not restate
it here [policy: never-pin-a-mutable-policy-value].

**Effort and ultracode for this Agent call:** read
`agent_playbook/spawn-effort-profiles` (`/policy get agent_playbook
spawn-effort-profiles`, in the tenant that owns the repo) and apply it. This
file sets no level.

**Spawn unconditionally — including when this session did not author the
plan.** A session cannot reliably tell whether its context carries authoring
reasoning: it may be `/pvi`, a resumed run, or a compacted one whose summary
still holds the author's rationale. A uniform rule has no such failure mode
(robustness). A re-vet of an already-VETTED plan gets a FRESH subagent too: the
artifact changed, so a prior verdict names a different `against`.

**The prompt carries these things, and nothing else:**

1. the resolved plan path;
2. the plan body **as read from `origin/main`** of the repo holding it (`git -C
   <plans repo> fetch` then `git show origin/main:<path>`) — not its git
   history, not earlier drafts — and, beside it, the sha it was read at
   (`git -C <plans repo> rev-parse --short origin/main`). Keep that sha: it is
   the "plan at `origin/main <sha>`" in §5.4 Step B's `against`. If the plan
   is not on `origin/main` yet, pass the body Step 1 read and say so — the
   stamp's `Vetted-by:` then reads "working-tree body (not on origin/main)" in
   place of "`origin/main` body", and its `Plan:` field says the same in place
   of a sha;
3. the repos it touches;
4. the vetting rubric, **PASTED into the prompt** — exactly these spans and no
   more:
   - Step 2 from "For each claim in the plan" through the end of §2a (the
     line before "### 3. Identify defects");
   - Step 3 from its "**Wrong**" bullet through "Don't flag style
     preferences…";
   - the **Decision priorities** section whole, from "When the plan's choices
     need to be evaluated" through "…that is itself a defect worth flagging."
     — the engineering order, the UX gates, and the implementation priorities
     with the three places they bind a vet;
   - the **Decision policy** section whole, from "When vetting surfaces a
     question" through its last paragraph — the priorities, the not-factors,
     the tie-break, the do-not-escalate rule with its two surfacing
     exceptions, and the write-the-decision sentence, which the
     return-in-verdict rule below converts.

   Each step's own lead-in sentence addressed to this session ("The Step 1.5
   subagent does this step…") sits outside those spans and is never pasted.
   Never point at this file's path: it also carries Steps 4, 5 and §5.4,
   which WRITE, and a subagent told to follow `/vet-plan` will follow them;
5. **`--phase N` only:** the phase number. It is scope, not reasoning — the
   subagent vets that phase's own section, plus the claims elsewhere in the
   plan that the phase relies on.

The prompt also says, in terms: **return the verdict only — no `Edit` or
`Write`, no commit or push, no coord write of any kind.** And: **inside the
pasted rubric, every instruction to write — into the plan, as a plan edit, or
as a §5.4 submission — means RETURN IT IN THE VERDICT.** A resolved question
goes in "resolved open questions", an item for the operator in "surfaced for
user", a manifest entry the rubric says "you
submit … in §5.4" goes in "manifest", and a fix goes in its defect's
"proposed fix". The subagent reads; this session writes.

⚠️ **Do NOT put the authoring conversation, a defect list, or "what the author
meant" into that prompt** — no "here is why I chose this design", no "I already
noticed X", no prior turn, no summary of this session. That omission IS the
control, and it is the one thing an implementer would "helpfully" add. A
subagent briefed on the author's intent is the reviewer who cannot catch what
the author assumed. The subagent may still run `git log` or read anything
itself: that is verification, not inherited context.

**It returns a structured verdict**, and you ask for exactly this shape:

- **defects** — each `{category, section, evidence file:line, proposed fix}`,
  with `category` one of Step 3's five;
- **resolved open questions** — each with the deciding priority named;
- **surfaced for user** — the ONE set of items left for the operator, each
  with why: the Decision policy's two surfacing exceptions (an
  operator-resource need, a plan too large for coordinator orchestration),
  plus a genuine product/scope call that changes user-facing semantics, which
  served `escalation-bar` `escalation-closed-list` keeps with the operator
  whatever the priority sets say. An engineering trade-off is never in it. It
  is the stamp's "Surfaced for user: <count>" and the §6 report's
  flagged-for-user line, and both read this field rather than re-deriving it;
- **report notes** — work the plan missed (never added as a phase; see Rules),
  and any note that the priority sets should be expanded;
- **manifest** — the §2a entries it computed, as the JSON array §5.4 submits;
- **read list** — every `repo@sha` it read (`git rev-parse --short
  origin/main` after its own fetch), which is what the stamp's `against` and
  §5.4's `independence.against` are built from;
- **policies** — every served policy document it read to decide (`/policy`,
  `name@version`), which is the stamp's `served policy` list;
- **checks** — one line naming what it verified (premises re-derived, counts
  recounted, prior art searched), which becomes `independence.verified`.

**This session stays the single writer.** Independence is a property of the
judgement, not of the file write, and one writer avoids the concurrent-edit
class entirely. From Step 4 onward you apply the verdict. You may re-check a
defect only where you are about to edit on it — to place the edit, not to
re-litigate it. Where your re-check contradicts the verdict, the contradiction
goes in the §6 report; do not silently overrule it. Keep the verdict: Step 5's
stamp and §5.4 Step B's declaration are both built from it.

**When no spawn is possible** — no `Agent` tool in this harness, or the spawn
failed and a retry failed — do Steps 2 and 3 inline yourself and take the
**self path** everywhere downstream: Step 5 writes `VETTED (self)` with
`Independence: NONE`, and §5.4 Step B sends no declaration. Never write the
unqualified stamp on a vet this session performed in its own context. An
independence you could not obtain is UNKNOWN and renders as NONE, never as
silence [policy: unknown-must-not-render-as-a-default].

Wait for the verdict on a bounded timer, per the **Parallelize research** rule
under Rules; never end a turn purely awaiting it.

### 1.6. For a plan that designs a surface: a second independent pass, the user advocate

When the plan is in the scope of §3's audience audit, spawn the `user-advocate`
agent beside the Step 1.5 subagent. It speaks for the people who will use the
surface, and it derives what they come for BEFORE it opens the design.

- **The prompt carries these things, and nothing else:** the plan's path; the
  name of the surface; the `audience_profile` documents the surface's audience
  needs, saved as files and read under the tenant that owns the plan's
  repository; the smallest and largest width the product supports. No defect
  list, no author's reasoning, no summary of this session. Add one sentence:
  where the plan has no `## Audience and questions` section, write the
  derivation first, then read the whole plan.
- **Where the harness lists no `user-advocate` agent type**, spawn a
  `general-purpose` subagent and give it that agent definition's body (the
  session's `.claude/agents/user-advocate.md`) as its brief, adding that it may
  use only Read, Grep and Glob: the body's sentence about its tools is then
  untrue. Say which you did. Where no copy of the definition is present either,
  make no advocate pass and write `Advocate: none (agent not installed)` on the
  stamp's `Advocate:` line (§5).
- **Where the spawn is refused because the user deselected the agent, or no
  spawn is possible at all** (Step 1.5's no-spawn case), do not spawn. Do its
  pass inline and write `Advocate: inline (deselected)` or `Advocate: inline
  (no spawn)` on the stamp's `Advocate:` line (§5). Never report that pass as
  independent.
- **It returns** its own per-role question list, a per-role reading of the
  first screen, and numbered objections marked `answers-nobody`,
  `not-on-first-screen` or `other`.
- **You file** each `answers-nobody` objection as a §3 Misaligned defect and
  each `not-on-first-screen` objection as a §3 Missing defect **only when the
  Step 1.5 subagent confirms it against the profile**: an element it can tie
  to no profile question, or an every-visit question the profile states that
  the first screen does not answer per unit of work. Once both have returned,
  send it the objections (continue it where the harness can; otherwise a
  fresh subagent given the plan's path, the profile files and the objections;
  on the self path you confirm them). An unconfirmed objection is counted on
  the stamp's `Advocate:` line (§5) as `advisory` and changes nothing: the
  reviewer raised both kinds on a question-shaped design in 3 of 3 canary
  runs (plan
  `2026-11-23-agents-design-a-page-from-what-each-audience-comes-to-it-to-do`
  Phase 3). An `other` objection goes to the report notes. Where the Step 1.5
  verdict and the advocate disagree, both go in the §6 report.

### 2. Verify every concrete claim

**The Step 1.5 subagent does this step, not you.** What follows is its rubric:
hand it over verbatim. You apply the verdict it returns.

For each claim in the plan, validate against the current codebase. Run these in parallel where possible:
- **File / module exists** → `Glob` or `Read`
- **Function or symbol exists** → `Grep` for the exact name
- **"No prior art for this" assertions** → `Grep` aggressively for related patterns; the prior art is usually one rename away (e.g. plan says "wrappers need a proxy" — search for `*proxy*.rs` across the repo)
- **Architectural assumptions** → spot-check 1–2 representative files
- **Memory references** → cross-check against `MEMORY.md` entries (memories can be stale; verify before quoting)

**As you verify each of those, write it down as a manifest entry** — §2a below
gives the one-to-one mapping from the bullet you just used to the entry it emits.
It is transcription of a result you already have, not a second pass.

When the plan proposes a NEW abstraction, always check whether an existing one already covers it. The single most common defect in plans is "let's add helper X" when helper X already exists under a different name.

If the plan touches any of the SDK files below, also verify the runner-side parallel implementations exist — a plan that only edits the SDK side without naming the runner-side wireups is incomplete and should be flagged as a defect.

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
> If the plan ALSO touches response shape, query-param parsing, or status-code mapping (not just route registration), flag the absence of a `qontinui-runner/scripts/contract-smoke.ps1` run as a vet defect — the manifest diff catches missing routes but not field-stripping, query drops, or status-code drift.

#### 2a. Record each verified claim as a manifest entry, AS you verify it

**This is transcription, not a second pass.** Every entry below is written from
what your `Grep` / `Read` / `Glob` *already returned* — the file, the line span,
the match count — plus one `sha256`. Nothing here asks you to look at anything
you were not already looking at, and nothing here asks you to form a new opinion.
That is deliberate, and it is the whole design constraint: **a control that costs
the vetter more will be routed around**, so this one is mechanical from work
already done.

The manifest is an array of **anchors** in coord's existing anchor vocabulary —
`blob` / `pr` / `migration` / `schema` / `flag`, each discriminated by a `"type"`
key (`crates/coord/src/anchor_observer.rs`, `parse_anchor`) — plus two types this
skill emits: **`region`** (a line span carrying a content digest) and **`probe`**
(a claim that is not a single file location). You submit it as `vet_evidence`
alongside the `→ vetted` transition in §5.4. coord stores one row per anchor and
re-resolves them on a timer, so a vet that **decays** becomes observable instead
of staying green forever.

Map each claim class from the bullets above onto an entry:

| Claim class (verbatim, from the list above) | Entry emitted | Mechanical? |
|---|---|---|
| **File / module exists** → `Glob` or `Read` | `blob{repo,path,sha}` — the sha you already have from `git hash-object` | **Yes** |
| **Function or symbol exists** → `Grep` for the exact name | `region{repo,path,start_line,end_line,digest,on_ref}` over the matched hunk — the grep already returned the file and the line | **Yes** |
| Line-span / struct-field claims (*"`UsageSample` (`config.rs:42-47`) carries … and NOT `expected`"*) | `region` over that span | **Yes** |
| Exact-count claims (*"exactly 5 `compareByUsageHeadroom` call sites, at …"*) | `probe{kind:"count", command, expect_n, sites}` **plus** one `region` per site | **Yes** — the count is the grep's own output |
| Negative claims (*"`usage_rank` has NO consumer outside `config.rs` and `account_usage.rs`"*) | `probe{kind:"absent_outside", pattern, allow_paths}` | **Yes** |
| Test-location claims (*"the ranking tests are at `account_usage.rs:509`, `:530`"*) | one `region` per test fn | **Yes** |
| A phase's **`Arming:` line** naming a test or symbol (*a `gate` arming that enters via `handle_request`, proved by `tests/http.rs::stamps_through_gate`*) | one `region` over the named test fn / entry-point symbol; a `count` / `absent_outside` `probe` when it names a probe class (`sweep_narrowing` / `convention`); `Arming: none — <reason>` emits nothing | **Yes** — the same grep as any symbol claim |
| **Memory references** → cross-check against `MEMORY.md` | none — a `judgement` note only | **No** |
| **Architectural assumptions** → spot-check 1–2 representative files | none — a `judgement` note only | **No** |
| **"No prior art for this" assertions** → `Grep` aggressively | `probe{kind:"absent_outside"}` **only when** your search was a concrete pattern over a concrete path set; otherwise a `judgement` note | **Partially** |

**The `Arming:` row is an ordinary claim, and that is the point.** *(Plan
`2026-09-20-a-landed-change-is-never-observed-to-run-on-the-population-it-was-written-for`
Phase 4.)* `/create-plan` §5 gives every phase an `Arming:` line naming what is
observed to change and where the population enters. The test or entry point it
names is a claim about the tree like any other, so it gets the same anchor —
and when that test is renamed or the entry point moves, the vet DECAYS
observably instead of the plan quietly arming nothing. A named test or symbol
that does not exist at the vetted ref is a vet defect (fix the line), never a
manifest entry pinned to nothing. A phase with NO `Arming:` line is §3's
**Missing** defect, fixed in §4 by writing one.

**The two classes that are NOT mechanical, and why.** *Architectural-assumption
spot-checks* produce a judgement — "this is consistent with how the codebase
solves this elsewhere" — not a proposition with a truth value; there is nothing
to digest. *Memory cross-checks* resolve against `coord.memory_records`, whose
freshness is already governed by coord's anchor watcher; anchoring a vet to a
memory record would make a work unit's `vet_state` a function of another
subsystem's `anchor_state` — a coupling with no owner.

Record both as `probe{kind:"judgement", note}` entries, which are **explicitly
non-resolvable**: they resolve `Unresolved` by construction, are **excluded from
the roll-up**, and are carried for the audit trail only. Emit them anyway — the
vet did that work and the record should say so. But do not dress them up as
checks: **an entry that pretends to be checkable and is not is worse than one
that says it is a judgement**, because the first one silently inflates a manifest
a later reader will trust, and it will resolve `Unchanged` forever while
asserting nothing.

**What a `region` does and does not assert.** It pins *bytes*, not a claim. The
plan body states the claim; the anchor proves the ground under it did not move.
So do not read a manifest of unchanged regions as "the plan is still correct" —
read it as "the ground the vet stood on has not shifted". The entry carries no
field for the claim text, so quote the claim beside its anchor in your §6 report.

##### The digest rule — stated here so you and coord compute the same number

`digest` is `sha256` over the anchored region with:

1. **line endings normalized to `\n`** — so a CRLF checkout does not read as decay;
2. **trailing whitespace stripped per line** — so a whitespace-only lint pass does not either;
3. **the line numbers themselves excluded** — you digest the content, never a `42:` prefix.

The recipe that computes it, which is also what coord re-runs against its
mirror. **The read is PINNED, and the pin is the load-bearing half** — a path
that is absent from the ref must never reach `sha256sum`, because an absent path
hashes to the well-formed `e3b0c442…` digest of nothing and **two different
absent paths then verify as identical**. `git show <ref>:<path>` cannot say
which state it is in once it is piped: its only signal for *absent from the ref*
is exit 128, and a pipe spends the exit code (`set -o pipefail` does not rescue
it — `sha256sum` succeeds on empty input). So the read goes through the fleet's
pinned reader, and its status is observed via a **redirect**, which preserves
`$?` where a pipe would not:

```bash
start=<N>; end=<M>            # the anchored region, 1-based and inclusive

# `mktemp` is CHECKED. An unwritable or full TMPDIR leaves $region empty, the
# redirect below then fails with status 1, and 1 is MISSING_AT_REF — so an
# environment fault would be recorded as a decay verdict. 2 (UNKNOWN) is the
# honest code for "I could not tell".
region="$(mktemp)" || exit 2
trap 'rm -f "$region"' EXIT     # if your script already traps EXIT, CHAIN it

bash <workspace-root>/qontinui-claude-config/scripts/lib/pinned-read.sh \
  --root <the repo checkout being anchored> cat <ref> <path> > "$region"
rc=$?
if [ "$rc" -ne 0 ]; then
  # 1 = MISSING_AT_REF — the path is not in that ref. Do NOT anchor this claim.
  # 2 = UNKNOWN        — the ref did not resolve. Say UNKNOWN, never `Unchanged`.
  # PROPAGATE rc; do not flatten both to 1. "The path is gone from this ref" is
  # a decay verdict a caller must record; "I could not tell" is not a verdict at
  # all and must never be stored as one.
  echo "pinned-read rc=$rc: no digest for <path> at <ref>" >&2
  exit "$rc"
fi

# GUARD TWO — the REGION. The read above guards the FILE; the identical
# collision lives one level down and this is the arm that closes it.
# `sed -n '900,950p'` over a file truncated to 100 lines prints nothing and
# **exits 0**, so the digest would be sha256("") — byte-for-byte the same
# `e3b0c442…` (`PIN_EMPTY_SHA256` in pinned-read.sh), the same stable false
# `Unchanged`, for every vanished region in every file. A region straddling the
# new EOF is worse in a different way: it digests the surviving prefix silently
# and comes out *changed*, i.e. right by accident. And this is the COMMON case —
# a MISSING_AT_REF is a rename nine times in ten, so the file usually still
# exists and it is the content that moved.
# `awk END{NR}` rather than `wc -l`, so a final line with no trailing newline
# still counts. Exit 4 is this guard's own: 1/2 belong to `cat`, and 3 is
# reserved across pinned-read.sh for `grep`'s PATHSPEC_EMPTY.
want=$(( end - start + 1 ))
got=$(sed -n "${start},${end}p" "$region" | awk 'END{print NR+0}')
if [ "$got" -ne "$want" ]; then
  echo "region ${start},${end} is ${got} of ${want} lines at <ref>: deleted or truncated" >&2
  exit 4
fi

sed -n "${start},${end}p" "$region" | sed -e 's/\r$//' -e 's/[[:space:]]*$//' | sha256sum
```

The byte-normalization is unchanged from the one-liner this replaced, so digests
computed either way agree; what changed is that the two non-`FOUND` states now
have somewhere to go other than a digest. `pinned-read.sh` also prints one
`pin:` line to stderr naming the ref **as given** and the sha it **resolved to**,
so "names a ref" and "was read through that ref" cannot diverge in your §6
report — the exact failure occurrence 13 of dossier
`stale-shared-checkouts-read-as-defects` recorded.

Digest a **committed** state — pass `HEAD`, or better a resolved sha, as
`<ref>` — never the working tree: coord re-resolves against its bare mirror, so
a digest of an uncommitted edit resolves as decay on the very first tick.

##### `on_ref` — when to pin, when to keep tracking

`region` carries an optional `on_ref`:

- **Omit it** when the claim should keep tracking the repo's default-branch head.
  That is the right default for a *decay* signal and the same posture `blob`
  already has, and it is what you want for most claims: you *want* to be told
  when main moves under the plan.
- **Set it** to the exact commit the vet was performed at when the point of the
  anchor is "this was true when I looked" — a claim about a historical state, or
  a digest taken against a branch that is about to be rebased away. A pinned
  anchor can never report decay. That is the trade: reproducibility bought with
  the alarm.

**Omitting is the default; pinning is the exception, and the worked example below
shows it that way deliberately.** A pinned anchor resolves `Unchanged` forever,
so it satisfies the floor while contributing nothing to the signal this manifest
exists to produce — which means **a high fleet-wide pin rate would silently
degrade the decay signal to noise while every roll-up still read green**. Phase
5/6 of `2026-09-01-vet-evidence-manifest-and-decay` should measure the pin rate
alongside the roll-up, because that degradation is invisible from the roll-up
alone.

##### The floor — hit it deliberately

A manifest meets the floor when it carries **at least one mechanically-resolvable
anchor** — one of `region` / `blob` / `pr` / `migration` / `schema` / `flag` —
and **every entry parses** (coord refuses the whole submission at the first
unparseable entry, naming its index, so a partial manifest is not a thing that
can exist). The constant is `ATTESTATION_FLOOR_MIN_ANCHORS = 1`.

**No probe of any kind counts toward the floor — including `count` and
`absent_outside`.** That is not an oversight about what a proposition is; both
of those *are* propositions. coord cannot resolve either one today: a
`count` probe carries a **command line**, and executing caller-submitted commands
inside coord is remote code execution, so it is deferred by construction. A floor
satisfiable only by entries coord can never re-check would admit a transition on
a promise, which is the one thing the floor exists to refuse.

**So a manifest of nothing but probes will be refused, and you should not
discover that from a `403`.** Emit probes — they carry real claims and the audit
trail wants them — but make sure at least one of the six anchor types is in
there. Any honest vet produces several: the §2a worked example clears the floor
eight times over on its `region` entries alone, while its two resolvable probes
and its judgement note contribute nothing to it.

The floor is deliberately low, and deliberately not a number. A numeric threshold
("forty anchors") invites padding and makes the outcome depend on a count nobody
can predict. "Not empty, and every entry is a real proposition" is a floor you
satisfy by doing the work and cannot satisfy by not doing it.

##### Worked example — five real claims from a real vet

From the 2026-09-01 vet of `2026-09-01-account-selection-use-it-or-lose-it`
against `qontinui-runner`, digested at `fc34cb48f`. Five claims become eleven
entries — ten mechanical, one judgement. Every digest below was computed with the
one-liner above; `repo` is the bare slug, which coord canonicalizes against
`coord.canonical_repos`.

**This is the form to copy.** No `on_ref` anywhere: every one of these anchors
keeps tracking the default-branch head, which is what makes it capable of
reporting decay. The digests are still the ones taken at `fc34cb48f` — that is
correct and is exactly how a real vet works. *You digest what you see now; coord
re-resolves against the moving head later.* Recording a digest is not the same as
pinning a ref.

```json
[
  {"type": "region", "repo": "qontinui-runner",
   "path": "src-tauri/src/ai_provider/config.rs",
   "start_line": 42, "end_line": 47,
   "digest": "sha256:6100d0fe3deb721a853b1cc7133a638da283802fb0c7c0d0f8f52438c16a67c4"},

  {"type": "probe", "kind": "count", "repo": "qontinui-runner",
   "command": "git grep -n 'sort(compareByUsageHeadroom)' -- 'src/*' ':(exclude)*.test.ts'",
   "expect_n": 5,
   "sites": ["src/components/settings/ai-settings/ClaudeCliSection.tsx:260",
             "src/components/settings/ai-settings/ClaudeCliSection.tsx:456",
             "src/components/terminal/TerminalPage.tsx:1160",
             "src/components/terminal/LaunchMenu.tsx:525",
             "src/components/terminal/commands/useTerminalCommands.ts:576"]},
  {"type": "region", "repo": "qontinui-runner",
   "path": "src/components/settings/ai-settings/ClaudeCliSection.tsx",
   "start_line": 260, "end_line": 260,
   "digest": "sha256:d863d3ebbe10cc7ad4202e0cf8c35cafcf0c980a4f1f25b27823807e07e5fac1"},
  {"type": "region", "repo": "qontinui-runner",
   "path": "src/components/settings/ai-settings/ClaudeCliSection.tsx",
   "start_line": 456, "end_line": 456,
   "digest": "sha256:49eb82fe2b5490df5d64f46767f925f2d0025cd7547b40853dbee071c718752a"},
  {"type": "region", "repo": "qontinui-runner",
   "path": "src/components/terminal/TerminalPage.tsx",
   "start_line": 1160, "end_line": 1160,
   "digest": "sha256:000a1d8a438759b50a0f1463da7666a1ff8329eeac8457694ff3d81f5adef8f1"},
  {"type": "region", "repo": "qontinui-runner",
   "path": "src/components/terminal/LaunchMenu.tsx",
   "start_line": 525, "end_line": 525,
   "digest": "sha256:4e7c889378edcd1a9fda0967e77eaa797b925188f164fc2e8ae798bd89aa3f68"},
  {"type": "region", "repo": "qontinui-runner",
   "path": "src/components/terminal/commands/useTerminalCommands.ts",
   "start_line": 576, "end_line": 576,
   "digest": "sha256:6aa649f3704eed090542bd65ae9dc8ce39cc80eb5c72d37ded8b0d94cc5ccf29"},

  {"type": "probe", "kind": "absent_outside", "repo": "qontinui-runner",
   "pattern": "usage_rank",
   "allow_paths": ["src-tauri/src/ai_provider/config.rs",
                   "src-tauri/src/ai_provider/account_usage.rs"]},

  {"type": "region", "repo": "qontinui-runner",
   "path": "src-tauri/src/ai_provider/account_usage.rs",
   "start_line": 509, "end_line": 527,
   "digest": "sha256:cd149120caa81081dd7757b202a602b2ef51f22bf21e67faf7cf82c1352a04bd"},
  {"type": "region", "repo": "qontinui-runner",
   "path": "src-tauri/src/ai_provider/account_usage.rs",
   "start_line": 530, "end_line": 548,
   "digest": "sha256:6a51afdfe2dd1f0de787357b9c565b60437d505cb91069175e7f2fa66a9eb53a"}
]
```

…plus the judgement entry, which carries no ref and no digest because there is
nothing to resolve:

```json
  {"type": "probe", "kind": "judgement",
   "note": "Architectural spot-check: usage-aware account ranking is threaded through the same selection seam the cooldown ordering already uses, rather than a parallel one. Consistent with how this codebase composes selection keys. Non-resolvable by construction."}
```

**Read the shape off those blocks, not off prose.** A `region` is
`{type, repo, path, start_line, end_line, digest}` plus an optional `on_ref`; a
`probe` is `{type:"probe", kind, …}` where `kind` selects the rest. `count`
carries the command whose output *is* the count, so a reader can re-run it;
`absent_outside` carries the pattern and the paths the matches are allowed to be
in, so "no consumer outside A and B" is checkable rather than asserted.

**What actually happened to those anchors — the measurement that makes the case
for leaving them unpinned.** All five claims were re-confirmed by hand at
`9c048ef4a`, 20 commits later, and all five still held. But
`TerminalPage.tsx:1160` had **moved to `:1175`** — identical bytes, 15 lines
down; line 1160 in the later tree is a different line entirely. Re-digesting the
recorded span alone would call an unchanged claim `Moved`. The bounded re-anchor
search is what finds it, within its window.

That is the unpinned anchor working as designed: it went out looking, found the
content had shifted, and resolved it. A pinned copy of the same anchor would have
reported `Unchanged` without learning anything, because it would have been asked
about a commit that cannot change. Two consequences for you: leave `on_ref` off
so your anchors can do that, and treat a single `moved` in a roll-up as
"re-check this one", never as "the vet is void".

##### The pinned variant — the exception, not the template

Set `on_ref` only when the anchor's *purpose* is to name a historical state:
you are recording a claim about how something was at a specific commit, or
reconstructing a vet after the fact against the tree it was originally performed
on. **Do not pin a claim you want to keep tracking.** Same entry, pinned:

```json
  {"type": "region", "repo": "qontinui-runner",
   "path": "src/components/terminal/TerminalPage.tsx",
   "start_line": 1160, "end_line": 1160, "on_ref": "fc34cb48f",
   "digest": "sha256:000a1d8a438759b50a0f1463da7666a1ff8329eeac8457694ff3d81f5adef8f1"}
```

One key different, and the anchor's meaning inverts: it now asserts "this was
true at `fc34cb48f`" — permanently true, permanently `Unchanged`, permanently
silent. That is the right entry for the Phase 1 falsification harness, which
*must* address two historical SHAs to run at all. It is the wrong entry for a vet
of work that has not shipped yet.

##### What this buys, stated honestly

This manifest is **a bookkeeping control against a session skipping or outliving
its own verification — not an adversarial one against someone who wants to forge
review.**

It catches: the perfunctory or skipped vet (which becomes a visibly empty
manifest); silent decay (a vet whose ground moved out from under it); the wrong
ranking of a self-vet carrying verified anchors *below* a peer's bare assertion;
and an honest vetter's own mistakes, caught by a machine on a timer instead of by
hand or not at all.

It does **not** catch: an agent fabricating checks — anchors are submitted, not
observed at submission time, so real digests over regions nobody read are
indistinguishable from a genuine manifest and will resolve unchanged forever; a
manifest of trivially-true anchors (pinning `README.md`'s first line meets the
floor and asserts nothing); wrong-but-stable claims, since a digest pins content
and not correctness; or judgement claims of any kind, whose share of a vet's real
value is not small. Do not describe it, in your report or anywhere else, as
making review unforgeable. It raises the floor and makes decay observable.

### 3. Identify defects

**The Step 1.5 subagent does this step too**, and returns each defect in the
verdict shape named there; you apply it. Its categories:
- **Wrong** — claim contradicts the code (path, signature, behavior)
- **Redundant** — proposes new code that duplicates existing infrastructure
- **Missing** — overlooks a concrete consumer, edge case, or coupled subsystem
- **Misaligned** — proposes a pattern inconsistent with how the codebase already solves the same problem
- **Stale** — built on a prior assumption that has since changed

**A phase with no parseable `Arming:` line is a Missing defect** *(plan
`2026-09-20-a-landed-change-is-never-observed-to-run-on-the-population-it-was-written-for` Phase 4)*. Every phase carries one beside `Gate:` —
`<seam_class> | <what is observed to change> | <entry point>` (`seam_class`:
gate, sentinel, sweep_narrowing, convention, detect_deliver, counter, library), or
`none — <reason>`. A phase that has none, or one whose value does not parse,
is **Missing** — it names how the code is proved correct and never what will be
observed to change on the population it was written for. **Scope:** the
rule applies to phases NOT YET SHIPPED, in plans dated on or after 2026-10-07
(the check #75 cutoff) — an older plan predates the template and is not
retro-failed; under `--phase N` it applies to phase N only. This is THE
enforcement point: plans reach the corpus by direct push, so no CI gate sees
them, and the corpus measurement (check #75) only counts.

**A phase that builds a requirement whose criterion text does not exist yet is
a Missing defect** *(plan
`2026-11-26-acceptance-results-are-not-kept-and-the-regression-tests-page-has-no-role-beside-ci`
Phase 3, its D6)*. A requirement's acceptance criteria are the oracle its tests
check, so they are written before the code, at one of two timings: a
**behaviour** criterion (data truth, permissions, unknown states) with the
`domain_spec` behaviour, whose `probe:` line names the AC id; a **surface**
criterion at the surface's audience-first derivation in the module plan, before
the phase that builds it. A criterion written before a customer contract carries
`[assumption]` until the customer confirms it. Each phase of a plan whose repos
carry a requirement registry (`requirements/registry.yaml` on the repo's
`origin/main`) declares a `- Requirements:` line — the REQ ids it builds, or
`none — <reason>` — and a named REQ id passes only when the registry holds its
row with criterion text, or the plan writes `AC-<P>-<n>.<k>: <text>` for it
first: in an earlier phase, or in the same phase before its first code step. A
write is a list item or numbered step that begins with the AC id; prose that
merely quotes one ("Phase 3 will write …") is not a write. **Scope:** plans
dated on or after 2026-11-26 ("dated" is the filename's stem, as above) whose
repos carry a registry. Every checkout the `Repo(s)` field names anywhere counts
as one of the plan's repos, unless one of three exact forms says it is not
changed, with the repo immediately adjacent: `No change(s) in|to <repo>[, <repo>]
[and|or <repo>]` ending its clause, `<repo> [is] [cited] read-only [and is never written [by this
plan]]` ending its clause, or `<repo>['s changes] belongs to the
sibling|other|another plan`. Only the occurrence a form names is skipped:
any other occurrence of that repo in the field keeps it checked, as does any
other phrasing.
The 2026-11-26 cutoff is the date the rule was implemented, not the date it
lands, so a plan dated between the two can be returned for a missing
`Requirements:` line, which §4 fixes by writing it. Under `--phase N`, pass
`--phase N` to the script, which then reports phase N's defects only. The
Step 1.5 subagent runs the check and returns each defect line it prints as a
Missing defect:

```bash
python3 <workspace-root>/qontinui-claude-config/scripts/plan-criteria-check.py --plan <plan file> --workspace <the directory holding the repo checkouts> [--phase N]
```

Exit 0 is clean (or `not applicable` / `not checked`). Exit 1 prints the defects
(`phase <N> builds <REQ id>, which has no criterion text yet`, `phase <N> names no
requirement`). Exit 2 is UNKNOWN, and its causes are: an unreadable plan; no
`Repo(s):` field, or one that names no repository checked out here; a named repo
(`owner/name` of a known owner) with no checkout here; a repo whose `origin/main`
does not resolve (fetch it); an unparseable registry; a registry plan in which
no phase heading was recognised; no phase N for `--phase`; PyYAML missing; or a
usage error. Report each exit 2 as UNKNOWN with the reason line the script
printed, never as clean, and never as a defect the plan must fix
[policy: silent-empty-is-unknown]. A requirement held in the spec service rather
than a registry is the spec front end's `spec_gate_run`'s to check, not this
rule's, so one requirement is checked once.

**Audit `## Audience and questions` — a surface is derived from what its audiences
come to it to do** *(served `ux-priorities`
`a-surface-is-designed-from-what-its-audiences-come-to-do`; the template is
`/create-plan` §5)*. **Scope:** a plan dated on or after 2026-11-30 (the date
plans are expected to be authored against that template; the same population
cutoff as check #105, `scripts/lint-plan-audience.py`) with an
unshipped phase that creates a page, screen or panel, or changes what one shows
or its order; a restyle, a copy fix or a bug fix that changes neither is out of
scope. Read the cited `audience_profile` documents and the surface's
`domain_spec` yourself, under the tenant that owns the plan's repository. Five
checks, each failure a defect:

1. **Section absent → Missing, and NOT fixable by mapping.** Never propose a
   section written around the layout the plan already has. Say so, and leave
   the section to the independent pass.
2. **A question id that does not resolve in the served profile's per-surface
   section → Wrong.** The fix is the profile write, marked `proposed`, then the
   citation. A profile that reads `unedited_seed: true` is no audience.
3. **An every-visit question with no element on the first screen of the role
   that asks it, at a width the plan names → Missing.**
4. **A first-screen element that answers no question, or an order that follows
   modules, navigation entries or a permission table → Misaligned.** Propose
   the removal, the move behind one step, or the re-order. An empty answer to
   "what did you decide NOT to put on this surface" is the same defect.
5. **A definition for an unanswerable top question parked as a question for the
   operator → Wrong.** The clause's tier is proceed. Propose the fix: record
   the definition as an assumption in the surface's spec and the profile, and
   remove the open question. Only the clause's two named cases are surfaced.
   Such a definition is not a "surfaced for user" product/scope call in the
   Step 1.5 verdict and not `escalation-closed-list` item 3: the clause's more
   specific trigger and its tier decide it [policy: clause-precedence;
   policy-answers-before-the-operator].

**Audit `## Done when` — acceptance is a served claim** *(plan
`2026-10-05-declared-intent-drives-autonomous-work-selection` Phase 2; the
template and its three shapes are `/create-plan` §5)*. **Scope:** plans dated on
or after 2026-10-07 — the same cutoff as the Arming rule above — where "dated"
means the `YYYY-MM-DD` stem of the plan's filename, never a date in its body or
status block; an older plan is not retro-failed, though a `## Done when` it does
carry is audited all the same. Four checks, and
the subagent returns each failure as a defect in the Step 1.5 verdict shape:

1. **Section absent, or present with neither a claim bullet nor the escape
   line → Missing, auto-fixable.** §4 writes it by PROPOSING the
   claim: the served claim whose subject the plan's `## Why` names, read from the
   domain spec it touches. Where no served claim observes it, propose an appended
   probe block (check 3's grammar) on the spec the phases make observable; where
   nothing could, write the escape line. Never propose a claim id you have not
   just read in a served `domain_spec` `claims[]` array, nor one that already
   reads `confirmed` there (check 2's **Stale**).
2. **Each named `domain_spec/<name>#<claim_id>` resolves.** A citation on any
   kind other than `domain_spec` is **Wrong**: coord's claim sweep probes
   `domain_spec` alone (`PROBED_KINDS`, qontinui-coord
   `crates/coord/src/prompt_document_claims.rs`), so such a claim is never
   verdicted and can never read `confirmed` — fix it to the `domain_spec` claim
   it meant, or propose one. `coord_get_prompt_document`
   for `domain_spec` and that name; the id must appear in the served `claims[]`. A
   document that does not resolve, an id absent from the array, or a read with
   `claims_probed: 0` is **Wrong** (the citation names nothing coord observes).
   An unreachable door is UNKNOWN, never a pass — say which door failed
   [policy: silent-empty-is-unknown]. Record each claim's CURRENT `state` in the
   report; a claim that already reads `confirmed` before any phase lands is
   **Stale** — the plan cannot be what moves it, so it is not this plan's
   acceptance. A STALE row (`detail.stale: true`) whose `detail.stored_state` is `confirmed`
   counts as already confirmed (**Stale** too); a document whose `claims_state_source`
   is not `table` is UNKNOWN — report it, never pass the citation on it.
3. **Each appended probe parses under `parse_probe_blocks`' grammar**
   (qontinui-coord `crates/coord/src/prompt_document_claims.rs`). In the plan the
   block is a `text`-fenced TEMPLATE whose first line is `probe`; coord itself
   recognises a block only when its opening fence line is
   exactly a ```` ```probe ```` fence (`PROBE_FENCE`), so the `text` fence is
   display-only and the phase that moves the block into the spec must change the `text` fence
   to a ```` ```probe ```` fence and drop the leading `probe` line. After that
   line, one `key: value` per line — `claim` (kebab-case, unique in the
   target document — collide with a served id and it is **Wrong**), `anchor` (ONE
   JSON object with a `type` the anchor registry serves; `none` must carry a
   non-blank `reason`), `verified_at` (RFC 3339 UTC), `verified_against` — plus
   the OPTIONAL `addressed_by: <plan-stem>#<phase>[, …]` (stem
   `[0-9]{4}-[0-9]{2}-[0-9]{2}-[a-z0-9-]+`, naming THIS plan when present; its
   absence is not a defect). `<phase>` must be a phase index (`5`, or the
   `phase5` / `Phase-5` spellings coord also reads) or a lettered phase heading
   label (`A1`, `B5`; coord upper-cases a leading lower-case letter, so `b5`
   is not a defect) — `AddressedBy::phase_index`,
   `delivery_view::normalize_phase_label`; a token that is neither (`5-g2`,
   `S1a`) reads `phase_unaddressable`, never fires, and is **Wrong**. Coord's parser
   ignores every other key, so a misspelled key is silently dropped: treat any
   key outside those five as **Wrong**. Inside the plan the block must sit in a
   `text` fence; a `probe` fence there is **Wrong** — it is parsed as a live claim
   of whatever document the plan body is pasted into.
4. **D5 — a source-only anchor on a goal-facing claim is flagged `source_only`.**
   Goal-facing means the claim's document declares `serves:` (or, until that
   frontmatter lands, is the domain spec for an initiative `in_scope` item). A
   `content` or `blob` anchor there confirms that source exists, not that the
   behaviour happens, so record `source_only: <claim id>` in the report and in
   the plan's `## Done when` beside the bullet. It is a flag, not a defect: until
   behaviour anchors exist it is often the best available claim — but it must
   never be read as a demonstration.

**The escape `Done when: no claim — <reason>` passes, and is COUNTED** — report it
by name in §6 every time. A reason that only asserts difficulty ("hard to
probe") rather than naming why no served anchor can observe the outcome is
**Missing**: propose the claim instead.

**Audit a declared `**Intake-exempt:** <class> — <reason>` header line** *(plans
`2026-11-28-repo-intake-read-is-intermittent-and-step-0-47-proceeds-on-one-unknown`
and `2026-12-09-launchers-accept-every-served-intake-exempt-class`)*.
It lets `/implement-plan` Step 0.47 and `/vet-imp-sweep` Step 3 proceed on a
repo whose intake reads HOLD or UNKNOWN, so it must be honest against the plan's
content: `fixer` / `steward` / `shepherd` only for a plan that IS that drain lane's
work (when any phase of a `shepherd` plan allocates a worktree, its
reason must name every PR replaced, `supersedes <owner/repo>#<n>`, or coord's
allocation door refuses the class; a repair on the PR's own branch is `fixer`), `control-repair` only for a plan that repairs the intake control itself,
and `throughput` only for a plan whose phases measurably cut CI or land time on the
held repo itself (served clause `a-throughput-repair-of-a-held-repo-is-drain-class`).
The two newer classes have audits of their own:

- **`security-grant — <id>`** (served clause
  `a-security-grant-repair-of-a-held-repo-is-drain-class`) is honest only when all
  three hold: the cited record `<id>` (a coord finding or memory) exists and
  describes a GRANT, a principal keeping or gaining an authority it should not
  hold, rather than a WITHHOLD, a latent mix-up or a hardening wish; a phase removes
  that authority, with a test that fails on today's code; and every other phase is
  the fix's prerequisite or the same defect's fix, never unrelated scope riding the
  exemption. A plan that only touches a security-surface glob is not this class.
- **`operator — decision_record/<name>`** (served clause
  `an-operator-ruling-exempts-one-named-plan-from-the-intake-cap`) is judged by the
  launchers' verifier, LIVE and never by eye:

  ```bash
  python3 -I <workspace-root>/qontinui-claude-config/scripts/sweep-token-budget.py intake-exempt --plan <the plan file> --stem <plan stem> --verify [--plans-repo <owner/name>]
  ```

  It reads the record under the tenant proven to own the plans repo and applies the
  clause's five conditions as a parser reads them: the record exists in that tenant;
  coord serves `status` `accepted`, `withdrawn` false and `pending_with` null
  (`why=provisional` until the customer or partner confirms); frontmatter
  `decided_by: operator`; the plan's stem as a whole token in `plan:` or
  `decision:`; and a `source` quoting the operator's words and the question that
  drew them (the verifier checks only that it is non-empty; this audit reads it).
  Always pass `--stem`: for an `operator` line the verifier refuses to run without
  it (a usage error, exit 2), since the `<edited file>`'s own name is not the plan's
  stem. A `why=door_override` line, or one ending ` door=override`, came through a
  test seam, not coord: unset
  `$SWEEP_TOKEN_BUDGET_OWNER_CALL` and run it again. Pass `--plans-repo` when the file is not inside the plans
  checkout. Print its line in §6 verbatim, the attestation with it
  (`verified=shape_only` until coord stamps who decided a record).

  Then read the record itself: `coord_get_prompt_document` (kind
  `decision_record`, name `<name>`), with `acting_tenant` set to the tenant
  `coord_tenants_for_repo` resolves for the plans repo. An owner that is not
  `resolved`, or any read in this step that does not answer (a question cited only
  by a short id no read resolves included), is UNKNOWN: keep the line and report
  it. Judge two things in the record:
  - **Its `source`.** It must quote the operator's own words AND the question that
    drew them: an AskUserQuestion dialog, or a coord question the operator
    answered. When it cites a coord question, read that question
    (`coord_get_answer`, the same `acting_tenant`). A `status` other than
    `answered`, or an `answered_by` that is empty or starts with one of coord's
    machine-responder prefixes (`MACHINE_RESPONDER_PREFIXES`: `agent:`, `auto:`,
    `policy:`, `system:`), means the operator did not answer it, so the source
    quotes no operator answer. A source that quotes no operator answer and question
    makes the line **Wrong**. Record a security finding
    [policy: security-and-autonomy/security-findings-are-recorded-before-anything-else]
    with `prompt_document:decision_record/<name>` in its `resource_keys`, then
    withdraw the record (`coord_write_prompt_document` operation `withdraw`, a
    one-line reason in `content`, that finding as `notification_ref`, and a
    one-line `change_note`, which coord requires on every write), as the clause's
    "Who may write such a record" requires: an operator record the operator did
    not give grants an exemption nobody decided.
  - **Its own Bounds**, against the plan's phases: every phase must fall inside
    them.

  The line is **Wrong**, and deleted, when a phase falls outside the bounds, the
  source fails the read above, or the verifier answers `why=not_found`,
  `not_operator` or `withdrawn`: the line then cites no live operator ruling about
  this plan. A `why=plan_not_named` line is deleted only when the record you read
  above names the stem in neither its `plan:` nor its `decision:`, in any form. The
  verifier reads `plan:` as a one-line value or flow list, or as the `- item` lines
  right below an empty `plan:`, so a record that names the stem another way (a
  flow list over several lines, a block list a comment or blank line breaks, a
  quoted value followed by anything but a whitespace-led `#` comment after its
  close quote, a stem only in an inline `#`
  comment, all read `plan_not_named`)
  keeps the line, reported: the launcher holds the plan until the record names
  the stem in a form the verifier reads. Any other `why=` is a state a later read can
  change, or an UNKNOWN, so keep the line and report it: the launcher re-reads the
  record at every launch, and an `operator_unverified` verdict holds the plan there.
  That includes `why=tenant_mismatch` and `why=record_mismatch`. The door stages only
  a token for the proven owner and asks for the record the line names, and coord's
  read is tenant-scoped, so a bad line reads `not_found`; either of those two means
  the door or coord misread
  [policy: verification-and-evidence/unknown-must-not-render-as-a-default]. A
  `why=client_authored` record also goes to a security finding
  [policy: security-and-autonomy/security-findings-are-recorded-before-anything-else],
  since an operator ruling the operator did not give grants an exemption nobody
  decided.

The exemption itself is served policy
[policy: planning-and-scope/a-repair-of-the-intake-cap-is-drain-class]; this audit
is what keeps it honest. A class the plan's phases do not bear out is **Wrong** — delete the line, reported
by name in §6. A class that `intake-exempt --classes` does not print is
unparseable and already read as absent; delete it as **Wrong** too.

**Audit each phase's `Commits to:` line** *(plan
`2026-12-07-the-intake-step-holds-a-run-that-commits-nothing-to-the-held-repo`)*.
`/implement-plan` Step 0.47, `/implement-phase` Part 0.0 and `/vet-imp-sweep`
Step 3 read the intake cap for the repos a run's phases declare on
`Commits to: <owner/name>[, <owner/name>…]` or `Commits to: none — <reason>`
(the parser is `sweep-token-budget.py intake-repos --plan <file> [--phase N]`),
so the line must be honest against its phase
[policy: planning-and-scope/the-intake-cap-is-read-for-the-repos-a-run-commits-to].
**Scope:** every phase on a whole-plan vet, shipped ones included (each judged
against what it committed to — its landed pull requests and direct pushes —
since a whole-plan read takes the union of every phase's line); under
`--phase N`, phase N only. **First run the parser the launchers run:**
`sweep-token-budget.py intake-repos --plan <the plan file>` on a whole-plan vet,
and `--phase <id>` for each phase in scope, since each answer names one bad line,
not necessarily the first, so fix it and re-run (where the
script is absent, check the lines by eye for the same causes, as the launchers'
own fallback does).
Each `basis=invalid line=<n>` is a **Wrong** line or title at line `<n>`, and
the INTAKE-REPOS section of `sweep-token-budget.py`'s docstring says why
the parser fails closed there. Fix each one and re-run until no run answers
`invalid`: one line per phase, in the grammar
(a reason names no repo, so a phase that commits to two repos
lists both before the dash), at the phase's top level and above any heading or
line that opens with a phase's name; every code fence closed; a heading or
mention reworded so the line does not open with the phase
(`## Summary of the phases`).
`basis=no_phase` under `--phase <id>` means the parser cannot find that phase's
title — **Wrong** too. **Titles:** give every phase a title in one of the
template's two shapes, `### Phase <id> — <name>` (a `##`–`####` heading) or
`**Phase <id> — <name>**`,
its id used by no other title, under the plan's `## Phases` heading,
and rewrite any other title even where the parser answers `declared`, since
a phase the parser does not see can narrow the read (the RESIDUE paragraph of
that docstring says which titles leave one, with examples). A phase whose title
the parser cannot read gets that title rewritten, not a line alone.
Then judge each line against the phase's own steps: a phase that commits to a
repo — on a branch for a pull request or by a direct push, edits to plan
documents included — names that repo; `none` admits no commit anywhere; the
status stamps a launcher itself writes (IN PROGRESS, SHIPPED) are not the
phase's commits. A line that names
too few repos, or says `none` for a phase that commits, is **Wrong** — correct
it to the stricter reading.
Once every phase has such a title, a missing line is not a defect, since the
launchers fail closed to the `**Repo(s):**` line; but when the phase's commits
are clear from its steps, add it, so new plans gain the line at vet.
A declared repo missing
from the plan's `**Repo(s):**` line is **Missing** — add it to that line.

Don't flag style preferences or hypothetical concerns — only material defects.

### 4. Edit the plan in place

**These are this command's first writes.** Do not reach them unless step 0.2's
plan reserve returned `granted` / `claimed` / `renewed` (or took the documented
no-machine-UUID skip). A foreign `held`, or a reserve that could not be answered,
stops the run before any `Edit`.

**You are applying the Step 1.5 verdict here, not forming a new one.** Every
edit below traces to a defect or a resolved question the subagent returned (or,
on the self path, to your own inline Steps 2–3).

Use `Edit` (not `Write`) to surgically fix the plan, preserving the author's voice and structure. Specifically:
- **Add a "Discovered prior art" section** near the top if the plan missed existing infrastructure. Include a small table with `Piece | Location | Notes`.
- **Rewrite speculative sections** ("search for X, it might be in Y") to point at the actual file:line.
- **Replace proposed abstractions** that duplicate existing ones — show the existing pattern as the template.
- **Update file inventories** to match what will actually be created/modified.
- **Resolve open questions** inline. Two ways a question gets resolved:
  - *Research answered it* — strike through and explain (`~~...~~ **Resolved.** ...`).
  - *No new evidence, but the question is about an engineering trade-off* — apply the **Decision policy** above. Pick the option that wins on power → scalability → robustness → clean code, and write the decision into the plan with one sentence of rationale naming the deciding priority. Do NOT punt the question back to the user just because it requires judgment.
- **Add concrete file:line citations** where the plan was vague.
- **Write each missing `Arming:` line** (the §3 Missing defect, within §3's
  scope: unshipped phases of plans dated on or after 2026-10-07; under
  `--phase N`, phase N only) from the phase's
  own verification text: the observable its "Verification" names is *what is
  observed to change*, the caller or route the population uses is the *entry
  point*, and the shape of that observation picks the `seam_class`. A phase
  that changes no behaviour (docs, a plan edit) gets `Arming: none — <reason>`.
  Never invent an observation the phase does not already imply — when the
  phase's text supports none, that is itself the defect to surface.
- **Write each missing criterion** (the §3 criterion-text Missing defect, within
  its scope): insert, before the phase's first numbered step, the step that
  writes `AC-<P>-<n>.<k>: <text>` for the requirement. The check reads a write
  only in this grammar: a list item or numbered step whose FIRST token is the AC
  id followed by `:` and the text, or a table row whose first cell is the AC id
  and second cell the criterion's prose (a row whose second cell holds any path
  or `file:line` token is a citation, not a write); a criterion quoted inside a sentence is
  not a write. Write it for a behaviour from the
  `domain_spec` behaviour whose `probe:` line names the AC id; for a surface, at
  the surface's audience-first derivation through the `audience-task-analysis`
  skill. Mark a criterion written before a customer contract `[assumption]`. A
  phase with no `- Requirements:` line gets one naming the REQ ids it builds, or
  `none — <reason>` when it builds none.
- **Correct or add each phase's `Commits to:` line** (the §3 `Commits to:`
  audit, within its scope): the stricter reading wins, a line is added only
  where the phase's commits are clear from its steps, a declared repo
  missing from `**Repo(s):**` is added to that line, every
  `basis=invalid` the parser named is fixed and every phase title the §3
  **Titles** rule does not allow is rewritten, re-running it after the edit.
- **Write a missing `## Done when`** (the §3 Done-when Missing defect, same
  scope rule): the claim §3 check 1 proposed, placed after `## Phases` and
  before `## Risks`, in `/create-plan` §5's shape — appended probe blocks in a
  `text` fence, never a `probe` fence. Fix a Wrong citation by replacing it with
  the served id it meant, never by deleting it and leaving the section empty.
- **Never write a missing `## Audience and questions` around the layout the plan
  has** (the §3 audience audit, check 1). Record the spawned advocate's own
  per-role question list as the section's questions, headed `derived at vet by
  an independent pass`, and write them into the profile as `proposed` (a
  served-document write: post the notification finding first where the
  document's authorship tier asks for one [policy:
  agent-authorship-is-the-default]). Apply each
  objection you filed (a confirmed one, §1.6; an `advisory` one changes
  nothing) as a change to the phases, under the same rule as any
  other defect, then write the section's first-screen table for the phases as
  changed, each element against one of those question ids, and keep the
  advocate's own reading of the first screen beside it as `first screen as
  submitted`. Only a spawned pass is recorded as the section. After an inline
  pass (§1.6), which read the design before it listed any question, or after
  none at all, leave the section absent and say so on the stamp's `Advocate:`
  line (`section: absent`): an absent section is honest, a rationalised one is
  not. The check-1 Missing defect then counts in "Defects found" and not in
  "Auto-fixed"; it is not a "Surfaced for user" item, which stays exactly the
  Step 1.5 verdict's set. The plan is stamped VETTED only with the
  derived section or a recorded reason for its absence: the `Advocate:` line's
  pass kind (`inline (…)` or `none (…)`) is that reason.
- **Turn a parked definition into a recorded assumption** (check 5): write it
  into the surface's spec and the profile, cite it in the section, and delete
  the open question.
- **Verify `Depends-On:` targets exist** — see [Depends-On verification](#depends-on-verification) below.
- **Don't gut sections that are already correct** — the goal is targeted fixes, not a rewrite.

If the plan's overall direction is sound but an entire phase is wrong, rewrite that phase. If the overall direction is wrong, stop and surface that to the user before editing — don't silently rewrite the architectural premise.

#### Depends-On verification

A plan MAY declare upstream dependencies inline in its status block
using a `Depends-On:` suffix — in any stamp shape (blockquoted, plain
`**Status:** X`, or list-form `- **Depends-On**: <stem>`):

```markdown
> **Status: VETTED 2026-05-21.** <summary>. Depends-On: 2026-05-20-default-tenant-propagation, 2026-05-19-some-other-plan.
```

Read the stems through the stamp parse owner (`_status-writers.md`), the
same reader `/verify-plan-status` and `/implement-plan` call:

```bash
stamp_reader=<workspace-root>/qontinui-claude-config/scripts/lint-plan-status.py
if [ -r "$stamp_reader" ] && command -v python3 >/dev/null; then
  python3 "$stamp_reader" --depends-on "<plan path>"   # one stem per line
fi
```

Exit 0 prints the stems (none is the common case), exit 3 means the window
holds no status stamp (UNKNOWN — report it, never read it as "no
dependencies"). Any other exit is no answer; apply the fallback rule below
by hand, as you do where the script or `python3` is absent.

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

For each dep stem, resolve to a plan file using the lookup chain:

1. Try `$QONTINUI_PLANS_DIR/<stem>.md`.
2. If that doesn't exist, check the suite dirs beside it (`$QONTINUI_PLANS_DIR/../<plan-dir>/`).
3. If still unresolved, the dep is **missing** — flag it as a vet defect.

Use `Read` (a failure is the not-found signal) or `Glob` to check. A missing dep is a `Wrong` or `Stale` defect per Step 3's
categories — it means the plan references upstream work that either was
renamed, never written, or already archived under a different stem.

When you find missing-dep defects:

- Add them to the report under "Missing dependencies" with the exact
  unresolved stem.
- Include them in the auto-fix count if you correct the stem in the plan
  (the plan author may have typo'd the stem). If you can't determine the
  correct stem, leave the typo'd value in the plan but flag it for the
  user — do NOT silently delete the Depends-On entry.
- A plan with one or more missing deps is still vettable; the missing-dep
  finding does not block stamping `VETTED`. It just gets surfaced in the
  report.

A plan with no `Depends-On:` field is the common case — no verification
needed.

### 5. Stamp the plan as VETTED

After surgical fixes are written, add a status block immediately below the
H1 title. Use the same format `/verify-plan-status` and `/implement-plan`
use, so the lifecycle reads cleanly:

```markdown
# <Plan Title>

> **Status: VETTED <YYYY-MM-DD>, against <repo> `origin/main` <short-sha>.**
> <one-line summary of what was checked
> and what survived the audit>. Defects found: <count>. Auto-fixed: <count>.
> Surfaced for user: <count>. <Optional: pointer to follow-up plan if you
> created one in the report.>
> Vetted-by: subagent (fresh context: plan path + `origin/main` body + repos
> + rubric only; no authoring context). Plan: <plans repo> `origin/main`
> <short-sha>. Read: <repo>@<short-sha>, <repo>@<short-sha>, ….
> Checks: <the verdict's one-line checks — never containing `Depends-On:`,
> `**Area:` or `**Initiative-Item:`, nor a wrapped line starting with a plain
> `Area:` or `Initiative-Item:`, which the plan adapter parses off any stamp
> line>. Served
> policy <names>@<versions>.
> Independence: context — the reviewer did not hold the author's reasoning.
> Advocate: <spawned (user-advocate|general-purpose) | inline (deselected|no spawn) | none (agent not installed)>; advisory: <n>; section: <derived at vet|present|absent>
```

**The `Advocate:` line** is written for a plan in the scope of §3's audience
audit (§1.6, §4) and omitted otherwise. It carries no `Area:`, `Depends-On:` or
`Initiative-Item:`, which the plan adapter parses off any stamp line.

**The stamp records WHO vetted, and with what context** *(plan
`2026-09-08-vetting-is-not-independent-and-nothing-records-that-it-was`)*. The
policy's recording half — the independence claim is STORED with the artifact,
beside what was verified and against what [policy:
`independence-is-context-not-credential`] — has its human-readable home in
this line. Build every field of it from the Step 1.5 prompt and verdict: the
parenthetical names each input the prompt actually carried; `Plan:` is the
sha item 2 recorded (or "working-tree body (not on origin/main)"); `Read:` is
the verdict's **read list**, every `repo@sha`; `Checks:` is its **checks**
line; `Served policy` is its **policies** field. The header's `against <repo>
origin/main <sha>` names the repo the claims were resolved against and must
be that repo's `Read:` entry — one read list, not a second "verified
against". §5.4 Step B's `independence` object is built from these SAME
fields, so the stamp and `metadata.attestations` cannot disagree, and the
stamp alone is enough to rebuild the declaration later.

**When Step 1.5 could not spawn, qualify the stamp — never omit the line.**
`VETTED` stays the FIRST token after `Status:`, so every parser that reads the
lifecycle still reads it:

```markdown
> **Status: VETTED (self) <YYYY-MM-DD>, against <repo> `origin/main` <short-sha>.**
> <summary as above>.
> Vetted-by: the invoking session (no subagent: <why the spawn was not made>).
> Independence: NONE — vetted in the invoking session's context.
> Advocate: <as above>
```

The test-equivalent, stated so it can be checked: **a vet run with the spawn
suppressed must produce the `VETTED (self)` stamp with `Independence: NONE`,
never an unqualified `VETTED`.** An independence this run could not obtain is
UNKNOWN and renders as NONE, never as a missing line [policy:
`unknown-must-not-render-as-a-default`] — an unqualified stamp is exactly the
indistinguishable-from-a-real-review artifact this line exists to end.

**The stamp names the TREE the vet read, not only the date** *(plan
`2026-09-05-a-verification-report-never-states-the-tree-it-read`, Phase 4)*.
The evidence manifest below already pins each verified claim to a commit via
`on_ref`; the stamp is the line a HUMAN reads, and until this it carried a date
and no sha — so the one artifact in this repo that already had real tree
identity was split down the middle, machine-readable half pinned and
human-readable half not. A date cannot answer *"has `main` moved since this was
checked?"*; a sha answers it in one comparison. On the subagent path take it
from the Step 1.5 verdict's **read list** — the subagent's own `git -C <repo>
rev-parse --short origin/main` after its fetch, the same source §5.4 Step B's
`against` uses. On the self path, read it yourself after your own §2a fetch,
with that same command. Either way name the repo — a bare sha names no checkout. When several repos were read,
name the one the plan's claims were resolved against in the header; every repo
read, that one included, is listed in the `Read:` field below it.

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
1. Read the top of the plan. Identify EVERY top-of-file blockquote that
   asserts a status, lifecycle state, or verification date — lines
   starting with `> **Status:`, `> **Edit YYYY-MM-DD —`, or `> **Update:`
   all count. Don't be picky about format; if it reads like a status
   declaration, it counts.
2. Use `Edit` to **delete every existing status-adjacent blockquote** —
   even if it came from a different skill (`/verify-plan-status` writes
   `VETTED/DRAFT <date> — not started` / `— partial: …`, and older runs
   left legacy `NOT STARTED` / `PARTIAL`; `/implement-plan` writes `IN PROGRESS` /
   `SHIPPED`; older `/vet-plan` runs may have left `Status: VETTED ...`).
   Yours replaces all of them.
3. Then `Edit` again to insert your single new `> **Status: VETTED …`
   block.
4. If folding in history is useful (e.g., the plan was previously
   not started per a verify pass, or had earlier verifier findings
   in a separate `> **Edit:` block), include the salient info in
   **one trailing line inside your new block**, prefixed `History:` or
   `Previously:`. Never as a sibling blockquote. A re-vet that lifts a hold
   keeps its trail here (§5.4 step 6, "And the converse"). The route-around `History:` line that item 4b carries is the one permitted
   second `History:` line: keep it verbatim beside your trailing line (a
   takeover trail included), never merged into it.
4b. **Carry every route-around `History:` line verbatim**, whatever its head
   (`adopted from …; work products: …; route-around owed`, `[adopted from …;
   ][work products: …; ]route-around opened as <owner/repo>#P`, `inherited from <source stem>`,
   `route-around discharged: …` or `route-around transferred to <stem>: …`)
   and every segment it carries (`work products:`, `owed for`, `superseded successors:`,
   `inherited from`, `route-around discharged:`, `prior art:`, `gates:`).
   A plan carries at most one
   such line: an adopting run takes an inherited line as its own, and rule
   6's inherit exit inserts its segments into a line already there, each at
   its place in the segment order (`/implement-plan` Step 4.5b item 5). It is the case-2c hand-off `/implement-plan`
   Step 0.5's route-around check reads, so folding history is NOT optional
   for it, on a re-vet as on a first vet: dropping it strands the
   route-around. It is changed only by `/implement-plan` (the route-around check's `; owed for` insertion, its `; gates:` record, Step 4.5b item 5's or the adoption half's transition, which rewrites the head and keeps every other segment, and Step 6's catch-up), by `/verify-plan-status` taking status-guard rule 6's exits, or retired by status-guard rule 6.
5. **Carry the `**Area:**`, `Initiative-Item:` and `Depends-On:`
   declarations.** If any block you are replacing (item 2 deletes every
   status-adjacent blockquote, not only the Status one) carries an
   `Area:` declaration (`` > **Area:** `<area>` ``, or a line-leading plain
   `Area:`), an `Initiative-Item:` line or a
   `Depends-On:` declaration, carry each verbatim into your new block (a
   `Depends-On:` stem this run corrected under the Depends-On verification
   above is carried as corrected) —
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

When `/vet-plan` and `/verify-plan-status` disagree on what the status
should be (the plan is both vetted *and* not started — a vetted plan
that nobody has implemented yet), consolidate: write the lifecycle
stage in the heading with the verdict appended (`Status: VETTED <date> —
not started (verified <date>).`, `/verify-plan-status` §5's form) and put the verifier's findings in the body. The two
skills do NOT both stamp side-by-side.

#### Lifecycle states

| State | Owner skill | Means |
|---|---|---|
| DRAFT | author | plan written, not yet vetted |
| VETTED | `/vet-plan` (also carried by `/verify-plan-status`) | claims audited; ready to implement |
| IN PROGRESS | `/implement-plan` | implementation underway |
| SHIPPED | `/implement-plan` or `/verify-plan-status` | all phases live in code |
| SHIPPED — UNCONFIRMED (<claim ids>) | `/implement-plan` or `/verify-plan-status` | all phases live in code, and the `## Done when` claims named do NOT read `confirmed` (or the section is unparseable — `done-when-unparseable`) — landed, not yet shown to work. Normalises to `shipped` in coord (the qualifier is for the human reader) |
| VETTED/DRAFT — partial | `/verify-plan-status` (lead word carried from the replaced stamp — `VETTED` only when that stamp led with `VETTED`, else `DRAFT`; never upgraded) | some phases live, some open |
| VETTED/DRAFT — not started | `/verify-plan-status` (lead word carried, as above) | no implementation evidence |
| PARTIAL / NOT STARTED (legacy) | none — no writer emits them as lead words now | read as above; overwritable |
| SUPERSEDED / OBSOLETE | any | terminal states |

`/vet-plan` writes only `VETTED` (on the self path qualified as
`VETTED (self)`, still `VETTED` first — §5). If the existing block is `SHIPPED`
(qualified `UNCONFIRMED` or not), `SUPERSEDED`, or `OBSOLETE`, do NOT overwrite — surface to the user
that they're vetting a closed plan and confirm they actually want this
rewrite. (The partial / not-started forms — `VETTED/DRAFT <date> — partial: …`,
`VETTED/DRAFT <date> — not started …` — and the legacy `PARTIAL` and
`NOT STARTED` are fine to overwrite — your vet pass produces fresher
information.)

##### `IN PROGRESS` is CONDITIONALLY overwritable — consumes Step 0.25

This section is the fleet's canonical arm table for that token. The shared
guard block below states the invariant every plan-status writer carries; the
arms after it are this command's own, and they are what the block points at.

**The block is byte-identical in every carrier and is never adapted per command
— so read its "the stamp already there" through this command's own capture.**
For `/vet-plan` the stamp is NOT re-read here: §4 has already rewritten the
plan, so "the stamp already there" means **Step 0.25's capture** of it (the
verbatim token, date and session marker), and the six rules are applied to that
captured value. Rule 2's resume branch — refresh the date, keep the trail —
likewise describes the writer's own token; `/vet-plan` writes `VETTED`, so a
resume here means proceeding to that write with the trail kept, never re-dating
an `IN PROGRESS` line. The table below this section states the same split for
both carriers, and `/implement-plan` sits on the other side of it: its capture
is Step 0.45 check 1 and its stamp is still intact, so it reads the stamp
inline.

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

`IN PROGRESS` is deliberately **not** a fourth unconditional token in the list
above, and adding it as one would be a regression: it has three dispositions,
and the file stamp cannot tell them apart in either direction.

**This section consumes a CAPTURE STEP's two values** — the verbatim status
block (token, date, session marker) and the delivery arm from the arm table.
Which step captured them, and whether the stamp is still readable here, depends
on the command you are reading:

| Command | Capture step | Stamp still readable at this point? |
|---|---|---|
| `/vet-plan` | **Step 0.25** | **No.** §4 has already rewritten the plan, and the single-stamp invariant below deletes every status-adjacent blockquote, so the marker is gone. Consume the capture: do not re-read the stamp, and do not re-issue the delivery read. |
| `/implement-plan` | **Step 0.45 check 1** (read-only, pre-reserve) | **Yes.** Step 0.5 is that command's FIRST write, so the stamp is intact — read it there and run the arm table inline. |

If the capture already resolved to delivery arm 1, or to case 3 / the
unidentified default below, that run should have stopped at its capture step
without editing anything.

**The arms below are scoped to a status block that reads `IN PROGRESS`.** A
`DRAFT`, absent, `VETTED/DRAFT — partial` / `— not started`, or legacy
`PARTIAL` / `NOT STARTED` block is governed by the paragraph
above this section, not by this table — do not read the "anything else" row as
refusing a first-time vet.

| # | Case | Discriminator (from Step 0.25's capture) | Disposition |
|---|---|---|---|
| 0 | The marker **IS** your own current session id | a resume, or a Step 0.5 re-run | **Refresh**, never take over: update the date and keep the trail. |
| 1 | Work has **landed** | delivery **arm 1** | **Refuse.** Do not overwrite; route to closeout. |
| 2 | The stamping session is **dead with zero work products** | the marker is a session id ≠ yours, AND its transcript tail shows death (or, on the same device, its claim ledger's `.alert` records `OWNER_GONE … pid_dead`; a cleared `implement→ship safety net` gate alone is a reason to probe, not evidence, since it also clears on a lapse — `/implement-plan` Step 0.5) — **or, when that transcript is not on this box, one of the three positive signals below the table** — AND, when that death was read on THIS device (the ledger `.alert`, a transcript on this box, or a coord row for a session that last ran here), no live successor carries its id (the void rule below the table; a cross-machine death is decided by "Case 2 across machines" alone) — AND its worktrees are clean and 0 ahead of `origin/main` (a worktree that is not is a STOP that names it and `/adopt-wip`, as case 2c's conjunct 4 routes it), AND no PRs and no branches exist for the plan | **Adopt.** Keep the fresh `VETTED` and record the takeover as the `History:` line **inside that one block** (never a second blockquote — see the single-stamp invariant), naming both session ids and the evidence. |
| 2b | The stamping session **handed the rest to a hold gate, and you are that gate's continuation** (gate-delegated adoption) | the marker is a session id ≠ yours, AND `printenv QONTINUI_GATE_ID` (by NAME, never an `env` dump) names gate G, AND the **last** `Held behind gate` line in the captured block is literally `Held behind gate <full gate_id> (<predicate>; anchor <work_unit_id>)` with G's **full** id (written only at the owner's closeout — `/implement-plan` Step 6.5), AND a FRESH `coord_gate_inspect {gate_id: G}` reads `verdict: cleared`, `continuation.consumed_by` equal to `$QONTINUI_GATE_DEVICE_ID` **and** to this device (`$QONTINUI_MACHINE_ID`, else `device_id` in `~/.qontinui/machine.json`), and an `anchor.work_unit_id` equal to this plan's unit or to the line's `anchor <work_unit_id>`. The `anchor <work_unit_id>` token is the last thing before the line's closing `)` — parse it from the RIGHT, so a predicate containing `;` or `)` cannot break the match. Case 2's zero-work-products checks do **not** apply: the predecessor's PRs are the expected state | **Adopt**, as case 2: keep the fresh write, and in place of the `Held behind gate` line (never keep it) write `History: adopted from <prior session id> via consumed hold <G full id>` **inside that one block** — a spelling that can never satisfy case 2b again. |
| 2c | The stamping session is **dead and left pushed work products** (route-around adoption) | case 2's death test, in full — the same evidence, the same successor void rule, the same "Case 2 across machines" signals — AND PRs or PUSHED branches exist for the plan, AND all four of the conjuncts listed under "Case 2c — the conjuncts and the work products" below the table hold: (2) every OPEN PR or bare pushed branch adopted is that session's, or another session's whose death reads by the same test (a phase subagent is no exemption), and the resource message answers PARKED; (3) no delegated successor is pending; (4) no work exists only on disk; (5) no successor owned by a LIVE or UNKNOWN session (a dead owner's successor becomes the product; your own is your own work) | **Adopt by route-around.** Keep the fresh `VETTED` and write `History: adopted from <prior sid> (case 2c, <death evidence>); work products: <owner/repo>#N[, …]; route-around owed[; prior art: <owner/repo>#N (closed) | <repo>:<branch>@<sha>[, …]]` **inside that one block**. When the block already carries a route-around `History:` line (whole-list, partial, finished or inherited), write no second line: insert the newly found open PRs into THAT line as `; owed for <owner/repo>#N[, …]` at their slot in the one segment order (`/implement-plan` Step 4.5b item 5; a PR the line already names in any segment is not added again), and record `adopted from <prior sid> (case 2c, <death evidence>)` in the takeover trail line (single-stamp item 4) only. Only OPEN PRs are `work products:` — the owed route-around items, and only they make `/implement-plan` a route-around adopter. A closed-unmerged PR (whoever wrote it) or a verified-dead author's tied bare pushed branch is PRIOR ART: read, never owed, parked, superseded or closed, listed only after `prior art:`, and never by itself an adoption by route-around. When no open PR exists, the line is `History: adopted from <prior sid> (case 2c, <death evidence>); prior art: <…>`, with no `route-around owed`. The `History:` line's `route-around owed` token is the hand-off: `/implement-plan` Step 0.5's route-around check reads it whatever lifecycle word the stamp carries by then, and its "Case 2c route-around duties" run in two halves — the adoption half (allocate the branch, find the predecessor's gates) at Step 0.5, the PR half (`supersedes` title, disclosure, park, re-point, close) at Step 4.5b item 5, once the successor exists; `/vet-plan` itself opens, parks and closes nothing. |
| 3 | The stamping session is a **LIVE PEER** | the marker is a session id ≠ yours and none of case 2's, case 2b's or case 2c's checks all hold | **STOP.** Do not vet and do not implement. |
| — | **Anything else** — the stamp carries **no** session marker, or one you cannot positively attribute | no evidence of death, and no evidence it is yours | **STOP**, exactly as case 3. |

**Case 2c — the conjuncts and the work products** *(plan
`2026-11-23-dead-owner-in-progress-adoption-routes-around-its-prs`)*. Case 2
STOPs on a dead owner's pushed PR or branch, and served policy says the opposite:
a dead author's pushed work is adopted by route-around [policy:
`git-operations` `abandoned-pr-branch-is-adoptable-by-route-around`], and when
the author is not open the work is finished by whoever finds it [policy:
`planning-and-scope` `discovered-work-goes-to-its-author-else-you`]. Case 2c is
that branch. The death test is case 2's, word for word; what changes is only
what a pushed work product means. Four more conjuncts must ALL hold, each a read,
and any one UNKNOWN is a STOP:

2. **Each work product's own owner is dead too.** Every OPEN PR or bare pushed
   branch you would adopt, or read as prior art, is attributable — by the `Session-Id` trailer on its head commit, the
   `agent/<device>-<session>/…` branch shape, or
   `coord_session_census {pr: "<owner/repo#n>"}` — to the stamping session, or
   to a session whose death you have read by the same test. Any author whose
   session id differs from the stamper's gets that test in full (its census
   row, `claude-successor.sh <sid>`): "phase subagent" may describe a product,
   but it never waives the test. A
   product whose author is a different session that is LIVE or UNKNOWN makes
   the row **case 3: STOP**; a live peer is never routed around, and the GitHub
   author is not an ownership signal. The clause's own first measurement holds
   too: a `coord_send_message` to `resource:<a file the branch touches>` answers
   PARKED (its "ESTABLISH LIVE OWNERSHIP FIRST") (a probe whose `delivered_to` names only your own session id counts as PARKED: the live holder it reached is you).
3. **No delegated successor is pending.** When the stamp's last `Held behind
   gate <id>` line names a gate that is still OPEN with an armed continuation,
   or `coord_gate_list {work_unit_id}` serves any other open gate on the plan's
   unit with an armed `run_skill` continuation, the owner handed the plan to
   coord: you are that continuation (case 2b) or you STOP and name the gate.
   Three kinds of gate are exceptions and never count here: the implement→ship
   net whose consumed continuation dispatched this run; any gate YOUR OWN
   current session registered (its own implement→ship net, its own Step 6.5
   hold gate), so a same-session resume never STOPs against itself; and any
   gate whose id is on the History line's `gates:` list — the gates a
   route-around registered or re-pointed about a case-2c product or its
   successor (each predecessor-close gate, the land gate of an open healthy
   predecessor left to land, and every predecessor gate re-pointed at the
   successor). Those watch work already in flight (conjunct 5 judges that),
   not a hand-off of the plan. `/implement-plan`'s "Case 2c route-around duties"
   records every such id there as `; gates: <id>[, …]`; a gate it did not record
   counts.
4. **No `WIP` / `UNPUSHED` checkout owned by that session** (no work exists
   only on disk). `bash <workspace-root>/qontinui-claude-config/scripts/scan-worktree-wip.sh`
   over the plan's paths
   reports no `WIP` / `UNPUSHED` checkout owned by that session, and no
   `refs/wip/*` leaf names it. A hit is a STOP that names the item and
   `/adopt-wip` — the gated door for another session's uncommitted work, since
   no served clause licenses this command to dispose of it. Exit 3 (INCOMPLETE)
   is UNKNOWN, so it STOPs too.
5. **No successor is owned by a LIVE or UNKNOWN session.** For each open predecessor, read
   `coord_pr_status` `superseded_by`, and search `--state all` for a
   `supersedes <owner/repo>#N` title. A successor found becomes the work product, and
   is judged by conjunct 2 like any other: a dead owner's successor is adopted
   as the product, a LIVE or UNKNOWN owner's is case 3. A successor authored by
   YOUR OWN current session id is your own work (a resumed run meeting the PR
   it opened): it is neither a blocker nor a product to adopt, so it never
   STOPs this conjunct.

**Sorting the work products.** Find them with a `--state all` PR search on the
stem across the plan's repos, a `git ls-remote` branch search, and
`coord_work_unit_list_citations`. Each is handled by its state, and the clauses
named here govern how — this section does not restate their procedure:

- **merged** → delivered work. Make sure the unit cites it, and do nothing else
  with it.
- **already has an open successor** — its `coord_pr_status` `superseded_by`, or
  a `--state all` search for a `supersedes <owner/repo>#N` title, names one,
  whoever authored it. Never open a second successor for the same `#N`,
  except in the chained supersession below. The
  successor is judged first (conjunct 5): a LIVE or UNKNOWN owner's is case 3;
  a dead owner's is also a product in its own right; yours is your own work.
  Sort every product's own state first: a successor that is itself a product
  and sorts as routed around is decided before any predecessor it
  supersedes, and a predecessor whose successor is so sorted skips
  **successor exists, PR half owed** and is handled only by the chained
  supersession below.
  When it is yours or a dead adopter's and is not itself routed around, the
  predecessor is **cite only** only
  if its PR half is verifiably complete — it is a draft, at least one LIVE
  close chain for it exists (a gate with `phase_name`
  `case-2c-close-predecessor <owner/repo>#N` whose continuation-free
  `pr_merged` gate is non-terminal and watches an open or merged PR), and no
  open gate is anchored to it or names it, other than its close gates. Otherwise it is **successor exists, PR half owed**:
  `/implement-plan` runs the park / re-point / close against that existing
  successor, idempotently, before counting it as routed around, and a close
  gate counts as already registered only when its chain is live (one gone
  terminal counts as absent, so a fresh close gate is registered). When a
  dead adopter's successor #M is itself red and routed around by a new
  successor #P, that is a chained supersession, the one exception to "never
  open a second successor" and to **cite only**: #N is not cite only, and #P's
  title carries
  `supersedes` for both #M and #N (#M's `superseded_by` naming #P is what
  authorizes the non-registrant re-point, and `coord_pr_status` for both #M
  and #N must serve #P), and the `pr_merged` gate on #M that #N's close gate
  rides is re-pointed onto #P. A refused re-point, or a
  read-back that does not show that gate non-terminal and watching #P, means
  the chain is not live: a fresh `case-2c-close-predecessor` close gate for #N
  is registered on #P and read back, and if that fails too the run STOPs and
  reports it. Once the fresh chain reads back, the stale pair (the old #N
  close gate and the `pr_merged` gate on #M) is withdrawn where this session
  or a verified-dead author registered it, and otherwise has its continuation
  cancelled. A gate whose withdraw and cancel are both refused is recorded as a
  finding and reported in the closeout as unretired, never passed over
  silently. The plan's route-around line names #M in
  `; superseded successors: <owner/repo>#M`, kept verbatim, so status-guard
  rule 6 still sees #M while it is open. `/implement-plan` Step 4.5b
  items 3, 6 and 7 carry this out. This row is read before the state rows
  below.
- **open and healthy** (green, mergeable, not stale) → it lands without its
  author, so leave it to land and cite it; a phase that depends on it waits on a
  gate on its land. Routing around it would fork it, and friction is not
  evidence of abandonment (the clause's ANTI-TRIGGER). If it later goes red or
  conflicted, route around it then.
- **open and red, conflicted or stale** → route around it [policy:
  `git-operations` `abandoned-pr-branch-is-adoptable-by-route-around`]: a fresh
  branch off `origin/main`, the original never pushed to, rebased or deleted.
  The successor's TITLE carries `supersedes <owner/repo>#N` [policy: `git-operations`
  `a-landed-adoption-closes-its-predecessor`]; the predecessor is parked as a
  draft while the successor is in flight [policy: `git-operations`
  `park-the-predecessor-while-its-successor-is-in-flight`]; the gates watching
  it, including those whose predicate names it, are re-anchored [policy:
  `git-operations` `an-adoption-must-re-anchor-the-gates-watching-what-it-supersedes`,
  `a-predecessor's-gates-include-those-whose-predicate-names-it`]; and its close
  is registered without riding the successor's `pr_merged` continuation [policy:
  `git-operations` `a-distinct-landing-follow-up-must-not-ride-a-pr-merged-continuation`].
  `/implement-plan`'s "Case 2c route-around duties" sub-step lists them and says
  where each runs: the fresh branch and the gate search at adoption (Step 0.5),
  the title, disclosure, parking, re-pointing and close once the successor PR
  exists (Step 4.5b item 5). Parking waits for the successor, because the
  comment names it.
- **closed unmerged** → **prior art, not owed**, whoever wrote it: a closed PR
  is read, never acted on, so its author does not matter here (conjunct 2 is
  read for open PRs and bare branches only). Read its diff and take what is
  still needed onto the route-around branch. It is never owed, parked,
  superseded or closed, and it is recorded only as `prior art:
  <owner/repo>#N (closed)` in the `History:` line, never in the `work products:`
  / `owed for` grammar.
- **a pushed branch with no PR** → **prior art, not owed**, when its author is
  verified dead: read its diff, take what is still needed, leave the branch
  untouched, and record it as `prior art: <repo>:<branch>@<sha>`. A bare pushed
  branch whose author is LIVE or UNKNOWN is a STOP, labelled as `/implement-plan`
  Step 0.45 check 3 labels it: tied by a `Plan:` trailer for this plan, it is a
  live peer (case 3); otherwise it is untied, and an untied match is UNKNOWN:
  STOP. A
  branch found only by the stem's 40-character prefix, with no `Plan:` trailer
  (no fleet hook writes one), is tied to THIS plan by the same rule
  `/implement-plan` Step 0.45 check 3 applies. A dead author is not evidence
  of which plan the branch is for, so the NAME ties it: the branch name's
  final path segment (after the `agent/<device>-<session>/` prefix) must
  EQUAL this plan's full stem exactly. A truncated name ties only when its
  head commit's full `Session-Id` trailer resolves (`coord_session_census
  session_id=<id>`) to a session whose recorded plan or work unit is this
  plan's stem; otherwise it stays UNKNOWN: STOP, and the report names the
  branch so an operator or a later run can record it. Then identify its author from the head commit's full `Session-Id`
  trailer (the branch shape's 12-hex prefix is not enough) and run the death
  test; it counts as this plan's prior art only when the name ties it, that
  author passes, and no `Plan:` trailer names a different stem. A name that
  does not tie it, a LIVE or UNKNOWN author, or no full session id leaves it
  untied, and an untied match is UNKNOWN: STOP.

Only OPEN PRs are owed route-around items, so only they are ever parked,
superseded by a `supersedes` title, re-pointed or closed. That leaves nothing
to transition, dedupe or discharge for prior art.

**A live successor VOIDS every death signal on this device.** A live Claude
process whose argv carries the stamping session's id is that session, resumed:
an account migration restarts it as `claude --resume <sid>` under a new pid.
It voids the ledger `.alert` `OWNER_GONE … pid_dead` / `pid_reused`, the tail
of a transcript on this box, and a closed or finished coord row for a session
that last ran here, and it forces STOP. A session that ran on another machine
gets no scan here (its successor would run there): "Case 2 across machines"
decides it. Probe it with

```bash
bash <workspace-root>/qontinui-claude-config/scripts/lib/claude-successor.sh <sid>
```

Exit 0 prints the live successor pid(s): LIVE, so STOP. Exit 1 means none, and
the death signal stands. Exit 2 is UNKNOWN, which makes the death clause
UNKNOWN: STOP. On Git Bash the probe answers 2 (UNAVAILABLE), so a same-box
death clause there reads UNKNOWN and STOPs until a Windows successor source
exists. A substring `pgrep -af <sid>` or `ps … | grep <sid>` is never
this probe, because it matches the probing shell (measured on nilan:
`pgrep -af <an unused uuid>` from Claude Code's Bash tool returns rc 0). On
2026-11-16 two migrated sessions logged `OWNER_GONE pid_dead` while their
`--resume` successors were alive, the second's coord row read closed, and a net
dispatched a duplicate onto each (findings `2a648c75` and `dd69d0ed`, dossier
`implement-ship-net-fires-on-a-live-session`, mechanism 4).

**Case 2b reads coord, never the environment alone.** `QONTINUI_GATE_ID` is
injected by the runner into a gate continuation (`_gate-registration` →
"`QONTINUI_GATE_ID` **and** `QONTINUI_GATE_DEVICE_ID`"), but it is a claim any
shell can set; what proves this session IS G's continuation is coord's record
that G's continuation was consumed by this device. The field is
`continuation.consumed_by` on `coord_gate_inspect` (`continuation_consumed_by`
on a `coord_gate_list` / `GET …/coord/agent-gates` row), confirmed on
qontinui-coord `origin/main` 049d74d7e. Every conjunct is a read: an absent
variable, a stamp that cites G only by a prefix, a gate read that fails or is
masked, a `consumed_by` that is null or names another device, or an
`anchor.work_unit_id` on an unrelated unit is **not case 2b** — fall to case 3 or the unidentified
default and STOP. An unmarked stamp cannot reach case 2b either: the
`History:` line must name the owner it takes over from. *(Plan
`2026-10-12-vet-plan-lifecycle-guards-have-no-arm-for-a-handed-off-owner-or-an-already-delivered-plan`,
Defect 1: a multi-phase plan's held phase was otherwise unreachable, since the
owner's own PR fails case 2's no-PRs check.)*

**Case 2 across machines needs a POSITIVE liveness verdict** *(plan
`2026-09-17-a-sender-cannot-see-its-ack-and-recon-reads-answer-for-the-credentials-tenant`,
D3)*. When the stamping session's transcript is not on this box, the death probe
is **UNKNOWN**, and with it case 2 does not hold — the row is **STOP** unless one
of these says dead-or-done. A signal stands in for the transcript-tail check
ONLY; the case's other checks must still all hold beside it: for case 2,
worktrees clean and 0 ahead (an unclean one a STOP naming `/adopt-wip`), no PRs
and no branches; for case 2c, conjuncts 2-5
(each open PR's and bare pushed branch's owner dead, no delegated successor pending, no on-disk-only
work, no successor owned by a LIVE or UNKNOWN session (a dead owner's successor becomes the product; your own is your own work)). Across machines no process scan can
run, so where signal 3 is the stand-in it holds only if EVERY row matching the
`claudeCodeSessionId`, in every tenant, reads closed or finished — one open row
means LIVE. Signals 1 and 2 are unchanged.

**Stage the credentials ONCE, first, and use them for all three signals.**
§0.25 has already deleted its own bearers, and signals 2 and 3 need one (the
session's own MCP door cannot carry signal 3's HTTP GET). So, from the
session's cwd, run

```bash
bash <workspace-root>/qontinui-claude-config/scripts/recon-tenant.sh --emit-bearer <owner/repo>...   # every one of the plan's Repo(s)
```

ONCE for the whole of case 2. `--emit-bearer` makes `MATCH` print one
`bearer <tenant>=<path>` line too; `MULTI` prints one per tenant as always (the
plan tenant first). `UNKNOWN`, or exit `2` with no verdict line (a usage
error: fix the argument and re-run), makes signals 2 and 3 UNKNOWN. Signal 2's send,
signal 1's ack read-back and signal 3's read all use THESE bearers — never a
second recon run — and when case 2 is decided, delete them: `rm -rf` the
directory the printed bearer paths sit in (recon-tenant.sh's own per-run
directory).

1. an `ack_response` of "abandoned" on a message you sent that session, read
   with `coord_message_status {message_id}` (the `message_id` is in
   `coord_send_message`'s receipt; once that tool is served, it returns
   `delivered_at`, `read_at`, `acked_at` and `ack_response` to the SENDER only). Read it over the SAME door
   and tenant the message was sent over — once served, a message sent under a
   bearer is visible only under that bearer's tenant and device (the plan's D1
   design), and a read anywhere else 404s. Until that tool is served —
   absent from your tool list, or `GET /coord/session-messages/<message_id>`
   answering 404 for a `message_id` your own receipt holds — the ack is UNKNOWN (one 404 also covers wrong device, wrong tenant and unknown id, so a 404 never says "no ack"), and `coord_inbox` cannot stand in for it:
   it is recipient-scoped and never shows a sender its reply;
2. `coord_send_message` to that session answering `queued: false` with
   `refused_not_promptable`, which is coord observing it `finished` /
   `waiting_human` / closed. **It counts ONLY when signal 3 corroborates it.**
   `waiting_human` is ALIVE (it may hold uncommitted work), and the refusal does
   not say which of the three states it saw: `refused_not_promptable` lists the
   refused session ids only, and the `reason` beside it is one FIXED string
   naming all three (`"every resolved target session is not promptable
   (session_status waiting_human/finished, or closed) …"`, `qontinui-coord`
   `crates/coord/src/mcp/tools.rs`, the `coord_send_message` handler). So the
   words `finished` and `closed` in that text are present for a live
   `waiting_human` peer too and are never evidence. Without signal 3 it is
   UNKNOWN. Send it under the **plan's** tenant, over
   `POST https://coord.qontinui.io/mcp` with the plan tenant's bearer from the
   staging run above, and read signal 1 back over that same bearer, since a
   send under the wrong tenant resolves no target at all;
3. coord's session row for that session reading `finished` / `closed`. The door
   is `GET https://coord.qontinui.io/coord/sessions/fleet?include_closed=true`
   (`qontinui-coord` `crates/coord/src/session_fleet.rs`, `get_fleet_sessions`:
   a device-JWT `FleetPrincipal` read whose tenant is the verified principal's,
   so it answers for the bearer's tenant only; `include_closed` defaults to
   `false`, which hides exactly the closed rows this signal needs). Read it
   with `-H "@<path>"` under EACH bearer the staging run printed, passing
   `nextCursor` back as `?cursor=` until it reads `null`,
   and match the stamping session on `claudeCodeSessionId`. On the matching row
   read `state` and `closedAt` (closed) and `sessionStatus` (`finished`), the
   latter only when the response's `workAxisColumnsPresent` is `true` — `false`
   degrades every `sessionStatus` to `null`, which is UNKNOWN, not unset; and
   `sessionBridgeColumnPresent: false` degrades every `claudeCodeSessionId` to
   `null`, so no row can match. A walk that stops before `nextCursor` is
   `null`, a non-2xx, a degraded flag, or no matching row in any tenant is
   **UNKNOWN, never dead**. Read EVERY bearer's walk before deciding: when
   the same `claudeCodeSessionId` matches rows under more than one bearer,
   the signal holds only if every bearer's walk completed AND every matched
   row, under any bearer, reads `finished` / closed. Rows
   that disagree (closed under one tenant, active or `working` under another)
   read LIVE, never dead: one open row is enough. Stopping at the first
   `closed` row would adopt a live peer. **The residual:** a migrated successor
   whose only coord row reads closed still reads dead here, because no process
   scan reaches another box (f51a0efc's row read `closed_at` while its
   successor ran). That is a binding-drift dossier follow-up (finding
   `dd69d0ed`), not something this signal can see.

**Silence on the bus is never adoptable**, and an empty `coord_orient`
`session_activity` is UNKNOWN by that tool's own contract (it lists live sessions
only). Nor is a *clear* from the recon reads: even folded across every
tenant `recon-tenant.sh` lists, a peer writing under a tenant this device is not
bound to stays invisible to them, which is why adoption needs one of the positive
signals above rather than the absence of a negative one. On 2026-09-17 a session adopted on exactly that silence and implemented a
plan its live peer was mid-way through (coord finding `c376a90e`, as cited by plan `2026-09-17-a-sender-cannot-see-its-ack-and-recon-reads-answer-for-the-credentials-tenant`).

Evaluate case 0 first — a run that positively identifies the marker as **its own
current session id** is refreshing its own stamp, not taking one over.

**The unidentified default is not a formality.** An unmarked `IN PROGRESS` stamp
(hand-written, operator-written, or predating the marker convention) matches
neither case 2, case 2b, case 2c nor case 3, and without this row the reader falls back to the
pre-change behaviour — overwrite — which is the regression this section opens by
forbidding. It bites hardest in the motivating scenario: under delivery arm 2 or
3 (UNKNOWN) with an unmarked stamp, no other row fires at all.

**Case 3 is invisible to the delivery read, by construction** — a peer
mid-implementation has no merged PRs yet, so the unit returns
`{shipped: false, evidence_complete: true, evidence_gaps: []}`, a clean
non-degraded arm-5 reading. Only case 2's four checks, case 2b's gate read, or
case 2c's death test with its four conjuncts separate adoption from case 3, and **the default when they fail is STOP, never adopt.** Adoption is the
*earned* branch; stopping is the fallback.

**Routing to closeout (cases 1 and 2's terminal half) has two halves, and one of
them you may not be able to write.** `plan-discipline` "Closeout" assigns
closeout to the unit's **owner**, and the coord statuses are gated: `shipped` is
derived (`422 status_is_derived`) and `vetted` / `superseded` / `obsolete` are
attested (`403 self_attestation_forbidden` when you own the unit **and send no
`independence` declaration**). So stamp the
**plan file** terminal status — always yours to write — and treat the coord
transition as best-effort, reporting it as owed if refused. `/implement-plan`
Step 6 draws the same distinction; do not report a closeout complete on the
strength of the file stamp alone.

Sources — read them before "simplifying" this condition away, because each
records a real cost already paid:
[[feedback_adopt_dead_session_in_progress_plans]] (case 2's checks; a plan
stamped by a session that died at its usage limit with zero work products should
be adopted, not re-vetted),
[[feedback_plan_already_stamped_by_other_session_is_live_peer]] (case 3; on
2026-06-08 a session rationalized a peer's stamp as "an automated self-stamp",
built four phases plus tests plus PR #479, and found on rebase that peer PR #468
had merged the same plan one commit after its branch point — a full
implementation wasted) and plan
`2026-11-23-dead-owner-in-progress-adoption-routes-around-its-prs` (case 2c;
plan `2026-11-08-an-agents-relay-tab-spends-the-operators-ui-bridge-budget` was
stamped `IN PROGRESS` by `61a189b8`, and its PR #2618 was authored by a
different session, `c760b72e`, a gate continuation for #2589 — exactly the
conjunct-2 shape, where each work product's OWN author must read dead, not only
the stamping owner. A later run would STOP under case 2's no-PRs conjunct until
session `db0d2123` followed served policy over this table, adopted it as #3109
`supersedes #2618`, parked #2618 as a draft and put its close on a gate; coord
finding `c1a5b241-ec17-4f83-a42a-61cf67e1191f`, the POLICY_GAP that session
posted on 2026-11-23).

This stamp is mandatory. A vetted plan without the stamp is
indistinguishable from a draft, and `/implement-plan` will treat it as
still-aspirational.

#### Difficulty stamp — write one ONLY on disagreement

After the Status blockquote is written, compare the plan's **computed**
difficulty rating with your own judgement. You have just read the plan in full
and verified its claims, which makes your judgement better evidence than the
lexical rubric (qontinui-web `backend/app/services/plan_difficulty.py`) — but a
`**Difficulty:** <level>` line is a pin that is re-derived from the body on
every re-rate, so it also stops the plan's level moving with any future rubric
improvement. Stamping on agreement buys nothing and costs that. So:

1. **Read the rating.** The runner door, credential-free:
   `GET http://127.0.0.1:9876/plan-library/search?kind=plan&slug=<stem>` →
   `difficulty` and `difficulty_source` of **the item whose `slug` equals the
   stem** — never whichever item comes first, because a backend predating the
   `slug` filter ignores it and returns an unfiltered page. Fallback:
   `GET https://api.qontinui.io/api/v1/plan-library?kind=plan&slug=<stem>` with a
   device JWT staged off argv (the Plan-corpus preamble's door 3), read the same
   way.
2. **No answer is UNKNOWN, never `low`.** The read failed, no row matches the
   stem (the plan is not captured yet), or `difficulty` is null (unrated): write
   **no** stamp, and say so in the §6 report. This is the common case, not the
   edge one — a vetter is usually looking at a plan the store has not captured
   yet.
3. **Compare.** When the FILE you are vetting already carries a
   `**Difficulty:**` line in its header region (before the first `##`–`######`
   heading), that line is the answer to compare against — whatever the library
   row's `difficulty_source` says, since the row may predate the stamp. Only
   when the file has no header-region stamp, compare against the library's
   computed level (the rubric's, over the body as it was captured, before your
   §4 edits). Agree → write nothing.
4. **Disagree → stamp.** Write `**Difficulty:** <high|medium|low> — <one
   clause naming why>`, the reason **on the same line** as the stamp (as
   `/create-plan` writes it) — never as a following blockquote, which the
   Single-stamp invariant would read as a status declaration and sweep.
   - **Placement:** on its own line **above the first `##`–`######` heading**,
     after the Status and `> **Repo(s):**` blockquotes — never inside the
     Status blockquote, and never under a section heading. The rubric reads a
     declared stamp only from that header region (everything before the first
     sub-H1 heading); anywhere else it is dead text.
   - **Idempotence:** an existing `**Difficulty:**` line in the header region
     is **replaced in place** — never add a second. The rubric takes the first
     match, so a duplicate below it would be dead text disagreeing with the
     live one. An existing line **below** the first sub-H1 heading is already
     dead: delete it, and write the new stamp in the header region.

The Single-stamp invariant above does not touch this line — it governs
`> **Status:` blockquotes only.

**Land the stamped plan with the helper — a stamp on disk is not a published
stamp.** When the plans directory is inside a git repo, publish the stamped file
with:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/land-plan-stamp.sh --based-on "<blob read at Step 0.25>" \
  "<plans-repo-root>" "<repo-relative plan path>" "<local plan file>" \
  "docs: stamp <plan-stem> VETTED"
```

**`--based-on` is required** (`_status-writers.md` → "Publishing a stamp — the compare-and-swap"): `<blob read at Step 0.25>` is the `BASED_ON` Step 0.25
item 0 recorded — the version the guard judged and the body Step 1.5 handed the
reviewer — and `<local plan file>` is the scratch copy of it this run edited. Exit 7 (STALE BASE) means origin moved since
then: re-read the plan off origin, re-run Step 0.25's capture and the
`IN PROGRESS` guard against it (a peer's new marker is a STOP), then re-apply
this vet's edits and land again with the new blob — or stop and report.

It lands the one blob directly on the plans repo's default branch when that
branch's ruleset requires no PR, and otherwise cuts a FRESH branch and opens a
NEW PR — it never pushes to an existing branch, so a stamp cannot ride a branch
whose PR coord already landed (plan
`2026-09-10-stamp-pushes-reuse-a-landed-branch-and-strand-the-first-pr-unobserved`).
Its single stdout line — `LANDED <commit|unchanged> <blob>` or
`PROPOSED <pr-url|branch> <branch>` — is the evidence the stamp is published;
quote it in the §6 report. A `PROPOSED` stamp that declares supersession (its title ends `(supersedes #…)`, including a suffix you appended from `SUPERSEDES_SUFFIX`, or its body carries the `Supersedes (earlier stamps of this plan by this session)` line) obliges you to park each named predecessor and register its close, per `git-operations` `park-the-predecessor-while-its-successor-is-in-flight`. **A non-zero exit means the stamp is NOT published**:
report the exit and the failure it names, and do not describe the plan as
VETTED-on-`origin` until a later run prints the line.

After stamping, fire the clearing `POST /coord/status` documented in
Step 0 with `current_task`, `current_repo` and `current_branch` all
`null` so the dashboard tile stops showing this vet session as
in-flight.

**Then release the plan reserve — only if THIS run acquired it.** In the same
try/finally (so it fires on every abort path too, including the step 0.2 conflict
flow's **Abort**), through the one release door, which withdraws an open
implement→ship net an earlier `/implement-plan` run left on this plan before it
releases (a release with that net open clears it and dispatches a duplicate). It
runs at most about 90 s, inside the Bash tool's 120 s default:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/plan-reserve-release.sh release \
  --stem "<plan-stem>" --repo "<owner/name>" --reason "<why>"
```

Quote its final verdict line in the §6 report (`RELEASED` is exit 0; a
`NET_UNRETIRED`, `NET_CANCELLED` or `NET_FIRED` line names a net id to report;
`RELEASE_WITHHELD` (7), `UNKNOWN` (2) and usage (64) released NOTHING, so run it
again once the cause is fixed, and do not stop the heartbeat loop after a 7 —
`/implement-plan` Step 0.48 has the exit-7 remedies).
The release MUST carry the SAME `agent_session_id` used at acquire — the owner
token is the match key, so omitting it (or sending a different session) returns
`"not_held"` and leaves the reservation to TTL out; the script resolves the pair
as step 0.2 does. **Skip the release entirely
if step 0.2 returned `renewed`**: under `/vet-imp` the orchestrator acquired the
reserve and `/implement-plan` still has to run on it, so releasing here would
unreserve the plan mid-lifecycle. `NOT_HELD` is evidence the reserve LAPSED, not a
clean no-op: report it.

### 5.4. Register a `unit_ready` gate for the vetted plan (dispatchable-work queue)

*(canonical spec: `_gate-registration` — keep copies in sync)*

> ⚠️ **A phase-scoped run (`--phase N`, §0.21) never reaches this section at
> all — §0.21 point 3 skips BOTH the registry transition and both gates below,
> on every caller, standalone or `/vet-imp` alike.** The table just below this
> one decides which gate a WHOLE-PLAN vet registers; it does not apply to a
> phase-scoped vet, which registers neither.

> ⚠️ **A hand-written work-unit status does not stick — the plan adapter reverts it,
> and this gate is what gets stranded.** The runner's plan/work-unit adapter
> (`qontinui-runner/src-tauri/src/plan_workunit_adapter/`, actor
> **`harness-markdown-adapter`**) re-derives each unit's status from the plan `.md`
> it scans and writes that back, so a direct `coord_work_unit_transition` you make
> here is reconciled away on its next cycle. `/implement-plan` documents the same
> mechanism with the observed status trace — read it there rather than re-deriving:
> `.claude/commands/implement-plan.md`, the `harness-markdown-adapter` block.
>
> The consequence is specific to THIS section: a `unit_ready` gate is registered
> against a status the adapter is about to undo, so the gate sits `Open` forever
> and the record of readiness goes stale. It carries no continuation (see the
> gate rules in step 5), so nothing is suppressed: the dispatching
> `continuation_spawn` rides the step-6 `time_elapsed` net gate, which does not
> read the registry status. **Stamp the plan FILE and let the adapter
> carry the status**; where you must transition directly, re-read the unit
> afterwards and say in the report if it did not hold.
>
> *(Restored here 2026-09-06. This warning was landed in the runner's bundled copy
> on 2026-08-31 and discarded when qontinui-runner#1244 de-forked the bundle in
> canonical's favour; the sibling copy in `/implement-plan` survived. Finding
> `80e43042`.)*

A VETTED plan is **ready, dispatchable work** — not a human decision — UNLESS
the vet's own verdict holds every remaining phase behind a live trigger gate
(step 6's **hold-gate skip**): such a plan is vetted-but-held, and neither gate
below is registered for it. When you
stamp VETTED **on a standalone vet**, register (or **refresh** an existing)
`unit_ready` gate (coord
tracks the plan as a generic **work unit**) so coord holds the ready plan as
watched, dispatchable work instead of letting it rot until someone clicks. On
**every** arm, standalone and `/vet-imp` alike, also register the safety-net gate
(**step 6**, always, unless step 2 finds no
`device_id`, §5.4's delivery skip, step 6's hold-gate skip, or — under `/vet-imp` only — step 6's no-withdraw-door skip applies) whose queued continuation dispatches into a session the operator can
**see** if nobody picks the plan up — under `/vet-imp` that net is the ONLY gate
this section writes. This **replaces** the old
`operator_approval`-bootstrap gate that used to queue ready work: a work queue is
`unit_ready`, NOT `operator_approval` (`operator_approval` is for genuine human
decisions only — see the predicate guidance in `_gate-registration`).

> ⚠️ **HOW MANY gates you register depends on the CALLER, and the record gate is
> STANDALONE-ONLY (2026-09-04).**
>
> | Invocation | step 5 — `unit_ready` **record** gate | step 6 — `time_elapsed` **net** gate |
> |---|---|---|
> | **standalone `/vet-plan`** | **register it** | register it |
> | **standalone `/vet-plan`, §5.4 REFUSED** | **DO NOT register it** | register it |
> | **under `/vet-imp`** | **DO NOT register it** | register it |
>
> On EVERY row, a plan that takes step 6's **hold-gate skip** registers
> NEITHER gate: it is not ready work, so there is nothing to record as ready
> and nothing for a 30-minute net to dispatch. A plan that takes §5.4's
> **delivery skip** (end of step 3) registers NEITHER gate on any row, and
> makes no `→ vetted` transition: its work has landed. On the `/vet-imp` row
> only, a session holding no withdraw door takes step 6's
> **no-withdraw-door skip** and registers no net either.
>
> **Why the record gate is skipped under `/vet-imp`.** Its predicate can only be
> satisfied while the unit is still at the vetted status AND no unmuted sibling
> is open on the unit. Step 6 registers the net on this same `work_unit_id`
> moments later, which pins the record gate `Open` as a sibling; and
> `/implement-plan` Step 0.5 transitions the unit to `in_progress` **before** it
> withdraws that net. So by the time the sibling clears, `status != ready_status`
> and the gate can never clear again — it fails **OPEN**, raising no
> `gate_unclearable_terminal` alert (that alert is verdict-scoped to
> `failed`/`misconfigured`), reaped by neither the orphan reconciler (whose
> `in_scope` excludes `unit_ready`) nor an `expires_at` (hardcoded `None` on the
> work-unit door), and invisible until the 7-day `stale_open` smell.
>
> The one escape is a sweep tick landing in the few seconds between step 5 and
> step 6. **Measured 2026-09-04 across 26 work units: won 18/25 times (72%), lost
> 6/25 (24%)** — 3 gates still rotting open on `status 'shipped'`, waiting for
> the since-retired Free fallback status, plus 4 withdrawn, 3 of which name this defect verbatim in
> their withdrawal reason. In the vet of the plan that fixed this, the race was
> won by **1.2 seconds**.
>
> **Under `/vet-imp` the record gate has no consumer anyway** — it advertises
> "ready, dispatchable work" for a plan the same chain is about to implement. So
> skipping it loses nothing and removes the coin-flip entirely. Standalone
> vetting, where the advertisement has a real consumer and the unit stays at its
> vetted status, is unchanged.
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
>
> Plan: `2026-09-04-vet-imp-leaks-an-unclearable-unit-ready-gate-every-run`.

> **DEFAULT — and on the `unit_ready` gate, UNCONDITIONAL: register it
> CONTINUATION-LESS — omit the
> continuation entirely: no `continuation` and no `continuation_prompt` (MCP
> `coord_register_gate`), and no `continuation_spawn` (HTTP `register-gate`).**
> All three spellings are the SAME knob (coord materializes both MCP fields into
> the DB's `continuation_spawn` and both spawn), and the default is **omission**
> — `continuation_spawn` NULL — *not* the typed `{"action":"notify_only"}`, which
> stores a payload and is a different DB state.
> The gate's durable record is always required — it is what keeps the ready plan
> visible instead of silently dropped. The *dispatching* continuation is
> the exception: charter rule 10 ("Finish to zero") makes a session finish its own
> follow-ups in-session, and when the follow-up already runs in THIS session a
> continuation makes coord ALSO queue a fresh runner-terminal session for
> it — a duplicate, parallel run of the same work (the exact concurrent-WIP clobber
> the coordination layer exists to prevent). So by default: still upsert the work
> unit, transition its status (per the registry step below — one `→ vetted`
> call, or REFUSED with the status unchanged), and — unless it was REFUSED —
> register the `unit_ready` gate for registry/dashboard visibility keyed on
> `vetted` (it auto-clears by predicate), but with NO continuation of any kind.
>
> ⚠️ **On the `unit_ready` gate this is not a default — it is UNCONDITIONAL
> WHEREVER that gate is registered at all, i.e. on the standalone arm
> (corrected 2026-08-30; scoped to the standalone arm 2026-09-04, since
> `/vet-imp` no longer registers the record gate — see the caller table above).**
> The ordering this section mandates
> makes a `unit_ready` gate **born cleared**, and a continuation on a born-cleared
> gate is not a safety net at all. `ready_verdict` is a bare
> `status != ready_status` compare, step 4 transitions the unit BEFORE step 5
> registers the gate keyed on `vetted` — so once the attestation lands,
> `status == ready_status` by construction — and a freshly-upserted unit has no open siblings. So the
> FIRST evaluation returns `Cleared`: the 10 s `run_gate_sweep` clears the gate
> and dispatches its continuation within ONE tick of registration.
> Measured 2026-08-26 (gate `87e8e72b`): dispatched, then
> `consumed_outcome: "spawned"` 509 ms later, while `/implement-plan`'s cancel
> arrived tens of minutes afterwards to a `409 already_consumed` — a redundant
> terminal on **every** completed `/vet-imp` run, not a residual case. coord now
> refuses that arming at the door (see the `continuation_dropped_born_cleared:`
> carve-out under step 7), so attaching one here is not merely pointless, it is
> dropped. The dispatching continuation goes on the SEPARATE net gate below.
>
> ⚠️ **That first clear is not the last word, and this blockquote used to say
> it was.** Until now it read *"`Cleared` is therefore the only reachable
> verdict from the first evaluation onward"* — which **step 7 of this same
> section contradicts**, and which is the premise #524 built a false
> retraction on before #527 reverted it. The sweep re-evaluates every tick
> against the siblings that exist by *then*, and step 6 registers the net gate
> on this same `work_unit_id` moments later, so the record gate goes back to
> `Open` behind it — *"…but 1 sibling gate(s) still open"* — until
> `/implement-plan` withdraws the net. The continuation argument above does not
> need the stronger claim: one tick is already enough for the dispatch to beat
> any cancel, which is the whole reason `unit_ready` is registered
> continuation-less. See step 7's `initial_verdict`-is-advisory note and,
> canonically, `_gate-registration` → "Registration warnings" → *What "born
> cleared" means*.
>
> ⚠️ **Precise scope of "goes back to `Open`": only a row still AT `open` can be
> re-pinned (measured 2026-09-04).** A row whose verdict has actually reached
> `cleared` is **terminal for the sweep** and a later sibling does not reopen it
> — gate `e5ece0e3-6b23-4487-a6de-e2dde4f4a6bd` stayed `cleared` across 4+ ticks
> with an open, unmuted `time_elapsed` sibling on the same unit. So the race
> between step 5 and step 6 has two ABSORBING outcomes, not a reversible one:
> win the tick and the record gate is safe forever; lose it and the gate is
> pinned, then stranded by `/implement-plan` Step 0.5's transition. That is
> exactly why the record gate is now skipped under `/vet-imp` (see the
> caller table at the top of this section) rather than left to a coin flip.
>
> **EXCEPTION — under `/vet-imp` the net gate is the ONLY gate: the vet→implement
> safety net (inversion 2026-07-28; re-shaped 2026-08-30; record gate dropped
> from this arm 2026-09-04).** When this vet runs as the first
> half of the `/vet-imp` chain, **skip the `unit_ready` record gate entirely**
> (see the caller table at the top of this section — its clearing window is
> closed by this very net plus `/implement-plan` Step 0.5's transition) and
> register **only** step 6's gate on
> the SAME `work_unit_id` under a **DISTINCT `phase_name`**
> (`"vet→implement safety net"`), carrying the dispatching `continuation_spawn`
> and this predicate:
>
> ```json
> {"kind": "time_elapsed", "duration_secs": 1800}
> ```
>
> Omit `since`: it defaults to registration time and coord self-containment-stamps
> it there, so the window is anchored to the moment of arming rather than to
> evaluation. The split is deliberate — do not "fix" it back into a continuation
> on `unit_ready`, and do not re-spell it `unit_status`.
> Under `/vet-imp`, the chain releases the plan reserve once step 8 reads this
> net's `gate_id` back (`/vet-imp` Step 3). `/vet-plan` itself never releases it,
> because its own reserve reads `renewed`.
>
> *Why the two gates are separate.* One gate was answering two different
> questions — *this plan is ready, dispatchable work* (a record, true the instant
> it is vetted) and *nobody has picked it up, so dispatch a session* (a wait,
> false the instant it is armed) — and could not satisfy either without breaking
> the other. Split, both hold: the record gate publishes immediately, the net
> stays genuinely unsatisfied for the whole window.
>
> *Why `time_elapsed` and NOT `unit_status: in_progress`.* `UnitStatusEvaluator`
> clears when the unit's status **equals** the predicate's value, and there is no
> negation anywhere in the predicate vocabulary. A net keyed on `in_progress`
> would therefore dispatch a fresh implementation session at exactly the moment
> implementation had already begun — the duplicate this split exists to remove,
> re-created with a longer fuse. `time_elapsed` needs nothing new, is a pure clock
> read, and states the real condition: *N seconds passed and nobody retired this
> net.*
>
> *Sizing the window.* **1800 s (30 min)** is the interim value. The floor is one
> 10 s `run_gate_sweep` tick, but the binding constraint is the real
> vet→IN PROGRESS latency — `/implement-plan` has to get through Step 0.45
> reconnaissance, the plan reserve and the first phase claim before it reaches its
> Step 0.5 stamp, which is minutes — and 1800 s is sized above that. Erring long
> costs latency on a genuinely stranded plan; erring short re-creates the
> every-run duplicate spawn with extra steps. Measure the latency across recent
> `/vet-imp` runs before changing the number.
>
> ⚠️ **The net gate BLOCKS the record gate until it CLEARS or is WITHDRAWN —
> cancelling its continuation is not enough, and muting it is not a retirement.**
> `open_sibling_gates` (`gates.rs:17290-17306`, qontinui-coord `089403222`)
> counts every gate on the same `work_unit_id` **across phase names** with
> `verdict = 'open' AND NOT muted`, excluding `unit_ready` predicates on that
> unit. The net is a `time_elapsed` gate on this unit, so it is a **blocking
> sibling** of the `unit_ready` record gate: while it is open, `unit_ready`
> evaluates `Open` with the reason *"…but 1 sibling gate(s) still open"* and
> stops publishing "ready, dispatchable work" for the whole window. And
> `cancel_continuation` writes only the `continuation_*` columns — **the verdict
> is untouched** — so a chain that cancels and walks away leaves the net gate
> open until its own 30-minute predicate clears, pinning `unit_ready` open with it
> for that whole window, delaying `unit_ready` from publishing the unit as ready
> by up to 30 minutes.
> `/implement-plan` Step 0.5
> therefore **withdraws** the net — `coord_withdraw_gate` `{gate_id, reason}`, or
> its HTTP twin, the bare device-authed `POST .../coord/gates/<id>/withdraw`
> `{reason}` (no `/agent/` infix exists for withdraw). `withdraw_gate_core`
> (`gates.rs:9131`) sets the terminal, non-clear, non-paging `withdrawn`
> verdict, cancels a dispatched-but-unconsumed continuation itself, and takes the
> row out of `open_siblings` and out of the open set in one call.
>
> **Mute is for noise, not retirement — a muted gate never clears.** This step
> used to be *cancel, then mute*. A mute un-pins the record gate exactly as a
> withdraw does (`open_sibling_gates` skips muted rows, and
> `all_unit_gates_cleared`, `work_unit_derive_worker.rs:1077-1095`, excludes
> muted and withdrawn alike), but a muted gate is still `verdict = 'open'` and
> `run_gate_sweep` (`gates.rs:20072`) skips it, so its predicate is never
> re-evaluated and the row sits in the open set forever (family A of plan
> `2026-09-27-gate-backlog-is-unretired-gates-not-slow-spawns`). Withdraw the NET gate only; **never withdraw the `unit_ready` record
> gate you still need cleared** — withdrawing the last counted gate leaves
> `all_unit_gates_cleared` with `total = 0`, vacuously not ready. (Under
> `/vet-imp` there is no record gate to unblock — that arm registers the net
> alone — so this governs the standalone arm, where the net clears on its own
> 30-minute predicate and the record gate clears behind it unless a later
> `/implement-plan` withdraws the net first.)
>
> *Why arming the net is safe.* `/implement-plan` **retires it when it stamps IN
> PROGRESS** (its Step 0.5): the withdraw above, optionally preceded by the
> pre-dispatch cancel `coord_cancel_continuation` `{gate_id, reason}` or its REST
> twin `POST $COORD_HTTP_URL/coord/gates/<gate_id>/agent/continuation-cancel` as
> a race optimisation. Because the net's predicate is genuinely unsatisfied for
> 30 minutes, the retirement lands **pre-dispatch**, which is the state Step 0.5
> documents and handles: a withdrawn gate never clears, so it never dispatches.
> The cancel is legal pre-dispatch too — `cancel_continuation` deliberately omits
> the `continuation_dispatched_at IS NOT NULL` guard, *"the pre-dispatch stamp is
> the whole point"*. Withdraw authorizes by registrant identity
> (`gates.rs::caller_is_registrant`), so when THIS vet and the
> implementing session run on different devices (or other not-the-registrant
> cases — MCP error or HTTP 403; `_gate-registration` → "Continuation cancel +
> refresh", point 2) the withdraw answers `NotRegistrant`; Step 0.5 then falls back to the cancel alone,
> never a mute (a cancelled net still clears on its own predicate, dispatching
> nothing; a muted one stays open forever — `coordination`
> `gate-lifecycle-end`), and names the gate id in its closeout.
>
> | window at the IN PROGRESS stamp | remedy from THIS session |
> |---|---|
> | pre-dispatch (`dispatched_at == null`) — **the expected state**, and the one the 30-minute net exists to produce | `coord_withdraw_gate` `{gate_id, reason}`, or `POST .../coord/gates/<id>/withdraw` `{reason}` — the withdrawn gate never clears, so it never dispatches, and it leaves the open set, unblocking the record gate. The pre-dispatch cancel may go first as a race optimisation |
> | post-dispatch, unconsumed (a net older than its window, or one registered by an older coord) | the same withdraw — it cancels the dispatched-but-unconsumed continuation itself |
> | already consumed | the spawn happened (the optional cancel answers `409 already_consumed`); report it, do not claim a clean takeover. **Still withdraw the gate** if it is open, or it pins `unit_ready` open |
>
> **This paragraph used to say the residual was unavoidable.** It said the cancel
> could not land from the session doing the work and that a redundant terminal
> "may still spawn" — because it named the OPERATOR route, which answers an agent
> `401 operator context missing; SSO required`. That belief cost a real spawn
> (gate `7902e457`, `continuation_consumed_outcome: "spawned"`, 2026-08-20,
> against a plan already stamped SHIPPED). Exercised end-to-end on the agent twin
> 2026-08-21, gate `336701f1`: dispatched 09:39:44Z, cancelled from the
> implementing session at its IN PROGRESS stamp, `200 {"cancelled":true}`.
>
> So the honest trade is now: a **silent** strand (old behaviour — plan rots
> unnoticed) has been exchanged for a net the completing chain retires itself,
> and — since the net is armed on a predicate that is false for 30 minutes rather
> than one that is already true — it no longer fires on chains that hold.
> Step 0.45 reconnaissance and the Step 0.6 claim conflict remain the second line
> of defence for a spawn that slips through — they are no longer the first.
>
> *Why the net is necessary at all.* The old continuation-less default disabled
> the safety net at exactly the moment it was needed. `/vet-imp` stalled after
> vetting repeatedly (diagnosed 2026-07-28, reproduced live): the plan got stamped
> VETTED, the gate cleared, and the chain ended without `/implement-plan` ever
> being invoked — leaving the plan **STRANDED**, vetted with nothing queued to
> pick it up. Standalone `/vet-plan` would have queued a dispatching
> continuation and self-healed; `/vet-imp` specifically opted out of it. The net
> restores that self-healing without paying for it on every completed run.
>
> Net effect: **a completed chain withdraws its own safety net; a dropped
> chain self-heals into a fresh, visible session 30 minutes later.**
>
> Follow step 2's `device_id` resolution and step 6's `continuation_spawn` shape
> below — including a populated `repos` — for the net gate. Standalone vetting
> uses the SAME net gate: nothing retires it there, so it fires at 30 minutes and
> dispatches the visible session that is the whole point of vetting standalone.
>
> **Attach a continuation only when the follow-up will outlive this session**
> — "finish to zero" is intent, and intent cannot survive exogenous session death:
> (1) the follow-up can only run after the watched event (a session never stays
> alive to wait — operator decision 2026-10-17 retired the ≲2h keep-alive arm of
> `dependency-wait-and-resume` — so every such wait outlives it); (2) vetting **STANDALONE**, where no
> implementation follows this session and the dispatch into a visible session is
> the whole point — **or vetting under `/vet-imp`, per the exception above,
> where the continuation is the net under a chain that may drop and
> `/implement-plan` Step 0.5 withdraws it when the chain holds**. In
> BOTH cases the continuation rides the step-6 `time_elapsed` net gate, never
> the `unit_ready` record gate;
> (3) `operator_approval` / genuine human-decision gates, which
> are unbounded in time (sensitive subject matter changes nothing here:
> `_gate-registration` → "Sensitive-work rule"); (4) cross-session
> dependency chains whose follow-up belongs to a different work unit or device.
> **(3) and (4) do not arise in §5.4 by construction** — this section registers a
> `unit_ready` record gate (and, at most, one `time_elapsed` net gate beside it) on
> THIS plan's own work unit, and `operator_approval` is both
> the wrong model here (a work queue is not a human decision) and 403-rejected on
> the device-authed `register-gate` door.
>
> ⚠️ **(1) and (2) are not a decision either — and this paragraph used to say they
> were (corrected 2026-09-03).** It read *"In §5.4, decide between (1) and (2)
> only"*, leaving a residue where the net was skipped because *"this session is
> carrying the work to completion and the wait is inside rule 10's window"*.
> **That residue is deleted, because it is undecidable at vet time by
> construction.** Whether this session survives to carry the work to completion is
> precisely what the net insures against, so conditioning the net on it asks the
> vetting session to predict its own death — and a session that could predict that
> would not need the net. Case (2) already covers BOTH standalone vetting and
> `/vet-imp`, which between them are every way `/vet-plan` is ever invoked. So the
> net gate is **UNCONDITIONAL in §5.4**, with named skips only, and each is a
> fact you can READ rather than a future you must guess: **no `device_id`
> resolves** (step 2), leaving a `continuation_spawn` with no target; a fresh
> delivery read after step 3 reads **arm 1** (the delivery skip),
> so there is no work left to dispatch; or the plan
> is **held behind an open, armed trigger gate** (step 6's hold-gate skip), so
> the plan already has a net keyed on its real trigger; or — **under `/vet-imp`
> only** — this session holds **no withdraw door** (step 6's
> no-withdraw-door skip), so the net could never be retired and would be a
> guaranteed redundant spawn. The
> `unit_ready` record gate is registered either way on the standalone arm and
> is continuation-less either way.
>
> *What the conditional actually cost, measured 2026-09-03.* Of the 7 `unit_ready`
> record gates registered tenant-wide that day, **6 had no net gate beside them at
> all** — no row under any phase name on the same `work_unit_id` — and the 7th
> (gate `2e3e3165`) carried a hand-invented `phase_name`
> (`"vet→implement handoff net (time_elapsed 2h; …"`) and a 2h window instead of
> the mandated spelling and 1800 s. So the 2026-07-28 inversion was inert on ~6/7
> of runs, and unaddressable-by-anchor on the remainder. The 6 raised no signal
> at all, because a lone cleared `unit_ready` gate with no siblings is
> indistinguishable from a healthy one — nothing alerts, and the vetting session
> reports success. That is why step 6 is now unconditional, why its literals are
> copyable rather than prose, and why step 8 reads both gates back.
>
> Sessions also die exogenously (usage limit, crash, reboot) — if you are
> *stopping* incomplete-because-WAITING, that is `/blocked`'s session-close
> protocol and it takes a continuation. (Canonical: `_gate-registration` →
> "Continuation policy".)
>
> **Verify the spawn path before relying on it.** `continuation_spawn` dispatch had
> a verified failure on this device (`spawn_failed: Failed to spawn shell:
> CreateProcessW ...` from a `%TEMP%\qontinui-identity-<uuid>\claude` shim path,
> 2026-07-16, both gates of the pr-failing-check-details plan). Not asserted fixed
> or still live — verify. If the spawn IS your recovery path, read the gate's
> `continuation_consumed_outcome` rather than assuming a `consumed` continuation ran.

Register exactly once per VETTED stamp (refresh, don't duplicate):

> **Agent sessions: use the device-authed work-unit door.** A vetting agent holds
> a coord **device JWT** (carrying `tenant_id`) but **no `OperatorContext`**. The
> work-unit **write** routes live on coord's `require_jwt` sub-router, so a
> device JWT resolves `tenant_id` server-side and CAN upsert + register — the old
> operator-only `/coord/plans/*` wall (which 403'd a vetting agent and silently
> broke §5.4 auto-dispatch) is gone. Registration is now **TWO calls** — upsert
> then register-gate — because `register-gate` does NOT upsert (it 404s
> `work_unit_not_found` if the slug is absent). Prefer, in order: (1) MCP
> `coord_register_gate` (now usable from a device session — it can upsert the work
> unit then register, both over the `/coord-mcp` proxy); (2) the **direct
> device-authed HTTP** routes when a raw device JWT is held:
> `POST $COORD_HTTP_URL/coord/work-units/upsert {slug,title?}` → capture
> `work_unit_id`, then
> `POST $COORD_HTTP_URL/coord/work-units/<plan stem>/register-gate`; (3) the
> acting-user-service token (`coord-acting-bearer.sh`) on the same two routes if no
> device identity is available. The legacy operator-only `/coord/plans/upsert` +
> `/coord/gates/register` are removed (coord P4) — do not use them.
> (`2026-06-15-coord-device-authed-plan-ready-gate-registration`, generalized to
> work units.)
>
> **Reads are on the `agent-` paths, not the write paths.**
> `GET /coord/work-units/<slug>` and `GET /coord/gates` are the operator
> dashboard's `TenantId`-tier routes and answer a device JWT with **403
> `tenant_not_resolved`**. The device-authed read doors are
> `GET $COORD_HTTP_URL/coord/agent-work-units/<slug>` (returns `{work_unit,
> recent_history, citations}`) and `GET $COORD_HTTP_URL/coord/agent-gates`
> (same query params as the operator gates list, incl. `work_unit_id` and
> `phase_name`). `/coord/agent-gates` is the **read** door; the gate **writes**
> have their own device-authed routes under an `/agent/` **INFIX** —
> `POST /coord/gates/:gate_id/agent/{reject,reopen,mute,unmute,snooze,
> continuation-cancel,force-clear,audience,repoint,correct}` (`repoint` and
> `correct` are agent-only, with no operator twin). Note the two spellings: `agent-`
> PREFIX for reads, `/agent/` INFIX for writes. `attest` **and `withdraw`** are
> device-authed on their BARE paths (no twin exists, and there is no operator
> withdraw route at all). `continuation-consumed` / `continuation-deferred` are
> unauthenticated — the runner's delivery-ack loop, out of your scope but not out
> of reach, save for the one arm where a session spawned AS a continuation posts
> its own `work_completed` / `work_abandoned` (canonical: `_gate-registration`).
> **`approve` is the only genuinely operator-only gate verb.**

1. **Upsert the work unit and capture `work_unit_id`.**
   `POST $COORD_HTTP_URL/coord/work-units/upsert` with
   `{ "slug": "<plan stem>", "title": "<plan H1>" }` (idempotent on slug; the stem
   is the filename without `.md`/path, the same `<plan-stem>` Step 0 used) →
   returns `{ "work_unit_id": "<uuid>", … }`. This is the **mandatory FIRST call**:
   the device-authed `register-gate` endpoint in step 4 does NOT upsert (it 404s if
   the slug is absent). The captured `work_unit_id` UUID anchors the gate AND is
   what the `unit_ready` predicate carries.
   **Omit `metadata` on this upsert — that is safe; sending it is not.** Since
   coord `9368af3d` an upsert that OMITS `metadata` (or sends JSON `null`)
   leaves the stored object byte-identical (plan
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
   `is_vet_transition` / `vet_work_needed` key retirement on an actual
   transition into `vetted`, so a manifest-less metadata-only or same-status
   upsert keeps the live generation; a transition into `vetted`, or ANY
   submitted manifest — including an explicit empty `[]`, on any status —
   retires the prior generation).
   With the UUID in hand, record it where the WIP-custody Stop hook reads it —
   this is the only lifecycle step that holds a real one, so without this the
   custody record's `work_unit_id` stays `null` for every worktree:
   `bash qontinui-claude-config/scripts/custody-intent-write.sh <this worktree>
   work_unit_id=<uuid> plan_slug=<plan stem>`. It merges rather than replaces,
   so it will not erase the `plan_slug` / `intent` `/preflight` Step 5 wrote, and
   it exits 0 on every path.
   **Then declare the plan's phases on the unit, best-effort:**
   `bash <workspace-root>/qontinui-claude-config/scripts/declare-plan-phases.sh <plan stem> <plan file>`.
   This upsert carries no `metadata`, and on a multi-bound device no scanner
   writes `phases` either, so without it `coord_work_unit_attest_phase` refuses
   every phase ("no established phase declaration"). The script skips a
   plan-backed unit, patches only on a difference, refuses any declaration that
   drops a phase coord has established (a narrowing is patched by hand), and
   bounds its own run time; its header is the contract. Quote its one verdict
   line in the vet report and continue whatever it says: it never blocks the vet.
   Until the runner ships `qontinui-pr plan-phase-declaration` (that plan's
   Phase 1), the verdict is `UNKNOWN` on every box: expected, not a fault.
   `/implement-plan` Step 0.5 runs the same script.
2. **Always: resolve the operator's `device_id` DYNAMICALLY** (never hardcode a
   UUID): env `QONTINUI_MACHINE_ID` first, else read `~/.qontinui/machine.json`
   and parse `"device_id"` (fall back to `"machine_id"` if present).
   This step is **unconditional**, because step 6 is — see the correction in the
   exception blockquote above. If neither source yields a UUID, that is one of the
   named cases where the net gate is skipped (the others are the delivery skip
   at the end of step 3, step 6's hold-gate skip and step 6's no-withdraw-door
   skip): a `continuation_spawn` has no target without it. Then still register
   the `unit_ready` record gate (per step 5's conditions, which exclude a held
   plan), and **say in your report that the net was skipped because no `device_id`
   resolved**, naming both sources you tried. A skipped net that goes unreported
   is the silent strand this whole section exists to prevent.
3. **Check for existing gates** anchored to this work unit
   (`GET $COORD_HTTP_URL/coord/agent-gates?work_unit_id=<id>` — find the OPEN
   `unit_ready` record gate for this plan, and any OPEN net gate beside it). If
   one exists, **refresh** it rather than creating a duplicate. **Before
   refreshing, retire the prior net gate** so the old queued runner-terminal spawn
   does not fire alongside the new one: for any OPEN **prior net** row in that GET — an
   armed `time_elapsed` gate under `phase_name` `vet→implement safety net` (or
   under a non-canonical name, per step 8, but
   never a gate whose `phase_name` begins `repo_intake hold`: `/implement-plan`
   Step 0.47's hold falls back to a 24 h `time_elapsed` gate on that anchor (its
   step 3: coord does not serve the `repo_intake` kind, or a registration is
   dropped), an armed timer under a non-canonical name that is the held plan's
   trigger) — carrying a
   `continuation_spawn` that is not yet consumed or cancelled — **pre-dispatch
   rows included**, which under the 30-minute net is the usual state — **withdraw
   it**: `coord_withdraw_gate` `{gate_id, reason}`, or its HTTP twin, the bare
   device-authed `POST $COORD_HTTP_URL/coord/gates/:gate_id/withdraw`
   `{reason:"refreshed — superseded by re-registration"}` (no `/agent/` infix
   exists for withdraw). One call sets the terminal `withdrawn` verdict, cancels a
   dispatched-but-unconsumed continuation itself, and takes the stale net out of
   the open set, so it stops blocking the fresh record gate as an open sibling.
   **Do not mute it instead** — a muted gate stays open forever (mute is for
   noise, not retirement). The pre-dispatch cancel,
   `POST $COORD_HTTP_URL/coord/gates/:gate_id/agent/continuation-cancel` (the
   device-authed `/agent/` **infix** twin of `coord_cancel_continuation`), may
   precede the withdraw as a race optimisation; it is legal pre-dispatch.
   If the withdraw answers `NotRegistrant` (not the registrant — MCP error or HTTP 403; causes: `_gate-registration` → "Continuation cancel + refresh", point 2),
   fall back to that cancel alone — never a mute — on the same gate (one that can
   never clear takes that same point 2's never-clear arm), and name
   the gate id in this session's closeout. The device
   session does the whole loop itself: `/coord/agent-gates` discovers the row.
   `cancelled_by` derives from the JWT and is not a body field. (The unprefixed
   cancel route is the operator's and answers an agent 401.) Never withdraw
   the `unit_ready` record gate you are refreshing — refresh it.
   Best-effort: a 409 `already_consumed` on the cancel = a spawn already happened
   (report it, don't pretend the cancel landed; still withdraw).
   (canonical spec: `_gate-registration` → "Continuation cancel + refresh".)

   **Evaluate step 6's hold-gate skip from THIS read, BEFORE any retirement — and
   never cancel, mute or withdraw a hold gate.** When the skip applies and this read also
   finds an OPEN `unit_ready` record gate left by an earlier standalone vet,
   withdraw it (`coord_withdraw_gate`): it publishes the held plan as ready
   work, and withdrawal only un-pins a unit that is not meant to be ready.
   Report the withdrawn `gate_id`. A gate that holds this plan behind its
   trigger carries an armed continuation BY DESIGN; it is the plan's real net.
   Withdrawing, cancelling or muting it here would leave the plan with no trigger, and a
   later re-read would then register a 30-minute net onto forbidden work.
   **The delivery skip — evaluate it HERE, after this step's retirements and
   before step 4.** RE-ISSUE `coord_work_unit_list_citations(<plan-stem>)` and
   read `.delivery` through Step 0.25's arm table, in its order (4, 3, 2, 1, 5,
   then 6) and with every arm-1 conjunct. The key is this FRESH read, never
   Step 0.25's capture: a capture that read arm 1 STOPped the run at Step 0.25
   and never reaches §5.4, so only a plan that landed (or became readable as
   landed) after the capture can take this skip. If it now reads **arm 1**,
   **skip steps 4, 5 and 6** — no `→ vetted` transition, no record gate, no net:
   a vet→implement net would dispatch an implement session onto delivered work.
   Like the hold-gate skip, withdraw any OPEN `unit_ready` record gate an
   earlier standalone vet left on the unit (`coord_withdraw_gate`; it would
   publish delivered work as ready) and report its `gate_id`; step 8 then
   asserts ZERO open rows. Write `delivery skip: landed mid-vet (<PR
   list>)` into the stamp's `Checks:` line and re-land it with §5's
   `land-plan-stamp.sh` (`--based-on` the blob §5's own `LANDED` line
   printed; when §5 answered `PROPOSED`, the `git hash-object --no-filters` of the file §5
   proposed — exit 7 then means that PR has not landed yet), message `docs: stamp <plan-stem> VETTED (delivery
   skip)` (§5 already published the stamp), and report `NO NET (delivered: <PR
   list>) — closeout owed`. Any other arm, UNKNOWN included, is not the skip:
   continue to step 4. (`/vet-imp` Step 3's arm-1 STOP withdraws a net
   registered before the plan landed.)
4. **Set the work unit's registry status — UNCONDITIONALLY, on BOTH arms, and
   under the hold-gate skip too** (only the delivery skip above skips it). A held plan still ATTEMPTS the vetted
   transition (a refusal leaves the status unchanged, exactly as for any plan): the runner's plan adapter re-derives the status from the file's
   `VETTED` stamp and would revert any other word, and the unit cannot derive
   `ready` while the hold gate is open (it is a counted gate, so
   `total != cleared`). Once the hold gate clears it CAN derive `ready` — that
   is intended, and `/implement-plan` Step 0.45's all-cleared arm still defers
   to an owed re-vet continuation. The hold lives in the gate, not the status. This
   is the "Set the work unit's registry status" block below
   (read current → ONE `→ vetted` call carrying the `independence` declaration
   and the manifest → on refusal, status unchanged and the attestation OWED); do
   it here, before registering, and carry its outcome into step 5. It is
   written out after this list only because it is long.

   ⚠️ **Do NOT skip this because step 5 is skipped.** It reads as "the
   prerequisite for step 5's `ready_status`" and it is — but that is not its only
   consumer: `unit_status` gates and the dashboards read this column too.
   (`/implement-plan` Step 0.5 carries no `from_status` guard on its
   `→ in_progress` transition, so it is not one of them.) A REFUSED attestation
   leaves the status unchanged BY DESIGN — that is the arm below, not a skipped
   step. What this warning forbids is never attempting the transition at all.
   The attempt is unconditional — except under the delivery skip (end of step
   3), which skips steps 4–6 together; only step 5's gate is caller-scoped.
5. **Register the RECORD gate — STANDALONE VETS ONLY, and never under step 6's
   hold-gate skip** (a held plan is not ready work; a record gate would publish
   it as ready). **Under `/vet-imp`, SKIP
   this step entirely** and go straight to step 6; say in your report that the
   record gate was deliberately not registered, per the caller table at the top
   of this section. (Skipping it is the fix for a gate that is unclearable ~24%
   of the time under this caller; it is not a degraded path and needs no
   fallback.) **Also SKIP it when step 4 ended on the REFUSED arm**: a gate keyed
   on `vetted` over a unit that stays `""`/`draft`, and that `/implement-plan`
   later moves to `in_progress`, can never clear — nothing on that path writes
   `→ vetted` — and it pins open exactly as the warning below describes. Report
   instead: *record gate not registered — attestation OWED, see coord's auto-registered `attestation:vetted` gate <id> (none for `owner_unresolved` / `attester_unresolved`)*. When you DO register it —
   via the transport cascade in the blockquote above (the work unit
   was already upserted in step 1, so `register-gate` will find it): prefer MCP
   `coord_register_gate`; when a raw device JWT is held, the direct device-authed
   `POST $COORD_HTTP_URL/coord/work-units/<plan stem>/register-gate` (resolves
   tenant from the device JWT; body `{predicate, phase_name (required),
   continuation_spawn?, clearance_audience?, gate_class?}` — `slug` comes from the path, the
   predicate carries the `work_unit_id` UUID from step 1). `register-gate` does NOT
   upsert — if step 1 was skipped it 404s `work_unit_not_found`. The acting-user
   token works on the same route when no device identity is held. The legacy
   operator-only `/coord/plans/upsert` + `/coord/gates/register` are removed (coord
   P4) — do not fall back to them.
   - **Predicate:** `{"kind": "unit_ready", "work_unit_id": "<uuid from step 1>", "ready_status": "vetted"}`
     — coord auto-clears it when the work unit's `status` column reaches
     `ready_status` AND every other gate anchored to this unit is cleared. (The
     `register-gate` endpoint accepts any **predicate-cleared** kind; only
     `operator_approval` — a human decision — is rejected 403, so it can never
     become a work-queue-as-decision fallback.)

     > ⚠️ **Do the registry transition FIRST, then register the gate keyed on
     > `vetted`.** `ready_status` is compared by exact `!=` against
     > `coord.work_units.status`, so a gate keyed on a status the unit will never
     > reach pins open forever — and it fails **OPEN**, not `failed`, so no
     > `gate_unclearable_terminal` alert fires and nothing surfaces it until the
     > ~7-day stale-open sweep.
     >
     > That is what a hardcoded `ready_status: "vetted"` used to do here, before a
     > vet could carry an `independence` declaration. `vetted` is an **Attested**
     > status: without a declaration coord refuses it unless the attester's actor
     > key differs from the unit's recorded owner, and step 1's upsert makes THIS
     > session the owner (ownership is claimed by the first non-attesting write —
     > creation counts, even with no `status` field). So the session that
     > registers the gate was the one actor barred from satisfying it. §5.4 Step
     > B's declaration removes that bar, and that is why `vetted` is now the only
     > key.
     >
     > Ordering the transition first makes the outcome observed, not guessed. When
     > the attestation lands, the gate is born cleared. When it is REFUSED, the
     > status is unchanged and the attestation is OWED — and the record gate is
     > NOT registered (step 5's REFUSED skip): keyed on `vetted` it would pin open
     > forever, because the unit moves on to `in_progress` without ever passing
     > through `vetted`. The owed attestation's record is coord's own
     > `attestation:vetted` gate. Never key it on the unchanged status: on a
     > fresh unit that is `""`, and a `ready_status: ""` gate clears at once,
     > which is the false green Step A forbids. Never key it on a status coord
     > does not recognise either: the old Free fallback status is retired, and a
     > coord carrying the change that retired it refuses the write. Never
     > `in_progress` — that is what `/implement-plan` Step 0.5 writes, and reusing
     > it makes "vetted, waiting to start" and "already being implemented"
     > indistinguishable. (Step A's skip arm, which keys on an already-past status
     > it READ, is the one exception.)
   - **Anchor:** the plan (work unit). The `work_unit_id` comes from the step-1
     upsert; pass `phase_name` (the plan title, or a synthetic label like
     `"vet→implement handoff"` for a whole-plan gate — `phase_name` is **required**,
     since coord's anchor is `work_unit_id` + `phase_name` together).
   - **`continuation_spawn` — OMIT IT on this gate, ALWAYS.** The `unit_ready`
     record gate is continuation-less unconditionally: this whole field absent on
     the HTTP body, and no `continuation` / `continuation_prompt` on the MCP tool
     either — all three are the same knob, and this gate is born cleared, so coord
     drops any continuation armed on it (step 7's
     `continuation_dropped_born_cleared:` carve-out). *Born cleared = the
     predicate held at the DOOR; the row is still born `open`, and step 6's net
     pins it back `Open` until the net clears or is withdrawn.* When an exception DOES apply
     (most often: vetting standalone, **vetting under `/vet-imp`** — see the
     exception above — or a follow-up that waits on an event), the
     continuation goes on the SEPARATE net gate in step 6, targeting the
     operator's device with a **visible** session —
     ```json
     {
       "target_device_id": "<device_id from step 2>",
       "presentation": "terminal",
       "initial_prompt": "run /implement-plan <absolute path to the plan file>\n\nPlan: <plan-stem>\nWhy: <≤2 sentences from the plan's §Why>\nResource-keys: <keys a peer's coord_recent_findings would match>\nTried: this session vetted the plan and did NOT implement it",
       "repos": ["<the plan's repo slug(s) — see below>"]
     }
     ```
     **The trailing block after the blank line is the BRIEF, and it is not
     optional.** This is the untagged `continuation_spawn` shape, which has no
     `hint` field, so the brief goes into `initial_prompt` itself — coord would
     have produced the same text from a typed continuation's `hint`, plus a
     closing `/unattended` line it never adds to a legacy prompt. Without
     it the spawned session gets `run /implement-plan <path>` and only what
     coord's dispatch-time brief adds: it opens on a plan it has never read,
     with no idea why it was dispatched instead of the vetting session finishing
     the work. Six labelled lines
     (`Plan`/`Why`/`PR`/`Blocked`/`Resource-keys`/`Tried`), **references before
     bodies**, **≤2000 characters** — nothing enforces that cap and nothing
     truncates for you, so cut prose rather than references and end a cut brief
     with `[hint truncated at 2000 chars -- full context: <plan-stem>]`. Here
     `PR:` and `Blocked:` usually have no value yet (no PR exists at vet time) —
     omit those lines rather than writing `unknown`. **Do not add a
     `continuation_prompt` key inside this object** — it is INERT there, not a
     competing prompt field. Verified on coord `origin/main`
     (`crates/coord/src/gates.rs`): an untagged `continuation_spawn` takes the
     legacy branch of `ParsedContinuation::from_value`, which reads
     `initial_prompt` and nothing else and hardcodes `hint: None`; the only
     `continuation_prompt` coord knows is a SIBLING argument of the
     `coord_register_gate` MCP tool (`mcp/tools.rs`), never a key within the
     spawn object. One that sits here is silently ignored, so keeping it "in
     sync" maintains a dead key and invites the reader to believe the brief is
     carried twice. (Canonical:
     `_gate-registration` → "The brief — a continuation with no `hint` is a fresh
     agent with no context" — keep copies in sync.)
     `presentation: "terminal"` (coord PR #356) opens a VISIBLE terminal window on
     the target device running the `claude` CLI with the prompt as argv — the
     operator sees it and can interrupt (that is the point of a visible
     continuation, per the visible-gate-continuations plan).
     **Expand the plan path before you register it** — write the resolved absolute
     path, not the literal `$QONTINUI_PLANS_DIR`. The continuation runs later, in a
     shell on the target device, whose environment you cannot count on matching yours.
     **Populate `repos` with the plan's declared repo(s)** (from the plan's
     `**Repo(s):**` line, or the repos the plan touches) — do NOT leave it `[]`.
     An empty `repos` makes `acquire_continuation_workdir` skip worktree
     allocation and drop the continuation's terminal cwd onto the shared
     workspace root, uncoordinated — the exact concurrent-WIP clobber the
     coordination layer exists to prevent. With `repos` set, the runner
     provisions an isolated `.agent-worktrees/<id>/<repo>` worktree (the first
     repo) as the cwd, so the session edits a per-session worktree under a
     `kind=worktree` claim from the first tick. If the plan genuinely touches no
     repo (a pure-investigation plan), `[]` is acceptable.
   - **`clearance_audience`:** `unit_ready` auto-clears by predicate, so audience
     is moot for *clearing*; register consistently with the model (default
     `operator`) — the typed predicate, not a human, is what clears it.
   - **`gate_class`:** the body shape above accepts it. A routine `unit_ready`
     gate is `routine-review`, or omit it — omitting is safe and never a
     loophole. Full vocabulary and the "when to classify" rule: the `gate_class`
     bullet in the flagged-items section below, canonical
     `_gate-registration` → "`gate_class`".
6. **Register the SAFETY-NET gate — a SECOND gate, ALWAYS** (the exceptions are
   facts you READ rather than futures you guess: step 2's — no `device_id`
   resolved, so a `continuation_spawn` has no target — the **delivery skip**
   (end of step 3; it skips this step together with steps 4 and 5), the
   **hold-gate skip** defined just below, and — **under `/vet-imp` only** — the
   **no-withdraw-door skip** defined after it). This step is **not** otherwise
   conditional on which skill invoked
   the vet: `/vet-imp` and standalone vetting both take it, and between them that
   is every invocation. Same door and same transport cascade as step 5, same work
   unit, **different `phase_name`**.

   **The hold-gate skip — a plan whose remaining work is DELIBERATELY held.** Some
   vetted plans are not ready work at all: the vet's own verdict defers every
   remaining phase until an observable trigger fires (a measurement-first plan
   whose Phase 1 returned DEFER, with the re-measure trigger registered as a
   gate). The net's premise — *"vetted means dispatchable; if nobody picks it up
   in 30 minutes, dispatch a session"* — is false for such a plan, and arming it
   **manufactures** the wrong work: `/implement-plan` correctly stands down
   without stamping IN PROGRESS, so nothing retires the net, and 30
   minutes later it spawns a visible terminal to implement phases the plan
   forbids implementing. (`/implement-plan` stands down on a held plan at its
   Step 0.45 check 1, so it never stamps IN PROGRESS and never retires the net.) Skip the net — register nothing in this step — when
   **all three** hold, each read rather than assumed:
   - **The plan's status block defers ALL remaining phases behind one or more
     named gates** — it cites each `gate_id` and says not to implement until it
     clears. A plan with ANY phase that is dispatchable now does not qualify:
     that phase is ready work and the net covers it. This vet writes that block,
     so it is the weakest of the three; the next two are what make the skip a
     READ fact, and EVERY cited gate must pass both.
   - **A read of this `work_unit_id`'s gates returned that gate, and it is
     OPEN** — not cleared, failed, misconfigured, muted or withdrawn. Use step
     3's read, **re-issued if this vet registered the trigger gate itself** (a
     read taken before the registration cannot contain it). A cited gate you did
     not find is not a hold; register the net. A hold gate anchored by claim
     (`claim_kind` + `resource_key`) never appears in this read, so the skip does
     not apply to it — register the net.
   - **That gate's continuation is ARMED to come back to this plan** —
     `armed && will_dispatch` on the row (`has_continuation` on
     `coord_gate_inspect`), dispatching `/vet-imp` or `/implement-plan` on it.
     This is what makes skipping safe: the plan already has a net, and it is
     keyed on the real trigger instead of on a 30-minute clock.

   **Every case that fails these conjuncts is answered with a net, and that is
   safe by design:** a cited gate not found (including a claim-anchored one,
   invisible to a `work_unit_id` read), open but unarmed, or armed toward some
   other target. The session the net dispatches reaches `/implement-plan` Step
   0.45 check 1, which STOPS on any cited hold gate that is still open, armed or
   not, and ASKS (Abort / Proceed anyway) on one it cannot find or read. The
   cost is one wasted session, never a silent wrong implementation. The two
   rules differ on purpose: skipping the net needs proof the plan already has a
   working trigger; refusing to implement needs only that a cited hold is live.

   Say in your report that the net was skipped **because the plan is held
   behind gate `<gate_id>`**, quote that gate's verdict and `will_dispatch` as
   read, and step 8 then asserts the net is **absent** rather than present. Do
   NOT use this skip to avoid a net on work you merely expect to defer; the
   trigger must already be a registered, armed gate. And the converse: when a re-vet
   (typically the one the hold gate's own continuation dispatched) concludes
   PROCEED, rewrite the status block so it NO LONGER defers behind that gate,
   and keep the lifted hold's trail in its `History:` line (`Held <date> behind
   <trigger>; gate <id> cleared.`), as `/implement-plan` Step 0.5 does —
   a stamp that still says "do not implement until gate X clears" makes
   `/implement-plan` Step 0.45 stop on the chain's own implement half. Measured 2026-09-26 on
   `2026-08-07-web-memory-records-quota-incremental-counter` (DEFER behind
   `metric_threshold` gate `92009421`, `run_skill /vet-imp` armed) — coord
   finding `e0014717`.

   **The no-withdraw-door skip — under `/vet-imp` only, a net this session could
   never retire.** Under `/vet-imp` the net exists to be WITHDRAWN by this same
   session at `/implement-plan` Step 0.5. A session that can register it but not
   withdraw it arms a guaranteed redundant spawn: the net fires 30 minutes after
   registration however quickly the chain reaches IN PROGRESS. Measured
   2026-10-11, gate `59de8093`: a bootstrap-only session registered the net,
   stamped IN PROGRESS 12 minutes later, held no withdraw door, and the net
   dispatched a second session onto the plan on another device (plan
   `2026-10-12-a-bootstrap-only-session-arms-a-vet-to-implement-net-it-cannot-withdraw`).
   - **The withdraw doors are exactly `/gate`'s Withdraw cascade:** native
     `coord_withdraw_gate`; a live proxy nonce over `/gate`'s loopback-proxy JSON-RPC rung
     (including residual (a)'s in-process nonce mint); a device JWT, on
     `$COORD_HTTP_URL/mcp` or the bare `POST /coord/gates/<id>/withdraw` (from
     `$COORD_DEVICE_JWT`, the static file, or residual (b)'s runner mint).
   - **Two rungs register but cannot withdraw:** `/gate`'s bootstrap-credential rung
     ("ATTEST and WITHDRAW are not on this rung") and its
     residual (c)'s acting bearer ("register-scoped and does NOT carry
     withdraw"). Neither is a withdraw door.
   - **ESTABLISH the door by a read — never by tool visibility.** A tool list is a
     boot cache: in the incident the native coord tools were a service-token
     proxy carrying no withdraw tool. Read the door that carried THIS run's own
     earlier §5.4 writes (step 1's upsert, step 4's transition — `/gate` and
     `/coord-revive` both name the transport that answered). A step 3
     prior-net withdraw that came back `withdrawn` IS that read. If the
     door was the bootstrap-credential rung, there is **no** withdraw door: it
     is the cascade's last rung, so every withdraw-capable rung above it had
     already failed. If it was residual (c) (the acting bearer), that does
     NOT follow — `/gate`'s generic-remote-MCP rung, which comes after it,
     reads two static device-JWT sources (`$COORD_DEVICE_JWT`,
     `~/.qontinui/coord-device-jwt`) nothing earlier read — so probe those
     with the device-JWT control read before concluding there is none.
     Otherwise confirm with ONE read over that door —
     `coord-revive.sh tools` listing `coord_withdraw_gate`, or the device-JWT
     control read answering `200` (`/coord-revive` LIVE at L1, L2 or L4 — L4
     being a device JWT or a minted proxy nonce — and NOT L3, which is the
     acting bearer, nor L5 `PARTIAL_BOOTSTRAP`). A probe you could not make is UNKNOWN, and UNKNOWN
     means **no net** [policy: `verification-and-evidence`
     `unknown-must-not-render-as-a-default`].
   - **With no withdraw door, register NO net** and report
     `NO NET (no withdraw door: <the doors probed, and what each answered>)`.
     Step 8 then asserts the net is absent. The record-gate rules are
     unchanged (under `/vet-imp` there is none). The other withdrawals §5.4
     makes will have failed for the same reason — step 3's prior-net
     retirement and the hold skip's record-gate withdrawal, both of which
     run before this step — so report each such `gate_id` as
     **unretired**, never as retired.
   - **What recovers a dropped chain then:** nothing coord dispatches. A chain
     that dies after vetting leaves a `VETTED` stamp, and `/vet-imp-sweep`
     (which reads the stamp) is what picks it up. That is the accepted trade: an
     occasional stranded plan the sweep recovers beats a guaranteed wasted
     session on every bootstrap-only run.
   - **A standalone vet keeps the net whatever its doors.** Standalone, nothing
     retires the net by design and its firing IS the intended dispatch, so the
     withdraw door is irrelevant there. Never apply this skip outside
     `/vet-imp`.

   **Copy these two literals verbatim — do not paraphrase either.** They are a
   wire contract with `/implement-plan`, not description:

   ```
   phase_name: vet→implement safety net
   predicate:  {"kind": "time_elapsed", "duration_secs": 1800}
   ```

   - **Predicate:** exactly the JSON above — omit
     `since`; coord self-containment-stamps it at registration, so the 30-minute
     window is anchored to the moment of arming. Do not key this gate on
     `unit_status`: it clears on EQUALITY, so an `in_progress` net dispatches a
     fresh implementation session exactly when implementation has begun. Do not
     substitute your own `duration_secs`: `/vet-plan`, `_gate-registration` and
     `/implement-plan` all state 1800, and the sizing argument for it is in the
     exception blockquote above. Change it in all three or in none.
   - **Anchor:** the same `work_unit_id` from step 1, with
     `phase_name: "vet→implement safety net"` — **that exact string**, arrow and
     all. Two separate reasons, and it is worth being precise about which is
     which:
     - It MUST differ from the record gate's `phase_name`. coord's anchor is
       `work_unit_id` + `phase_name` together, so a colliding pair **refreshes
       the record gate** instead of adding a second one, and you end up back with
       one gate answering two questions. This one is a correctness constraint.
     - It must be the CANONICAL string because `phase_name` is the half of the
       anchor every by-anchor read is keyed on —
       `GET /coord/agent-gates?work_unit_id=…&phase_name=…`
       [policy: `coordination` `gate-read-back`], step 8's read-back below, and
       any peer or sweep looking for this plan's net. A net under an invented
       spelling is **findable only by scanning**, not addressable.
       Measured: gate `2e3e3165` (2026-09-03) went in as
       `"vet→implement handoff net (time_elapsed 2h; …"` (truncated here) with a
       2h window, and had to be withdrawn by hand.

     > **What a divergent `phase_name` does NOT do — stated because the obvious
     > guess is wrong.** It does not orphan the net. `/implement-plan` Step 0.5
     > retires the net by matching the armed `time_elapsed` predicate, not
     > this string, so a validly-armed
     > net under an odd name is still withdrawn at the IN PROGRESS
     > stamp. The cost is addressability and legibility, not a stranded gate.
     > Do not read the paragraph above as a stronger claim than it makes.
   - **`continuation_spawn`:** the shape shown in step 5, with a populated
     `repos`. This is the **only** gate §5.4 registers that carries one.
   - **This gate is a blocking sibling of the record gate until it is withdrawn
     or clears** — see the sibling warning in the exception blockquote above.
     Under `/vet-imp`, `/implement-plan` Step 0.5 withdraws it at the IN
     PROGRESS stamp; standalone, nothing retires it and it fires at 30 minutes,
     which IS the dispatch. Say in your report that the record gate reads `Open`
     with a *"1 sibling gate(s) still open"* reason until then — that is the
     designed state, not a stalled gate.
   - Same honesty rules as step 7: no net gate reported registered without a
     returned `gate_id`, and a failure here is reported as **no net**, never
     folded into the record gate's success.
7. **Masked-tool honesty + verification:** if `coord_register_gate` reads as
   unknown/method-not-found (per-agent allow-set masking) fall back to the
   device-authed HTTP routes (upsert → register-gate), and NEVER report a gate
   registered/refreshed without a returned `gate_id`.
   - **Dead transport is a different failure:** `"Command failed with no output"`
     means the tool was present and the transport was dead, so the masking
     fallback above never fires. Presume the registration **LOST**, run
     **`/coord-revive`**, re-issue over the door it reports LIVE, and verify by
     read. Canonical: `_gate-registration` → "Dead-transport honesty".
   - ⚠️ **Probe before you name a cause — here, and for the corpus reads this
     vet already made.** *"Command failed with no output"*, a `404` from
     `/api/v1/plan-library`, a `work_unit_slug` lookup that returns nothing: all
     three are **measurements**, and all three are always reportable. *"coord is
     down"*, *"the corpus is frozen"*, *"this plan was never authored"*, *"this
     deployment predates the route"* are **mechanisms** — and a vet that names
     one of them is deciding a plan's verdict on a guess that reads, in the
     report, exactly like evidence.
     - **Rung 1, unconditional.** Ask a **second, independent instance** of the
       door that failed before you say why it failed. For the corpus that
       instance is production:
       `curl -sS -o /dev/null -w '%{http_code}\n' -m 10 'https://api.qontinui.io/api/v1/plan-library?kind=plan&limit=1'`;
       for coord it is
       `curl -sS -o /dev/null -w '%{http_code}\n' -m 10 "${COORD_HTTP_URL:-https://coord.qontinui.io}/coord/agent-prompt-documents"`.
       Neither needs a tool, a nonce or a token, so no degraded transport
       excuses skipping this — and a `401` is still a **pass**: it proves the
       route is *served*, which is exactly the claim a local `404` was about to
       be used to deny.
     - **Rung 2, wherever any coord door answers.** Call
       **`coord_recent_findings`** for the `resource_keys` you are vetting (the
       plan stem, the files §2 checked its claims against) or the `topic` when
       you know the subsystem before the files. `coord.findings` is
       pull-by-relevance —
       nothing pushes a finding at you, so a session that never asks is told
       nothing. HTTP twin when the tool is masked or its transport is dead: `GET
       $COORD_HTTP_URL/coord/agent-findings?resource_keys=…&topic=…`. The two
       filters are **OR'd, not AND'd**, so passing both WIDENS the read; read
       `available` **before** `count`, and `available: false` is UNKNOWN, not
       "no finding was filed" [policy: `verification-and-evidence`
       `silent-empty-is-unknown`]. Measured 2026-09-01: a session declared this
       exact write door dead for ~5h45m while it was live, with the correct,
       correctly-keyed finding already six hours old and one call away.
     - **A zero-result corpus probe is UNKNOWN, not absence** — the corpus is
       a partial mirror of disk by construction, so a genuinely unauthored plan
       and an under-filled corpus are indistinguishable from here. If the second
       instance is silent too, that is **UNKNOWN as well** — not confirmation of
       the local mechanism — so say UNKNOWN, name both probes you ran, and
       **never** downgrade a plan's verdict on an unprobed mechanism.
   - **`initial_verdict` is ADVISORY — the row is born `open` regardless.**
     Registration never writes the `verdict` column (`GATE_INSERT_SHAPES`), so a
     response reading `initial_verdict: "cleared"` means the predicate was
     satisfied *at the door*, not that the gate is cleared. The sweep decides,
     and it re-evaluates against the siblings that exist by then — which is why
     the step-5 record gate really does end up `Open` behind the step-6 net, and
     why a gate satisfied at registration is **not** terminal. Report a gate's
     state from a ROW read (`coord_gate_inspect`), never from this response.
     Canonical: `_gate-registration` → "Registration warnings".
   - **A `gate_id` with a DEAD VERDICT is not a registered gate**
     [policy: `coordination` `gate-warnings-mean-not-usable`]. **Branch on the
     VERDICT, never on `warnings[].is_empty()`.** The row exists and the gate can
     never clear when `initial_verdict_reason` says the predicate **cannot be
     evaluated**, or when `initial_verdict` is a terminal state it can never clear
     from (`misconfigured` / `failed`). Then, and only then: re-check the
     predicate against a control, re-register on one coord can evaluate, withdraw
     the unusable one, and quote the NEW `gate_id`. Canonical:
     `_gate-registration` → "Registration warnings".
   - **A non-empty `warnings[]` is NOT that signal — read it, do not count it.**
     Two informational warnings are routine here. coord refuses to arm a
     continuation on a gate that is already `cleared` at registration: the
     registration still **succeeds**, a `gate_id` comes back and the row is a
     perfectly good record, but `continuation_spawn` is NULLed before the INSERT
     and the reason is pushed onto `warnings[]` and `steer` with the stable prefix
     **`continuation_dropped_born_cleared:`**. That gate clears fine — only its
     continuation was dropped — so KEEP the gate, quote its `gate_id`, say the
     continuation was dropped and why, and put the dispatching continuation on the
     step-6 net gate where it belongs. The other is coord's `pr_merged`
     orchestrated steer, which every `pr_merged` gate on a coord-orchestrated repo
     carries. Branching on emptiness would withdraw a healthy gate on every single
     `/vet-plan` run.
8. **Read BOTH gates back before you report §5.4 done.** One call, the same
   device-authed read door step 3 used:

   ```
   GET $COORD_HTTP_URL/coord/agent-gates?work_unit_id=<the UUID from step 1>
   ```

   (MCP twin: `coord_gate_list {work_unit_id, open_only: false}`.) **How many
   rows to assert depends on the caller** — the same split as the table at the
   top of this section: **standalone `/vet-plan` asserts TWO when step 5
   registered the record gate (the attestation landed, or Step A found the unit
   already past you); ONE (the net) otherwise — §5.4 ended REFUSED, Step A's
   status was UNKNOWN, or the vet ran under `/vet-imp`.** Under the
   **delivery skip** (end of step 3) every count is ZERO on every arm: assert
   no record or net row is open and un-withdrawn (a record gate the skip
   withdrew reads `withdrawn`; one it could not withdraw for want of a door is
   expected open — name its `gate_id` as unretired). Under step 6's
   **no-withdraw-door skip** (`/vet-imp` only) the net count is ZERO: assert no
   net row registered **by this run** is open; a prior-generation net step 6
   reported unretired is expected open — name its `gate_id`. Under step 6's **hold-gate skip** every
   count is ZERO on every arm: assert both absent — no row that is open and
   neither muted nor withdrawn, since this `open_only: false` read also returns
   the rows step 3 retired — and assert every cited hold gate still `open` with
   `armed && will_dispatch`. An open `unit_ready` row under the hold is
   remedied as in step 3: withdraw it and report its `gate_id` (a row it could
   not withdraw for want of a door, record gate or prior-generation net, is
   expected open — name its `gate_id` as unretired). Report each one's
   `gate_id` **in full**
   [policy: `coordination` `record-gate-ids-in-full`]:

   | expected row | how to recognise it | if it is MISSING |
   |---|---|---|
   | the **record** gate — **standalone only** | `predicate_kind: unit_ready`, continuation `armed: false` | standalone, attestation landed: step 5 did not land — re-issue it, and never report §5.4 done without it. **Under `/vet-imp` its absence is CORRECT** — assert it is absent, and do not re-issue it. **On the REFUSED arm its absence is CORRECT** — assert it absent, do not re-issue; quote coord's `attestation:vetted` gate id (none for `owner_unresolved` / `attester_unresolved`) |
   | the **net** gate — **always, unless the delivery skip, step 6's hold-gate skip or (`/vet-imp` only) its no-withdraw-door skip applied** | `predicate_kind: time_elapsed` **and** continuation `armed: true` **and** `will_dispatch: true` | step 6 did not land — re-issue it; if it still will not register, report **NO NET** explicitly with the reason, per step 6's honesty rule. **Under the hold-gate skip its absence is CORRECT** — assert it is absent and that the hold gate you cited is still open and armed. **Under the delivery skip its absence is CORRECT** (the record gate's too) — assert both absent and quote the arm-1 read's landed PRs. **Under the no-withdraw-door skip its absence is CORRECT** — assert it absent and quote the `NO NET (no withdraw door: …)` line |

   ⚠️ **Under `/vet-imp`, a `unit_ready` row PRESENT on this unit is the defect,
   not the success signal.** It means step 5 was run anyway; say so, and leave
   it alone unless the plan is HELD (then withdraw it, per step 3 — a held plan
   is not meant to derive `ready`); otherwise do **not** withdraw it: withdrawal removes it from the count, and
   if it is the unit's last counted gate `total = 0` makes `ready` vacuously
   false (see the caller table's ⛔ note). **The same holds on the REFUSED arm
   of a standalone vet:** a `unit_ready` row present there means step 5 ran
   despite its REFUSED skip — a gate keyed on `vetted` that can never clear.
   Say so in the report.

   **Recognise the net by its PREDICATE and its ARMED continuation, not by its
   `phase_name`.** The canonical name is what step 6 tells you to write and what
   makes the gate addressable by anchor — but a net that is present and armed
   under a divergent name is a **live net**, not a missing one. Reporting "no
   net" because the string did not match would be exactly the confident-wrong
   answer this step exists to prevent
   [policy: `verification-and-evidence` `unknown-must-not-render-as-a-default`].
   If you find an armed `time_elapsed` row under a non-canonical `phase_name`,
   say so and note it needs correcting; do not call it absent. The exception
   is a row whose `phase_name` begins `repo_intake hold`, which
   is an intake hold, never the net: `/implement-plan` Step 0.47's hold falls
   back to a 24 h `time_elapsed` gate on that anchor (its step 3: coord does
   not serve the `repo_intake` kind, or a registration is dropped), an armed
   timer under a non-canonical name that is the held plan's trigger, and its
   `repo_intake` hold gates sit on the same anchor. Count no such row as the
   net, in the table above or in any count this step asserts, report none as
   needing correction, and never withdraw, mute or cancel one (step 3).

   **Read `armed` and `will_dispatch` TOGETHER on the net row.** `armed: true`
   says a continuation is ATTACHED, never that anything would run — an inert
   `{"action":"notify_only"}` arm reads `armed: true, will_dispatch: false` and
   is not a net at all. Only `armed && will_dispatch` is an armed net.
   **Mind the two spellings:** `coord_gate_list` and the HTTP door return
   `continuation.armed`, while `coord_gate_inspect` returns the same fact as
   `has_continuation` (with `will_dispatch` under both). Read whichever your door
   serves rather than concluding a field is missing.

   **Why this step exists, and why it is not optional bookkeeping.** The two
   registrations are independent calls with independent failure modes, and until
   2026-09-03 nothing compared their outcomes — so a run that registered the
   record gate and silently skipped the net reported success, and the resulting
   state (one cleared `unit_ready` gate, no siblings) is byte-identical to a
   healthy one. That is how 6 of 7 vets in a single day left no net and raised no
   signal. A read-back that asserts the PAIR is the only thing standing between a
   skipped step 6 and a plan that strands exactly as it did before the
   2026-07-28 inversion. Same discipline as step 7's `initial_verdict` rule: report
   gate state from a ROW read, never from a registration response.

   **A read that fails is UNKNOWN, not "both gates present"**
   [policy: `verification-and-evidence` `silent-empty-is-unknown`]. If the door
   does not answer, say the read-back could not be performed and name the
   transport that failed — do not fold an unverified pair into a clean report.

(If coord doesn't yet accept `unit_ready` — e.g. the deploy that ships the
work-unit surface hasn't landed — report the gate as NOT registered with the
reason, rather than silently registering an `operator_approval` fallback that would
re-create the work-queue-as-decision antipattern.)

**Set the work unit's registry status — ONE attested call; on refusal the status stays where it is.**
When you stamp VETTED in the plan file, transition the coord work-unit registry so
the `unit_ready` predicate above has something to match. Do this BEFORE registering
the gate, and key the gate on `vetted` (step 5 says why).

**Step A — know the current status first. It may already be past you.**

**You already have it: step 1's upsert returned it.** That upsert carries no
`status` field, so coord treats it as metadata-only and echoes the stored status
back as **`previous_status`** — alongside `new_status` and `transitioned`, the same
shape from `coord_work_unit_upsert` (MCP) and `POST /coord/work-units/upsert`
(HTTP) alike. Read it as:

- **`previous_status: null`, `transitioned: true`** — step 1 *created* the row.
  There is no prior status to protect: proceed to Step B. **The row is not
  status-less, though — a status-omitting INSERT seeds the empty string**
  (`VALUES (…, COALESCE($3::text, ''), …)`), so the value Step B's CAS guard
  needs here is `from_status: ""`, not `null` and not `"draft"`.
- **`previous_status: ""`, `transitioned: false`** — same empty seed, seen on a
  re-run: the row exists and was created by an earlier status-omitting upsert.
  Treat it exactly like the case above — nothing to protect, `from_status: ""`.
- **`previous_status: "<non-empty status>"`, `transitioned: false`** — the unit
  already existed at `<status>`. That is the value the rest of this step means by
  "the current status".

> **Do not truthiness-test `previous_status`.** `""` and `null` are different
> rows — one exists with an empty status, one did not exist a moment ago — and
> both are falsy. Branch on the explicit cases above; a `if (!previous_status)`
> collapses them and loses the CAS value for the commonest path of all, the one
> where this very session just created the unit.

Only if you did not keep the upsert response, re-read it with
`GET $COORD_HTTP_URL/coord/agent-work-units/<plan stem>` and take
**`.work_unit.status`** (that response is `{work_unit, recent_history, citations}`,
not a bare unit).

If the status is already `vetted`, `ready`, `in_progress` or `shipped`, **write
nothing and skip to the gate registration**, keying `ready_status` on what you just
read. §5.4 is a re-runnable refresh path, and a blind write here would DEMOTE a
unit a peer already attested — destroying the attestation and, with it, the `ready`
derivation this whole ordering exists to protect.

> ⚠️ **The re-read is `agent-work-units`, NOT `GET /coord/work-units/<plan stem>`.**
> The unprefixed read is the operator dashboard's `TenantId`-tier route and answers
> a device JWT **403 `tenant_not_resolved`**. The split is by VERB, not by prefix:
> the `POST` writes under `/coord/work-units/…` (`/upsert`, `/transition`,
> `/register-gate`, …) *are* device-authed, which is why Step B's HTTP rung below keeps
> that path — it is only the `GET`s that moved to `agent-work-units`. Same
> operator-vs-`agent-` door split the transport blockquote above already calls
> out; it is restated here because getting it wrong is not cosmetic. A 403 yields
> no status, so the skip
> rule cannot fire AND Step B has no value for its `from_status` guard — **both**
> protections against demoting an attested unit fail from one wrong URL, and the
> failure reads as a credential problem rather than a wrong door.
>
> If the status is genuinely unavailable — you discarded the upsert response AND
> the re-read fails — that is **UNKNOWN, not `draft`**. Do not invent a
> `from_status`: a guessed one CAS-fails against every real row, and omitting it
> turns Step B into the unconditional write this ordering exists to prevent.
> Report the registry transition as **not made** and say why.
>
> **And do NOT register the `unit_ready` gate on a guessed `ready_status`.**
> `ready_verdict` is a bare `status != ready_status` string compare with no
> non-empty guard, so a guess fails in one of two ways and the quieter one is
> worse: guess `"vetted"` or `"draft"` and the gate pins **open** until the ~7-day
> sweep (bad, but visible as a stalled gate); guess `""` — the value a
> freshly-created row actually holds — and it compares EQUAL, so the gate **clears
> immediately** and publishes "ready, dispatchable work" for a unit that never
> reached any vetted-class status. A false green is strictly worse than the rot
> this section exists to prevent. Report the gate as **not registered**, with the
> reason, and let the next run key it on an observed status.
>
> (If the failure is total — no device JWT and no MCP — then step 1 never ran
> either, so there is no `work_unit_id` and no gate to register in the first
> place. The reachable version of this branch is the narrower one: the upsert
> succeeded, its response was discarded, and the re-read then failed.)

**Step B — ONE call that attests and stores, over the door that authenticates.**

The transition carries BOTH controls in the same request: the `independence`
declaration, which is what authorizes an Attested `→ vetted` from the session
that owns the unit, and the §2a manifest, which is the evidence coord stores in
the same transaction as the status write. There is no second call and no
fallback transition — with ONE named exception, `surface_unavailable` (below),
where coord refused the whole call before any mutation and a manifest-free
re-send is the only way the status write lands.

```json
{"slug": "<plan stem>", "to_status": "vetted",
 "from_status": "<what Step A read>",
 "reason": "vetted: <one line>",
 "independence": {
   "verified": "<what the reviewer verified>",
   "against":  "<every repo@sha it read, plus plans/<stem>.md at origin/main <sha>>",
   "context":  "<how it came by a context free of the author's reasoning>"},
 "vet_evidence": [ <the manifest you built in §2a, verbatim> ]}
```

**On the subagent path (Step 1.5 spawned), build the declaration from the
Step 1.5 verdict — the SAME facts as Step 5's `Vetted-by:` lines.** One source,
two readers: the stamp is what a human reads, `metadata.attestations` is what a
machine reads, and they cannot disagree if neither is composed separately.

| Field | Built from |
|---|---|
| `verified` | the stamp's `Checks:` — the verdict's **checks** line |
| `against` | the stamp's `Read:` list (every `repo@sha`) plus its `Plan:` field — the plan at `origin/main <sha>`, or "working-tree body (not on origin/main)" |
| `context` | the stamp's `Vetted-by:` parenthetical — each input the Step 1.5 prompt carried, and that no authoring context was passed |

**On the self path (`VETTED (self)`), send NO declaration.** This session held
the context the control exists to exclude, so any declaration it sent would be
the unearned, false witness statement the blockquote below forbids. Send the
call without `independence`; a refusal then takes the REFUSED arm below,
unchanged.

> ⚠️ **The `independence` declaration — what it is, and what it is not.**
> [policy: `independence-is-context-not-credential`] (verification-and-evidence
> v9, operator-decided 2026-09-03) settles what "independent" means here, and it
> is not identity: *"independence means the actor did not hold the AUTHOR'S
> CONTEXT. It does not mean a different credential, session id, device or
> token shape. A SUBAGENT QUALIFIES … it needs no distinct session id."*
>
> When the declaration is present and well-formed it AUTHORIZES the Attested
> transition and is stored on the unit at `metadata.attestations`. The
> fresh-context review it declares is Step 1.5's, performed before a single
> claim was checked, and the table above says how its verdict fills the three
> fields. A subagent spawned only now, after this session has vetted, edited
> and stamped the plan, is a spawn whose only purpose is satisfying an identity
> check — the kind the clause refuses to require. Every field must be non-blank
> (zero-width characters count as blank) and at most
> `work_unit_registry::INDEPENDENCE_FIELD_MAX` bytes; a field that fails either
> answers `422 independence_declaration_malformed`. Fix the field and re-send
> ONCE; that 422 is a bug in what you sent, not a refusal of the witness.
>
> **Do not fabricate the declaration to get past a refusal.** It is
> unfalsifiable by construction — the policy says so in the same breath as
> requiring it — which is exactly why it is STORED: the control is
> auditability, not prevention. A declaration asserting an independence you
> did not have is a false witness statement with your actor key next to it.
> A vet this session performed in its own context — the `VETTED (self)` path —
> has no honest declaration to send: send the call WITHOUT `independence`,
> expect `self_attestation_forbidden`, and take the REFUSED arm below.

⚠️ **The door is `coord_work_unit_transition` (or its HTTP twin) — NEVER
`coord_work_unit_upsert`, for the attestation.** The upsert has no
`independence` field, so a `vetted` sent through it carries no declaration and
cannot attest by context at all. Coord finding `05a215f1` is that shape
measured: two plans vetted by fresh-context subagents, stuck at `draft`,
because the attestation went through the upsert.

**The door ladder — take the first rung that applies, and know why each rung is
where it is.**

1. **The native MCP tool `coord_work_unit_transition`, when its LOADED schema
   lists BOTH `independence` and `vet_evidence`.** It is first because it
   carries the session's own device identity, and that identity is what the
   attestation authz evaluates. Check the schema your session actually loaded,
   not what coord's `origin/main` says: a client caches `tools/list` at
   connect, so the schema you hold can predate the door.
2. **Otherwise, the raw door over the same nonce:**
   `bash <session-workdir>/.claude/skills/coord-revive/coord-revive.sh call coord_work_unit_transition '<json>'`,
   with `<session-workdir>` substituted by the directory the runner provisioned
   this session's `.claude/` into, and the path spelled absolutely. It
   reads no cached schema, so it reaches the fields a stale client schema
   hides (coord finding `230b8af2`). `coord-revive.sh tools` shows what that
   door serves. A zero exit is not evidence the write landed: verify by read.
3. **The HTTP twin, ONLY with a device-scoped JWT whose `exp` you checked:**

   ```
   POST $COORD_HTTP_URL/coord/work-units/<plan stem>/transition
        {to_status:"vetted", from_status:"<what Step A read>", by_actor:"<this session>",
         reason:"…", independence:{verified,against,context},
         vet_evidence:[ <the manifest you built in §2a> ]}
   ```

   **Never the `/agents/credential` bootstrap token.** It derives no actor key,
   so coord refuses it `attester_unresolved` on purpose. That refusal is by
   design, not a transport fault, and no retry on the same token changes it.

**A refusal that NAMES `vet_evidence` or `independence` means change DOOR —
never drop the field.** The serving coord refuses an unknown body field loudly
(`400 unknown_body_field`, coord finding `f044e351`), and an MCP client with a
stale schema refuses it before it leaves the session. Both say the door you
used does not carry the field. Go down to rung 2, which does. Re-sending
without the field is not a degraded success: without `independence` the call
cannot attest, and without `vet_evidence` there is nothing to store.
**The one exception is `surface_unavailable`** (the table under the receipt
warning below). That refusal is not about the door: the door carried the
field, and coord answered that its evidence TABLE is absent, refusing the whole
transition before any mutation. No rung changes that, and coord accepts a
manifest-less transition there, so re-send with the `vet_evidence` KEY
omitted — not `vet_evidence: []`, which coord still treats as a manifest and
refuses again — and `independence` kept.

> ⚠️ **Do not confirm by the `200`. Confirm by the RECEIPT.** When the running
> coord carries the manifest surface, a write that touched it attaches a
> `vet_evidence` object to the transition's own `200` body:
>
> | Field | What it says |
> |---|---|
> | `stored` | how many entries coord **kept**. Quote *this* in your §6 report — never the number you sent |
> | `vet_generation` | the generation your rows landed as |
> | `retired_prior_rows` | how many rows from the previous vet were retired |
> | `admitted_on` | **which authz arm let the transition through** — see the table below |
> | `vet_evidence_error` | present only on a transition that carried **no** manifest, when the evidence surface was absent: it says the prior generation could not be retired, never that a manifest was dropped (a manifest sent to an absent surface is refused outright — the `surface_unavailable` arm below) |
>
> On a coord carrying qontinui-coord's change for plan
> `2026-09-20-the-vetted-unattested-fallback-is-still-writable-and-vet-plan-sends-the-manifest-down-a-door-that-cannot-authenticate`
> (its Phase 3), every `→ vetted` returns a receipt, with `stored: 0` when no
> manifest arrived. On an older coord the receipt appears only when the write
> touched the evidence surface. Either way **any condition in the
> *built but not stored* table below means your manifest was NOT stored**.
> Report it in §6 as *built but not stored*, with the arm's required detail (§6).
>
> **State of the surface.** The manifest door is on `qontinui-coord`'s
> `origin/main` as of `qontinui-coord#2207`: both HTTP doors
> (`POST /coord/work-units/:slug/transition` and the upsert) and both MCP tools
> (`coord_work_unit_transition`, `coord_work_unit_upsert`) accept
> `vet_evidence`, store it in the same transaction as the status write, and
> refuse an unparseable entry naming its index. `GET
> /coord/agent-work-units/<slug>` echoes the CANONICAL stored form back under
> `vet_evidence` — read it to verify what coord kept.
>
> **Key off the receipt and the read-back, not off a deploy date.** Until a
> receipt or a read comes back carrying your entries, "submitted" is UNKNOWN,
> not stored.
>
> **Built but not stored → post ONE finding, so N sessions converge on one
> readable row.** Prose in §6 reaches one reader; N sessions hitting the same
> serving build produce N transcripts and no row. So whenever the manifest ends
> up *built but not stored*, which is any of these four:
>
> | Condition | How you saw it |
> |---|---|
> | `no_receipt` | the transition answered `200` with no `vet_evidence` object |
> | `stored_short` | a receipt came back with `stored` below the count you sent (including `stored: 0`) |
> | `field_rejected` | you walked the whole ladder above and NO rung carried `vet_evidence` — every rung you could reach refused the field by name, or was unreachable (say which, e.g. rung 3 with no device JWT). The ladder forbids dropping it on the first refusal; this is the end state after the last rung, and the transition stays unsent rather than going out without the field |
> | `surface_unavailable` | HTTP `503` with `"error": "vet_evidence_surface_unavailable"`, or an MCP tool error beginning `vet_evidence_surface_unavailable:` — coord's evidence table is absent, and the whole call was refused **before any mutation**: on a transition the status was not written either; on the REFUSED arm's manifest-store upsert (below) nothing was stored |
>
> On `surface_unavailable`, re-send the transition with the `vet_evidence` key
> **omitted** (not an empty array) and **with** `independence`, so the status
> write still lands — the named exception to "change DOOR, never drop the
> field" above. Coord's advice to retry once the migration has applied is not a
> licence to retry the manifest here. The re-send's receipt may carry `vet_evidence_error`; that is
> the manifest-less retirement note from the receipt table above, not a fourth
> arm — a transition that carried a manifest never gets one.
>
> **also** post one coord finding under the FIXED resource key
> `vet-evidence-door-absent`:
>
> ```
> coord_post_finding(
>   kind          = "caveat",
>   topic         = "vet-evidence-manifest",
>   dossier_slug  = "vet-evidence-never-stored",
>   resource_keys = ["vet-evidence-door-absent", "<plan stem>"],
>   title         = "vet_evidence manifest built but not stored (<condition>) on coord <build_sha|UNKNOWN> — <plan stem>",
>   body          = (1) the condition from the table, with coord's error text
>                   verbatim on `surface_unavailable`; the re-send's receipt
>                   quoted verbatim if one came back (its `stored: 0` is
>                   coord's default for a send with no manifest, not a count of
>                   your entries), else `stored` ABSENT — never write a 0 coord
>                   did not send; the entry count you sent;
>                   the plan stem; the serving build — `build_sha` / `built_at`
>                   from `GET $COORD_HTTP_URL/health` (unauthenticated,
>                   per replica), or UNKNOWN when unreadable, never guessed;
>                   (2) the door that carried the transition (MCP tool / HTTP
>                   route) and the status it returned;
>                   (3) "re-check after this build is replaced; a later build
>                   answering with a receipt closes it")
> )
> ```
>
> Its HTTP twin is `POST $COORD_HTTP_URL/coord/agent-findings` with the same
> fields and a device JWT — the transport cascade, and why a `-32601` from the
> runner's proxy is not a missing door, are in `/unattended` **2b → Transport**;
> follow it rather than a copy here. `dossier_slug` files the occurrence under the
> existing `vet-evidence-never-stored` pattern; `topic` reuses the tag a peer
> already filed this subsystem under.
>
> **Dedupe before posting.** Read
> `coord_recent_findings(resource_keys=["vet-evidence-door-absent"], limit=100)`
> (twin `GET $COORD_HTTP_URL/coord/agent-findings?resource_keys=vet-evidence-door-absent&limit=100`;
> `limit` clamps at 100 and there is no cursor) — the fixed key **alone**: adding
> a `topic` or your plan stem makes the read a union, not a narrowing. Read
> `available` before `count`. Match on the title prefix
> `vet_evidence manifest built but not stored (<condition>) on coord <build_sha>`
> — condition and `build_sha` both inside it, the plan stem after it ignored. If
> a live row matches, do not post a second — cite that row's `finding_id`
> instead. Coord's own dedupe (`findings.rs`) folds an identical post only from
> the **same device and the same session** with equal `(kind, topic, title,
> body, dossier_slug)`, so it never merges a peer's post into yours — this read
> is the only cross-session guard. An unreadable probe, a full window (`count`
> 100) with no match, or a `build_sha` you could not read, is UNKNOWN — post.
>
> **At most one post per vet run.** A manifest-free re-send, or a second
> transition in the same run, can meet the same condition again: if this run
> already posted or deduped, cite that id and do not post again.
>
> ⚠️ **Scope guard: this is a REPORT, not a retry.** Do not add a fallback write
> path for the manifest, do not re-send the transition to "get it stored" (the
> manifest-free re-send above writes the STATUS and is not this), and
> never make the manifest a blocking precondition of the vet. The post is
> best-effort: a failed or refused post never changes the vet verdict or the
> transition you already made — it is one more line in §6.

**Confirm the declaration was STORED, not only that the transition landed.**
`admitted_on: identity` cannot tell the actor-key arm from the declaration arm
(the table below says why), so read `GET /coord/agent-work-units/<plan stem>`
and find your declaration in `metadata.attestations`. Quote both in §6. A `200`
with no stored declaration is UNKNOWN, not attested by context.

When the call lands, the unit is at `vetted`, which is the documented lifecycle
status: coord's derive worker promotes `vetted` + all-gates-cleared → the
derived status `ready`. No agent-reachable route produces `ready` any other way
(the operator-transition route can set it directly, but that is not yours).

**Read `admitted_on` from the receipt; do not infer which arm carried you.** It
is always present when a receipt is, because "which arm" has no sensible default:

| `admitted_on` | What actually happened |
|---|---|
| `identity` | ⚠️ **Two different things land here and coord does not distinguish them**: the ordinary actor-key comparison passed (you were on a different device from the owner), OR a well-formed `independence` declaration authorized it — both return `Authorized::Normal` (`policies::lifecycle_autonomy`), and there is no declaration tag. So `identity` is **NOT evidence that you were a different actor**. Say which you sent; the declaration itself is the distinguishing record, stored at `metadata.attestations`. **Your manifest did not carry this**, even if you sent one |
| `graduation` | a graduated actor self-attested; the flywheel's track record carried it, not your evidence |
| `no_transition` | the write stored a manifest without changing any status, so no authz question was asked at all — the REFUSED arm's manifest store below answers this |

There is no `evidence` value: coord has no evidence-admission arm, so a manifest
never carries a transition. Plan `2026-09-01-vet-evidence-manifest-and-decay`
Phase 7 designed one, but `qontinui-coord#2207` deliberately did not carry it:
`main`'s `IndependenceDeclaration` is the attestation control, and two admission
paths on one gate is a design nobody has made. Reporting that your manifest
admitted the `→ vetted` is exactly the overstatement this rule exists to
remove.

Send `from_status` as a CAS guard so a peer attestation that landed between your
read and this write cannot be clobbered. Use the value Step A established —
including the literal `""` when this session just created the row.

The CAS is checked BEFORE the attestation authz, so a stale guard answers **`409`**
`{"error":"from_status does not match current status","current_status":"<actual>","asserted_from_status":"<yours>"}`
— not one of the `403`s below. Distinguish them: a `409` means a peer moved
the unit under you, and **the response body already carries `current_status`**, so
re-apply Step A's skip rule against that value directly rather than re-reading (the
re-read would route back through a door that may be exactly what failed). Never
retry by dropping `from_status`; that converts the guard into the blind write it
exists to prevent.

Three 403 codes can answer the call. None is a failure of the vet:

- **`self_attestation_forbidden`** — `vetted` is an Attested status and, absent
  a declaration, coord enforces separation of duties: the attester must be on a
  different device from the unit's recorded owner (since qontinui-coord#2561 the
  compare ignores the agent half, so a re-allocated or same-device agent JWT
  does not help). Step 1's upsert made this session
  the owner, so this session is the one actor barred from writing it. **A
  declaration that ARRIVES never yields this code** — coord returns it only on
  the legacy arm. So if you sent one, it did not arrive: the door dropped the
  field, which is a door problem, and you go down the ladder to rung 2. The
  worked declaration is the Step B call above. If you have no honest
  declaration to send, take the REFUSED arm.
- **`owner_unresolved`** — the unit has no recorded owner at all (a row predating
  the ownership widening, or one created by a token carrying no device id). SoD
  cannot be evaluated, so it is refused rather than passed vacuously. ⚠️ **A
  well-formed `independence` declaration does NOT meet this refusal**: it
  evidences the attester's context, and an unresolved owner is deliberately not
  an obstacle to it (pinned in coord by
  `a_declaration_attests_an_ownerless_unit_but_never_anonymously`). So, as with
  the code above, meeting it after sending a declaration means the declaration
  never arrived: change door.
- **`attester_unresolved`** — YOUR token derives no SoD actor key: coord derives
  one only from a paired device JWT carrying `user_id`, or an agent JWT whose
  mint coord authenticated or drove itself (`admits_as_sod_actor` /
  `agent_class_admits`, qontinui-coord `crates/coord/src/jwt.rs`). A `tenant_id`
  with no `device_id` is refused, and so is the `Bootstrap` agent token that an
  anonymous or device-mismatched `POST /agents/allocate` mints. This is the one you will hit on the acting-user
  service token (transport tier 3 above) and on the `/agents/credential`
  bootstrap token. A declaration waives the owner comparison, not the witness,
  so it does not help. Re-send over a rung that carries a token coord admits. When
  every rung answers this, say in your report that the attestation was not
  merely refused — it was **unattemptable from every door this session holds**,
  and would need a caller coord admits as an SoD actor even to be evaluated.

Graduation relaxes exactly ONE of the three: `self_attestation_forbidden`. Both
`owner_unresolved` and `attester_unresolved` are returned verbatim and are **not**
relaxable — graduation is earned by a concrete actor's track record, so with no
resolvable actor key there is nothing that could have been earned
(`crates/coord/src/policies/lifecycle_autonomy.rs`, the
`OwnerUnresolved | AttesterUnresolved` arm).

None of the three is a coord bug, and none is a reason to run `/coord-revive` or
to report the vet as failed. The only re-sends are the ones above: a dropped
declaration goes down the ladder, `attester_unresolved` goes to a rung whose
token coord admits as an SoD actor, and `surface_unavailable` re-sends with the
manifest key omitted (Step B). Two facts so you do not burn a cycle looking for a way
around it:

- **This bullet describes the GATE ladder, not the check your `vetted` write
  meets** — that is the different work-unit path correction (a) below describes.
  The gate check is the `non_author_verdict` ladder (`gates_authority.rs`;
  `non_author_allows_identities` until qontinui-coord#4928, the landed successor
  of #2627) over
  `ActorIdentity { device, agent, session }`, not a flat actor-key string
  compare. Its doc comment is the authority; in outline: tier 0, a credential
  that is not `sod_actor_admitted` (`Claims::admits_as_sod_actor`), refuses before
  any identity comparison; tier 1, an internal-producer caller, and tier 2, an
  absent device, refuse.
  **Tier 3: a different device is NON-author.** Tier 4: same device with an EQUAL
  agent pair refuses, even with a declaration — refuse-only since
  qontinui-coord#2561, because every
  allocate rotates the agent id. Tier 5: same device with an EQUAL proven session
  pair refuses, even with a declaration — **refuse-only since qontinui-coord#4928**,
  because a session id is caller-mintable (plan
  `2026-09-26-gate-ladder-session-rung-is-caller-mintable-so-tier-5-proves-a-session-not-an-actor`).
  **Tier 6: same device, not refused above, and a well-formed `independence`
  declaration — NON-author, admitted on the declaration**, which a gate stores in
  `coord.gates.clear_independence` (a work unit stores its declaration on the
  unit, `metadata.attestations`, instead). Tier 7: anything else refuses. So on a
  single machine **the declaration is what decides**: a *different session* no
  longer qualifies on its id alone (until #4928 tier 5 admitted it). The sentence that
  stood here said a *subagent you spawn* does not qualify because it inherits the
  caller's session binding — see correction (b) below.

  ⚠️ **Two corrections to the paragraph above, and the second one matters more.**
  (a) That ladder is the **GATE** side (`gates_authority.rs`), as the bullet
  says. The
  WORK-UNIT attestation this step performs goes through
  `work_unit_registry::authorize_target_transition`, which compares the DEVICE
  half of the owner and attester keys (`parse_actor_key`, since
  qontinui-coord#2561, 2026-09-28) **only when no `independence` declaration is
  sent**. It shares the ladder's device floor and, like it, never admits on a
  differing agent id (it ignores the agent half entirely); it deliberately has
  no session rung — its doc comment says so. Do not read the tier analysis as
  describing what refuses your `vetted` write.
  (b) *"A subagent you spawn does not qualify"* is true of the ACTOR-KEY test
  and is no longer the operative rule. Under [policy:
  `independence-is-context-not-credential`] a fresh-context subagent is
  precisely what DOES qualify — Step 1.5's — and the `independence` declaration
  above is how you say so. The identity ladder is not the property; shared context is. And note the
  path that TIGHTENED — the same operator holding BOTH token shapes no longer
  passes on string inequality alone (`device:<d>` vs `device:<d>:agent:<a>`): on
  the gate ladder it refuses absent a well-formed `independence` declaration
  (qontinui-coord#4928), and on the work-unit check it refuses outright, because the compare reads the
  device (qontinui-coord#2561).
- **The operator route** (`POST /coord/work-units/:slug/operator-transition`,
  admin/operator bearer) deliberately skips the SoD check. That is the operator's
  lever, not yours: routing your own vet through it would defeat the control it
  bypasses.

**The REFUSED arm — the vet ends with the status UNCHANGED.** You are here on
`self_attestation_forbidden` or `owner_unresolved` with no honest declaration to
send, or on `attester_unresolved` from every rung. "No honest declaration" is the
`VETTED (self)` path. On the Step 1.5 path you hold one, so you reach this arm
on `attester_unresolved` from every rung; when no rung of the ladder carries
`independence` at all (`400 unknown_body_field`, or `self_attestation_forbidden`
from every rung because each dropped the field); or on a
`422 independence_declaration_malformed` that survives its one re-send — never
loop on it. Then also report the declaration as kept for the re-send. Its
durable home is the stamp: a later re-send rebuilds all three fields from
Step 5's `Vetted-by:` lines (`Checks:`, `Read:` + `Plan:`, the
parenthetical), per the Step B table, not from this session's memory. There is no fallback status. The old
Free fallback status is retired (a coord carrying the Phase 1 change of the plan
named above refuses it `422 status_retired`), and even where it is still
accepted, writing it parks the unit in a status coord does not recognise and
stamps this session as its owner. That trap was measured, not theorised. Two
writes, then stop:

1. **Store the manifest without a transition:**
   `coord_work_unit_upsert {slug, status:"<the status Step A read>", vet_evidence:[…]}`,
   over the same ladder — with rung 1 now asking whether the LOADED schema of
   `coord_work_unit_upsert` lists `vet_evidence`, and dropping to rung 2 when it
   does not. It re-states the current status, so no transition
   happens. That write stamps no owner and asks no authz question: its receipt
   answers `admitted_on: no_transition`. Quote `stored` from that receipt. Send
   the status Step A READ — the literal `""` on a row this session just created
   — and never invent one: a status you guessed is a transition, and a
   transition is exactly what this arm must not write. If Step A's status is
   UNKNOWN, skip this write and say so. If this upsert meets
   `surface_unavailable` (same `503` / tool-error shape as on the transition,
   `work_unit_registry::post_upsert`), there is nothing to store: skip it, post the
   `vet-evidence-door-absent` finding (Step B), and report that no receipt came
   back.
2. **Report the attestation as OWED**, quoting the refusal code coord returned
   (and on `attester_unresolved`, every rung you tried). The plan file's VETTED
   stamp stands: `/implement-plan` gates on that stamp and never reads the
   registry status, so the plan is fully dispatchable meanwhile. What is owed is
   the registry's `→ vetted`, and with it the derived `ready`. **Do not register
   step 5's record gate** on this arm (see step 5); report *record gate not registered — attestation OWED, see coord's auto-registered `attestation:vetted` gate <id> (none for `owner_unresolved` / `attester_unresolved`)*.
   Read the gate id back from coord's gates for this `work_unit_id`; on
   `owner_unresolved` and `attester_unresolved` coord registers none, by design.
   On the Step 1.5 path, a `self_attestation_forbidden` from every rung DOES
   get the gate, best-effort (coord registers it on that code whatever
   dropped the field); a `400 unknown_body_field` or a surviving `422` gets
   none. Read it back either way and quote what the read returned.

A later session that DOES hold an honest declaration discharges the debt with
Step B unchanged. The declaration arm ignores the recorded owner, so the session
that was refused is not barred from the re-send once it has a fresh-context
review to declare — the kept Step 1.5 declaration, or a re-vet's own Step 1.5
verdict; never a subagent spawned only to clear the refusal.

**Submitting a manifest can never cause a refusal** that would not otherwise
have happened — except `surface_unavailable`, whose remedy is Step B's
manifest-free re-send — so there is no reason to withhold one. What it DOES do once
stored: coord re-resolves it on a timer, and a vet observed to have decayed
(`vet_state` `moved`/`gone`) withholds the derived `ready` once the derive worker
is armed. A manifest never makes `ready` or `shipped` directly settable, because
those are coord-computed and there is nothing there to attest.

**The read-only harness door does not carry this.** `.agents/skills/coord` — the
Agent Skill for harnesses with no MCP client — is a **read-only** wrapper over
coord's device-authed HTTP reads (`verdict` / `events` / `economics` / `policy` /
`work-unit` / `gates` / `findings` / `check`). It has no write verb at all, so it
can show you a work unit's status and its stored evidence but **cannot submit a
manifest**. Manifest submission needs a write door: the coord MCP tools, or the
`/gate`-class transport cascade. From pi, Codex, a plain shell or CI, build the
manifest into your report and hand it to a session that holds a write door — do
not report the transition as made.

The registry is directly writable, and this explicit transition is what marks the
unit ready **now**. The plan `.md` VETTED stamp + its commit/push remain the
operator-private artifact record. (A repo that is NOT coord sole-authority lands
its PRs via normal GitHub flow.)

> ⚠️ **The transition marks it ready now; it does not keep it ready.** This
> paragraph used to add "there is no longer a plan-ingest worker mirroring the
> plan directory", which is false. The runner's plan/work-unit adapter
> (`plan_workunit_adapter/`, actor `harness-markdown-adapter`) reconciles the
> plans directory into the registry on a ~68 s cycle and overwrites the status
> with whatever it reads from the plan `.md` **copy it walks** — including a stale
> copy in another session's worktree. See `/implement-plan` Step 0.5 for the trace.
>
> **What a revert costs here.** The `unit_ready` record gate derives from the
> registry status, so if the adapter reverts `vetted` → `draft` it sits Open and
> never clears, and the dashboard shows stale state. It carries no continuation
> (see the step-5 gate rules), so nothing is suppressed: the dispatching
> `continuation_spawn` rides the step-6 `time_elapsed` net gate, which does not
> read the registry status. Do not "fix" a revert by moving a continuation onto
> `unit_ready`. Wait about one adapter cycle (~68 s) and read the status back
> before reporting the unit ready; if it reverted, say so in your report.

### 5.5. Offer to register a coord gate for a flagged-but-not-fixed item

*(canonical spec: `_gate-registration` — keep copies in sync)*

If vetting surfaces an item you flagged for the user that **cannot be resolved
now because it gates on an observable condition** (an upstream PR must merge, a
deploy/CI must go green, a metric must cross a threshold, a time window must
elapse, or an operator must approve), offer to register a coord gate for it — so
coord watches the condition rather than the finding rotting in the report. A
flagged item with no observable trigger (a product/scope call) is NOT a gate;
leave it in the report.

- **Default = explicit offer** via `AskUserQuestion` (header `Register gate?`,
  options Register / Skip), showing the derived anchor + predicate + condition.
  Under opt-in auto mode (env `QONTINUI_AUTO_GATE=1`) register without asking and
  note the gate_id in the report.
- **Anchor (zero user input):** `work_unit_id` (a UUID) from the MCP tool
  **`coord_work_unit_upsert`**, or its REST twin
  `POST $COORD_HTTP_URL/coord/work-units/upsert`, with the plan stem as `slug`
  (capture the returned `work_unit_id`; or the device-authed
  `GET /coord/agent-work-units/<slug>` — the operator `GET /coord/work-units/<slug>`
  403s a device JWT);
  `phase_name` from the relevant phase/section heading. Anchor = (work_unit_id,
  phase_name).
- **Register:** prefer MCP `coord_register_gate` (kinds: `pr_merged`,
  `deploy_healthy`, `claim_terminal`, `operator_approval`, `ci_green`, `pr_ci_green`,
  `pr_ci_red`, `pr_conflicting`,
  `release_in_sync`, `branch_reapable`,
  `ref_exists`, `metric_threshold`, `time_elapsed`, `unit_ready`,
  `migration_at_head`, `infra_drift_clear`, `file_exists`, `content_matches`, `sql_count`,
  `unit_status`, `gate_cleared`, `commit_live`, `runner_served_sha`, `allocation_available`,
  `schema_object_exists`, `alert_open`, `repo_intake`; plus — **exception cases only,
  see the Continuation bullet below** — an optional typed `continuation` or legacy
  `continuation_prompt`). **HTTP fallback** when MCP is unavailable — for a
  plan-anchored gate it is now TWO device-authed calls on coord's `require_jwt`
  sub-router (device/agent/service JWT all work): (1)
  `POST $COORD_HTTP_URL/coord/work-units/upsert {slug, title?, status?}` →
  **capture `work_unit_id`**; (2)
  `POST $COORD_HTTP_URL/coord/work-units/<slug>/register-gate`
  `{predicate, phase_name (required), continuation_spawn?, clearance_audience?, gate_class?}` —
  `register-gate` does NOT upsert (404s `work_unit_not_found` if you skip step 1).
  Reach the two routes over a held device JWT, the `/coord-mcp` proxy (injects a
  device JWT), or the acting-user-service token; MCP `coord_register_gate` now works
  from a device session too. A claim-anchored gate (no slug) uses MCP or
  `POST $COORD_HTTP_URL/coord/gates/register` (default `https://coord.qontinui.io`).
  Tenant derives server-side — never pass it.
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
  `self_attestation_forbidden`**: a re-allocate no longer changes the verdict by itself (qontinui-coord#2561 — the refusal now says in its own words that the compare reads the device, not the agent id). A different hole — in GATE clearance, not this refusal: the `agent_non_author` ladder's caller-mintable session rung — was closed by qontinui-coord#4928 (plan `2026-09-26-gate-ladder-session-rung-is-caller-mintable-so-tier-5-proves-a-session-not-an-actor`): a differing session pair no longer admits, so minting one gets you nothing. For the work-unit rule read policy live rather than restating it:
  `/policy get policy plan-discipline` and `verification-and-evidence`
  [policy: never-pin-a-mutable-policy-value]. (Canonical for gates:
  `_gate-registration` → "`gate_class`".)
- **Predicate choice:** wait-on-PR (non-coord repo) → `pr_merged`; work landing
  on a **coord-orchestrated repo** → `commit_live` `{repo, commit_sha}` with a
  **post-land main SHA** (NEVER a pre-land branch-head SHA — rebase-land rewrites
  SHAs so the gate rots open, gate `c14d103c` 2026-07-11; or anchor `unit_status`
  instead — **NOT `file_exists`, which is broken, see below**); wait-on-deploy →
  `deploy_healthy`; wait-on-CI → `ci_green`; burn-in → `time_elapsed`; metric →
  `metric_threshold` (explicit `labels` — e.g. `coord_ci_runner_count` MUST filter
  `{status:"idle"}`); a vetted plan that is ready, dispatchable work → `unit_ready`
  `{work_unit_id, ready_status}` — transition the unit FIRST (one `→ vetted`
  call carrying an `independence` declaration) and key `ready_status` on
  `vetted`; never on the status a REFUSED transition left, which on a fresh unit
  is `""` and clears at once; on a refused transition register no `unit_ready`
  gate (§5.4 has the full procedure; canonical: `_gate-registration`). (**NOT** `operator_approval` — `operator_approval`
  is for genuine human decisions, not a work queue); the whole alembic chain
  applied → `migration_at_head` `{schema: "coord"}` (database-wide; born cleared
  if registered before coord observes the new head — see `_gate-registration`,
  What "born cleared" means);
  one table/column existing on the serving DB → `schema_object_exists`
  `{schema, object, column?}`; infra drift cleared → `infra_drift_clear`; a repo
  file/workflow existing → `file_exists` `{repo, path, on_ref?}` — **usable again;
  the 2026-08-05 fleet-wide 403 was FIXED by coord `e6f486b8` (2026-08-15) and that
  fix is deployed** (ancestor of the serving build, re-probed live 2026-08-31:
  registered `201`, `verdict: cleared`). Residual: that probe was one PUBLIC repo,
  so re-probe before relying on it against a private one;
  a coord data count crossing a bound → `sql_count` `{query_id,op,n}` (whitelisted
  `query_id`, never raw SQL); an umbrella plan reaching a status → `unit_status`
  `{work_unit_id,status}`; another cross-anchor gate clearing → `gate_cleared`
  `{gate_id}`; a genuine closed-list human decision → `operator_approval`
  (prefer an observable predicate on the result of the operator's action).
  Security / credential / billing subject matter is **not** a predicate choice:
  gate on the observable, proceed, and notify
  (`_gate-registration` → "Sensitive-work rule").
- **Masked-tool honesty:** if `coord_register_gate` fails as unknown/
  method-not-found (per-agent MCP allow-set masking, coord `mcp/mod.rs`), report
  **"gate NOT registered — coord_register_gate not in this session's tool
  allow-set"** and fall back to HTTP (or surface to the operator). NEVER report a
  gate registered without a returned `gate_id`.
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
  warnings. When the verdict test DOES fire, do NOT report the flagged item gated:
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
- The plan-file `## Gates` block is a **local convenience mirror only** — coord is
  the source of truth; never require it, never read it back as authoritative.
- **Re-registering for the same plan/anchor:** first retire the prior gate
  (the §5.4 refresh rule applies to any continuation-carrying gate too) —
  `GET .../coord/agent-gates?work_unit_id=<id>` for OPEN rows
  carrying a `continuation_spawn` with `continuation_consumed_at == null ∧
  continuation_cancelled_at == null` (**including pre-dispatch rows**) — **never a hold
  gate** (step 6's hold-gate skip: it is the plan's real net; retire only the prior
  gate you are re-registering or the `vet→implement safety net` row) — then
  **withdraw** it — `coord_withdraw_gate` `{gate_id, reason}` (native MCP) or
  `POST .../coord/gates/:gate_id/withdraw {reason}` (its HTTP twin, bare and
  device-authed — no `/agent/` infix exists for withdraw). One call sets the
  terminal `withdrawn` verdict, cancels a dispatched-but-unconsumed
  continuation, and takes the dead gate out of the open set so it stops blocking
  its siblings; a mute would leave it open forever (mute is for noise, not
  retirement). The pre-dispatch cancel — `coord_cancel_continuation`
  `{gate_id, reason}` (native MCP) or
  `POST .../coord/gates/:gate_id/agent/continuation-cancel {reason}` (its REST
  twin; `cancel_continuation` is deliberately unguarded on
  `continuation_dispatched_at`) — may precede it as a race optimisation. On
  `NotRegistrant` (not the registrant — MCP error or HTTP 403; causes: `_gate-registration` → "Continuation cancel + refresh", point 2) fall back to that
  cancel alone — **never mute**: a cancelled gate dispatches nothing and stays
  open until its own predicate clears; one that can never clear takes `_gate-registration` → "Continuation cancel + refresh" point 2's never-clear arm (`coord_retire_gate` where coord serves it, else leave it for coord's terminal-anchor retirement and record a finding naming the gate id and the evidence) — and name the gate id in the
  session closeout.
  These are the device-authed doors, so a device
  session does the whole loop itself. `cancelled_by` derives from the JWT and is
  not a body field. Best-effort. (This bullet used to say the cancel "stays
  operator-only" and that a device session had to reach an operator door; that
  was wrong — it named the unprefixed OPERATOR route, which answers an agent
  401.) (canonical spec: `_gate-registration` → "Continuation cancel + refresh".)

**Attest-on-completion (close the loop).** Vetting normally registers gates
rather than completing gated work — but if this run also COMPLETES work that a
registered gate was watching, it MUST attest that gate (otherwise an agent-fact
gate rots open until a human clicks it).

- **Find the gate:** by the `gate_id` recorded at registration, or by lookup
  `GET $COORD_HTTP_URL/coord/agent-gates?work_unit_id=<id>&phase_name=<name>` — the OPEN
  gate whose condition the completed work satisfies. That is the **device-authed**
  read door; the operator `GET /coord/gates` is `TenantId`-only and 403s a device
  JWT (a wrong-door 403, not a missing gate).
- **Attest (unchanged — keyed by `gate_id`):** prefer MCP `coord_attest_gate` (pass
  `gate_id` — works from a device session since attest takes no upsert); fall back to
  the device loopback forwarder `POST http://127.0.0.1:{runner_port}/coord-mcp/gates/{gate_id}/attest`
  (header `X-Coord-Mcp-Proxy-Key`, or `Authorization: Bearer <nonce>` on configs
  written after the Phase 2 header move, a `${QONTINUI_COORD_MCP_NONCE_<K>:-<nonce>}`
  value expanded from your own environment first — `mcp_expand_env_ref_for_url <var> <door url> <value>`, `scripts/lib/mcp-env-ref.sh`,
  handed the SAME url you send to: it reads the environment only for `127.0.0.1:$QONTINUI_RUNNER_API_PORT` and gives every other door the file's own default (never the plain `mcp_expand_env_ref`, which reads it for any destination), never sent literally — no body bearer; maskless fallback), then the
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

### 6. Report

**First, decide WHO this report is for — it changes whether the turn ends.**
This skill has two callers, and only one of them wants a finished-looking
deliverable at this point:

| Invocation | What Step 6 does |
|---|---|
| **Standalone `/vet-plan`** | Emit the report and END THE TURN. Vetting is the whole job. |
| **First half of the `/vet-imp` chain** | **COLLECT** the report and **DO NOT END THE TURN.** Return control to the orchestrator, which carries it into `/vet-imp` Step 3. |

If you were invoked by `/vet-imp` (you will have been called via the Skill tool
from that orchestrator, with the plan path passed through), the chain is
**not finished** when you stamp VETTED — `/implement-plan` still has to run, in
this same session, on this same plan. So:

- **Do NOT write an end-of-turn summary.** Hand your report content back as an
  intermediate result; `/vet-imp` Step 5 emits the single combined report at the
  true end of the chain.
- **Do NOT write "proceeding to /implement-plan"** (or any equivalent) and stop.
  That sentence is the observed stall: it reads as a completed hand-off while
  nothing was actually invoked. See `/vet-imp`'s "Never narrate the hand-off"
  rule — the confirmation text and the `Skill: implement-plan` call belong in
  the SAME assistant turn, with the Skill call last.
- The VETTED stamp is a **midpoint**, not a finish line. Treat reaching it as
  the trigger to continue, not as a deliverable.
- **The one exception: §5.4 step 6's hold-gate skip.** Then the plan is
  VETTED-HELD and `/vet-imp` Step 3 ends the chain at its Step 5 instead of
  invoking `/implement-plan`. Still hand the report back without ending the
  turn, but say HELD in it and carry the hold line below.

Brief — under 150 words. State:
- What the plan was about (one sentence)
- The 2–5 material defects found, each with the section they were in
- What you changed (referenced by section name, not full diff)
- **If §5.4 step 6's hold-gate skip applied:** `HELD — net skipped, plan held
  behind gate <gate_id> (verdict <v>, will_dispatch <b>)`, one per cited gate
- **If §5.4 step 6's no-withdraw-door skip applied (`/vet-imp` only):**
  `NO NET (no withdraw door: <doors probed>)`, plus every `gate_id` §5.4
  could not retire for the same reason, named as unretired
- **If §5.4's delivery skip applied:** `NO NET (delivered: <PR list>) —
  closeout owed` — the plan landed mid-vet; under `/vet-imp`, its Step 3 delivery read then
  routes to closeout instead of implementing
- The status stamp you added — `Status: VETTED <date>, against <repo>
  origin/main <short-sha>` — and **quote the sha**, not just the date. It is
  what lets the next reader tell a citation that has gone stale from one that
  was always wrong, without re-resolving every row
- **The independence path taken** — `subagent` (Step 1.5 spawned: say whether
  §5.4 Step B sent the `independence` declaration and whether
  `metadata.attestations` shows it stored) or `self` (no spawn: name why, and
  confirm the stamp reads `VETTED (self)` with `Independence: NONE` and that
  no declaration was sent). Where your edit-time re-check contradicted the
  subagent's verdict, say so
- **The difficulty outcome** (§5 "Difficulty stamp"): `stamped <level>` with
  the computed level it overrode and the one-clause reason, `agreed <level>`
  (no write), or `UNKNOWN — <why>` (read failed, not captured, or unrated; no
  write). Never report UNKNOWN as agreement
- **The `## Done when` outcome** (§3): each named claim with its served `state`
  now (`domain_spec/<name>#<id> unknown`, …), the appended-probe count and whether
  each parsed, every `source_only` flag, and — by name, every time — `ESCAPE:
  no claim — <reason>` when the plan took the escape. `UNKNOWN — <door that
  failed>` when the claims read could not be made; never report that as resolved
- **The evidence manifest** (§2a): quote `stored` from the transition's `vet_evidence` receipt — the count coord **kept**, never the count you sent — and `admitted_on`, the arm that actually carried the transition (`identity` / `graduation` / `no_transition`). **Read both; do not infer either.** ⚠️ Where you sent an `independence` declaration, SAY SO explicitly: `admitted_on` reads `identity` on that path too, so it cannot be quoted as evidence of an actor difference. **The *built but not stored* arm — any condition in §5.4 Step B's table (`no_receipt`, `stored_short`, `field_rejected`, `surface_unavailable`) — REQUIRES its evidence:** name the condition, quote the refusal body coord returned (HTTP status, error code, message) where there was one (`field_rejected`, `surface_unavailable`; for `no_receipt` / `stored_short` quote the response you got instead), and name the §5.4 ladder rung you reached (1 native MCP tool / 2 `coord-revive.sh call` / 3 HTTP twin with a device JWT). A *built but not stored* line without all three (condition, refusal body or response, rung) is not a report of the arm, because the next occurrence must be diagnosable from the report alone. On the REFUSED arm, report the transition as **refused, status unchanged, attestation OWED**, say the record gate was **not registered** and quote coord's `attestation:vetted` gate id (none for `owner_unresolved` / `attester_unresolved`), name the refusal code (`self_attestation_forbidden` / `owner_unresolved` / `attester_unresolved`, with every rung tried on the last) — never the manifest, which admits nothing — and quote `stored` and `admitted_on: no_transition` from the manifest-store upsert's receipt — or, where that upsert met `surface_unavailable`, say no receipt came back and name the finding. On any *built but not stored* arm, also name the `vet-evidence-door-absent` finding §5.4 Step B had you post: its `finding_id`, or the existing row's id you deduped against, or that the post failed and how. A failed post is reported, never a changed verdict
- Open questions you **resolved using the Decision policy**, with the deciding priority in parentheses (e.g. "picked registry-backed lookup (scalability)")
- Anything you flagged for the user that you did NOT auto-fix — exactly the verdict's **surfaced for user** set (Step 1.5): the Decision policy's two surfacing exceptions plus genuine product/scope calls on the `escalation-closed-list`; engineering trade-offs should already be resolved in the plan. Add the verdict's **report notes** (missed work, priority-set gaps) beneath it

**One exception to the 150-word budget:** when the manifest was not stored — no
`vet_evidence` receipt came back, the write door was unreachable, or you are in a
read-only harness — append the manifest JSON itself as a code block *after* the
brief. It does not count against the word limit, because in that case the report
is the manifest's only carrier and dropping it discards the work. When the
receipt DID come back, do not paste it: quote `stored` and `admitted_on` and let
`GET /coord/agent-work-units/<slug>` be the copy of record.

End-of-turn summary: one or two sentences — **when invoked standalone.**

**When invoked as the first half of `/vet-imp`: do NOT end the turn.** There is
no end-of-turn summary here, because this is not the end of the turn. Return
control to the `/vet-imp` orchestrator so it can run its Step 3 VETTED gate and
then invoke `Skill: implement-plan`. Ending the turn at this line is the
mechanical cause of the vet→implement stall diagnosed 2026-07-28: `/vet-plan`
was written as a standalone skill, and when it was composed into `/vet-imp` this
instruction fired and `/vet-imp`'s Steps 3-5 were never reached.

## Rules

- **Reserve before the first `Edit`.** Step 0.2's plan reserve is the exclusion
  primitive for this command; it runs ahead of every write so that a foreign
  `held` stops the run with the plan file untouched. A `held` held by a different
  owner is a STOP, and a reserve that coord could not answer is UNKNOWN — fail
  closed. The only branch that proceeds unreserved is a device with no machine
  UUID at all.
- **Edit the plan, don't rewrite it.** Surgical changes only. Preserve the author's structure unless an entire section is wrong.
- **Cite the code.** Every claim added to the plan should reference a file:line. "Almost certainly exists" is not good enough.
- **Verify memories before quoting them.** `MEMORY.md` entries are point-in-time observations; check the current code before treating a memory as fact.
- **Don't add new phases or scope.** If you find work the plan missed, note it in the report — adding a new phase is a decision for the user.
- **Parallelize research.** Use Glob, Grep, and Read in parallel; spawn `Explore` for broad surveys (or, where the session has a Workflow tool, Workflow agents; effort and ultracode per `agent_playbook/spawn-effort-profiles`, as Step 1.5 points to). When you spawn agents, never end a turn purely "awaiting notification" on their results — completion notifications are an optimization, never a guarantee (the wake-up channel is at-most-once); re-check for finished results on a bounded timer and proceed on evidence. On any nudge / system-reminder wake, FIRST re-check whether the awaited research already finished (evidence over memory), collect it, and continue — never re-spawn completed research.
- **No new files.** The plan file is the only thing you should be writing to.
- **Decide; don't escalate.** Engineering trade-offs surfaced during vetting must be resolved in the plan using the Decision policy. Effort and backward compatibility are not factors. Only kick a question up to the user when it is in the verdict's **surfaced for user** set (Step 1.5): an operator-resource need, a plan too large for orchestration, or a genuine product/scope call on the `escalation-closed-list`.
