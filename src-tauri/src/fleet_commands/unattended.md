---
description: "Session-close holistic audit — answers one question: if NO operator ever reads this session's output, will the implementation still be complete and correct? Classifies every unit of this session's work as LANDED / WATCHED / RECORDED / IMPEDED / DROPPED (plus RECEIPTED-UNVERIFIED for a memory-write receipt no door confirmed), converts every DROPPED item into a durable store, and where no store could hold it, sweeps for unactivated functionality and unimplemented plans before authoring a new one."
argument-hint: "[optional: area to focus on, or a plan slug this session was working]"
allowed-tools: Read, Write, Edit, Bash, PowerShell, Glob, Grep, ToolSearch, Agent, AskUserQuestion
---

# /unattended — will this survive an unread session?

**The predicate.** Assume the transcript of this session is never read by a
human. Assume this session's context is destroyed the moment it closes. Under
that assumption: **does the implementation still reach complete and correct?**

Everything below exists to make that question *answerable per item* rather than
answerable as a feeling. A closing session always *feels* done; the failure mode
this command exists to catch is the item that lives **only in the transcript**.

This is a **holistic audit of the automation loop**, not a code review. You are
measuring how well qontinui — coord, the gate registry, the memory store, the
plan corpus — actually captured the work, and you are repairing what it did not.

> **Autonomous by construction.** This command **acts, then reports** — it
> registers the gates, writes the memories, authors the plans. A command whose
> output an operator must read in order for the work to complete would itself be
> an instance of the defect it measures. Escalate only on the fleet's closed
> list (`escalation-bar` `escalation-closed-list`).

## Step 0 — Re-read served policy LIVE (do not skip, do not use memory of an earlier session)

Run **`/policy list`**, then fetch each of the documents this audit turns on
that is not held (below):

`planning-and-scope` (`finish-to-zero`), `session-protocol`, `operating-rules`,
`verification-and-evidence`, `memory-and-notes`, `coordination`
(`gate-read-back`), `escalation-bar`, `git-operations`.

**Policy is re-read at CLOSEOUT, not only at session start.** Documents version
mid-session; a declaration made against v5 goes stale when v6 lands, and this
command's entire output is a set of declarations. Record the version of each
document you read and cite it in the report.

**The listing is mandatory every run. Whether a body must be fetched again
depends on two things.** Run `/policy list` at the start of this `/unattended`
run. Each line gives a document's `current_version`. Then decide, per document:

- **fetched:** this `/unattended` run fetched the body.
- **held:** this session already holds the body at the version the listing
  shows now, and can point to where it got it. Fetching an unchanged version
  again returns the same text, so it adds nothing. There are two ways to hold a
  body:
  - an earlier fetch by this session (`coord_get_prompt_document`, `/policy
    get`, or the HTTP door), at the same version the listing shows now.

    The fetch must also have been made for the same tenant as this run's
    listing. Doors can act for different tenants. A sibling `.mcp.json` nonce
    on the loopback rung, the bootstrap credential, or a hand HTTP fetch on
    another JWT can each serve another tenant's document at the same version
    number. So call `coord_query_identity` over the door, and with the
    credential, that carried the fetch. Call it again over the door that
    carried this run's listing. Either call may be made in the same turn as
    the fetch or the listing, or now. Each answer's TOP-LEVEL `tenant_id`
    counts, never an entry of `device_tenant_bindings.tenant_ids[]`. The fetch
    establishes held only when the two uuids are equal, compared
    case-insensitively. It cannot establish held when:
    - either door cannot answer `coord_query_identity` with that same
      credential (including a door that no longer answers), or answers it
      with a null top-level `tenant_id`. This covers the hand-written HTTP
      routes and the file mirrors: the mirrors carry no tenant at all;
    - the two uuids differ (the body is ANOTHER tenant's document, whatever
      its version says);
    - either answer carries a `TENANT MISMATCH:` or `TENANT UNVERIFIED:`
      notice. The runner's coord-mcp proxy adds these to `coord_query_identity`
      answers when the answering tenant is not the tenant of the repo the
      session was spawned in (or the tenant named at spawn), or when it could
      not tell.

    A notice refuses held; its absence proves nothing. Only a call that passed
    through the runner's coord-mcp proxy can carry one, and many calls do not.
    The generic remote `/mcp` door never does. A stdio `coord-mcp-shim.py`
    entry can fall through to it per call, and says so only in `_meta`, which
    the model does not see. A runner build without `coord_mcp_tenant.rs` emits
    none at all. So when no notice appears, the uuid equality alone decides.
  - a body the runner injected at spawn or resume, under a header naming the
    document and version (the `===== policy/<name> (v<N>) =====` block). In
    practice this covers `session-protocol`. Compare the header's version with
    this run's listing: on resume the runner can re-send an older block, and a
    header that does not carry a `v<N>` version cannot establish held.

    Compare the block's TENANT too. A runner carrying plan
    `2026-11-13-runner-policy-injection-uses-the-device-default-tenant-not-the-sessions`
    puts a `[tenant: <slug> <uuid>]` line directly under that header; the
    word before the closing `]` is the uuid of the tenant the block was read
    for (the slug may be the two words `slug unknown`). The block establishes
    held only when this run's `/policy list` was carried by `/policy` Step 1
    (this session's native coord-mcp tools) AND that uuid equals, compared
    case-insensitively, the TOP-LEVEL `tenant_id` that `coord_query_identity`
    returns over those same native tools (never an entry of
    `device_tenant_bindings.tenant_ids[]`, which lists every tenant the
    device is bound to). It cannot establish held when:
    - this run's listing came over any other rung of `/policy`: those carry
      another credential or file, or no tenant at all, so they do not show
      which tenant this session's own coord-mcp reads;
    - the acting tenant could not be read (no answer, or a null top-level
      `tenant_id`);
    - the tenant line has no uuid before its `]`, or names a different uuid
      (the block is ANOTHER tenant's document, whatever its version says);
    - the block has no tenant line at all. A runner without that plan fills
      the block from its own credential's tenant, and this rule does not try
      to reconstruct which tenant that was; fetch the body instead;
    - that `coord_query_identity` answer carries a `TENANT MISMATCH:` or
      `TENANT UNVERIFIED:` notice. Even when the uuids match, that notice means
      the acting tenant is not the tenant of the repo the session was spawned
      in (or the tenant named at spawn), or the proxy could not tell. As in
      the earlier-fetch arm, the notice's absence proves nothing, and the uuid
      comparison above still decides.

  A served version number is treated as naming fixed content: an edit to a
  document's body bumps its version. "Held" needs a pointer, which the Step 4
  line carries. A body remembered from an earlier session, or a version you
  think you know, is not held.
- **NOT READ:** everything else. That includes a document whose version moved
  since the body you hold.

**Stop decisions need all eight fetched fresh in this run, and each decision
checked or re-checked against them.**
A stop decision is any of these, made anywhere in this session:

- writing a row as `IMPEDED (operator_reserved)`;
- writing any unit with `(no_agent_door)`, whatever its state, or otherwise
  deciding that a step has no agent door;
- asking the operator anything (`coord_ask_question`, `/ask-operator`), or
  handing an item to the operator (a hand-off finding, `/blocked`, a
  recommendation in place of doing it);
- declining, deferring or handing back work this session was assigned or
  found, including a scope cut, a decision not to adopt, and a stand-down from
  a gate continuation;
- recording a POLICY_GAP in place of taking the action;
- a `deferred` row in the POLICY_COMPLIANCE footer that served
  `session-protocol` Step 3 requires.

"Held" never counts for a stop decision. So when any step from Step 1 on is
about to produce one, go back to Step 0 first and fetch all eight in this run. Then
check it in one of two ways:

- **checked:** a decision made during this `/unattended` run is made after that
  fetch, against those bodies;
- **re-checked:** a decision made earlier in the session (before this run) is
  re-checked against this run's bodies. If the bodies say the decision was
  wrong, undo it: do the work, withdraw the question, and change the row.
  Record the outcome as `re-checked (upheld)` or
  `re-checked (reversed → <new row state>)`. A re-check that finds the
  decision wrong and cannot finish the undo in this run makes that unit
  DROPPED (owed agent work), converted through Step 2. Record it as
  `re-checked (reversal unfinished → DROPPED)`, never as `upheld` or
  `reversed`.

Fetching the bodies does not check a decision. Each stop decision records which
of the two it got, and Step 4 carries it.

These are the decisions a skipped clause has already got wrong. On 2026-10-04
a closeout read three of the eight (plus `agent-restricted-actions`, which is
not among them), skipped `operating-rules`, and escalated as an operator
reservation a step that `operating-rules`
`operator-asks-are-decisions-never-api-calls` assigns to the agent. The clauses
cite one another, and the one that decides a stop is often in the document you
skipped. A version that has not moved since session start is no protection
there: the session may never have read the clause that applies.

**How it reaches the verdict.** Step 4 carries the required fleet policy read
this run line, listing each of the eight with its state, and a separate
**policy-read confidence** line. A run that made no stop decision has nothing a
`NOT READ` could have got wrong, so on such a run a `NOT READ` lowers
confidence to PARTIAL and leaves the work verdict alone. On a run that made a
stop decision, any of the eight that is not `fetched` makes the work verdict
INCOMPLETE, because the decision itself is then unchecked. So does a stop
decision that carries none of the four Step 4 markers. Until coord can
issue a read receipt (plan
`2026-10-04-a-missing-agent-door-was-escalated-as-an-operator-reservation`,
Slice 5), both lines are self-reported, and the report says that too.

If the policy door is unreachable on every transport, say so explicitly and name
the failure you actually saw. **An unreadable policy door is UNKNOWN, not "no
policy"** — do not proceed as if unconstrained.

## Step 1 — Classify every unit of this session's work

Enumerate what this session actually did. Sources, in order of trustworthiness:

1. **Committed tree** — `git log` on every touched repo/worktree. Verify the
   **committed** tree, not the working tree; post-rebase and post-review edits
   sit uncommitted and vanish with the session.
2. **PRs** authored by this session (`/pr-status`, `mine=true` — fresh from
   coord's twin, never from memory). This list is not filtered by state: a PR
   that is no longer open can still appear, with `pr_state: merged` if coord
   landed it (coord stamps that for both land shapes) or `closed` if its author
   closed it (usually — but coord's land provenance can lag the close, or be lost on
   a dying land until a backfill heals it, if one does; the close comment, not
   `pr_state`, says whether a close was deliberate). Or it can be gone once its
   worktree is released. In every case nothing on the card covers commits pushed
   to its branch after the close; the WATCHED rule below the table is what
   catches that.
3. **Registered coord gates** anchored to this session's work (`/gate-sweep`).
4. **The transcript itself** — the residue. Anything that appears *only* here is
   by definition a candidate DROPPED item.
5. **The plan document itself, as its own unit.** The `.md` this session vetted,
   stamped or shipped is a unit of work, not a byproduct of one — and it is the
   unit sessions systematically forget to classify, because the code landing
   *feels* like the whole delivery. It is not: with no archive directory, git
   history on `origin/main` is the only thing preserving a finished plan
   (`/implement-plan` Step 6 item 2), so an unlanded plan file is a lost record
   even when every line of its code is on `main`.

   Classify it by the SAME `origin/main` content check the table demands below,
   after a `fetch`: the stamped file's content hash must equal `origin/main`'s
   blob at its path. That read-back now lives in `scripts/land-plan-stamp.sh`,
   which `/implement-plan` Step 6 item 3 calls: after a fresh fetch it hashes
   the blob at the ref and exits 3 on a missing path or a different blob, so a
   `LANDED` verdict line from it has passed the check — and a `PROPOSED` one has
   NOT landed, it is on a fresh branch awaiting its PR. An existence check is not enough, because after a stranded
   stamp push an earlier, unstamped version is already at that path. **A plan that is committed and pushed is not thereby LANDED**: a bare
   `git push` lands it on whatever branch the plans checkout was on, and nothing
   opens a PR for that branch or merges it. Measured 2026-09-02 on
   the fleet's plans repo: 45 plan files reachable only from unlanded remote
   branches, the oldest ~4 months stale. A plan whose read-back fails is
   **DROPPED** — route it to a store in Step 2 by landing it per
   `/implement-plan` Step 6 item 3, which is the durable store for this class.
6. **On-disk-only state** — what exists only on this box's disk dies with the
   session, and source 1 reads the committed tree only. First enumerate the
   TREES: this session's coord allocations, every repo source 1 walks, and any
   other path the transcript shows this session editing. Read the allocations
   as the union of two sources:
   - the `allocate-worktree.sh` output lines in this session's WHOLE transcript:
     `<config-dir>/projects/*/$CLAUDE_CODE_SESSION_ID.jsonl`, the subagent files
     beside it (`<id>/subagents/*.jsonl`), and any earlier file a resume
     continued from. A subagent's allocation can be filed with no session id,
     so the coord read below cannot show it;
   - `coord_session_worktrees` in KEYED mode
     (`{"claude_code_session_ids":["<this session's id>"]}`, no other argument).
     Take the rows from whichever of `sessions[]` or `unknown[]` holds the id.
     An unfiltered read is the wrong read: it is the tenant's first page, so it
     says nothing about this session. A reply with no `claudeCodeSessionIds`
     echo came from a coord that ignored the key, so use the output lines alone.

   Find a row's tree with
   `git -C <a checkout of that repo> worktree list --porcelain`: the worktree
   whose path holds the agent id from the row's `worktreePath` (a session can
   switch its tree to another branch), else the one on the row's branch, unless
   its path holds another allocation's agent id, which makes it a peer's tree.
   `worktreePath` is a spelling, not a location: a runner-spawned session's own
   tree usually lives under `qontinui-worktrees/` while its row says
   `agent-worktrees/`. Then run these checks per tree. Each check is scoped to
   THAT tree.

   **A tree that is not one of this session's coord allocations is SHARED**
   (a primary checkout, or a peer's tree). Its local `main` routinely holds a
   peer's unpushed commit and its stash stack holds peers' stashes. In a
   shared tree, count ONLY state this session owns: a path this session wrote,
   a commit this session made, a stash the transcript shows this session
   created. Everything else there is **peer state**. Peer state is never a
   DROPPED unit, and it is never committed, pushed or popped by this session
   (`git-operations` `shared-checkout-route-around`). It goes on Step 4.9's
   informational line and nowhere else. A commit's owner is read from its
   `Session-Id:` trailer: this session's id is this session's; another
   session's id is peer state. A commit with NO trailer is **unattributed**,
   and the transcript check is then mandatory. If the transcript does not
   settle it, and its author email is this session's git identity AND its
   commit time falls inside this session's window (session start to now), it
   gets its own `  unattributed (not settled): <tree>: <sha>` line and the
   headline is UNKNOWN: it may be this session's work. Any other unsettled
   unattributed commit goes on the peer-state line. The identity is
   `git -C <tree> config user.email`. The session start is the first
   `timestamp` in `<config-dir>/projects/*/$CLAUDE_CODE_SESSION_ID.jsonl`,
   else the coord row's `started_at`; when neither is readable the window is
   unbounded, so every unsettled commit carrying this identity is UNKNOWN. On
   a single-author box the email check narrows nothing (every commit carries
   it), and the window alone decides.
   - **Uncommitted:** `git -C <tree> status --porcelain --untracked-files=all`.
     Any untracked path is found (in a shared tree, only paths this session
     wrote). Untracked files are outside every `refs/wip/` snapshot;
     `.gitignore`d files are not listed, by design. Classify the tracked
     changes with
     `bash <workspace-root>/qontinui-claude-config/scripts/dirty-provenance.sh --json <tree>`
     and read the JSON, not only the exit code: exit 1 also covers
     `EOL_REWRITE_ONLY`, a tree whose only UNIQUE files are line-ending
     rewrites of the upstream tip's own blob. A non-empty top-level `error`, a
     body that does not parse, or an exit other than 0/1/3 is UNKNOWN. A body
     with no `content_unique_count` field comes from a copy that predates it:
     there exit 1 is found, never read as a count of 0, and the rest of this
     rule does not apply. Otherwise: `content_unique_count > 0` or
     `outside_footprint_count > 0` is found; otherwise `unknown_count > 0` is
     UNKNOWN; otherwise clean. A UNIQUE file with
     `content_upstream: true` is clean, because nothing in it exists only on
     disk. For a clean tree anyway, name its remedy,
     `git restore --source=<upstream> --worktree -- <path>` (`<upstream>` is
     the JSON's `upstream`). In a shared tree the counts judge every file,
     peers' included, so read `files[]` only for the paths this session
     wrote. Per file, `class: UNKNOWN` is UNKNOWN (it wins over
     `restorable: false`), then `class: UNIQUE` with `content_upstream: true`
     is clean, then `class: UNIQUE` or `restorable: false` is found, and
     `restorable: true` is clean. A path of this session's that is absent
     from `files[]` is clean only when `error` is empty.
   - **Unpushed commits:** `git -C <tree> fetch --prune` (without `--prune`, a
     remote branch deleted before it landed still hides the commits it held),
     then `git -C <tree> rev-list HEAD --not --remotes` (also for a branch this
     session's allocation reserved, when HEAD is elsewhere). In a shared tree,
     sort each sha by owner (above) with
     `git -C <tree> log --no-walk --format='%H %ae %cI %(trailers:key=Session-Id,valueonly)' <sha>...`.
     A non-empty answer is **not yet found**: coord rebase-lands and reaps the
     remote branch, so a landed branch's original commits are on no remote.
     A commit Step 5's commit-message route calls superseded (its item 5,
     once the PR's branch on the remote holds the commit the route built)
     is not unpushed either: leave it out, and an answer left empty is
     clean.
     Settle the rest with
     `bash <workspace-root>/qontinui-claude-config/scripts/classify-branch-state.sh <tree>`:
     exit 0 clean, 3 UNKNOWN, 1 / 2 escalate. Escalate through the patch-id
     rule below the table ("Escalate every patch-id `UNLANDED` to a per-file
     BLOB comparison"), or through
     `bash <workspace-root>/qontinui-claude-config/scripts/land-evidence.sh <tree>`:
     exit 0 clean, 1 / 2 found, 3 / 5 UNKNOWN, anything else UNKNOWN. Never
     treat 5 as 0. It is found only when an addition is shown missing from
     `main`; unsettled is UNKNOWN
     [policy: `verification-and-evidence` `an-unknown-input-must-not-fire-a-detector`].
     **In a shared tree, neither tool's tree-wide verdict is this session's**
     unless every ahead commit is this session's. Both judge the whole branch,
     a peer's commits included, and `classify-branch-state.sh` also forces
     `UNIQUE_WIP` on uncommitted changes, which in a shared tree are usually a
     peer's. So run `land-evidence.sh --json <tree>` and read `commits[]` only
     for this session's shas, by each entry's `verdict` field:
     `PROVEN_LANDED` is clean only when the
     top-level `ahead_merge_commits` is exactly 0 (a merge commit on the branch
     is what patch-level evidence under-reads), `PARTIAL` / `NONE` is found,
     anything else is UNKNOWN. A session sha absent from `commits[]` is
     UNKNOWN, never clean. Step 2 then routes only those commits
     (a fresh branch carrying them), never a push of a `main` that carries a
     peer's commit.
   - **Stashes:** `git -C <tree> stash list`, keeping only entries whose
     `WIP on <branch>:` / `On <branch>:` names this tree's branch. In a shared
     tree, keep only a stash the transcript shows this session created. When
     that cannot be established, the stash is peer state.
   - **Missing directory:** clean only when its branch's PR reads merged
     (source 2) or its content is proven landed; otherwise UNKNOWN.

   Each found item is a **DROPPED** unit. Step 2 converts it: commit and push
   it, or record where it lives and why it stays. A check that could not run
   (a git error, a helper answering UNKNOWN / INCOMPLETE) is UNKNOWN for that
   tree, never clean. So is an enumeration that could not be read
   [policy: `verification-and-evidence` `silent-empty-is-unknown`]. Step 4.9
   re-runs these checks after Step 2's conversions.

Now put **every** unit into exactly one terminal state:

| State | Meaning | Evidence required |
|---|---|---|
| **LANDED** | On `main`, verified **by content** on `origin/main` | The landed SHA plus the content check. `gh` PR state is not evidence in EITHER direction — `closed, merged=false` and `MERGED` with `mergeCommit.oid == headRefOid` are **both** normal coord lands (`coord-ff-lands.md`). Ancestry only on the LANDED sha, never the head |
| **WATCHED** | Incomplete, but a coord gate watches the trigger and can resume it after every session dies | `gate_id`, **read back** after registration (`coordination` `gate-read-back`) |
| **RECORDED** | Not resumable work, but a durable record exists so the next session need not re-derive it | The memory record id / plan slug / policy clause |
| **RECEIPTED-UNVERIFIED** | A 2c memory write returned a `memory_id`, but no door CONFIRMED the row: no read-back door was reachable, or the by-id read was not served or UNKNOWN and search did not find it. Memory-write receipts only; counts as neither RECORDED nor DROPPED | The `memory_id` plus each named read-back door failure or zero-hit query (2c's by-id read-back rule) |
| **IMPEDED** | Not done, for one of exactly two causes, written in the row as `IMPEDED (<cause>)`. **`environment`**: a condition that is **currently true, environmental and shared** blocks it, and that condition is now posted where the next session will be handed it. **`operator_reserved`**: a served clause reserves the step or decision to the operator, and the hand-off is recorded (see the paragraph under this table). A missing agent door is never IMPEDED (the `no_agent_door` paragraph below) | `environment`: the returned `finding_id`. `operator_reserved`: the clause quoted as `<doc>@<current_version> <clause>`, for closed-list item 2 also the door test's `class: "B"` verdict, and the `question_id` or hand-off `finding_id`. Cite an `alert_key` too *if you actually have one* — `GET /coord/alerts` takes a device JWT, and coord#1601 added a machine arm over a closed allowlist (`FLEET_INFRA_MACHINE_KINDS`), but that arm is **legacy-posture only** and production runs `COORD_ALERTS_TENANT_STRICT=1`, so it never fires. What decides whether you can read this class is your principal's **tenant**, not its kind — measure yours before reading a quiet result in either direction: from the system tenant it is a real read, from an ordinary tenant it is UNKNOWN. Table: `coord-gates-and-access.md` -> "A `200` from a fleet read is not a COMPLETE answer"; mechanics in the alerts note under 2b-findings. Where the blocker is an agent-responder alert, read it from the agent queue, `GET /coord/alerts/queue` (same visibility): a live claim on it means another agent is working it, so cite the row and its claimant rather than working it in parallel. A `404` there, or a body naming `schema_migration_pending`, means the queue is not served yet: cite from `/coord/alerts` and say so. Any other `5xx` is transient: retry |
| **DROPPED** | Exists only in this transcript | — |

IMPEDED is a *converted* state, not a softer DROPPED: it is earned by the
returned id, never by the blocker being real. An item whose post returned no
id (no `finding_id`, or for `operator_reserved` no `question_id` or hand-off
`finding_id`) is **DROPPED**, exactly as a gate you did not read back is.

**`operator_reserved` needs the clause, not the belief.** The row quotes the
reserving clause from the `agent-restricted-actions` catalog or the
`escalation-bar` closed list. When that clause is closed-list item 2, the row
also carries the door test's verdict with `class: "B"` and the reason only a
human can grant the resource (`/next-move` C0, "Item 2 is a hit only after the
door test"). No quoted clause, or a door test that answered A, means the row is
not `operator_reserved`: it is the next case.

**A missing agent door is NOT IMPEDED. It is agent work, and it is owed.** This
covers any blocker that is only the absence of a door an agent can open for a
mechanical step: an operator-only route, a refusal such as
`no_agent_clearable_hits`, a route with no agent twin. A missing door for a
mechanical action is NOT a closed-list item-2 hit, because building the door is
agent work [policy: operator-asks-are-decisions-never-api-calls]. Find a door in
flight first:

```bash
python3 <workspace-root>/qontinui-claude-config/scripts/escalation-door-test.py search \
  --terms "<words from the refusal>" --plans-repo <workspace-root>/qontinui-dev-notes; echo "search exit=$?"
```

It prints its JSON; exit 3 means a half of the search failed, which is UNKNOWN,
never "no door", and so is a cut result (a term in `truncated_terms`, or
`prs`/`plans` shorter than `prs_matched`/`plans_matched`).

Then land or adopt the confirmed door, or build it, and take the step as an
agent. The unit ends in one of three states, never IMPEDED:
- **LANDED**: the door landed and the step ran.
- **WATCHED**: a read-back gate watches the door (its PR's land, or, when the
  door is still to be built, a time or plan trigger), and its continuation
  builds or lands the door and then runs the step as an agent. A gate whose
  clearance is an operator doing the step does not count.
- **DROPPED**: neither of the above. A plan alone (RECORDED) does not discharge
  it: pair the plan with such a gate
  [policy: operator-asks-are-decisions-never-api-calls].

Write `(no_agent_door)` after the state, so a reader can tell owed agent work
from a hand-off that really needs the operator.

**A commit on a pushed branch that is not on `origin/main` by content cannot be
WATCHED unless a PR carries it — or a plan lane holds it released.** The lane
arm is served `planning-and-scope`
`a-released-lane-plan-is-watched-by-its-read-back-lane-close-gate` (plan
`2026-12-12-plans-land-in-lanes-so-one-pr-carries-several-plans`, POLICY_GAP 2;
`/implement-plan` "Lane mode (`--lane`)" L5). Read the clause live; it governs
over this summary. A commit this session released into a plan lane is WATCHED,
and does not hold the session open, only when ALL of these were read back:
1. `lane.sh status --lane <owner/repo>/<name>` (exit 0, a `STATUS` line)
   naming the plan in `stems=`, and the lane branch tip on origin containing
   the plan's commits, identified by their `Plan:` trailers (a close's rebase
   changes their hashes);
2. while no lane PR exists, BOTH the batch's lane close gate (a `time_elapsed`
   gate no later than the batch's close trigger, whose `run_skill`
   continuation closes the batch) AND its backstop `time_elapsed` gate at the
   trigger + 2 h, each read back with `armed && will_dispatch` and its gate id
   in full; once the batch has closed, the lane PR's `pr_merged` gate naming
   the plan, read back the same way — from then on the ordinary PR rule below
   governs;
3. the lane ledger — in the LANE repo on origin, `refs/lanes/<name>/ledger` —
   carrying this plan's release row (its commit range and review id) AND the
   batch's `gates` row that `lane.sh record-gates` writes AFTER both gates of
   item 2 were read back, naming those same gate ids. Gates read back but not
   recorded (`record-gates` answered `UNKNOWN`, or was never run) are not yet
   the watch.

A gate other than the batch's own close and backstop gates never satisfies
item 2, and a gate that cannot be read back is not a watch. A RELEASED lane
commit that fails only item 3 (both gates read back, `record-gates` still
`UNKNOWN`) is `IMPEDED (environment)` with the coord finding `/implement-plan`
L5 item 3 posts. It is never DROPPED and never sent down the fresh-branch path:
the batch already carries it, and a PR of its own would land it twice. A `lane.sh` verdict
other than `STATUS` (`UNKNOWN`, a usage exit, an absent script) is not evidence
either way. Unreleased lane work, a branch with no ledger row, and a lane
outside the clause's bounds (qontinui/qontinui-coord lanes of that plan only,
until the clause expires) are NOT covered: such a commit is DROPPED unless the
PR arm holds.

A commit evicted to `lane-evict/<stem>/…` is out of the lane. An evict ref
never gets a PR of its own, and is never sent down the fresh-branch path:
`/implement-plan` L6 replays its commits onto a fresh allocation instead.
Judge the evict ref as ONE unit:
- **Carried**: a PR carrying the plan's `Plan: <stem>` marker, whose head is
  not a `lane/<name>/*` branch, was opened after the evict by the replay run.
  The lane PR never counts: it lists every stem released into the batch. Judge
  that PR by the PR arm below.
  `git patch-id --stable` only corroborates, and a miss there is not a miss.
  The replay recommits the wip commit's contents and may resolve conflicts,
  so its patches change.
- **Replay waiting or running**: WATCHED when `coord_watch_verdict` reads
  `watched` on any of the plan's `lane-evict <stem> replay*` gates, open or
  cleared. A cleared gate whose replay run is live reads `watched` too. An
  open `lane-evict <stem> replay hold` gate is `IMPEDED (environment)`
  instead, with the finding id L6 posted and the hold's gate id.
- **A regeneration evict** (`/implement-plan` L6 defines it): RECORDED by the
  closer's finding, and never replayed. The next close regenerates the
  inventory, and that regeneration is only correct on top of the lane batch.
- **Otherwise**: DROPPED. Step 2 registers L2's 60 s replay gate for the plan
  and reads it back. It never replays the ref inline.

For the PR arm, whether a PR carries the commit is decided by
`knowledge-base/qontinui-specific/coord-ff-lands.md` → "Pushing to a branch
whose PR may already have landed":
- An OPEN PR is necessary but not sufficient (phantom-open).
- A CLOSED or MERGED PR carries nothing pushed after its close.
- Landed-ness is per-commit `git patch-id --stable`, never
  `git merge-base --is-ancestor`, because after a rebase-land your SHA is never
  on `main`.
- **But patch-id UNDER-REPORTS too, and a patch-id `UNLANDED` is therefore
  UNKNOWN rather than a strand.** It is sound only on a branch nothing merged
  INTO. Where coord's merge orchestrator merged `main` into the branch before
  landing it — which it does routinely to clear a conflict, leaving a
  `Merge branch 'main' into …` commit on the branch — the patch coord finally
  lands is not the patch your commit carried, so the hash does not match. The
  merge commits themselves never match either, for the same reason.
- **Escalate every patch-id `UNLANDED` to a per-file BLOB comparison before
  recording anything.** For each file the branch changed against its base,
  compare `git rev-parse <tip>:<path>` against `git rev-parse origin/main:<path>`;
  an identical blob sha means that file's content is on `main` whatever any
  commit-level test said. Read the residue carefully: a file that DIFFERS is
  only a strand if YOUR change is the thing missing from it — `main` moving on
  after the land edits your files legitimately, so grep `main` for your own
  additions in exactly those files before concluding.
- This is a DETECTING consumer and the firing condition is "not found on
  `main`", so an input you could not measure must not reach it
  [policy: `verification-and-evidence` `an-unknown-input-must-not-fire-a-detector`].
  Recording a strand off patch-id alone manufactures a false one, and the
  remediation it triggers re-proposes landed work.
  MEASURED 2026-09-28 on `qontinui/qontinui-runner#1597`: patch-id called 2 of
  8 non-merge commits UNLANDED, including the one that created a 1054-line new
  file that was on `main` the whole time. 32 of the branch's 35 files were
  byte-identical to `main` and the other 3 carried every one of its additions.
  Coord memory `383738fd-4f6d-4b0e-90b0-44443cf4438a`.

Read it with `gh pr list --head <branch> --state all --json number,state,headRefOid`.
Without `--state all`, an empty answer cannot tell "no PR yet" from "PR closed
under you". A carrying PR alone does not make the commit WATCHED: the table's `gate_id`
evidence still applies. A `pr_merged` gate on a PR that no longer carries the
commit does not watch it, and neither does a `commit_live` gate on that PR's
post-land SHA, because both clear on the land itself. Such a commit is
**DROPPED**; route it by that section's fresh-branch path. Plan
`2026-08-30-a-closed-pr-strands-every-later-push-to-its-branch` measured at
least 27 such branches fleet-wide on 2026-09-01.

**Run the per-branch check above for EVERY branch this session pushed to, and
classify from it.** It is the only check that sees both stranding shapes, and
nothing below replaces it or lets you skip it for any branch. If the check
itself fails on a branch — `gh` unauthenticated, rate-limited, refusing —
nothing below can substitute for it. A commit already shown to be on
`origin/main` by content is LANDED and needs no PR at all, so the failure
changes nothing for it. Every OTHER commit on that branch is **DROPPED** on
the failure alone: name the failure in the record, because an unverifiable
commit captured is recoverable and an unverifiable commit assumed landed is
not. The classification does not wait on the record landing anywhere; Step 2
owns where it goes.

**Then, additively, the server-side cross-check.** That plan's Phase 3 merged
to `origin/main` as `qontinui/qontinui-coord`**#2076** on 2026-09-11, adding
an `unproposed_branches` list to `coord_query_train_health`. LANDED is not
SERVED — whether the coord instance answering YOU carries it is a separate
fact you read rather than assume. Measured on
the fleet's plans repo: **absent** at 2026-09-11T23:50Z, **present**
(`[]`, `unproposed_branches_total: 0`,
`unproposed_branches_truncated: false`) at 2026-09-12T00:41Z — the deploy
went through in between. That is a dated observation, not a guarantee for
your box: read the table below rather than expecting any particular row from
it. If `coord_query_train_health` is not a visible tool, load it with
`ToolSearch` first. Then call it once per repo this session pushed to, with
`repo` as the full `owner/name` slug (`<owner>/<repo>`), not the
bare name every other line here uses. Classify the RESPONSE before you read
anything into a branch:

| What you see | What it is | Verdict |
|---|---|---|
| the `unproposed_branches` key is **absent**, and the payload is an ordinary train-health object | the coord build serving you predates `qontinui/qontinui-coord`#2076 | UNKNOWN |
| the payload is a lone `{note}` — no `repo`, no `as_of` — naming a **tenant-blind token** | a credential problem, not a repo problem: the tenant comes from the verified identity, never from arguments, so it repeats on every repo. Retry over a tenant-bound door — the native MCP tool, or `coord-revive.sh call` against a proxy nonce, both of which carry a device identity — rather than over whatever bearer produced this | UNKNOWN after one such retry; record it as a credential condition, not as a repo fact |
| the payload is `{repo, as_of, note}` naming that repo as outside your tenant's **coord authority** | TWO artifacts look exactly like this before a real one does. (a) A bare slug: the authority test is exact string equality against `canonical_repos ∪ tenant_repos` with no trimming and no owner-prefixing, so a bare `<repo>` lands HERE rather than erroring — re-issue with the full `owner/name`. (b) A credential that is not tenant-bound: a door the resolver marks `PARTIAL` answers every tenant-scoped read vacuously, and **it answers exactly this note**. So the test is the door, not the repo count: only a correct slug over a NON-`PARTIAL` door makes this a statement about the repo. Seeing it on every repo you tried is corroboration of a credential artifact, not the test — one repo is the ordinary closeout | UNKNOWN. Once both are excluded, stop expecting it for that repo for the rest of this closeout — but never write it down as a permanent fact; authority is mutable state |
| the key is present and **`null`** | coord's own record read failed. If `superseded_candidate_heads_basis` beside it says the merge-proposal tables are missing, no derivation ran at all. (`table_provisioned` is NOT this discriminator — it reports the CI-samples table and appears on ordinary payloads too) | UNKNOWN |
| a client-side **`InputValidationError`**, naming no accepted arguments | the tool's schema is not loaded — nothing was sent. `ToolSearch`, then re-issue | not a reading yet; UNKNOWN if it recurs after one load |
| coord answers **`unknown_argument`** and names the accepted set | your argument name is wrong — and this also PROVES the transport is live end to end. Fix the name against what it printed and re-issue ONCE | UNKNOWN if it refuses again |
| the tool is **unreachable**, or answers `Command failed with no output` | a dead cached transport, not a verdict — but reviving it is `/coord-revive`'s job, not this step's. This cross-check is additive and every commit already has its terminal state, so do NOT spend the closeout resurrecting a door for it. Resolve the door only if this closeout needs coord for something else (a finding, a gate, a memory write); those steps carry their own recovery | UNKNOWN |
| the key is present and holds a **list** | a reading | read it as below |
| **anything else** | not a reading | UNKNOWN |

Record in the closeout which row you landed on. **No row of that table
classifies anything by itself** — a reading only corroborates, or CHANGES an
already-classified commit toward capture (the asymmetric rule below).
Nothing here produces a first classification and nothing here clears one;
the only transition it can cause is landed → DROPPED. An UNKNOWN therefore never
leaves a unit unclassified: the per-branch check has already given every
commit its terminal state.

**What a list adds, and only adds.** Each entry is coord's observation at
`last_seen_at`, not a live read, and coord proves containment with
`git merge-tree` tree equality rather than the per-commit
`git patch-id --stable` this section uses — the same PROPERTY by a different
algorithm, so the two can disagree.

- An entry naming a branch you pushed to, whose `tip_sha` is the tip you
  pushed, **corroborates** a DROPPED you already reached. Match on `tip_sha`,
  not on the branch name alone: the list is already scoped to one repo, so a
  name match is the same remote ref — but the recorded tip may be a PEER's
  push to a branch you share, not yours. A name match with a DIFFERENT
  `tip_sha` is UNKNOWN — your own later push that coord has not re-probed, or
  a peer's — and on its own decides nothing.
- **Disagreement is asymmetric, because only one direction loses work.**
  Coord naming COMMITS you classified as landed — its `commits` list, not
  the branch as a whole; this section is per-commit throughout — wins
  **whatever the entry's `tip_sha` says**. Match them the way the entry
  allows: each element is `{short_sha, subject}` and carries **no full sha**,
  `short_sha` being what `git log --format=%h` printed, so test whether your
  commit's full sha STARTS WITH that `short_sha` (and corroborate on
  `subject`). Comparing 40-character shas against this list matches nothing,
  ever, and reads as "coord corroborates nothing" — which is the one failure
  this rule exists to prevent. **A no-match is only conclusive when `elided`
  is 0.** The listed commits are the OLDEST of the run coord examined, not
  the newest: coord walks the branch oldest-first and keeps the first 20, so
  `elided` counts the ones nearest the tip — which, on a branch this session
  pushed to, are this session's own. If `elided > 0` and none of your commits
  matches, the entry still may name them and the list cannot tell you.
  Treat that as coord naming them, for the reason this bullet gives
  throughout: over-capturing costs a record, under-capturing loses the work.
  That is also the one place the previous
  bullet's "a tip mismatch decides nothing" is overridden, because
  over-capturing costs a redundant durable record and under-capturing loses
  the work. **It moves CAPTURE, not remediation:** treat those commits as
  DROPPED for Steps 2 and 3, and let the fresh-branch path's own per-commit
  guard ("if nothing is unlanded, nothing is owed") decide whether a new PR
  is actually owed — coord's entry is an observation at `last_seen_at` and
  the re-probe is memo-bounded to about one per branch per hour, so a strand
  that landed since can still be listed, and opening a PR off this alone
  would re-propose landed commits. **One case that guard cannot settle,
  because the guard IS per-commit patch-id:** a commit whose patch landed and
  was then reverted. Patch-id matches it on `main` and the guard says nothing
  is owed, while coord's `merge-tree` against the live base correctly says
  the content is not there. Do not let the guard's silence end it — keep the
  capture, and post a coord finding naming the two verdicts and the branch.
  That is the durable store Step 2 would give it anyway, and it needs no
  operator to read this transcript.
  The other direction is the harmless one: coord silent on a branch you
  classified DROPPED changes nothing, because coord cannot clear a strand
  (below). Record the disagreement either way, **with the entry's
  `last_seen_at`**: an entry older than your last push MIGHT be explained by
  staleness and an entry newer than it cannot, so the timestamp is what says
  whether staleness is even available as an explanation. It never decides the
  case on its own — the algorithm difference above produces the same
  disagreement at any age. This list exists partly to be measured.
- The strand's size is `len(commits) + elided`, never `len(commits)` alone:
  the listed commits are capped and `elided` carries the rest. **Report it as
  "at least N" unless you actually read `boundary_beyond_walk: false`** —
  that observed `false` is the only thing that makes the sum exact. `true`
  means the boundary walk hit its cap, so the sum is a floor. Absent or
  `null` means you cannot tell, and you report that the same way a floor is
  reported; an absent key is NOT `false`. Absent is the case you will usually
  meet for as long as the serving build predates
  `qontinui/qontinui-coord`#2077, which added the projection (merged
  2026-09-12; #2076 had written the key into coord's record and left it off
  this door). Treat that as background rather than as the test: the test is
  what the payload in front of you carries. If `elided` is `null` but `commits` is a list,
  `len(commits)` is still a floor — use it. If `commits` itself is `null`
  there is no N at all: say the size is UNKNOWN and name the branch anyway.
- **`cause` narrows what the strand is owed — and narrows LESS than its names
  suggest.** The values are coord's `UnproposedCause` enum, and it is computed
  from exactly two inputs: whether a PR ever named the branch, and whether any
  of the branch's content is already on the base. Do not expect the
  `grew_after_land` shape the exclusions bullet further down uses as its
  example: all three entries the fleet's agent-config repo served at
  2026-09-12T03:24Z read `grew_after_unlanded_close`.
  - `never_proposed` — no PR ever named this branch, and its newest push is
    over 24h old. Owed a PR, subject to the per-commit "if nothing is unlanded,
    nothing is owed" guard. This is the only value that forecloses the
    deliberate-close exception below, and it forecloses it because there is no
    PR to have been closed.
  - `grew_after_land` — a PR named the branch, reached a terminal state, was
    pushed to afterwards, and **some** of the branch's content is on the base.
  - `grew_after_unlanded_close` — the same, with **none** of it on the base.
  **The cause does not read the close reason, so it cannot tell you whether the
  close was deliberate.** `grew_after_land` says only that content containment
  found something; the candidate is any PR in a terminal state, landed or not.
  So on **any** entry carrying a `pr_number`, read the close comment before
  routing it, per `coord-ff-lands.md`'s **"Exception: a deliberate close"** — a
  superseded or abandoned PR is recorded, not re-proposed. The commits are
  still **DROPPED** and still owed a durable record in Step 2 either way; what
  the close comment decides is whether a new PR is owed at all. Say which you
  concluded and on what evidence — "coord listed it" is not that evidence, and
  neither is the cause name.
  `landed_through` is **not** that PR: it is the abbreviated sha of the newest
  commit on the branch already on the base — the boundary the strand starts
  after. The PR is `pr_number`, always. A `null` `landed_through` therefore
  never means an absent PR, and it does not mean a floor either: it is written
  for **two different reasons** and only one of them is a floor. Either no
  boundary was found because none of the branch is on the base (the size is
  EXACT), or the backward walk hit its cap before reaching one (a floor). The
  field that separates them is `boundary_beyond_walk`, exactly as the bullet
  above says — read that, not this one, to decide "at least N". Do not infer
  the cause from it in either direction: a capped walk makes
  `boundary_beyond_walk` true, which reads as "something landed" and yields
  `grew_after_land` — but only where a `pr_number` exists, since an entry with
  no `pr_number` is `never_proposed` whatever the walk did. A non-null
  `landed_through` does not imply a PR either, for the same reason: a branch no
  PR ever named is `never_proposed` however much of its content reached the
  base.
  A cause outside those three is UNKNOWN: name it and route the branch by the
  per-branch check alone. Nothing here overrides that check — `cause` changes
  the REMEDIATION Step 2 and Step 3 owe, never the classification Step 1
  already made.
- `unproposed_branches_truncated: true` means the list was cut at 50;
  `unproposed_branches_total` minus the list's length is how many you did not
  see. Those are UNKNOWN, not absent — and the omission is **not random**:
  the read is oldest-`first_seen_at` first, so truncation drops the newest
  RECORDS. That is against you for a branch this session pushed after its PR
  closed, whose record would have been minted just now. It is not the reason
  a never-proposed branch of yours is missing (that is the 24h hold below),
  and a branch coord recorded earlier has an old `first_seen_at` and survives
  the cut.

**A branch missing from the list is never evidence that it is fine** — not
when the list is empty, and not when it is present, non-empty and untruncated.
Things coord's record cannot or does not name:

- a branch stranded behind a **phantom-open** PR (OPEN, but its head already
  on `origin/main` by content — the case
  `knowledge-base/qontinui-specific/coord-ff-lands.md` names). The two
  minting arms exclude such a branch in SQL and the re-probe arm's rows are
  cleared by the resolve pass that runs first on every sweep, so no route
  reaches it — and none of the three `cause` values covers it. Invisible
  **by construction**;
- a **never-proposed branch whose newest push is under 24h old**, which coord
  holds back deliberately because a fresh push with no PR is the normal
  authoring flow. This session's pushes are minutes old, so a branch you
  pushed, never proposed, and that coord holds **no existing record for**
  cannot appear yet. A branch coord already recorded is re-probed with no age
  gate, so it can appear at your newest tip — that entry is a real match, not
  a collision;
- branches excluded from the **`never_proposed` arm only** — the fixed
  default-branch NAMES (`main`, `master`, `develop`, `trunk`), `gh-pages`,
  `production`, `release/*`, `backport/*` and coord's scratch refs. The
  post-close arm (the two `grew_after_*` causes) applies none of these, so a
  `release/*` branch whose PR landed and then grew IS recorded, as
  `grew_after_land`;
- anything the sweep did not serve on its last tick — rows past its 500-row
  fetch page, or branches deferred by its per-arm probe budget or its probe
  deadline. Coord publishes that remainder as the
  `coord_landed_branch_grew_backlog` gauge.

So the cross-check can confirm a strand and can never clear one. The
per-branch check at the top of this block is what clears it.

**Every DROPPED item is a defect in the automation loop.** Not necessarily a
defect in your judgement — the work may have been correctly deferred. The defect
is that the deferral was not durably captured. Steps 2 and 3 convert them.

### Step 1a-bis — Closing a duplicate this session superseded

**Closing a duplicate this session superseded: the order that never fails the gate** (plan `2026-11-21-a-session-that-closes-its-own-superseded-duplicates-cannot-be-finished` Phase 4; it adds no rule, the served `git-operations` clauses `an-adoption-must-re-anchor-the-gates-watching-what-it-supersedes`, `a-landed-adoption-closes-its-predecessor` and `a-predecessor's-gates-include-those-whose-predicate-names-it` already hold it). A `pr_merged` gate on a PR that closes with no land record goes `failed`, and `coord_withdraw_gate` refuses anything that is not `open`, so closing first leaves a gate nothing can clear. Do it in this order, only after the successor has LANDED:

1. `coord_declare_supersession` {predecessor_repo, predecessor_pr, successor_repo, successor_pr}. Coord verifies server-side that the successor landed AND that the successor's own title or body references the predecessor; a successor that does not cannot be declared, so reference the predecessor in the successor's body first. Its read-back (`live: true`) is the evidence.
2. On this session's own open `pr_merged` gate for the predecessor: `coord_cancel_continuation` if one is armed, then `coord_withdraw_gate`, and read the gate back (`withdrawn`). Coord's auto gate on every PR is withdrawable by another device in the tenant only through the supersession-discharge arm, which needs step 1's declaration first (cancel its armed continuation before withdrawing). A peer's gate is left to its registrant.
2b. Before step 3, read the predecessor's card back (`coord_pr_status`) and wait until its `superseded_by` entry carries a content verdict, or coord retires it through patch-id evidence. Coord records that verdict only in a sweep that probes an OPEN predecessor (30 min rest, doubling to 24 h), so declaring and closing within minutes leaves the PR reading `unknown`, not `retired`. If you must close sooner, expect `unknown` until the next sweep.
3. Only then close the PR. `coord_declare_supersession` says it itself: it does NOT close the predecessor, "closing stays yours, after you move or retire the gates".

A gate already `failed` is not repaired (it cannot be withdrawn or re-pointed): record its discharge as a finding naming the dead `gate_id`. On a coord carrying the Phase 2 change, a closed superseded PR and its failed gate read `retired` when a landed declared successor's content verdict shows the PR's work carried, or when coord has patch-id land evidence for it. On a coord carrying plan `2026-11-26-a-closed-duplicate-whose-successor-carries-its-intent-with-different-content-can-be-finished` Phase 2, they also read `retired` when a reviewed intent attestation (next block) stands for it. Otherwise they keep reading `not_watched` or `unknown`.

**When the successor carries the duplicate's intent with DIFFERENT content: attest it, after an independent review** (plan `2026-11-26-a-closed-duplicate-whose-successor-carries-its-intent-with-different-content-can-be-finished` Phase 4). The rule is [policy: `finished-criteria` `a-closed-unmerged-pr-is-finished-when-its-work-is-on-the-default-branch`], item 1's fourth form and item 4. It applies when the duplicate is closed unlanded and its successor LANDED, but no content verdict can read `noop`: its `superseded_by` content verdict was recorded and is not tree `noop`; the duplicate's head conflicts with the default branch under `git merge-tree`; the successor never references the duplicate, so `coord_declare_supersession` refuses; or `content` is null. No sweep fills a null `content` in for a closed or cross-repo duplicate, so measure it yourself: fetch both shas and run `git merge-tree --write-tree <successor merge_commit> <duplicate head_sha>`. Exit 1 with a tree oid on stdout's first line is a conflict. Exit 0 with a tree other than `<merge_commit>^{tree}` means the content differs, and one equal to it means the bytes match. Any other non-zero exit, or a cross-repo pair (no shared history), cannot be measured. Either way proceed, and tell the reviewer what you found. A declaration alone does not retire the failed gate here; the attestation does. Run it only once the successor's `coord_pr_status` reads `land_stamp` `terminal`; until then, register (vi)'s `time_elapsed` gate:

(i) **Probe the door and prove the owner before spending a review.**

   - **Door:** it is served when `tools/list` on your door (or `coord-revive.sh tools` on the runner proxy) lists `coord_attest_intent_carried`, or when `POST https://coord.qontinui.io/coord/pr-intent-attestations` with the body `{}` gets any HTTP answer other than 404, whatever the credential. A 401, 403 or 422 means the route exists; `{}` writes nothing. A transport failure is no answer: probe up to 3 times, then run `/coord-revive`; still no answer ends the attempt (last bullet of (vi)). If neither door serves it, skip the review and go to (vi)'s not-served arm.
   - **Owner:** in ONE Bash call, set `CTC_TMP` to a private `mktemp -d` directory, source `scripts/lib/coord-tenant-credential.sh`, run `ctc_owner_tenant <predecessor owner/repo> <successor owner/repo>` (one tenant must own both), and print `CTC_TMP`, `CTC_STATE`, `CTC_TENANT` and `CTC_BEARER_SRC`. Later calls use that literal `CTC_TMP` path. On `CTC_STATE=proven` it stages that tenant's bearer at `$CTC_TMP/bearer.hdr`; pass it as `-H @"$CTC_TMP/bearer.hdr"`, never on argv. A `CTC_BEARER_SRC` ending in `mint` or `mint(cached)` is the bootstrap credential coord refuses here: none usable. `refuted` or `unknown` means no single owner is proven (last bullet of (vi)).
   - **Tenant:** when `CTC_TENANT` is the tenant your door acts in (`coord_query_identity` `tenant_id`), use the MCP tools below. Otherwise run (ii) to (v) under the staged bearer over the HTTP twins: `GET`/`POST https://coord.qontinui.io/coord/agent-findings`, `POST https://coord.qontinui.io/coord/pr-intent-attestations`, and `GET https://coord.qontinui.io/coord/overlord/watch-verdict?gate_id=<id>` (or `?repo=<owner/repo>&pr_number=<n>`). The card's `intent_attestation` is read in the caller's tenant and has no HTTP twin, so this arm never consults it.

(ii) **Reuse a review, or get one. Never attest without one.** A review this procedure posts is a finding titled `intent-review: ...`, and the duplicate PR carries a comment naming it ((iii)). Read the comment first: `gh pr view <n> --repo <predecessor owner/repo> --comments`, then each finding it names by id (`coord_recent_findings {finding_id}`, which serves it past expiry; read any `superseded_by` by id and count it too). Then catch any the comments missed with `coord_recent_findings` over the resource keys `<predecessor owner/repo>#<n>` and `<successor owner/repo>#<n>` with `limit: 100`; a full page is UNKNOWN. Its HTTP twin is `curl -sS -G https://coord.qontinui.io/coord/agent-findings --data-urlencode 'resource_keys=<predecessor owner/repo>#<n>' --data-urlencode 'resource_keys=<successor owner/repo>#<n>' --data-urlencode limit=100 -H @"$CTC_TMP/bearer.hdr"` (encoded, or `#` starts a URL fragment). Count only unsuperseded findings with that title prefix whose body quotes both CURRENT full shas and carries an `independence` triple.

   - If ANY such review answers `not carried` or `cannot tell`, do not attest, whatever else is live, and do not commission another. If the card's `intent_attestation` reads `recorded`, or in the HTTP arm always, run Retraction. The PR stays owed ((vi) says in what state).
   - Otherwise a `carried` review is reused: go to (iv) with its `finding_id`.

With no such review, spawn a fresh-context reviewer subagent and give it: the duplicate's diff at its CURRENT head (`gh pr diff <n> --repo <predecessor owner/repo>`, checked against the card's `head_sha`); the successor's whole landed change (`gh pr diff <n> --repo <successor owner/repo>`); the default branch; and the merge-tree result above. Do NOT give it this session's reasoning, its own "superseded duplicate" finding, or why the PR was closed [policy: `verification-and-evidence` `independence-is-context-not-credential`]. Ask it one question: does the landed successor carry the duplicate's intent on the default branch? Post its answer as (iii) says, whatever it is; any other answer is handled as the first bullet above says. Only `carried` goes on to (iv).

(iii) **Post the review as a coord finding** (`coord_post_finding`). Title it `intent-review: <predecessor owner/repo>#<n> -> <successor owner/repo>#<n>: <carried | not carried | cannot tell>`, with topic `intent-attestation` and the two resource keys from (ii). Its body must quote BOTH full 40-hex shas the review read (the duplicate's head and the successor's land), then the answer and its reasons, then this session's `independence` triple: `verified` (what the review confirmed), `against` (the two diffs at the two shas, and the default branch) and `context` (how the reviewer's context excluded this session's reasoning). Coord checks for both on every read, so an abbreviated sha contributes nothing. A `not carried` or `cannot tell` answer sets `supersedes` to the `carried` review (ii) counted, else to the card's live attestation's `review_finding_id`. Keep the returned `finding_id`, and leave the durable trace (ii) reads first: `gh pr comment <n> --repo <predecessor owner/repo> --body 'intent-review: <answer> finding=<finding_id>'`, read back with `gh pr view <n> --repo <predecessor owner/repo> --comments`. A trace that does not read back ends the attempt as (vi)'s last bullet says.

(iv) **Write the record.** Re-run (ii)'s read first: a `not carried` or `cannot tell` review that has appeared since stops the write. Then call `coord_attest_intent_carried` {predecessor_repo, predecessor_pr, successor_repo, successor_pr, duplicate_head_sha, successor_land_sha, review_finding_id, independence: {verified, against, context}}. `successor_land_sha` is the successor card's `merge_commit`, exactly. `independence` is the triple in the review's body, copied verbatim. A repeat answers `written: false`, so re-issuing is safe. Its HTTP twin takes the same fields, with (i)'s bearer.

(v) **Read it back** with `coord_watch_verdict` `{item: {repo, pr_number}}` for the duplicate AND `{item: {gate_id}}` for its failed `pr_merged` gate. Only a `retired` gate is the evidence. When no failed `pr_merged` gate watches the duplicate, the evidence is the PR reading `retired` (or `landed`, when a same-repo declaration stands) beside a fresh `coord_pr_status` whose `intent_attestation` reads `recorded` with an entry where `head_current` is true, `successor_land` is `terminal` at the attested sha, and `review` is `resolved` with an empty `missing`. In the HTTP arm the watch-verdict alone decides: the PR `retired` with a `reasons[]` entry `independently attested: successor <repo>#<n> carries this PR's intent (finding <id>)`.

(vi) **Anything but a `retired` read-back is UNKNOWN. The item stays owed; never report it retired.**

   - **Refused** (`retryable: false`, the code in `error`: HTTP 422, or 403 for a `caller_*` code). Fix what the code names, then run (iv) again:
     - `duplicate_head_mismatch`: go back to (ii) and review the CURRENT head. Never write a new sha into a finding whose review read another head.
     - `review_finding_unresolvable`: read the finding by id. If `superseded_by` is set, go back to (ii). Re-post only when it is absent from the attesting tenant. `review_finding_missing_sha`: re-post the review quoting both shas it actually read, or go back to (ii) if it read others.
     - `not_owner`: re-run (i); if coord still refuses, end at the last bullet.
     - `successor_land_mismatch`: correct `successor_land_sha` to the card's `merge_commit`. With none on the card, end at the last bullet.
     - `successor_not_landed`, `predecessor_not_closed_unlanded`, `independence_missing`, `independence_blank`, or `invalid_argument` (a missing, malformed or unknown field, which the message names): correct that argument; for a state coord must reach, register (vi)'s `time_elapsed` gate (WATCHED), else end at the last bullet.
     - `caller_tenant_unresolved`, `caller_device_required` or `caller_presenter_unproven`: use (i)'s owner bearer.
   - **Scoped out**: a REST 403 whose `code` is `bootstrap_credential_scope`, or over MCP a masked-tool answer (`tool_not_available_to_principal`). Re-issue over the HTTP twin with (i)'s owner bearer. With none, end at the last bullet.
   - **Retryable** (`retryable: true`, `verification_unavailable`, HTTP 503): nothing was decided. Retry up to 3 times, a minute apart, then end at the last bullet.
   - **Transport failure** (a timeout, any other 5xx, or the MCP client's "Command failed with no output"): presume the write LOST. Run `/coord-revive`, re-issue over the door it reports LIVE, and read back as in (v).
   - **Not served**: `-32601` or "unknown tool" means the coord or runner build predates the door. A runner-proxy refusal (`error.data.code` `COORD_MCP_PROXY_METHOD_NOT_ALLOWED`) says nothing about coord: try the HTTP twin. A 404 there means coord predates the door too. That is the `(no_agent_door)` case above, not IMPEDED: the door is that plan's Phase 2 (coord) and Phase 3 (the runner proxy). A finding alone (RECORDED) does not discharge it. Register through `/gate`, in the tenant (i) proved, a read-back gate whose continuation re-runs this block, which makes the unit WATCHED. While the PR that ships the door is open (`gh pr list --repo qontinui/qontinui-coord --search "<plan stem>" --state all`), that is `{"kind":"pr_merged","repo":"qontinui/qontinui-coord","pr_number":<n>}`. Once it has merged or closed, or when the search finds nothing or fails, it is `{"kind":"time_elapsed","duration_secs":21600}`. Either way the continuation is `{"action":"run_skill","skill":"babysit-prs","args":["<predecessor owner/repo>#<n>","<successor owner/repo>#<n>","--attest-intent=<failed gate_id, or none>"]}`, which `/babysit-prs` Step 1 routes straight to this block. Read the gate back by its `gate_id`. With no such gate the unit is DROPPED.
   - When a refusal you could not fix, a credential you could not stage, a transport failure a re-issue did not settle, or a read-back that is not `retired` ends the attempt, post a finding that names the PR, its failed `gate_id`, the review `finding_id` and what coord answered, verbatim. Classify the unit DROPPED, unless Step 1's IMPEDED evidence rule holds; the finding never makes it RECORDED. A decisive `not carried` or `cannot tell` review leaves owed work too: re-propose the duplicate's remaining intent as a new PR (WATCHED on that PR's read-back `pr_merged` gate), or the unit is DROPPED.

**Retraction.** When a review finds the intent NOT carried while an attestation is live, (iii) posts it superseding the `carried` review, so neither (ii) nor coord's resolver reads that review again. Then call `coord_retract_intent_attestation` {predecessor_repo, predecessor_pr, successor_repo, successor_pr, reason}, with `reason` citing the new finding's id. Its HTTP twin is `POST https://coord.qontinui.io/coord/pr-intent-attestations/retract`, with the same body and (i)'s bearer. Read `coord_watch_verdict` back: the gate (or PR) must leave `retired`, and the item is owed again. Treat any of these as an urgent UNKNOWN: a refused retract (`no_live_attestation` means none was recorded), an unserved one, a transport failure that a re-issue did not settle, or a PR or gate that still reads `retired` afterwards. Post a finding naming the pair and the disproving review's `finding_id`, and never report the item finished.

### Step 1b — Finish-to-zero conformance

Independently of capture, audit this session against `planning-and-scope`
`finish-to-zero` and `operating-rules`:

- Was any task narrowed, deferred, or sampled **because it was large**? That is
  never a valid reason. Name it.
- Was a sweep reported as complete while its detector reached only part of the
  tree? Check the detector's **reach** before quoting any count — a pathspec like
  `'dir/**/*.rs'` is not recursive without `:(glob)` and silently reaches a
  fraction of the files.
- Was any test run believed on exit code alone? Require `running N tests` **and**
  `test result` in the output. A background task's reported exit code is the
  **pipeline's** (`grep`/`tail`), not the command's — a failed run notifies green.
- Was any negative finding ("X does not exist", "nothing calls this")
  load-bearing? Those are the ones that get fabricated. Re-verify each one
  yourself; do not accept a subagent's report at face value.
  For a CAPABILITY negative ("no door", "agents cannot", "no such route") the
  re-verification IS the census below — a probe of one URL does not count:

<!-- detector-reach-fence:start -->
> **A capability negative cites EMITTED EVIDENCE, never a probe.** Before
> recording "no door", "agents cannot", "this route does not exist" or any
> other claim that a capability is ABSENT, paste beside it, verbatim, ONE of
> the two lines that can evidence one (items 1 and 2; item 3 can only refute
> one) — each from a tool run from wherever your deployment installs it,
> spelled by its absolute path, because a bare relative path resolves only
> from the checkout that ships it, and a session standing anywhere else gets
> exit 127:
>
> 1. **A census trailer** from the route census,
>    `coord-route-census.sh <fragment>` (it reads `origin/main` of BOTH
>    `qontinui-coord` and `qontinui-web`, never a working tree and never a
>    live host):
>    `census: fragment=<f> hosts_read=coord.qontinui.io,api.qontinui.io ref=<sha>,<sha> routes=<n> unextracted=<n> unmounted=<n> generated=<ISO time>`
>    — the line that parses under the census tool's own `CENSUS_TRAILER_RE`.
>    `routes=UNKNOWN` (exit 2) settles nothing; `routes=0` with both refs
>    resolved is the only honest negative; `routes=` above 0 contradicts it;
>    `admits=unknown` on a listed row means unmeasured, never "operator-only".
> 2. **A `FLOOR-CLAIM:` line** from
>    `coord-revive.sh --floor-claim` (the coord-revive skill's resolver)
>    whose verdict is `FLOOR` — `verdict=LIVE` contradicts the negative, and
>    `verdict=UNKNOWN` settles nothing.
> 3. **A `refusal-read:` line is NOT evidence FOR a negative.** It comes from
>    `refusal-remedy.sh`:
>    `refusal-read: code=<code> tool=<tool> state=<REMEDY_WORKS|REMEDY_PRECONDITION_UNMET|REMEDY_FAILED|NO_REMEDY_PROBE|UNKNOWN> detail=<token> measured=<ISO>`
>    — and a typed refusal shows coord ANSWERED and named a precondition, so
>    it never stamps a negative. Any state that shows coord answered
>    CONTRADICTS the negative whose code (or the tool the probe called) it
>    matches: `state=REMEDY_WORKS`, `REMEDY_PRECONDITION_UNMET` with
>    `detail=` `session_not_owned_by_caller`, `caller_owns_no_active_session`,
>    `harness_session_id_required_measured`, `header_not_honored` or
>    `stale_build`, and `REMEDY_FAILED detail=build_current`. Publish the
>    precondition and its remedy instead of the negative. Every other line
>    shows nothing either way: `UNKNOWN`, `NO_REMEDY_PROBE` (no probe ran),
>    `REMEDY_FAILED detail=orient_refused` (the probe's own call was
>    refused), a detail this list does not name.
>
> Where no census tool is reachable at all, a route negative cannot be
> settled and is UNVERIFIED.
> Your deployment's reference documentation names where these tools are
> installed and how to invoke them.
>
> A stamp counts only when the tool EMITTED it on this box; a line you typed,
> however well-formed, is not evidence. It counts only beside the negative it
> is offered for: a census only for a negative about the route it names —
> never a refusal, never one in a sentence naming a coord tool — and only
> when censuses cover every route that negative names; a `FLOOR-CLAIM:` for
> a door or credential negative with no refusal in it — and every negative
> in the text, clause by clause, needs its own. A 401, 404 or 405 on ONE spelling of
> ONE host is a sample, not a search: `/api/v1/memory` refuses on
> `coord.qontinui.io` and answers on `api.qontinui.io`. `_routes` is not a
> census either — of the five `user_id`-bearing credential doors (roster in
> `knowledge-base/qontinui-specific/coord-gates-and-access.md`), "three of
> them are not routes at all, and one of them (door 5) is a file on local disk
> that no route census, `_routes` enumeration or allowlist read can surface."
> So **a credential-door class-negative is settled by probing the roster,
> never by enumerating a surface**, and a report that could not probe a
> member says `UNKNOWN (door N unprobed)` for it rather than folding the miss
> into a class verdict. A claim without accepted evidence is **UNVERIFIED and
> is not recorded** — not as a finding, not as a memory, not as a plan
> premise. The publication-time capability-negative gate quotes this very
> block as its deny message.
<!-- detector-reach-fence:end -->

- Did anything claimed as "verified" inspect the working tree instead of the
  committed one?

Report conformance per policy clause, by clause name — not as a summary grade.

### Step 1c — Reap this session's stale processes

`/unattended` asks whether this session's work survives an unread transcript.
A stale process is the same question inverted: something that **survives when it
should not**. Both harms are real, and the second is the one this step exists
for.

- **Resource.** A background shell holds a harness slot, a PID against this
  box's task/PID ceiling, and whatever RSS its child allocated — the two
  exhaustion signatures are OOM kills and a fork/spawn that fails while memory
  looks fine. A box that saturates stops being able to allocate, which is the
  state every other step here depends on.
- **Honesty, which is worse.** A dead waiter and a live one are
  **indistinguishable** in a background listing: both report nothing. So a
  session waits on an answer that can no longer arrive and reads the silence as
  *still running*. That is served policy `verification-and-evidence`
  `silent-empty-is-unknown` applied to process state — the same shape dossier
  `empty-read-published-as-verdict` records for reads, a probe that could not
  answer answering anyway. Measured 2026-10-03: two subagents each spent a turn
  re-reporting on waiter shells that had already been reaped, while the verdicts
  they were meant to carry sat in the logs the whole time.

**It runs HERE, after Step 1 and before Step 2, for a reason.** Staleness is not
a property of a process; it is a property of the relation between a process and
what this session owes. You cannot tell a dead waiter from a live verifier
without Step 1's inventory. A verdict this step rescues out of an artifact
resolves a unit; one it cannot rescue **demotes** a unit — and Step 2 routes
both.

#### The governing constraint: identity cannot authorize a kill here

Read this before writing any predicate, because two plausible ones were built
and measured wrong on this exact box.

⚠️ **"The command line contains my session id" is UNSOUND in both directions.**
Coord names every allocated worktree
`agent-worktrees/<allocating-session-uuid>/<repo>`, so a uuid in argv identifies
**the tree a process stands in, not its owner**. And it *misses* most of what it
should find: a harness background job is a wrapper `bash -c '<cd …/<id>/… && cmd>'`
whose **child** is the real worker, and the child's argv is just `sleep 240` —
no path at all. Measured 2026-10-03: of this session's own stale orphans, a path
test found **1 of 3**, and the two it missed were the leaf workers holding the
RSS and the PID that the "Resource" rationale above is about.

⚠️ **"It descends from my `claude` process" is ALSO unsound, and here it is
WORSE.** A session and **every subagent it spawns share one `claude` process and
one `CLAUDE_CODE_SESSION_ID`**. Measured: five live processes —
`bash → bash → {tee, tail}` running `cargo-verify.sh check` — carried <!-- lint-cargo-verification-form: ok this names a MEASURED PAST RUN as the subject of a mis-kill, not a verification recipe this step prescribes -->
`CLAUDE_PID` and `CLAUDE_CODE_SESSION_ID` identical to the reaping session's
while belonging to a *subagent* mid-build in another worktree. Descendancy
claims all five; the substring predicate would have spared them, because their
argv carried the worktree's uuid and not the session's. Descendancy is
transitive, so it crosses every session boundary *below* the anchor.

**Therefore ownership NEVER licenses a kill in this step.** No identity test on
this harness can separate "my stale waiter" from "my subagent's live build",
because the two are the same session. Ownership narrows the candidate set and
nothing more. What licenses a kill is the orphan gate plus a staleness proof.

**Read ownership from `/proc/<pid>/environ`, not from argv.** It is readable for
a same-uid process, it carries `CLAUDE_CODE_SESSION_ID` verbatim, and it reaches
the leaf workers argv cannot: measured, a child spawned as `exec sleep 47` with
no path in its command line still carries the session id in its environment. It
inherits the subagent-shares-one-id property above — which is exactly why it
narrows rather than authorizes.

#### Only an ORPHAN is reapable

A process re-parented to **`PPid: 1`** has been abandoned: the shell that started
it is gone, so nothing is left to consume what it produces. That is the whole
reapable population, and restricting to it buys two safety properties
mechanically rather than by judgement:

- **a subagent's live work is excluded**, because its parent is alive. Measured:
  the build above sits under a live shell, and the harness parents both
  tool-call shells and `run_in_background` shells to a process that lives as
  long as the shell does — the long-lived `claude` on Linux, Git's native
  `bash.exe` launcher on Windows — so a wanted background job stays a
  non-orphan for the life of the session. On Linux, the one shape that does
  reach `PPid: 1` while still wanted is a process the session *deliberately*
  detached (`setsid`/`nohup` from a shell that then exited) — which is what the
  staleness proof below is for. On MSYS every native-parented process reads
  `PPid: 1`, wanted or not; the paragraph after this list covers that.
- **this step's own pipeline is excluded.** A `tee` or `head` in the same
  pipeline is a *sibling* of the shell running the step, not an ancestor, so an
  ancestor-exclusion list does not cover it — and the step nominates `tee` as a
  staleness example, so it could otherwise kill the process capturing its own
  output. Ancestors are a different matter, and that list covers them: the
  fence walks `PPid:` up from `$$` (at most 32 links) and skips every pid on
  the chain, including the first that reads `PPid: 1`. On MSYS that link is the
  tool-call wrapper, which a fence run as `bash <file>` would otherwise list as
  a candidate; on Linux it is an ancestor above `claude`, such as the tmux
  server or `systemd --user`.

⚠️ **On Windows Git Bash (MSYS), `PPid: 1` means "no live MSYS parent", not
"abandoned".** `/proc/<pid>/status` reports it for an MSYS process whose parent
is a native Windows process and for one whose MSYS parent died; the two read
identically. Every harness tool-call shell (native chain `claude.exe` → Git's
`bin\bash.exe` launcher → `usr\bin\bash.exe`), hook-dispatch shell,
claim-heartbeat loop and `python.exe`-started build wrapper is therefore a
`PPid: 1` "orphan" while it is live. Measured 2026-11-13 on one box: of the
`PPid: 1` MSYS processes, 22 had a live `bash.exe` launcher parent, 3 a live
`python.exe` parent (one a `cargo-verify.sh test` wrapper) and 14 had no parent
left; and this step's enumeration, run verbatim, listed the live shell running
it as a `candidate`. Neither safety property above holds there on the `PPid:`
gate alone. So when `/proc/$$/winpid` exists the fence takes ONE
`Win32_Process` snapshot before its loop, and a `PPid: 1` process is an orphan
only when the native parent of its `/proc/<pid>/winpid` is absent from that
snapshot or was created after it (a recycled pid). A live native parent counts
under `not_orphan`, and so does a present parent when Windows reports no
creation time for either the parent or the child: an unknown age cannot prove
a recycled pid. That native-parent gate is what restores the two properties on
MSYS. A snapshot that cannot be taken or parsed ends the step
`PROCESS REAP UNKNOWN`, signalling nothing, and the collateral line names the
gate that ran (`orphan_gate=ppid` or `orphan_gate=native-parent`).

An orphan is a **candidate**, not a target. It is reaped only on a positive
staleness proof:

1. **Orphaned waiter or follower** — the consumer that would read what it
   produces is gone. A `tail -f`, `tee` or poll loop whose reader exited
   qualifies **even though its file still exists**; the artifact outliving the
   reader is the normal case, not a disqualifier.
2. **Unsatisfiable waiter** — its exit condition can no longer become true: the
   sentinel it polls can only be written by a producer that is gone, or its own
   command line satisfies its own match pattern so it sees itself forever.
3. **Answered waiter** — the artifact it polls already carries a terminal
   verdict. It has nothing left to report.
4. **Superseded waiter** — its subject moved: the head it was armed against is
   no longer the branch head, or the PR it polls has landed.

**The default is RETAIN.** A candidate with no proof is reported and left alone.

> ⚠️ **Duration is NOT staleness, and treating it as such destroys work.**
> Measured 2026-10-03: a `cargo-verify.sh check` on a cold target was killed at <!-- lint-cargo-verification-form: ok this names a MEASURED PAST RUN as the subject of a mis-kill, not a verification recipe this step prescribes -->
> 580 s for looking hung. The same build, left alone, needed **65m48s** and
> finished clean — so the kill destroyed an hour of work and produced nothing,
> leaving compilation UNKNOWN. Age bounds nothing; only the four proofs do.

#### The never-kill fences — a backstop, not the gate

The first two are served policy `production-and-cost` `runner-lifecycle`.

- **Never `node`, `claude`, `pwsh`/`powershell`** — killing one ends live Claude
  Code sessions, this one and peers'.
- **Never the runner or the supervisor**, primary or secondary.
- **Never a build** — `cargo`, `rustc`.
- **Never a session host or a service manager** — `tmux`, `systemd`. Both are
  `PPid: 1` by design, so the orphan gate does not exclude them: measured, the
  `tmux: server` on this box is an unfenced orphan hosting **230** sessions, and
  the user `systemd` manager is another. Killing either takes down work that was
  never this session's.
- **Never the Python side** — `python`, `python3`, `poetry`, `uvicorn`. The
  runner drives a Python subprocess, and 214 `python3` orphans were measured
  here in one pass.
- **Never a claim-heartbeat loop** — `coord-claim-heartbeat.sh __loop` is
  detached by design, so it passes the orphan gate once the shell that started
  it exits (measured on MSYS), and it owns its own lifecycle (`stop`,
  `OWNER_GONE`). Its image is `bash`, so the
  fence matches it by command line. Measured 2026-11-13: a same-shell run of
  this step listed the session's own live loop as a `candidate`.

⚠️ **Test BOTH `/proc/<pid>/exe` and `/proc/<pid>/comm`, matching if either
hits.** Neither alone is sufficient. `comm` is the settable thread name (default
basename of argv[0], rewritable by `prctl`), so it is not the image: measured,
two live processes read `comm = next-server (v1` and `comm = MainThread` while
`readlink exe` resolved both to `…/bin/node`. But `exe` alone misses a wrapper
launched as `node <cli.js>`, where `exe` is `node` while `comm` carries the
wrapper's own name. Patterns stay **prefixes**: userspace `comm` is capped at 15
bytes (`qontinui-supervisor-longname-test` reads back `qontinui-superv`), and
`exe` may carry a ` (deleted)` suffix that must be stripped.

⚠️ **A fence is a denylist and denylists cannot be completed, so it is not what
makes this safe.** A build driven through a shell wrapper runs under image `bash`
and passes every pattern above. The orphan gate and the staleness proof are the
gate; the fence only catches what must never be signalled even if those admit
it.

#### A process's identity is `(pid, starttime)`, never the pid alone

The window between enumerating and killing is long by design — classification
reads each candidate's artifact — and the kernel recycles pids inside it.

⚠️ **Comparing command lines does not establish identity.** Measured: two *live*
processes with byte-identical cmdlines
(`bash …/cargo-verify.sh check`), because shared boxes routinely run several <!-- lint-cargo-verification-form: ok this names a MEASURED PAST RUN as the subject of a mis-kill, not a verification recipe this step prescribes -->
identical build wrappers. A cmdline-equality guard discriminates nothing inside
exactly the population that must never be killed.

`/proc/<pid>/stat` field 22 (`starttime`, clock ticks since boot) distinguishes
process *instances*: those two wrappers read `311563291` and `311563304`.
Capture it at enumeration and require it unchanged at kill time.

Read it by **stripping through the last `)` first** — `stat` is
`pid (comm) state ppid …`, and a `comm` containing a space shifts every later
field. Measured: `tmux: server`, `tmux: client` and five `next-server (v1`
processes all mis-parse, and this session's own ancestor chain runs through
`tmux: server`. Read the parent from `/proc/<pid>/status` `PPid:` for the same
reason. **Require the result to be all digits**: `comm` may contain a newline,
which splits the `sed` input and yields a value that passes a bare `-n` test
while carrying a stray line.

And read both with **no positional parameter**. A command body is injected with
its ARGUMENTS substituted, so a dollar-digit inside one of these fences is
consumed as the command's argument before any shell sees it. Unfilled it stays
literal and the code works — which is why review misses it — and filled, the
field reference vanishes. `/unattended` takes an argument, so this is live.
Check #18's harness-placeholder guard refuses it, and it refused exactly these
helpers twice during authoring.

#### Run it — one command, these fences verbatim

Where the fleet config checkout is present, do not retype the two
fences below into a tool call. Run them through its reap script, which pulls
them out of this file at run time and executes them unchanged. It keeps no
copy of its own, and it finds both fences with check #101's own locator, so
the Enumerate fence it runs is the one #101 lints and runs against a fixture.
No lint executes the Kill fence; it runs verbatim. It reads this file from
its own checkout's working tree, so on every run that gets that far (not `--print-fence`) its first line
names the file and the git blob id it ran. A retyped scan is not this step: a recipe protects only
the run that pastes it in whole.

```bash
bash <workspace-root>/qontinui-claude-config/scripts/unattended-process-reap.sh [--kill <pid>:<starttime>]...
```

A run with no `--kill` enumerates and retains every candidate, which is the
default. For each candidate that one of the four staleness proofs above
covers, read its
artifact first, then run the script again with
`--kill <pid>:<starttime>` (one per pid). The script never decides that
anything is stale. If any pair it is given is not a `candidate` row of its own
fresh enumeration, it signals none of them. It also refuses (UNKNOWN) on
output that a process's command line could have forged. Its last line is
`HEADLINE <h>`, where `<h>` is spelled as "Reporting it" below spells it.
Paste `<h>` verbatim as the Step 4 item. Exit codes: 0 `REAPED` or `NO CANDIDATES`, 1
`STALE PROCESSES LEFT`, 3 `PROCESS REAP UNKNOWN` (including a fence it could
not find in this file), and 2 for a usage error. A `--kill` run enumerates
again, so its counts describe that run.

Where the script is absent (a runner-bundled copy of this command on a device
with no fleet config checkout), run the two fences below yourself,
each one whole and unaltered.

#### Enumerate

```bash
# Helpers take their argument in PID_IN (WINPID_IN for the native snapshot)
# and answer in *_OUT. No positional parameters: a dollar-digit in this fence
# is a harness argument (see above).
read_ppid()  { PPID_OUT=$(sed -n 's/^PPid:[[:space:]]*//p' "/proc/$PID_IN/status" 2>/dev/null); }
read_start() { START_OUT=$(sed -e 's/^.*) //' "/proc/$PID_IN/stat" 2>/dev/null | cut -d' ' -f20)
               case $START_OUT in ''|*[!0-9]*) START_OUT="" ;; esac; }
read_img()   { IMG_EXE=$(readlink "/proc/$PID_IN/exe" 2>/dev/null); IMG_EXE=${IMG_EXE##*/}
               IMG_EXE=${IMG_EXE% (deleted)}
               IMG_COMM=$(cat "/proc/$PID_IN/comm" 2>/dev/null); }
read_sid()   { SID_OUT=$( { tr '\0' '\n' <"/proc/$PID_IN/environ"; } 2>/dev/null \
                 | sed -n 's/^CLAUDE_CODE_SESSION_ID=//p' | head -1); }
read_winpid() { WINPID_OUT=$(cat "/proc/$PID_IN/winpid" 2>/dev/null)
                case $WINPID_OUT in ''|*[!0-9]*) WINPID_OUT="" ;; esac; }
read_win()   { WIN_PPID_OUT=${WIN_PPID[$WINPID_IN]:-}; WIN_BORN_OUT=${WIN_BORN[$WINPID_IN]:-}; }

SID="${CLAUDE_CODE_SESSION_ID:-${CLAUDE_SESSION_ID:-}}"
[ -d /proc ] || { echo 'PROCESS REAP UNKNOWN - no /proc on this box'; return 2>/dev/null || exit 0; }
[ -n "$SID" ] || { echo 'PROCESS REAP UNKNOWN - no session id in the environment'; return 2>/dev/null || exit 0; }
PID_IN=$$; read_start; MY_START=$START_OUT
[ -n "$MY_START" ] || { echo 'PROCESS REAP UNKNOWN - could not read this shell starttime'; return 2>/dev/null || exit 0; }

# This invocation's own ancestry: $$ and each parent up to and INCLUDING the
# first whose PPid reads 1 -- on MSYS the tool-call wrapper a `bash <file>`
# run would otherwise list, on Linux an ancestor above `claude` (tmux server,
# `systemd --user`). Bounded, and it stops on an unreadable link.
SELF_CHAIN=""; PID_IN=$$; walk=0
while [ "$walk" -lt 32 ]; do
  walk=$((walk+1)); SELF_CHAIN="$SELF_CHAIN $PID_IN"
  read_ppid
  case $PPID_OUT in ''|*[!0-9]*|0|1) break ;; esac
  PID_IN=$PPID_OUT
done

# On MSYS `PPid: 1` means "no live MSYS parent", not "abandoned" (see above),
# so the orphan gate needs the NATIVE parent: ONE Win32_Process snapshot of
# pid, parent pid and UTC creation time (0 when Windows reports none), taken
# before the loop. Bounded: a wedged WMI must not wedge the closeout, and a
# timeout is UNKNOWN like any other failure.
ORPHAN_GATE=ppid
if [ -r "/proc/$$/winpid" ]; then
  ORPHAN_GATE=native-parent
  WIN_SNAP=$(timeout -k 5 60 powershell.exe -NoProfile -NonInteractive -Command 'Get-CimInstance -ClassName Win32_Process -Property ProcessId,ParentProcessId,CreationDate | ForEach-Object { $b = if ($_.CreationDate) { $_.CreationDate.ToUniversalTime().ToString("yyyyMMddHHmmssfff") } else { "0" }; "{0} {1} {2}" -f $_.ProcessId, $_.ParentProcessId, $b }' 2>/dev/null) \
    || { echo 'PROCESS REAP UNKNOWN - orphan gate unresolvable on MSYS (snapshot failed)'; return 2>/dev/null || exit 0; }
  unset WIN_PPID WIN_BORN; declare -A WIN_PPID WIN_BORN; n_bad=0
  while read -r w_pid w_ppid w_born w_extra; do
    w_pid=${w_pid%$'\r'}; w_ppid=${w_ppid%$'\r'}; w_born=${w_born%$'\r'}; w_extra=${w_extra%$'\r'}
    [ -n "$w_pid$w_ppid$w_born$w_extra" ] || continue
    case $w_pid in ''|*[!0-9]*) n_bad=$((n_bad+1)); continue ;; esac
    case $w_ppid in ''|*[!0-9]*) n_bad=$((n_bad+1)); continue ;; esac
    case $w_born in ''|*[!0-9]*) n_bad=$((n_bad+1)); continue ;; esac
    [ -z "$w_extra" ] || { n_bad=$((n_bad+1)); continue; }
    WIN_PPID[$w_pid]=$w_ppid; WIN_BORN[$w_pid]=$w_born
  done <<< "$WIN_SNAP"
  # A dropped row would make its children read "native parent gone", which
  # fails toward a candidate: one unparseable row fails the whole snapshot.
  [ "$n_bad" = 0 ] || { echo "PROCESS REAP UNKNOWN - orphan gate unresolvable on MSYS ($n_bad unparseable snapshot rows)"; return 2>/dev/null || exit 0; }
  # This shell is alive, so a snapshot that does not hold it (empty, another
  # box's table) cannot vouch for anyone's parent.
  PID_IN=$$; read_winpid; WINPID_IN=$WINPID_OUT; WIN_PPID_OUT=""
  [ -n "$WINPID_IN" ] && read_win
  [ -n "$WIN_PPID_OUT" ] || { echo 'PROCESS REAP UNKNOWN - orphan gate unresolvable on MSYS (snapshot does not hold this shell)'; return 2>/dev/null || exit 0; }
fi

n_fence=0; n_unreadable=0; n_not_orphan=0; n_other_session=0; n_cand=0; n_unclaimed=0
for d in /proc/[0-9]*; do
  pid=${d#/proc/}
  case " $SELF_CHAIN " in *" $pid "*) continue ;; esac
  # Not readable by us. `-O` is euid-AND-dumpable, so it also excludes a
  # privilege-changing exec of ours; it over-excludes, which is the safe
  # direction, and such a process is counted here rather than claimed.
  [ -O "$d" ] || { n_unreadable=$((n_unreadable+1)); continue; }
  [ -r "$d/cmdline" ] || { n_unreadable=$((n_unreadable+1)); continue; }
  # The process can exit between that test and this read; group the redirection
  # so the shell's own error does not leak. `|| continue` is the handler.
  cl=$( { tr '\0' ' ' <"$d/cmdline"; } 2>/dev/null ) || { n_unreadable=$((n_unreadable+1)); continue; }
  [ -n "$cl" ] || continue                        # kernel thread
  PID_IN=$pid; read_img
  [ -n "$IMG_EXE$IMG_COMM" ] || { n_unreadable=$((n_unreadable+1)); continue; }
  # Spelled out twice rather than shared through a variable: a fence is not a
  # place for `eval`, and either read hitting is enough to refuse.
  case $IMG_EXE in
    node*|claude*|pwsh*|powershell*|qontinui-*|cargo*|rustc*|tmux*|systemd*|python*|poetry*|uvicorn*)
      n_fence=$((n_fence+1)); continue ;;
  esac
  case $IMG_COMM in
    node*|claude*|pwsh*|powershell*|qontinui-*|cargo*|rustc*|tmux*|systemd*|python*|poetry*|uvicorn*)
      n_fence=$((n_fence+1)); continue ;;
  esac
  # A claim-heartbeat loop is detached by design and owns its own lifecycle.
  case $cl in *coord-claim-heartbeat.sh*) n_fence=$((n_fence+1)); continue ;; esac
  # ONLY an orphan is reapable. This is the gate, not a heuristic.
  PID_IN=$pid; read_ppid
  [ "$PPID_OUT" = 1 ] || { n_not_orphan=$((n_not_orphan+1)); continue; }
  # On MSYS that says only "no live MSYS parent": an orphan is one whose
  # NATIVE parent is gone, or was created after it (a recycled pid).
  if [ "$ORPHAN_GATE" = native-parent ]; then
    PID_IN=$pid; read_winpid; WINPID_IN=$WINPID_OUT
    [ -n "$WINPID_IN" ] || { n_unreadable=$((n_unreadable+1)); continue; }
    read_win
    [ -n "$WIN_PPID_OUT" ] || { n_unreadable=$((n_unreadable+1)); continue; }   # not in the snapshot
    CHILD_BORN=$WIN_BORN_OUT; WINPID_IN=$WIN_PPID_OUT; read_win
    # A present native parent is live unless it is provably younger than the
    # child (a recycled pid). An unknown age (0) proves nothing, so it counts
    # as live: the safe direction.
    if [ -n "$WIN_BORN_OUT" ]; then
      if [ "$CHILD_BORN" = 0 ] || [ "$WIN_BORN_OUT" = 0 ] || [ "$WIN_BORN_OUT" -le "$CHILD_BORN" ]; then
        n_not_orphan=$((n_not_orphan+1)); continue
      fi
    fi
  fi
  PID_IN=$pid; read_start
  [ -n "$START_OUT" ] || { n_unreadable=$((n_unreadable+1)); continue; }
  # Started at or after this shell: it belongs to THIS invocation, not a past
  # turn, so it is never a stale waiter.
  [ "$START_OUT" -lt "$MY_START" ] 2>/dev/null || continue
  PID_IN=$pid; read_sid
  if [ "x$SID_OUT" = "x$SID" ]; then
    n_cand=$((n_cand+1)); printf 'candidate\t%s\t%s\t%s\n' "$pid" "$START_OUT" "$cl"
  elif [ -z "$SID_OUT" ]; then
    n_unclaimed=$((n_unclaimed+1)); printf 'unclaimed\t%s\t%s\tno session id in environ\n' "$pid" "$START_OUT"
  else
    n_other_session=$((n_other_session+1))
  fi
done
printf 'collateral\tfence=%s\tunreadable=%s\tnot_orphan=%s\tother_session=%s\tunclaimed=%s\tcandidates=%s\torphan_gate=%s\n' \
  "$n_fence" "$n_unreadable" "$n_not_orphan" "$n_other_session" "$n_unclaimed" "$n_cand" "$ORPHAN_GATE"
```

An `unclaimed` row is an orphan this step could not attribute — reported, never
signalled. Let the artifact decide it, rather than widening a test that cannot
tell your work from a peer's.

Live owned work is worth *reporting* even though it is never reaped. Where you
want that line, resolve the nearest ancestor whose `exe` or `comm` matches
`claude*` and count its descendants; if no such ancestor resolves, that count is
UNKNOWN, which changes nothing about the reap.

#### Kill, then observe

```bash
# $pid and $START_SEEN as enumerated
START_NOW=$(sed -e 's/^.*) //' "/proc/$pid/stat" 2>/dev/null | cut -d' ' -f20)
case $START_NOW in ''|*[!0-9]*) START_NOW="" ;; esac
if [ -n "$START_NOW" ] && [ "x$START_NOW" != "x$START_SEEN" ]; then
  printf 'SKIPPED\t%s\tstarttime changed - pid recycled since enumeration\n' "$pid"
elif [ -z "$START_NOW" ] && [ -d "/proc/$pid" ]; then
  # The directory is there but the read failed: that is an UNREADABLE PROBE,
  # never a death. Send nothing.
  printf 'UNKNOWN\t%s\tstarttime unreadable while /proc entry exists - no signal sent\n' "$pid"
elif [ -z "$START_NOW" ]; then
  printf 'ALREADY-GONE\t%s\tno /proc entry before the signal\n' "$pid"
else
  kill -TERM "$pid" 2>/dev/null
  # A dying process keeps /proc/<pid> for a moment, so an immediate test
  # reports a healthy exit as "survived". Poll, bounded: 25 x 0.2s = 5s.
  i=0
  while [ "$i" -lt 25 ]; do
    [ -d "/proc/$pid" ] || break
    command sleep 0.2; i=$((i+1))
  done
  if [ -d "/proc/$pid" ]; then printf 'PRESENT\t%s\tstill present after TERM + 5s\n' "$pid"
  else                         printf 'KILLED\t%s\n' "$pid"
  fi
fi
```

⚠️ **An empty starttime is UNKNOWN, not death — and this is the branch most
likely to be got wrong, because its failure is CORRELATED with the condition the
step exists to relieve.** The read is two forks (`sed`, `cut`); on a box at its
task/PID ceiling — the exhaustion signature named at the top of this step —
those forks are what fails. Measured during authoring: with `cut` off `PATH`,
and again with `sed` forced to fail, an earlier version printed
`ABSENT … already gone before the signal` for a process that was verifiably
alive, **and sent no signal** — so it both spared and buried every candidate,
while the headline computed a full reap. `KILLED`, `ALREADY-GONE` and `UNKNOWN`
are therefore three distinct tokens: one verdict word for "I killed it" and
"it was already dead" makes the reaped count uncomputable.

`kill` exiting 0 means the signal was delivered, not that the process is gone,
and served policy `ux-priorities`
`a-status-signal-must-observe-the-state-it-names` forbids reporting the one as
the other — hence the poll. Without it the *successful* case reports a false
`PRESENT`: `/proc/<pid>` is sometimes still there the instant after `TERM` and
gone 0.2 s later, so the naive test is a race that resolves toward the alarming
answer. A still-`PRESENT` process is **not** escalated to `KILL` silently: name
it on the verdict line. Exit status is only readable where the shell owns the
process as a job, and `TERM` yields **143** there (measured: `143` for `TERM`,
`144` for `SIGSTKFLT`) — so a reported 144 is *not* evidence of a plain
`kill`/`pkill` and must not be quoted as one.

This fence is **self-contained on purpose**: every tool call is a fresh shell,
so a block reusing the helpers above would die with `read_start: command not
found`, and that failure would land in the equality test — skipping every kill
while reporting nothing wrong. Safe, but a silently dead step.

#### Reap in dependency order, and never let a kill discharge a unit

Killing a producer orphans every waiter on it, so a reap that ignores order
**manufactures the class it is clearing**. Enumerate and classify everything
first; then reap; and never kill a live producer to tidy up.

**Before killing a waiter, read the artifact it was polling** — this is what
keeps a reap from turning a WATCHED unit into a lost one:

- the artifact carries a terminal verdict → **record the verdict from the
  artifact**, and the waiter's death loses nothing. Measured 2026-10-03: four
  `EXIT=0` verdicts outlived their reaped waiters and were read off the logs.
- the artifact carries no verdict → the unit it was watching is **UNKNOWN**, and
  it reverts to Step 1's classification for Step 2 to route like any other
  DROPPED item.

Killing the carrier never settles the thing carried. Say which of the two
happened, per process.

#### Reporting it

One headline, fail-closed, highest precedence first, then one line per process
with the verdict token the fences printed. Report it under Step 4's
**Process reap (Step 1c)** item:

- `PROCESS REAP UNKNOWN — <reason>`, when the enumeration could not run (no
  `/proc`, no session id, no readable starttime for this shell, or on MSYS no
  usable native process snapshot for the orphan gate) or any kill returned the
  `UNKNOWN` token;
- else `STALE PROCESSES LEFT — <present> of <proven_stale>`, when something
  proven stale was still `PRESENT` after its signal;
- else `REAPED <killed> of <candidates> candidates — <retained> retained,
  <skipped> skipped, <already_gone> already gone`, counting the `KILLED`,
  `SKIPPED` and `ALREADY-GONE` tokens, with `<retained>` the candidates that
  reached no staleness proof;
- else `NO CANDIDATES — nothing orphaned and attributable to reap`.

Every headline carries the **collateral check** the enumeration prints:
`fence`, `unreadable`, `not_orphan`, `other_session` and `unclaimed`, measured in
this run, plus `orphan_gate`, the orphan gate those counts were taken under
(`ppid`, or `native-parent` on MSYS). Note what `unreadable` is and is not — on
these boxes **peer sessions run as the same Unix user**, so it counts processes
this step could not read
(kernel threads, daemons, privilege-changing execs), *not* other tenants' work.
Under `orphan_gate=native-parent` it also counts a `PPid: 1` process whose
native parent could not be resolved: one with no readable `winpid`, or one
absent from the snapshot because it started after the snapshot was taken.
That is what makes the claim auditable rather than reassuring: a reap that
reports only what it killed cannot be told from one that killed too much.
Process populations on a shared box move by the minute, so a count carried over
from another run is not evidence about this one.

## Step 2 — Convert every DROPPED item into a durable store

For each DROPPED item, route it to a store. Try in this order, and stop at
the first that fits. A finding may **accompany** a gate or a memory where the
sections below say so explicitly; what it must never do is **substitute** for
one.

### Probe before you re-derive

Before asserting any **environmental** claim in this step or the next — a door
is 404ing, a checkout cannot be pulled, a cache has never rendered — call
**`coord_recent_findings`** for the `resource_keys` you are about to touch, *or*
for the `topic` when you know the subsystem before you know the files. Findings
are pull-by-relevance: nothing pushes them at you, so a session that never asks
is told nothing.

> ⚠️ **`resource_keys` and `topic` are OR'd, not AND'd — passing both WIDENS the
> read.** coord's `recent` matches
> `f.resource_keys && $2 OR ($3 IS NOT NULL AND f.topic = $3)`
> (qontinui-coord `crates/coord/src/findings.rs`), so a call carrying both is a
> **union** and returns **more** rows than either alone. There is no way to ask coord for
> *"findings about these files, **within** this subsystem"* — if you need the
> intersection, read twice and intersect yourself.
>
> This matters here more than anywhere else the pair appears. The whole point of
> this section is that a wrong-**width** answer arrives looking like data rather
> than like an error, and a reader who adds the `topic` believing it *sharpens* the
> probe gets the opposite and cannot tell, and **nothing upstream says otherwise**:
> `coord_recent_findings`' own tool description reads *"Filter by resource_keys …
> **and/or** topic"*, which carries the identical ambiguity. `coord-read.ps1`'s
> `findings` verb prints a union warning on stderr when it is handed both; over MCP
> the reader is the only guard.

**This probe has the same two doors the post does — use them.** If
`coord_recent_findings` is masked or its transport is dead, read the twin:
`GET /coord/agent-findings?resource_keys=…&topic=…&limit=…` (repeatable *and*
comma-separated keys; `limit` defaults to 20 and is clamped to `1..=100` rather
than erroring — and the two filters are the same **OR** as above, so that URL
spelled with both is a union, not a narrowing). Both call the same
`findings::recent`, so this is the same answer, not a lesser one — the full
cascade, and the credential to drive it, are under **2b → Transport** below.

> ⚠️ **Comma-separated keys are an HTTP-ONLY spelling — do not carry them to MCP.**
> The two doors run the same *query* and deliberately do **not** run the same *input
> parsing*. A query string has no array type, so `resource_keys=a,b` must mean two
> keys and the HTTP door splits it; a JSON body and an MCP argument already carry an
> array, and splitting there — in coord's own words — *"would turn one key containing
> a comma into two"*, so the MCP door does not split
> (`crates/coord/src/findings.rs`, `normalize_resource_keys` vs
> `normalize_query_resource_keys`).
>
> Hand `coord_recent_findings` the string `"a,b"` and it filters on **one literal key**
> `a,b`. `recent`'s `&&` is EXACT element equality, so that matches nothing and answers
> `count: 0` with `available: true` and `resource_keys_truncated: false` — a clean,
> confident, **wrong zero**, produced by reading the HTTP recipe one line too far. Over
> MCP, pass an **array**. This is this section's own failure mode landing on this
> section's own recipe.

A probe that is mandatory before asserting an environmental claim must not be
the one step with a single point of failure, and
the session that cannot reach MCP is precisely the one holding a condition worth
looking up.

**An empty result is two different answers, and the response tells you which —
on either door.** The response is six fields — `{count, findings, limit,
resource_keys_applied, resource_keys_truncated, available}` — and **three of them
are honesty bits you have to read yourself**:

| Read | When it says | Because |
|---|---|---|
| **`available`** | `false` → the answer is **UNKNOWN**, not "nothing was filed" | `coord.findings` is not provisioned [policy: `verification-and-evidence` `silent-empty-is-unknown`] |
| **`count` vs `limit`** | equal → the page was **FULL**, so there may be more | `limit` is echoed back beside the row count, which makes this a complete truncation test at *any* page size. **`limit` defaults to 20**, so a probe that comes back with 20 rows has told you nothing about row 21 — raise it (clamped `1..=100`) or narrow the filter |
| **`resource_keys_truncated`** | `true` → the pull is **partial** | a distinct key was actually **dropped**. The ceiling is 100 (`RECENT_MAX_RESOURCE_KEYS`) and the guard fires on the 101st, so a pull naming *exactly* 100 is complete and correctly reports `false` |

Those six fields have their **own** provenance, later than the door's: the G0 route
landed at `61a107be` (the sha 2b → Transport still cites) serving four, and `count`,
`limit` and the *"READ `available` BEFORE `count`"* guidance arrived at `70aedbb7`
on 2026-08-24. A build older than that answers a smaller shape — measured 2026-09-01,
production serves the six.

Read all three before you read `findings`. This is the read-side mirror of the
`{"posted": false}` trap under 2b, and it fails in the more dangerous direction:
a write that silently stored nothing is at least still in your transcript, while
a read that silently returned nothing becomes the evidence you re-derive a whole
condition from. The `count == limit` row is the one that used to be missing here,
and it is the one a *successful, provisioned, untruncated* read can still fail on.
It is missing upstream too: the tool description says **"READ `available` BEFORE
`count`"** and then never says what `count` should be compared against.

This clause exists because a real session re-derived a standing
`/api/v1/plan-library` 404 from scratch **while a memory line naming that exact
404 was already in its context**. Knowing a thing and being told to look are not
the same, and this command previously told you to look nowhere.

If a returned finding already covers the condition, **cite it and move on** — do
not repeat the investigation. If your own evidence *corrects* it, post the
replacement with `supersedes` set to the stale `finding_id`, so reads return one
live head rather than two contradictory rows. Then read the collapse back, per 2b
("After posting a correction with `supersedes`, READ BACK THE COLLAPSE").

**Probe again immediately BEFORE each post — the first probe is not enough.**
A closeout runs for tens of minutes between reading and writing, and peers close
out concurrently. Measured 2026-08-25: a session probed `topic=plan-corpus`, got
one finding, worked for ~40 minutes, and posted a correction — not knowing a peer
had filed the same correction 40 minutes into that window. Two live heads saying
the same thing, which is precisely what `supersedes` exists to prevent.

The deconfliction surfaces cannot catch this: `coord_who_is_working_on` answers
"who has DECLARED this", not "who has just DONE it", and a peer who finishes
inside your window appears in neither. So the re-probe is the only guard, it
costs one call, and it belongs against the `resource_keys` you are about to
write — not against the ones you started from.

When the re-probe shows a peer got there first, do **not** publish in full and do
**not** suppress: publish the **delta**, per [policy: coordination
`concurrent-duplicate-discovered-at-write-time`]. Keep the peer's row as the
primary record, carry only what your run produced that theirs could not — a
different method, a different timestamp, a contradiction — and say which row is
primary. Superseding a peer's correct work is a different decision, permitted
only when that row is factually wrong; superseding **your own** near-duplicate to
collapse it to the delta is always allowed and is the repair when you notice too
late.

### 2a — Is it WAITING on an observable condition? → a coord gate

If the reason it is unfinished is a condition coord can watch flip, register a
typed gate — the MCP tool **`coord_register_gate`** where this session has it,
and the `work-units/<slug>/register-gate` REST route (named in the `unit_status`
hazard below) where it does not. **Use `/blocked`** — it is the canonical
session-close procedure and already carries the predicate-selection table and the
full registration cascade over both transports (`_gate-registration` is the spec
both implement). A REST route quoted in a hazard below is a route, not the only
door: the tool reaches the same handler, so a bearer you cannot mint at
session-close never means the gate cannot be set.

Hazards that make a gate *look* registered when it is not, each of which this
step must actively defeat:

- A coord write returning **"Command failed with no output"** is a dead cached
  transport, and the write is **presumed LOST**. Run `/coord-revive`, re-issue
  over the live door, and **verify by read**.
- ~~**`pr_merged` … never fires at all on a coord-orchestrated repo (ff-land
  closes with `mergedAt:null`)**~~ — **both halves corrected.** The gate does
  not read GitHub's `merged` bool at all: `gates::pr_merged_verdict` clears on
  coord's own land record (`pr_state = 'merged'` **or** `close_cause ∈ {merged,
  commits_landed_via_other_pr}`), so it clears on a coord land, and a coord land has **two**
  GitHub shapes anyway — `CLOSED, merged=false` only when the rebase rewrote the
  sha, `MERGED` with `mergeCommit.oid == headRefOid` when it did not
  (`knowledge-base/qontinui-specific/coord-ff-lands.md`). What survives is
  narrower and is **not** a false clear: an explicitly `open`/`draft` `pr_state`
  carrying a land cause hits the **contradiction guard** and returns `Open`
  until the PR leaves open/draft. The guard is deliberately narrow — `pr_state =
  None` plus a land cause is **not** a contradiction and still clears: that is
  coord's ff-land record beating the webhook, and the content really did land.
  The real coin-flip is the **pre-land SHA
  anchor** — a `commit_live`/`ref_exists` gate on the branch head you read
  before landing clears only on the sha-preserving shape — so anchor
  `commit_live` to a **post-land main SHA**, never a pre-land one.
- **`file_exists` 403s fleet-wide.** Do not use it.
- ~~**`unit_status` is rejected 400/422 over the device HTTP door**~~ —
  **corrected 2026-08-23: it is accepted.** Registering
  `{"kind":"unit_status","work_unit_id":"<uuid>","status":"shipped"}` over
  `POST $COORD_HTTP_URL/coord/work-units/<slug>/register-gate` with a
  runner-minted **device JWT** returned a `gate_id` with an empty `warnings[]`,
  and the gate evaluated on schedule (`verdict: open` against an `in_progress`
  unit, `continuation_will_dispatch: true`) rather than pinning unevaluated.
  Keep the rest of the hazard: a **`pr_merged` on a PR closed WITHOUT a land
  cause** (`author_closed` / `unexplained` / `branch_deleted_by` / NULL) **goes
  terminal `failed`, un-withdrawable** — a PR closed *with* a land cause clears
  normally. **The no-land-cause class includes the dying-land arm**, where
  the land pushed and flipped the proposal but died before the provenance
  stamps — it reaps `closed` with `close_cause = 'unexplained'`, which is why it
  lands in this class — so the gate reads `Failed` on work that is provably on
  `main`. Content
  on `main` is **not** the discriminator there (a routine `author_closed` whose
  work shipped via a different PR looks identical); a `merged`
  `coord.merge_proposals` row for **this** PR is. That is a reason to check a
  `Failed`, **not** a reason to avoid the predicate on a coord-orchestrated
  repo — it clears there normally. **`unit_status` on the plan's own work unit is
  usually the right one for "resume when this plan's work has landed"**, because
  `shipped` is DERIVED from merged PR citations.
- **`Misconfigured` is terminal** — the sweep re-evaluates `open` only. A
  wrong-Open gate self-heals; a wrong-Misconfigured one is permanent.
- A blocker with **no observable trigger is not a gate.** Do not force-fit a
  predicate onto an open-ended TODO; that pollutes the registry with gates that
  never clear. Route it to 2b, 2c or 2d instead.
- **Send `gate_class`, and read `initial_verdict_reason` back.** These are the
  two registration mechanics this step is a consumer of, and omitting either is
  invisible at registration time. `gate_class` decides **who may clear** the
  gate — omit it and a closeout silently files unclassified gates, which is how
  the clearance-authority surface stayed dark fleet-wide for a week. An
  `/unattended` gate is a session-close artifact with no operator watching, so
  classify it BY DEFAULT rather than leaving it to a later reader.
  `initial_verdict_reason` is what separates a REGISTERED-BUT-NOT-USABLE gate
  from a usable one: a returned `gate_id` is **not** sufficient. **Branch on the
  VERDICT, never on `warnings[].is_empty()`.** Treat the gate as **not
  registered** for the purposes of Step 2a — the item is still DROPPED and must
  fall through to 2b/2c/2d — when `initial_verdict_reason` says the predicate
  **cannot be evaluated**, or when `initial_verdict` is a terminal state it can
  never clear from (`misconfigured` / `failed`).

  **A non-empty `warnings[]` is NOT that signal — read it, do not count it.**
  Most warnings are informational, and dropping on their presence throws a
  WATCHED item back into DROPPED, which at a session-close door is the expensive
  direction. Two you will meet routinely: a `pr_merged` gate on a
  coord-orchestrated repo *always* comes back carrying coord's informational
  `ℹ … the clear may lag GitHub's close by one provenance write` steer, which
  `check_predicate` pushes into **`warnings[]`** and not only into `steer`
  (`gates.rs`, `pr_merged_orchestrated_warning` → `warnings.push`); and
  `continuation_dropped_born_cleared:` reports that only the CONTINUATION was
  refused, on a gate that clears fine. Both are steers, **not rejections**: the
  gate is registered and usable. Read the warning text before dropping anything.
  Canonical: `_gate-registration`, which lists this command as a consumer.

Read every `gate_id` back. **A gate you did not read back is still DROPPED.**

### 2b — Is it a condition that is currently TRUE, environmental and shared? → a coord finding

`coord.findings` is the cross-session knowledge feed this fleet already ships,
and it describes itself as *"the tier between a session's private transcript and
the permanent, distilled `MEMORY.md`: raw recent investigation, TTL ~14 days,
resource/topic-scoped, auto-expiring"*. A closeout is exactly what it was built
to receive; this command simply never offered it. A sibling closeout
(`/cleanup-steward`) has been routing to it all along.

Route here when the item is a **standing condition of the environment** rather
than work to resume or a durable fact — a door that is 404ing, a checkout that
cannot be pulled with peers holding WIP, a capability that is unavailable *right
now*:

```
coord_post_finding(
  kind          = "status" | "gotcha",
  scope         = "tenant" | "fleet-infra",
  topic         = "plan-corpus",
  resource_keys = [ "<the files/globs/PR/plan-slug a peer would be working>" ],
  dossier_slug  = "<slug>",
  title = "<the one-sentence CLAIM a reader sees when bodies are projected away>",
  body  = "<evidence, then method, then what a peer should do differently — in that order>")

# The same write from bash, and the read it owes (the 201/200 is not the answer):
W=<workspace-root>/qontinui-claude-config; . "$W/scripts/lib/envelope.sh"; R=$(mktemp -d)
bash "$W/.claude/skills/coord-revive/coord-revive.sh" call coord_post_finding \
  '{"kind":"status","scope":"tenant","topic":"plan-corpus","dossier_slug":"<slug>","resource_keys":["<key>"],"title":"<claim>","body":"<evidence>"}' > "$R/p"
envelope_mcp_body coord_post_finding "$R/p" > "$R/b"
P=$(envelope_require coord_post_finding posted "$R/b")          # FIRST - enforced, not printed
if [ "$P" = true ]; then
  envelope_require coord_post_finding finding.finding_id "$R/b"   # nested - never `finding_id` off the envelope
elif [ "$P" = false ]; then  # coord answered: nothing stored, and the reason says why
  echo "NOT STORED (posted=false)"; envelope_require coord_post_finding reason "$R/b"
else  # posted unreadable = UNKNOWN, never "not stored": the write is presumed LOST
  echo "UNKNOWN (write presumed LOST - verify by read)" >&2
fi
rm -rf "$R"
```

Those are the argument names on both doors — the HTTP twin under **Transport**
below takes the same fields as a JSON body (`title` and `body` required), so
this shape is what you send either way.

**`topic` is a TAG, not a headline, and the shape is a rule.**
`^[a-z0-9][a-z0-9-]*(:[a-z0-9-]+)?$` — lowercase kebab, 2-64 bytes, one optional
`:`-namespaced suffix. `merge-engine`, `coord-deploy`, `plan-corpus` and
`dossier:<slug>` all parse; `coord_work_unit_list filter and truncation honesty`
never does. This is not style: **every read door matches `topic` by EXACT string
equality, never by prefix or substring**, so two spellings of one subsystem are
two disjoint tag spaces and neither session ever sees the other's row. Pick the
tag a PEER would guess, not the one that describes your incident.

**`dossier_slug` when this is the Nth occurrence** of a known pattern — whether
or not a `dossier:<slug>` head exists yet. It means *"this occurrence belongs to
that pattern"*, and it is what lets `/findings-steward` fold the row without
re-deriving the cluster. It is a **top-level argument** on both doors, and its
shape is the `topic` grammar **minus the colon** — `^[a-z0-9][a-z0-9-]*$`,
lowercase kebab, 2-64 bytes, **no `:` anywhere**, which is a DIFFERENT rule from
`topic`'s, not the same one. That rules out the `dossier:` prefix — that prefix
belongs on the head's `topic`, and coord refuses it here, and offers the
corrected value when the remainder is itself a legal slug
(`dossier:merge-engine` → *send `merge-engine`*). When the remainder is NOT a
legal slug the refusal is the bare shape message with no correction at all —
`dossier:`, `dossier:a`, `dossier:merge:engine`, `dossier:dossier:foo`,
`dossier:-lead` — because a suggested correction that is itself refused is
worse than none. But it also
rules out `merge:engine`, and the reason is the part that makes it stick: the
head's own `topic = "dossier:<slug>"` already spends the single `:`-namespaced
suffix a topic may carry, so a slug containing a colon would key a head topic of
`dossier:merge:engine` — three `:`-separated parts, which the write door
REFUSES. Such an occurrence could never be folded into any head, so coord
refuses the colon here rather than storing dead data. Use `-` where you reached
for `:`. A present-but-**blank** `dossier_slug` is refused too, not silently
dropped — omit the argument entirely when you have no slug; absent stays
absent-and-fine.
Coord STORES it at `artifact_refs.dossier_slug`, which is where every read
projection and `/findings-steward`'s classifier looks for it, so writing it
inline in `artifact_refs` yourself is the equivalent coord also accepts and
validates identically (the explicit argument wins when both are given). Prefer
the top-level argument: it is the spelling the tool schema documents and the
one a refusal names.

The write door's schema is `additionalProperties: false`, so an unknown
argument name is REFUSED **with the accepted set returned** — read that refusal
rather than a list written down here, which goes stale the next time coord
deploys. That is also the one case where the `artifact_refs` spelling is not
merely equivalent but required: a coord deployed BEFORE the typed field lands
answers exactly that refusal, with `dossier_slug` absent from the set it names.
Re-send it inside `artifact_refs`; the row is identical either way.

**Body order is evidence, then method, then what a peer should do differently.**
The title is what survives projection — a steward or a boot-time pull reads
titles and never your body, so a title that says "investigated X" tells the next
session nothing while "X is Y because Z" tells it everything.

**One finding per condition per session — correct with `supersedes`, never post a
second.** A second row for the same condition splits the evidence between two
ids that no read can join, and `supersedes` is resolved server-side against your
own tenant, so a correction chain is cheap and a duplicate is not.

**After posting a correction with `supersedes`, READ BACK THE COLLAPSE.** Re-probe
the same `topic` (or `resource_keys`) with `coord_recent_findings` and confirm the
prior head is **gone** from the result and yours is present. The returned
`finding_id` says the row was WRITTEN; it says nothing about whether the chain
collapsed, and that read is the only thing distinguishing a retraction from a
second contradictory row. It is one call. The measured failure: `5a4dfbc1`,
titled `RETRACTION of 708b7fc1 — …`, was posted with `supersedes: null`, came back
`posted: true`, and both rows stood as live heads for 8 days (plan
`2026-09-21-a-retraction-with-no-supersedes-argument-is-accepted-silently-and-never-retracts`).
That plan's Phase 1 makes coord refuse a retraction-shaped title with no
`supersedes` once it is deployed; even then a reworded one and a `supersedes` naming the wrong row still pass,
and the read-back catches both. If the prior head is still listed, the
correction did not take: say so and fix the edge. **"Gone" is only evidence when
the page was complete** — `available: false` is UNKNOWN, and a page whose `count`
equals its `limit` (the default is 20) may simply have cut the prior head off;
re-read with a larger `limit`, or ask the HTTP door by id
(`GET /coord/agent-findings?finding_id=<prior>`, which applies the same
supersede-hiding: an empty page there means collapsed, an id outside your
tenant, or no such id — check the id you sent is the full one).

**Precondition for a DOOR-SHAPED `status` / `gotcha`** (a finding whose body
says a route, tool or host is absent, refuses, or cannot be reached by agents):
the census trailer is part of the body, or the finding is not posted.

<!-- detector-reach-fence:start -->
> **A capability negative cites EMITTED EVIDENCE, never a probe.** Before
> recording "no door", "agents cannot", "this route does not exist" or any
> other claim that a capability is ABSENT, paste beside it, verbatim, ONE of
> the two lines that can evidence one (items 1 and 2; item 3 can only refute
> one) — each from a tool run from wherever your deployment installs it,
> spelled by its absolute path, because a bare relative path resolves only
> from the checkout that ships it, and a session standing anywhere else gets
> exit 127:
>
> 1. **A census trailer** from the route census,
>    `coord-route-census.sh <fragment>` (it reads `origin/main` of BOTH
>    `qontinui-coord` and `qontinui-web`, never a working tree and never a
>    live host):
>    `census: fragment=<f> hosts_read=coord.qontinui.io,api.qontinui.io ref=<sha>,<sha> routes=<n> unextracted=<n> unmounted=<n> generated=<ISO time>`
>    — the line that parses under the census tool's own `CENSUS_TRAILER_RE`.
>    `routes=UNKNOWN` (exit 2) settles nothing; `routes=0` with both refs
>    resolved is the only honest negative; `routes=` above 0 contradicts it;
>    `admits=unknown` on a listed row means unmeasured, never "operator-only".
> 2. **A `FLOOR-CLAIM:` line** from
>    `coord-revive.sh --floor-claim` (the coord-revive skill's resolver)
>    whose verdict is `FLOOR` — `verdict=LIVE` contradicts the negative, and
>    `verdict=UNKNOWN` settles nothing.
> 3. **A `refusal-read:` line is NOT evidence FOR a negative.** It comes from
>    `refusal-remedy.sh`:
>    `refusal-read: code=<code> tool=<tool> state=<REMEDY_WORKS|REMEDY_PRECONDITION_UNMET|REMEDY_FAILED|NO_REMEDY_PROBE|UNKNOWN> detail=<token> measured=<ISO>`
>    — and a typed refusal shows coord ANSWERED and named a precondition, so
>    it never stamps a negative. Any state that shows coord answered
>    CONTRADICTS the negative whose code (or the tool the probe called) it
>    matches: `state=REMEDY_WORKS`, `REMEDY_PRECONDITION_UNMET` with
>    `detail=` `session_not_owned_by_caller`, `caller_owns_no_active_session`,
>    `harness_session_id_required_measured`, `header_not_honored` or
>    `stale_build`, and `REMEDY_FAILED detail=build_current`. Publish the
>    precondition and its remedy instead of the negative. Every other line
>    shows nothing either way: `UNKNOWN`, `NO_REMEDY_PROBE` (no probe ran),
>    `REMEDY_FAILED detail=orient_refused` (the probe's own call was
>    refused), a detail this list does not name.
>
> Where no census tool is reachable at all, a route negative cannot be
> settled and is UNVERIFIED.
> Your deployment's reference documentation names where these tools are
> installed and how to invoke them.
>
> A stamp counts only when the tool EMITTED it on this box; a line you typed,
> however well-formed, is not evidence. It counts only beside the negative it
> is offered for: a census only for a negative about the route it names —
> never a refusal, never one in a sentence naming a coord tool — and only
> when censuses cover every route that negative names; a `FLOOR-CLAIM:` for
> a door or credential negative with no refusal in it — and every negative
> in the text, clause by clause, needs its own. A 401, 404 or 405 on ONE spelling of
> ONE host is a sample, not a search: `/api/v1/memory` refuses on
> `coord.qontinui.io` and answers on `api.qontinui.io`. `_routes` is not a
> census either — of the five `user_id`-bearing credential doors (roster in
> `knowledge-base/qontinui-specific/coord-gates-and-access.md`), "three of
> them are not routes at all, and one of them (door 5) is a file on local disk
> that no route census, `_routes` enumeration or allowlist read can surface."
> So **a credential-door class-negative is settled by probing the roster,
> never by enumerating a surface**, and a report that could not probe a
> member says `UNKNOWN (door N unprobed)` for it rather than folding the miss
> into a class verdict. A claim without accepted evidence is **UNVERIFIED and
> is not recorded** — not as a finding, not as a memory, not as a plan
> premise. The publication-time capability-negative gate quotes this very
> block as its deny message.
<!-- detector-reach-fence:end -->

`kind="status"` for *this is how the world is right now*; `kind="gotcha"` for an
operational trap a peer will walk into. `scope="fleet-infra"` **only** when the
condition is a truth about **shared** coord/runner behaviour — anything
tenant-local stays `scope="tenant"` (the default). `resource_keys` is not
decoration: it is the overlap key a peer's `coord_recent_findings` matches on.
Because the two filters are **OR'd** (see "Probe before you re-derive"), a finding
filed with none is not strictly unreachable — a peer probing your `topic` still
gets it. But topic is a subsystem guess the peer has to make *before* they know
the files, and the mandatory probe above is keyed on the files they are about to
touch, so **a finding with no `resource_keys` is one the reader most likely to
need it will not be handed.** Fill both.

**The split against 2c, stated so nothing routes twice.** Findings **expire in
~14 days**. That makes them right for what is *true now and expected to become
false*, and wrong for what will still be true next quarter. A permanent hazard —
an interface that will always mangle Windows paths, a probe that is vacuous by
construction — belongs in **memory**, distilled. Routing everything to findings
would quietly delete the durable half a fortnight later; routing everything to
memory buries today's transient condition among permanent ones. One item may
legitimately produce **both**: the *condition* as a finding, the *lesson* as a
memory. What it must never produce is a finding standing in for a memory.

**Transport — findings have TWO doors, and MCP is the one that dies first.**
Measured: a session held a working coord **device JWT** for its whole run —
work-units, gates, prompt-documents and the `/pr-merge` feed all answered — while
`/coord-mcp` returned `401` and the workspace `.mcp.json` had been deleted
outright by an ephemeral runner. That is precisely the degraded session most
likely to be holding a fleet-infra condition worth recording, and it is the
session the second door was built for. So try, in order:

1. **`coord_post_finding`** when the tool is visible **and a call answers**.
   Those are two different things through the runner's `/coord-mcp` proxy:
   `tools/list` is unfiltered while `tools/call` is gated by
   `COORD_MCP_ALLOWED_TOOLS`, so a `-32601` means *not callable here*, not
   *not shipped*. (Both findings tools are on that allowlist today —
   verified — so this arm works; the point is not to read visibility as
   proof.) **Do not wait for the refusal to point you at arm 2 — through the
   runner's proxy it structurally cannot.** Both verbs are registered in coord's
   `MCP_HTTP_DOORS`, so a refusal *coord* generates names the HTTP route serving
   the same core (before those rows existed it said "no HTTP route is
   registered" — the dead end G0 exists to prevent). But the `-32601` above is
   emitted by the **runner proxy**, locally, from the allowlist compiled into the
   running binary; the runner's own source calls it a bare `-32601` that "reads
   like *no such tool* rather than *your proxy withholds it*." **But it is not
   silent — read `error.data.code`:**
   `"COORD_MCP_PROXY_METHOD_NOT_ALLOWED"` is the proxy telling you it withheld
   the call, which is the discriminator the `-32601` alone hides. Either way the
   refusal says nothing about whether the door exists upstream — deliberately —
   so go to arm 2 on your own initiative. If the call returns `"Command failed with
   no output"`, that is a dead cached transport and the write is **presumed
   LOST** — `/coord-revive`, re-issue, verify by read.
2. **The device-authed HTTP twin — LANDED 2026-08-23, not pending.**
   `POST /coord/agent-findings`, read side
   `GET /coord/agent-findings?resource_keys=…&topic=…&limit=…` (those two filters
   are OR'd — see "Probe before you re-derive"), both verbs on one
   `.route()` on the `require_jwt` sub-router beside `agent-work-units` and
   `agent-gates` (`61a107be`, coord#1601, Phase 2/G0 — `routes.rs`
   `agent_findings_authed`, handlers `post_finding_agent` /
   `recent_findings_agent`). **So a `404` here is no longer "not shipped yet"** —
   it is a wrong path, a wrong base URL, or a serving build genuinely behind
   `origin/main`, and the last of those is the only one that is arm 3.
   - **Same core, so the shape above is unchanged.** Both doors call
     `findings::post`, which owns the size bounds and the trim/de-duplicate
     normalization, so the finding's **content** stores identically whichever
     transport you held. `title` and `body` are **required**
     (`PostFindingBody`); everything else is optional.
   - **One field does NOT match across the doors: `author_session`.** The HTTP
     door deliberately does not reproduce the MCP handler's
     `resolve_self_session` fuzzy fallback — coord rejects that bridge for
     attribution because it names the wrong parent under concurrent sessions,
     which is this fleet's normal state. Over HTTP the session is taken from the
     proxy-injected `X-Coord-Caller-Session` header and validated **fail-closed**
     as bound to your device; absent or unprovable, it stores `NULL`, meaning
     *coord could not prove which session this was* — Unavailable, never Absent.
     **And the proxy is what injects that header, so on this door — whose whole
     audience is sessions whose proxy is dead — `NULL` is the normal case, not
     an edge one.** If you know your own coord session id, forward it as
     `X-Coord-Caller-Session` and the attribution survives. Either way it costs
     you nothing for IMPEDED (the `finding_id` is what you cite), but do not
     later read a `NULL` author as evidence that no session filed it, and expect
     anything that ranks or filters by `author_session` to see arm 2's output as
     unattributed.
   - **Declare the rung on the request**:
     `-H 'x-qontinui-transport: http_agent_door'`
     `-H 'x-qontinui-reporter: unattended'`, plus
     `-H 'x-qontinui-transport-attempted: native_mcp'` when arm 1 is the rung
     that refused you. These are not credentials and may ride on argv; they let
     coord count this closeout as the degraded session it is (plan
     `2026-09-20-first-rung-coord-reachability-is-unmeasured-then-unfixed`).
   - **Identity is refused, not ignored.** `tenant_id`, `author_session` and
     `author_device` are lifted from the credential, and a body carrying any of
     them is rejected with a `400` naming the field — so do not "fix" that error
     by filling more of them in.
   - **Credential — it must carry a `device_id` claim.** A verified token
     without one is refused `400` (*not* `403`) saying the finding "would have no
     attributable author", so read that as *wrong credential*, not as *denied*.
   - ⛔ **NEVER mint that credential from `POST /agents/allocate`.** This step
     used to recommend it by name, and that recommendation is **withdrawn**.
     `.claude/commands/gate.md:816` and `policy.md:323` already carry the
     prohibition verbatim — *"NEVER carry this rung on a JWT minted from `POST
     /agents/allocate`. That route is genuinely unauthenticated and mints a
     4-hour full-scope agent JWT to anyone who knows a registered device UUID"* —
     and it is an open security question that plan
     `2026-08-31-coord-mcp-credential-selection-by-binding-provenance` surfaces
     and explicitly refuses to build on (coord finding `65d574cc`).

     **This file was the gap, and it was the worst possible one:** the
     prohibition reached `gate.md` and `policy.md` but not `/unattended`, whose
     entire audience is degraded sessions with dead credential doors — i.e.
     exactly the population the ruling is for (findings `e91f21b9`,
     `31d62d46`). Measured against `origin/main` 2026-09-02: `gate.md` and
     `policy.md` carried the prohibition once each; this file carried it **zero**
     times and instructed the route **twice**.

     Two further measured costs, so the route is not merely disallowed but
     actively bad: it **leaks an unreleasable ledger row per call** — coord
     OVERRIDES `isolation.mode:none` and registers a worktree the minting agent
     cannot release, because release is operator-gated (finding `3c922516`) —
     and calling it with `repos: []` returns a **credential-shaped blank**
     (`token: ""`, reproduced 3x on 2026-09-02), while a non-empty `repos`
     returns a real token *and* the leaked row. So the shape that avoids the
     leak yields no credential, and the shape that yields a credential leaks.

     **If no legitimate door answers, the honest outcome is arm 3: the finding
     was NOT recorded.** Name the transport failure and leave the item DROPPED.
     A closeout that buys its own bookkeeping with a standing security exposure
     has made the fleet worse, not better.
   - **This token is scoped to coord's agent doors — it is not a fleet-wide
     credential.** It opens `/coord/agent-findings`; it does **not** open
     qontinui-web's plan-library write routes (3b), which refuse it `401`
     because the allocate mint carries no `user_id` claim — see the blockquote
     under 2b-bis. Do not read "my closeout finding posted" as evidence that
     your other closeout writes will.
3. **Neither answered → say the finding was NOT recorded.** Name the transport
   failure you actually saw, and leave the item **DROPPED**.

> **Corrected 2026-08-30.** Until then this section opened *"findings are
> MCP-only today"* and arm 2 said the HTTP twin *"is being added by Phase 2"*.
> Both were the driving plan's **G0 gap statement** copied here as standing
> fact, and both outlived the gap by a week: G0 shipped on 2026-08-23 in the
> very commit arm 2 now cites. The cost was not cosmetic — it told the one
> session that had lost MCP that its only fallback might not exist yet, which is
> the exact failure G0 was built to prevent. #377 corrected the *alerts* half of
> this same paragraph and left the *findings* half standing, two paragraphs
> apart, because a correction lands where it was discovered rather than
> everywhere the fact is consumed.

**Never report a finding as stored on the strength of having issued the call —
on either door.** Both answer the same envelope (duplicated deliberately, not a
shared helper): `{"posted": false, "reason": "coord.findings is not provisioned
yet …"}` when the table is unprovisioned — a **success status that stored
nothing**. Over arm 2 that distinction is also in the status line, which is the
cheapest check you have: **`201 Created` stored a row, `200 OK` did not.** Per
this command's own rule, an item with no returned `finding_id` is DROPPED, not
IMPEDED.

Read every coord/web/runner response through `scripts/lib/envelope.py` / `envelope.sh`; assert `count`-vs-rows agreement before acting on any zero; an `UNKNOWN:` line is UNKNOWN, not a negative. The
key names — `posted` first, then the id nested under `finding` — live in the
helper's docstring (`scripts/lib/envelope.py`), one home, and are not restated
here: a session that reads the wrong key off a correct envelope declares
DROPPED on a write that actually succeeded, the mirror image of the failure this
paragraph is about, and the helper cannot return that empty value.

**Edges by convention — no schema is being added.** Record dependence in the
finding **body** as `blocked_by: <slug>` and `causes: <slug>` lines naming the
other findings (with their `finding_id`s where you have them).
`coord.findings` has no edge column and none is proposed; the convention is what
makes *"what is blocking plan dedup?"* answerable at all. Do not invent a field
name that reads like schema — a fabricated column is worse than prose, because
the next session will query it.

The same pair belongs in `alerts.detail` when the condition is *also* carried by
an alert — but **you cannot write it from a session**: every `INSERT INTO
coord.alerts` is a coord-internal watcher, and there is no `coord_post_alert`
tool and no alert-write route on the agent door. Reading is barely better for
this class, and **the fix that was supposed to change that has landed without
changing it.** `GET /coord/alerts` accepts a device JWT; coord#1601 (`61a107be`,
Phase 2/G2 of the plan above) added a machine arm so a device principal could
read the infra class, scoped to a closed kind allowlist
(`FLEET_INFRA_MACHINE_KINDS`) AND the no-device/no-tenant/no-repo shape. But the
arm is gated `!strict_tenant` in `alerts_scope_predicate_sql`, the one predicate
`build_get_alerts_query` and `fleet_health_rollup_sql` both compose since
qontinui-coord `6d2a862a2`, and production runs `COORD_ALERTS_TENANT_STRICT=1`
— measured 2026-08-25 against the running service `qontinui-staging-coord:857`,
and there is no separate staging. So the arm never fires in the only environment
that exists, and infra-global alerts remain unreadable from an ordinary tenant's
session exactly as before. **Read that as UNKNOWN, not as "no alert exists"**
[policy: `verification-and-evidence` `silent-empty-is-unknown`]. Do not "verify"
this by finding that you CAN see infra-global rows (no device, no tenant, no
repo): an operator/system-tenant device reaches that class through a
pre-existing arm — the `is_system_tenant` arm of that same
`alerts_scope_predicate_sql`, which keys on the **tenant alone**, with no
reference to principal kind or `is_admin` — so a privileged principal is not a
sample. A NULL-`device_id` row alone proves nothing either way: under strict
alert visibility an ordinary tenant is also served rows stamped with its own
tenant and the repo-scoped rows of repos it owns. So the finding body is the
edge record you actually author; the `alerts.detail` mirror is a note for
whoever owns the alert, not a step in this procedure. Never report an edge as
mirrored when no door existed to mirror it through.

**The agent door onto open alerts is now the queue, and it adds ownership, not
reach.** `GET /coord/alerts/queue` (MCP `coord_alert_queue`) serves the open
agent-responder rows with `responder_domain` and claim state; `coord_alert_claim`
/ `coord_alert_release` take and give back a lease (plan
`2026-09-18-notifications-are-agent-actions-and-alerts-are-agent-work` Phase 2;
the protocol is `knowledge-base/qontinui-specific/coord-gates-and-access.md` ->
"The agent alert work queue — claim before you act"). It runs under the **same**
visibility predicate as `/coord/alerts`, so everything above about which
principal reads which class still holds, and an empty queue is UNKNOWN on the
same terms. What it changes for this audit: claim a row before you work the
condition it names and work it only when the answer's `status` is `claimed`
(KB -> "The claim answer — act only on `status: claimed`"), release it when
done, and never report a condition *resolved* because you claimed or fixed it —
coord resolves only by re-observation. Fall back to the `/coord/alerts` read
above, and say so, only on the three answers the KB names: coord refuses the
tool as unknown, the route answers `404`, or the body or tool error names
`schema_migration_pending`. Any other `5xx` is transient — retry.

**Claim mechanics** (KB -> "The claim answer — act only on `status: claimed`"):
add the alert id to this session's claimed list when the claim is SENT, not when
it answers, so a claim retried after a `5xx` that comes back `claimed, renewed:
true` reads as yours; a `claimed_by` of `device:<d>:session:<your own session>`
is always yours. Release over the door you claimed through; a `claimed_by_other`
whose `claimed_by` equals the label you recorded is your own lease under another
label — release again over that door, or let it lapse if that door is
unavailable, never a third door. `tool_not_available_to_principal` (with an
`alternate_door`) means use the HTTP twin it names; it is not a fallback to
`/coord/alerts`.

**Measure your own principal rather than carrying either verdict.** The operator
box's device is on the system tenant and read the class from an agent JWT on
2026-08-29 (measured by ccfg#437, not re-run here); a customer tenant's paired
runner is not on that tenant and would not. The principal table is in the
coord gates-and-access reference in your deployment's knowledge base, where it
ships one, -> "A `200` from a fleet read is not a COMPLETE answer" ->
"Which principal sees what". It covers the `/coord/fleet/health` alert rollup as well,
because the rollup and the list compose one predicate. Read it there; it is one
home for a fact this command, `/manual-test-coord` (where your deployment
provides it) and `/dev-ops-steward` all consume, and re-deriving it is how its
direction got written backwards once already (ccfg#437).

**This is not a gate, and must not become one.** A finding *records* a condition;
a gate *watches an observable trigger* and resumes the work when it flips (2a,
`/blocked`, `_gate-registration` — gates remain for observable triggers only). If
the condition has a predicate coord can evaluate, it belongs in 2a, and you may
post the finding **as well** so peers know it is true today. If it does not, the
finding is the honest store, and force-fitting a predicate onto it pollutes the
registry with gates that never clear.

### 2b-bis — Is this an instance of a RECURRING issue? → a dossier

A finding records **this occurrence**. A dossier records **the pattern**. They
are different questions, and the fleet has been answering only the first.

**Why this step exists.** On 2026-08-25 a closeout searched the stores for one
issue class — *a stale shared checkout read as a defect in shipped code* — and
found **8 memory records** (2026-05-25 → 2026-08-03), **3 findings**, and **7
plans of which 5 had SHIPPED**. It had recurred **twice that same day**, to two
independent sessions ~7h apart, each filing a fresh false "shipped code is
broken" report and then retracting it. One of those memories documents its own
recurrence in its body: *"The trap is easy to fall into even knowing this memory
exists."*

Eighteen artifacts, five shipped fixes, still recurring — and **no surface in
the fleet could show that sentence**, which is why nobody had acted on it.
Assembling it took a memory search, a findings pull and a 1,197-file `git grep`.
No session does that spontaneously. This step is what makes it happen.

Only in aggregate does the actionable defect appear. In that instance it was:
*every shipped fix targeted detection or the pull decision; none changed the read
path an agent actually uses* — a conclusion about the SET, invisible from inside
any one record. **For a recurring defect the actionable signal is recurrence
DESPITE remediation, and recurrence is a property of a collection.**

**The rule.** Before filing a finding for an environmental condition, check
whether it is the Nth occurrence — and find the dossier's **head** by its key,
not by its phrasing. That is ONE call to the dossier query door (plan
`2026-10-03-dossier-query-door-filters-sort-cursor`). It returns one row per
slug, the newest live `kind=dossier` row, as a summary with no body:

```
coord_list_dossiers(slug="<slug>")          # the live head, by its exact slug — PRIMARY
coord_list_dossiers(q="<a word of the issue>")   # no slug yet: substring over slug AND title
#   HTTP twin (device JWT), for when the MCP tool is not callable:
#   GET https://coord.qontinui.io/coord/agent-dossiers?slug=<slug>   (or ?q=<text>)
#   The runner's coord-mcp proxy forwards the tool from qontinui-runner#2532
#   (landed 2026-11-04 as 5f39c6027) once the box's runner is rebuilt onto it. On
#   an older build, METHOD_NOT_ALLOWED there is the runner's allowlist, not a missing door.
#   A row is the HEAD only if its title starts `DOSSIER <slug> ` -- the door has
#   no title filter, so a RETRACTED pointer can be the newest row for the slug.
# FALLBACK, labelled — a head that still lives only in MEMORY (retired by that
# plan's Phase 8 once no live memory head remains):
coord_memory_search(query_text="DOSSIER <slug>", kinds=["mental_model"])   # the literal KEY
coord_memory_search(query_text="<the condition in its own words>")
coord_memory_search(query_text="<the condition, phrased a second way>")

# The same lookup from bash, with every read it owes. Copy THIS, not a hand-rolled
# `.get(...)`: coord_memory_search has NO `count` and its rows are `hits`.
W=<workspace-root>/qontinui-claude-config; . "$W/scripts/lib/envelope.sh"
REVIVE="$W/.claude/skills/coord-revive/coord-revive.sh"; R=$(mktemp -d)
# DOOR is carried into the memory loop below:
#   unreached   - no dossier door answered usably (not callable, or an error/non-JSON
#                 envelope such as the proxy's METHOD_NOT_ALLOWED): the labelled memory
#                 fallback IS the lookup of record, under the title-prefix and MOVED rules
#   unavailable - a door answered `available: false`: no memory hit is the head
#   row | candidates | miss - the door answered; see each branch
DOOR=unreached
if ! bash "$REVIVE" call coord_list_dossiers '{"slug":"<slug>"}' > "$R/f"; then
  echo "UNKNOWN (door): coord_list_dossiers not callable here - read GET https://coord.qontinui.io/coord/agent-dossiers?slug=<slug> with a device JWT"
  echo "  axes: hosts=<the .mcp.json proxy> prefixes=tools/call credentials=proxy-nonce unprobed=coord.qontinui.io,api.qontinui.io"
elif ! envelope_mcp_body coord_list_dossiers "$R/f" > "$R/fb"; then
  echo "UNKNOWN (envelope): the tool answered an error or a non-JSON body - read its stderr reason above; a refusal names the bad parameter"
elif [ "$(envelope_require coord_list_dossiers available "$R/fb")" != true ]; then
  DOOR=unavailable; echo "UNKNOWN: dossier store unavailable or unread - never \"no head\", and NOT a route into the memory probes as a miss"
else
  D=$(envelope_collection coord_list_dossiers dossiers "$R/fb")   # `count` must equal the rows
  if [ -z "$D" ]; then echo "UNKNOWN (envelope): rows unreadable"
  elif [ "$D" = "[]" ]; then
    # An empty slug answer is not yet a MISS: slugs drift (`stale-checkouts` beside
    # `stale-shared-checkouts`). Retry by substring over slug AND title first.
    if ! bash "$REVIVE" call coord_list_dossiers '{"q":"<a word of the issue>"}' > "$R/q"; then
      echo "UNKNOWN (door): q= retry not callable - never a MISS"
    elif ! envelope_mcp_body coord_list_dossiers "$R/q" > "$R/qb"; then
      echo "UNKNOWN (envelope): q= retry answered an error or a non-JSON body - never a MISS"
    elif [ "$(envelope_require coord_list_dossiers available "$R/qb")" != true ]; then
      DOOR=unavailable; echo "UNKNOWN: q= retry says the dossier store is unavailable - never a MISS"
    else
      DQ=$(envelope_collection coord_list_dossiers dossiers "$R/qb")
      if [ -z "$DQ" ]; then echo "UNKNOWN (envelope): q= rows unreadable - never a MISS"
      elif [ "$DQ" = "[]" ]; then DOOR=miss; echo "MISS (no migrated head: slug= and q= both empty) - the memory probes below still run"
      else DOOR=candidates; printf '%s\n' "$DQ"
        echo "CANDIDATES by q= - each is a head only if its title starts 'DOSSIER <its slug> ' (a RETRACTED or DOSSIER-CONTRIB row can be newest). A matching head is the one to UPDATE; if you reject every candidate as a different issue, that is the door's MISS."; fi
    fi
  else DOOR=row; printf '%s\n' "$D"; echo "HEAD only if its title starts 'DOSSIER <slug> ' - else UNKNOWN: read coord_recent_findings(topic=\"dossier:<slug>\",kind=\"dossier\")"; fi   # envelope-ok: an instruction string, not a call
fi
# FALLBACK (memory-resident heads): three probes, each ending HIT / MISS / UNKNOWN - never a bare zero.
for Q in '{"query_text":"DOSSIER <slug>","kinds":["mental_model"],"limit":50}' \
         '{"query_text":"<the condition in its own words>","limit":50}' \
         '{"query_text":"<the condition, phrased a second way>","limit":50}'; do
  bash "$REVIVE" call coord_memory_search "$Q" > "$R/m" || { echo "UNKNOWN (door): $Q"; continue; }
  H=$(envelope_mcp_body coord_memory_search "$R/m" | envelope_require coord_memory_search hits -) \
    || { echo "UNKNOWN (envelope): $Q"; continue; }
  if [ "$H" != "[]" ]; then
    echo "HIT (door=$DOOR): $Q"; printf '%s\n' "$H"
    # A `DOSSIER <slug> — MOVED to finding <id>` row is a migration POINTER, never a
    # head: read the finding it names. With door=row (once its title passed) the
    # finding is the head and these rows only feed CONTRIB/DELTA merging; with
    # door=unavailable NO hit is a head; with door=unreached a hit whose title
    # starts `DOSSIER <slug> —` (and is not a pointer) is the labelled fallback head.
    printf '%s\n' "$H" | grep -qE -- '"title": ?"DOSSIER [^"]*— MOVED to finding ' \
      && echo "  POINTER row(s) above: not a head - read coord_recent_findings(finding_id=<the id it names>)"   # envelope-ok: an instruction string, not a call
    [ "$DOOR" = unavailable ] && echo "  door answered available:false - no memory hit is the head; report the head as UNKNOWN"
    [ "$DOOR" = unreached ] && echo "  no dossier door answered - this is the LABELLED FALLBACK; say so in your output"
    continue
  fi
  # An empty `hits` is a hypothesis. It is a MISS only beside a populated store
  # (this response's own `live_row_count`) AND a common-word control query that
  # returns rows through the same door; anything else is UNKNOWN.
  # `vector_arm` says which retrieval ran: `skipped_no_embedding` (the normal
  # case) means full-text only, so a rephrasing may still hit.
  L=$(envelope_mcp_body coord_memory_search "$R/m" | envelope_require coord_memory_search live_row_count -)
  V=$(envelope_mcp_body coord_memory_search "$R/m" | envelope_require coord_memory_search vector_arm -)
  # Control word: pick one that is common in the corpus yet selective
  # (`dossier`). A stopword such as `the` is dropped by full-text search and
  # always returns 0; a control that errors or times out leaves `C` unread,
  # which is UNKNOWN - never a MISS.
  bash "$REVIVE" call coord_memory_search '{"query_text":"dossier","limit":1}' > "$R/c"
  C=$(envelope_mcp_body coord_memory_search "$R/c" | envelope_require coord_memory_search hits -)
  if [ "${L:-0}" -gt 0 ] 2>/dev/null && [ -n "$C" ] && [ "$C" != "[]" ]; then echo "MISS (vector_arm=${V:-unread}): $Q"
    echo "  axes: hosts=<the .mcp.json proxy> prefixes=tools/call credentials=proxy-nonce unprobed=coord.qontinui.io,api.qontinui.io"
  else echo "UNKNOWN (live_row_count=${L:-unread}, vector_arm=${V:-unread}, control=${C:-unread}): $Q"; fi
done
rm -rf "$R"
```

**The finding is the primary store; memory is the fallback.** The door's
`MISS` line is printed only after BOTH the `slug=` read and the `q=` retry came
back empty with `available: true`; a `slug=` zero on its own is never a MISS.
`available: false` on either read is UNKNOWN and is not a route into the memory
probes as if it were a miss — a migrated finding head the door could not read
may exist. A memory row titled `DOSSIER <slug> — MOVED to finding <finding_id>`
is a migration pointer, **never a head**, although its title carries the key:
read the finding it names (`coord_recent_findings(finding_id="<finding_id>")`,
following `superseded_by` on an empty page) and treat that as the head. When the door
returns a head, **that head is authoritative** — still run the memory
probes, but only to pick up `DOSSIER-CONTRIB` / `DOSSIER-DELTA` rows not yet
merged into it, never to second-guess the finding. The memory probes are the
lookup of record in exactly ONE case: the slug's head still lives in
memory — not yet migrated (plan
`2026-10-03-dossier-query-door-filters-sort-cursor` Phase 6 migrated the bulk;
a residue remains until its Phase 8 retires this fallback).

**The "serving coord rejects the `dossier` kind" hedge is DELETED, because the
capability SHIPPED.** Verified on qontinui-coord `origin/main` `967f8474`
(2026-09-07): `dossier` is in `FINDING_KINDS`, `DOSSIER_TTL` is `100 years`
selected by `ttl_for_kind`, and `recent()` takes a `kind` filter. Measured live
the same day: `kind="dossier"` with no other filter returns **25 heads, exactly
one per slug**. So the findings store, read through the dossier door above, is
the primary lookup on every current box, and a session that skips it because a document warned the door
might refuse the kind is skipping a working door — which is what a live hedge
against a shipped capability costs. If a future box genuinely refuses, that is a
version fact to report and measure, not a branch to pre-write here.

**The head has a deterministic key.** A dossier head's title MUST be exactly
`DOSSIER <slug> — <issue statement>`. A contribution or a delta MUST NOT start
with `DOSSIER <slug>` — title it `DOSSIER-CONTRIB <slug> — …` or
`DOSSIER-DELTA <slug> — …`. **And a contribution is never `kind="dossier"`.**
That kind is what `coord_recent_findings(kind="dossier")` lists as HEADS. The
dossier door is worse: it keeps only the newest `kind=dossier` row per slug, so
such a CONTRIB can HIDE the head. A `DOSSIER-CONTRIB` posted with it reads as a
second live head on the slug — the
accretion this step exists to stop (measured 2026-09-12: finding `0cda45a8`,
occurrence 19, listed beside the head `e1108168` until it was folded). Post a
contribution as `kind="gotcha"` (or `"status"`), with the slug in `topic`, and
let the next head merge it; only the merged head carries `kind="dossier"`.
Measured 2026-09-02: full-text search on the
literal key `DOSSIER coord-memory-search-zero-hit` DID return the head — at
rank 4 of 4, behind a `DELTA on dossier …` row and two `DOSSIER
plan-library-capture-loop … (contribution)` rows whose titles also began
`DOSSIER`. FTS finds the key; it cannot tell the head from its contributions,
and under the 50-hit cap a busy slug can page the head out entirely. The
prefix rule is what makes the head the only row whose title starts with
`DOSSIER <slug>`.

**Interim lookup rule (until `title_prefix` lands).** `coord_memory_search` is
**full-text only** unless the call carries a query vector — read its
`vector_arm` (`skipped_no_embedding` is the normal case) — so run **at least
three differently-phrased probes, one of them the literal key above** — the
recipe's loop does. "No dossier" needs a `MISS` from the door (after its `q=`
retry) AND a `MISS` from every memory probe; the dossier `0585cd3f` records why
one probe is never enough.

**Head resolution is the dossier door, not memory search.** The primary
lookup is already one call, `coord_list_dossiers(slug="<slug>")` (plus its
`q=` retry), as the recipe above runs it. A server-side `title_prefix`
argument to `coord_memory_search` (plan
`2026-09-02-steering-layers-unreadable-without-a-credential` Phase 2) would
only tighten the memory FALLBACK for heads not yet migrated, and that fallback
is retired by plan `2026-10-03-dossier-query-door-filters-sort-cursor` Phase 8.
Until the tool advertises the argument, an unknown-argument call is rejected —
keep to the interim rule above for the fallback, and even with it a
`MOVED to finding` pointer row is excluded from the head pick.

**The supersede half is delivered elsewhere.** `coord_memory_supersede` — the
door that lets a head be corrected in place — is owned by
`2026-09-01-coord-memory-has-no-supersede-door-so-a-stale-record-cannot-be-corrected`
(coord#1845 + runner#1299; it reaches a box after the next runner rebuild, the
allowlist being compiled in). This convention is the LOOKUP half only, and it
governs **memory-resident** heads; a head that is already a finding is
superseded with `coord_post_finding(supersedes=…)`, which is live on every box
today — see the update rule below.

The door call carries the `available` bit (HTTP twin
`GET https://coord.qontinui.io/coord/agent-dossiers?slug=<slug>`);
`available: false` here means you do not know whether a dossier exists, which is
not the same as knowing there is none. Read `available` before `count` — the
recipe above does, through the envelope helper — and treat
**every empty answer — from either store — as UNKNOWN, never as "no dossier"**: a
`count: 0` from the door says only that no *migrated* head exists, so
the memory probes still run.

The memory probes carry the same caveat, from a different cause. A
`coord_memory_search` miss is UNKNOWN, not "no prior dossier", **specifically
because the file fallback in 2c produces records the search cannot see**: a
dossier authored into a local topic file never reached coord (Phase 3b retired
the sync), so the exact queries above return 0 for it however many occurrences
it records. Measured 2026-09-01: 0 hits on three phrasings for
`empty-read-published-as-verdict`, a dossier with 8 recorded occurrences that
existed only as a local file until that session ported it by hand. The
self-describing zero (`live_row_count`, `query_echo`, `anchored_hit_count` —
`CLAUDE.md`, "Recall") still holds and is still worth reading: it proves the
store was read and the query was the one you meant. It cannot speak for a
record that was never written to the store. Say both: "0 hits against a live
store; a fallback-written head may exist that coord cannot see". Before
opening a new dossier, grep this box's project memory dirs for `DOSSIER <slug>`
and for `coord_fallback:` — a hit is a head to port over the live door (2c)
and then UPDATE, never a second head.

**Two or more prior records of the same condition → open or update a dossier.**
Still file the finding — it is this occurrence's evidence — and add its
`finding_id` to the dossier's ledger.

**Primary shape.** A dossier is a coord **finding** of `kind="dossier"` — the
one finding kind that never expires — written and superseded with
`coord_post_finding` (HTTP twin `POST /coord/agent-findings`, the same cascade
as 2b → Transport):

```
kind          = "dossier"
topic         = "dossier:<slug>"          # a TAG, matched by exact string equality — spell the slug once
scope         = "fleet-infra" | "tenant"
title         = "DOSSIER <slug> — <one-line issue statement>"   # the deterministic key above, unchanged
resource_keys = the paths/plans a peer would be working when they hit it
supersedes    = <the prior head's finding_id>   # omitted only on a slug's first head
dossier_slug  = "<slug>"                   # top-level, as in 2b; coord stores it
                                           # at `artifact_refs.dossier_slug`, so the
                                           # ledger below carries it without you
                                           # spelling it twice. COLON-FREE
                                           # (`^[a-z0-9][a-z0-9-]*$`, 2-64 bytes) —
                                           # the `topic` grammar minus its `:`
                                           # suffix, because the `dossier:` above
                                           # already spends it; blank is refused,
                                           # absent is fine
artifact_refs = {                          # the STRUCTURED ledger (plan §4.1)
  "recurrence_count": <N>,
  "first_seen":       "<YYYY-MM-DD>",
  "last_seen":        "<YYYY-MM-DD>",
  "readiness":        "accumulating" | "ready_for_pvi" | "pvi_in_flight" | "in_remediation"
                      | "remediated" | "remediated-pending-verification" | "closed" | "needs_evidence",
  "evidence":         { "memories": [<ids>], "findings": [<ids>] },
  "remediations":     [ { "plan": "<stem>", "status": "<that plan's status>", "held": false } ],
  "exit_criterion":   "<what would close it>"
}
body          = the synthesis: the issue; why it keeps winning; the evidence
                ledger, one row per line in the format below; the analysis;
                candidate directions for /pvi; and the explicit exit criterion
```

`readiness` is coord's registered vocabulary (`DOSSIER_READINESS`; the eight
canonical values above). A post with any other string is stored as written but
answers a `warnings[]` entry `unregistered_dossier_readiness` that lists the
registered set and its legacy spellings. Read that warning, and use the
canonical spelling on the next fold. `coord_list_dossiers`'s
`facets.readiness` shows the values that live heads actually carry.

`artifact_refs` is the structured ledger and `body` is the prose one — write
**both, always**. The dossier query door reads `artifact_refs` server-side, so
*"which issues recur most despite shipped fixes?"* is two walks of one query:
`coord_list_dossiers(sort=recurrence_count, order=desc, remediation_state=shipped)`
AND the same with `remediation_state=unknown`. Follow `next_cursor` until it is
null on each, and do not open any body. The second walk is not optional: one
entry coord cannot classify (a `live_status` of `""`, `done`, `landed`, …, or a
plan with no work unit) rolls a head up as `unknown` even when every other
remediation shipped — measured 2026-11-02, `stale-shared-checkouts-read-as-defects`
(finding `d284868f`). List the `unknown` rows separately and labelled UNKNOWN;
an answer from the `shipped` walk alone is PARTIAL and must say so. The `evidence` arrays carry
ids while the prose rows carry claims, so the day-15 expiry of a cited
finding loses a pointer, never the claim. `topic` has **no uniqueness
constraint** (plan §4.1): nothing in coord stops two sessions spelling one
slug two ways, so the deterministic title key and the lookup rule above are
the whole of the integrity — find the head first, then write.

**Fallback shape (a coord that rejects `kind: dossier`, or a head still in
memory).** A dossier is a coord **memory** record of kind
`mental_model`, titled exactly `DOSSIER <slug> — <one-line issue statement>`
(the deterministic key above), carrying: the issue; why it keeps winning; an
**evidence ledger**; the analysis; candidate directions for `/pvi`; and an
explicit exit criterion. Memory is permanent, agent-writable and full-text
searchable, which the plan corpus is not and which findings were not until
Phase 2 — so this is the shape every pre-Phase-2 head has, and the shape you
write when the serving coord refuses the kind. A contribution or delta in
this shape keeps its `DOSSIER-CONTRIB <slug> — …` / `DOSSIER-DELTA <slug> — …`
title, whichever shape the head is in.

**Every ledger row carries the claim, its date, and its source id — never a
bare id:**

```
- <YYYY-MM-DD> — <claim in one sentence> — finding <id> | memory <id> | plan <slug>
```

A ledger of bare ids rots: every finding kind but `dossier` — which is to say
every evidence row the ledger cites — expires at a hardcoded 14 days
(`FINDINGS_TTL_DEFAULT`, `findings.rs`), `recent()` filters `expires_at >
now()` unconditionally, and there is no UPDATE path — so on day 15 a row that
says only `finding 8b23391a` says nothing. The claim is what survives the
citation; the date is what lets a reader see recurrence without dereferencing
anything. The worked example is the live head
`60170b4c-e90a-4184-a09d-227758bc3a51` (`DOSSIER coord-merge-throughput — …`),
whose ledger already carries a claim per row and says why; add the date column
when that head is next superseded, not as a separate write.

> **Why a dedicated finding kind, and why not the plan corpus** — both stores
> were measured before the shape was chosen, and the history is what explains
> it. Until plan `2026-08-25-dossiers-durable-issue-files-for-recurring-defects`
> Phase 2, `coord.findings` expired at a **hardcoded 14 days no caller could
> override**, had **no UPDATE path** to extend it, and `recent()` filtered
> `expires_at > now()` unconditionally in its only SELECT — so a dossier stored
> there went **permanently unreachable on day 15**, and `kind` was not even a
> filter; that is why the first dossiers lived in memory. The `dossier` kind is
> **exempt from that TTL** (a per-kind interval at insert, no migration, no
> change to the read filter) and Phase 2 adds the **`kind` filter** to
> `recent()` and both doors — which is exactly what makes a finding the primary
> store above. The plan-library write door is closed to a degraded session too — but
> **not for the reason this line used to give.** It said the door "requires a web
> User principal"; it does not. `POST /api/v1/plan-library` and its edge routes
> take `get_audit_actor_user`, which has accepted a coord **device** JWT since
> 2026-08-15 (`704d394d`), attributing the row to the device's paired operator;
> the one Cognito-only route left on that surface is `PATCH /{id}/kind`, and its
> own comment says so. What actually closes it is narrower and worse: the
> `/agents/allocate` token that arm 2 **used to** send you to is minted by
> `jwt.rs` `issue()`, which sets **`user_id: None`**, and the web door refuses a
> device token with no `user_id` claim — `401 "Device token missing user_id
> claim."` (Arm 2 no longer sends you there at all: that rung is prohibited —
> see the ⛔ bullet above. This paragraph is kept because the `user_id` fact is
> still the reason the plan-library door is closed to a degraded session, and
> because a reader who finds the allocate route elsewhere should know it would
> not have opened this door either.) So the credential a *degraded* session
> could still mint is precisely the one that door rejects, while the healthy
> device JWT it no longer has would have worked. The measurements are plan
> `2026-08-25-dossiers-durable-issue-files-for-recurring-defects` §3 and §4.

**When updating, MERGE the synthesis forward and supersede the prior head. Do
not append a second dossier for the same slug.** Accretion without synthesis is
the exact failure this step exists to fix — it is how 8 memories on one issue
came to exist without anyone drawing the conclusion. Locate the head by its
key first (the lookup rule above); a contribution you cannot merge yet is
titled `DOSSIER-CONTRIB <slug> — …` so it never impersonates the head.

**The mechanism.** Post a **new** head with the merged synthesis and
`supersedes=<the prior head's finding_id>`; `recent()` returns only the live
head of a `supersedes` chain (`NOT EXISTS (… s.supersedes = f.finding_id)`, in
SQL), so the next `coord_list_dossiers(slug="<slug>")` yields exactly the new
head and the old one stays as history.
Bump `recurrence_count`, move `last_seen`, add this occurrence's `finding_id`
to `artifact_refs.evidence.findings` **and** as a dated prose row in the body.
Never re-post the old body with a line appended — merge.

**A head still in memory is migrated on this update, not left where it is.**
Post the merged synthesis as the slug's **first finding head** (primary shape,
no `supersedes`), then retire the memory rows so they stop answering as heads
— the plan's Phase 4 step 2 cascade, over the first door that answers:
(a) `coord_memory_supersede` if it is a visible tool; (b) qontinui-web's
device-JWT door — `POST https://api.qontinui.io/api/v1/memory/records/{id}/supersede`
for the newest head (it MINTS a replacement row, so give it a one-line pointer
titled `DOSSIER <slug> — MOVED to finding <finding_id>`) and
`DELETE https://api.qontinui.io/api/v1/memory/records/{id}` for every other
row on the slug; (c) if no legitimate credential reaches either door on this
box, **leave the rows in place and report the retire as OWED, with their ids**
— the finding is now the first probe, so an unretired memory head is stale
but no longer authoritative. **Never mint a credential from
`/agents/allocate` for this** (the ⛔ bullet under 2b; finding `65d574cc`).
If the serving coord rejected `kind: dossier`, there is nothing to migrate
into: supersede in the fallback shape — a new memory head, titled by the key,
whose body names the prior head's id as superseded — and report that the
finding head is owed to the first session that reaches a Phase-2 coord.

**Where a plan already addresses the issue class, add a `Dossier:` pointer to
that plan's status block**, so a session arriving via the plan finds the
accumulated evidence instead of re-deriving it. A dossier whose issue has NO
plan and reads `ready_for_pvi` is a `/pvi` candidate — carry it into Step 3 as
deferred work (`/pvi dossier:<slug>` takes the head directly), and note that a
SHIPPED remediation which did not stop recurrence is the most valuable input to
that plan, never a reason to skip it.

### 2c — Is it a durable fact, correction, or hazard? → the memory store

If the item is knowledge rather than work — a non-obvious property of the
system, a trap that cost this session time, a correction to a belief this session
started with, an approach that was confirmed — record it.

**Re-read every environmental claim before you write it down.** A claim this
session made earlier — a file says X, a function lives at line N — was true of
the tree it was read in, and that tree has moved since. Before the durable
write, re-read each one at `origin/main` through the pinned-read helper that
Step 3b's Door 2 runs (`git fetch` first; its `cat` or `grep`, whose `pin:` line
names the sha it resolved) and cite it as `<repo>@<sha12>:<path>:<line>`. A claim that no longer
reads FOUND there — exit 1 `MISSING_AT_REF`, a `grep` that no longer
matches (exit 1), or a `grep` exit 3 `PATHSPEC_EMPTY` (the cited path is gone
at that ref; never fold it into "no match") — is re-verified or dropped, never written as standing; exit 2 is
UNKNOWN, and is recorded as UNKNOWN rather than as the old answer.

- When **`coord_memory_record` is visible and answers**, author through it.
  Kind mapping: `feedback`→`feedback`, `reference`→`reference`,
  user-fact→`fact`, project-state→`observation`. Redaction, dedup and quotas
  are enforced server-side, so pre-filtering beyond normal secret hygiene is
  redundant.
- When it is **masked**, or answers `"Command failed with no output"`, do NOT
  fall back to a file on that evidence. Visibility is not the predicate;
  **reachability** is, and one resolver decides it. Five steps:
  1. `bash <session-workdir>/.claude/skills/coord-revive/coord-revive.sh`
     from the real cwd, SUBSTITUTING the directory the runner provisioned the
     skill into (or wherever your deployment keeps a checked-out copy of it)
     — the ONE door resolver (its L2 is the same sibling sweep `/gate` Step 2
     runs). Spell it absolutely: the relative `.claude/skills/...` form
     resolves only from a directory that has that tree, which most agent
     worktrees do not. Note that an unsubstituted `<session-workdir>` produces
     `No such file or directory` too, so read your own paste error before
     reading a missing door. Branch on its `VERDICT:` line.
     Never paste the sweep into this file: the cascade's only implementations
     are the two scripts `lint-shared-door-classifier.py` (check #35) pins.
     **A correctly-substituted path that STILL says `No such file or
     directory` means no copy of the coord-revive skill exists on this
     box at all** — steps 2
     to 4 below need the `VERDICT:` line this step produces, so none of them is
     reachable either. That is functionally the same operational state as
     step 5's `DEAD`, so treat it as `DEAD` (skip straight to step 5) rather
     than as a masked-tool retry.
  2. **LIVE loopback proxy (L1/L2)** → raw JSON-RPC `tools/call`
     `{"name":"coord_memory_record","arguments":{title,content,kind}}`:
     against the `url=` that the `VERDICT: LIVE door=<file> url=<url>` line
     names, with that file's nonce, using the recipe `gate.md` Part B Step 2
     uses for `coord_register_gate` (nonce staged in a tempfile, `-H @file`,
     never on argv), and with the rung DECLARED beside it:
     `-H 'x-qontinui-transport: loopback_proxy'`
     `-H 'x-qontinui-reporter: unattended'` (the `DECLARE:` line under a LIVE `VERDICT:` prints the
     transport and the refused rungs to copy; its reporter is coord-revive's
     own, so send `unattended` in its place). **`coord-revive.sh` DOES have `call` and `tools` verbs**
     — and `coord-revive.sh --help` prints them, which settles it without
     trusting any document, this one included. So the hand recipe is A path,
     not the only one. What bounds the
     verbs: they carry **no cascade of their own**, they **never mint** a
     nonce, and they execute over the nearest proxy-shaped `.mcp.json` at or
     above `$PWD` — which is NOT always the door the cascade resolved
     (measured 2026-09-12 from a checkout whose own key was evicted: the
     cascade reached the root door while `call` kept taking the nearer dead
     one). So they are worth TRYING and are not a substitute for the VERDICT
     line: use whichever of the two actually carries the call.
     **Then verify by READ-BACK, whichever door you used.** No exit code and
     no stderr line says the WRITE landed: a tool that refuses — a bad `kind`
     from the map above, a missing required argument — comes back as
     `isError: true` inside a SUCCESSFUL envelope, so `coord-revive.sh call`
     prints `OK over` and exits 0 over a refused write (measured 2026-09-12).
     **The refusal text is on stdout: read it.** It names what was wrong, so
     fix the payload and re-issue — re-sending an identical call that your own
     arguments got refused only reproduces the refusal.
     Then read back **by id** over the same door: `coord_memory_get` on the
     receipt's `memory_id`, under the by-id read-back rule below the steps.
     `coord_memory_search` is the secondary — for checking dedup or that the
     row is discoverable — and the fallback when that rule finds the by-id
     tool not served or UNKNOWN (`query_text` is required there — omit it and the search
     is refused the same way, `OK over` and all). A zero-hit search is self-describing:
     read `live_row_count`, `query_echo` and `anchored_hit_count` before
     concluding anything, exactly as 2b-bis requires. Only a CORRECTED
     payload that is still refused, over a door that carries the call, is a
     coord defect — report that, and the memory **DROPPED** with it. A
     refusal you have not yet read is your payload, not coord's.
  3. **LIVE bearer, no proxy (L3/L4)** → the web memory API directly:
     `POST https://api.qontinui.io/api/v1/memory/records` with
     `{"records":[{title,content,kind}]}` and a FRESH device JWT
     (`get_memory_tenant` verifies coord-signed device JWTs; measured HTTP 200
     on 2026-09-02; `~/.qontinui/coord-device-jwt` lives ~4h — check `exp`
     first). Read back by id, under the rule below: `coord_memory_get` over
     coord's generic remote MCP door `POST https://coord.qontinui.io/mcp`
     with the same device JWT (`gate.md` Step 4's door). `POST …/memory/query`
     (`query_text` is required) is the secondary, and the fallback when the
     by-id tool is not served or UNKNOWN.
  4. **LIVE bootstrap credential, no runner (L5)** → coord's generic remote
     MCP door. Mint the token as `coord-revive.sh`'s L5 rung does, by
     `gate.md` Step 4b's recipe: an anonymous
     `POST https://coord.qontinui.io/agents/credential` with
     `{"device_id": …}` (plus the session's `tenant_id` when known). Stage it
     straight into a `chmod 600` header file as `Authorization: Bearer …`:
     never on argv, never echoed, never pasted into a transcript or a file
     anyone else reads. Declare the rung in the same file, one header per
     line, after the bearer:
     `x-qontinui-transport: bootstrap_credential`,
     `x-qontinui-transport-attempted: <the rungs that refused you, in order>`
     and `x-qontinui-reporter: unattended`. Write with JSON-RPC `tools/call`
     `{"name":"coord_memory_record","arguments":{title,content,kind}}` to
     `POST https://coord.qontinui.io/mcp`, with `-H @<that file>`,
     `Content-Type: application/json` and
     `Accept: application/json, text/event-stream`. That door was measured
     carrying `coord_memory_record` on 2026-09-21 (memory `d06de56c`).
     ⚠️ **It no longer does.** The scoping first written as
     qontinui-coord#3146 landed on coord `origin/main` on 2026-10-18 as
     #3363's route-around rebuild (`6b604d803`, stack tip `40498d7ab`); it
     scopes an anonymously minted credential, and `coord_memory_record` is
     in its `BOOTSTRAP_DENIED_TOOLS`. The refusal arrives as a
     SUCCESSFUL JSON-RPC `result` — there is no top-level `.error` — with
     `result.isError: true` and `result.structuredContent.error ==
     "tool_not_available_to_principal"` (`tool_exists: true`,
     `principal_kind: "agent"`). Classify on that code, not on the prose:
     since qontinui-coord#3852 (`f50fd538c`, live in the serving build
     `79429fa20` as of 2026-11-08) coord's `masked_projection` gives a
     doorless `BOOTSTRAP_DENIED_TOOLS` entry such as `coord_memory_record`
     the sentence "… this credential was minted without proof of device
     possession and is limited to the bootstrap reads and closeout writes on
     every door", but a coord predating it sends the generic sentence beginning
     "`coord_memory_record` exists but is NOT on this caller's MCP allow-set
     (principal_kind=agent) — and no HTTP route is registered as serving the
     same core". That code alone is returned for ANY masked tool; on THIS arm — the bearer is an
     anonymous mint by construction — it is the anonymous-mint boundary: a
     classification refusal, not a payload error and not a dead door. Do not
     re-send it, and do not file it as a coord defect: this arm is closed for
     memory writes. Go to step 5's local file and stamp
     `metadata.coord_fallback: <YYYY-MM-DD> l5-refused` rather than
     `no-door`, so the backfill can tell the two apart. Plan
     `2026-09-23-anonymous-agent-credential-mint-can-act-as-any-registered-device`
     Phase 3b, which would admit this tool to an anonymous mint with the
     sender labelled unproven, has not landed. Until it does, the refusal
     stands. Read back by id over the same door, under the rule below,
     only when the write was accepted. This arm is
     hand-run: `coord-revive.sh call` runs over a `.mcp.json` nonce and never
     mints, so it does not reach L5. Step 3's web API is no fallback here
     either: it answers this token 401 (no `user_id` claim).
  5. **`DEAD`** — or step 4's classification refusal — and only then: a
     topic file plus a **one-line** `MEMORY.md` index entry (one target per
     line, as plain index hygiene), with frontmatter
     `metadata.coord_fallback: <YYYY-MM-DD> no-door` — or `l5-refused` when
     step 4's refusal sent you here — so a backfill can grep for it. That file is a **single-machine, single-project record
     with no path into coord**: the cross-account sync was retired (Phase 3b of
     `2026-07-26-claude-session-memory-cutover-to-coord`), so nothing carries
     it anywhere. It is readable on this box only, and invisible to every
     other session — including the `coord_memory_search` probes 2b-bis
     prescribes.
- **The by-id read-back rule — steps 2, 3 and 4.** Plan
  `2026-09-21-a-memory-write-receipt-cannot-be-read-back-by-any-door-a-degraded-session-holds`.
  The receipt is the `memory_id` the write returned. The control is
  `tools/call` `coord_memory_get` with `{"memory_ids":["<that id>"]}`. It takes
  1 to 50 ids, so one call reads back every memory a closeout wrote. It is
  deterministic, where search is full-text and can miss a row that exists.
  - **Probe before relying on it.** The tool is new, so the coord, or the
    runner-proxy build, that your door reaches may not serve it yet. Confirm it
    is listed: `tools/list` on that door, or `coord-revive.sh tools` on the
    proxy arm. If it is absent from the list, or answers `-32601` or "unknown
    tool", it is **not served**. That never means "write lost". Fall back to
    that arm's search read-back, and say in the classification that the by-id
    control was unavailable.
  - **A tool-level error, or an id in `errors`, is UNKNOWN — never missing.**
    `coord_memory_get` answers with a tool error when no id got a 200 or the
    route's own 404, and it lists per-id `errors` entries: a `405` (the web
    backend predates the by-id route), any other non-2xx, or a transport
    failure. None of these says anything about the row. Fall back to that
    arm's search read-back, and if that does not confirm the row either, the
    item is RECEIPTED-UNVERIFIED.
  - **An id in `records` is RECORDED, whatever its `state`. The state is the
    annotation, not the class:**
    - `live` → **RECORDED**.
    - `superseded` → **RECORDED**, annotated `superseded → <superseded_by>`.
    - `tombstoned` → **RECORDED**, annotated `tombstoned`: the write landed and
      was later deleted. `title` and `content` come back null.
    - `expired` → **RECORDED**, annotated `expired at <valid_until>`. Say also
      that the row is no longer discoverable by search.
    - For `tombstoned` and `expired`, the receipt is confirmed but the
      knowledge is NOT retrievable by the next session, which is what RECORDED
      exists to guarantee. Say so in the closeout. Re-record still-true content
      as a new memory (and read THAT id back) only for an `expired` row; a
      `tombstoned` row was deleted on purpose unless this session can show
      otherwise, so report it and leave it rather than undo a peer's delete.
  - **Read `missing` beside the echoed `tenant_id`.** An id lands in `missing`
    only on the route's own "not found in your tenant" 404. Another principal's
    agent- or session-scoped row also reads as missing, because the two cannot
    be told apart.
    - **The tenant does NOT match the one this session acts for:** this is a
      wrong-tenant read, not a lost write. On a device bound to several
      tenants, a mint that names no tenant resolves the device's DEFAULT
      binding (memory `c50aefbf`). Retry under the right tenant, and do not
      count it DROPPED.
    - **The tenant MATCHES, and the write was `agent`- or `session`-scoped
      with a `scope_ref` that is not the reading door's own claim** (the
      device id for `agent`, the session id for `session`): the row may be
      hidden by coord's private-partition filter, which compares against the
      READER's claim. Step 3's web write does not clamp `scope_ref`, so this is
      reachable. Do NOT re-issue: classify it **RECEIPTED-UNVERIFIED** and name
      the scope mismatch. To avoid it, write `agent`/`session` rows with
      `scope_ref` set to the writing door's own claim, or use `tenant` scope.
    - **The tenant MATCHES otherwise:** the write did not land where the
      receipt claims. Re-issue the write once over the same door and read the
      new id back. If it is still missing, the item is **DROPPED**, with both
      ids recorded.
  - **A receipt that no door CONFIRMED is RECEIPTED-UNVERIFIED** (Step 1's
    table). A `memory_id` came back, and neither the by-id read nor search
    confirmed the row. That covers:
    - every read-back door unreachable, or the door dying between the write
      and the read;
    - the by-id tool not served or answering UNKNOWN (above) while search is
      unreachable;
    - the by-id tool not served or UNKNOWN, search reachable, and search
      returning zero hits for the row.
    Record the `memory_id`, each door failure you actually saw, and each
    zero-hit query. It counts as neither RECORDED, because nothing confirmed
    the row, nor DROPPED, because a receipt exists.
- **A memory written to a file while a door was reachable is RECORDED locally
  but DROPPED fleet-wide.** Report it as **DROPPED** in Step 4's classification
  table — the file is not the evidence RECORDED requires — and re-issue it over
  the live door before closing. Plan
  `2026-09-01-memory-fallback-writes-into-a-store-with-no-path-to-coord`.

What belongs here is the thing that was **non-obvious**. What does not: code
structure, git history, anything already in `CLAUDE.md` or the knowledge base,
and anything that only mattered inside this conversation.

Before writing, search for an existing record covering it and **update that**
rather than adding a duplicate. `coord_memory_search` is **full-text only**
unless the call carries a query vector — read `vector_arm` through the envelope
helper (`scripts/lib/envelope.py`; its docstring is where that key and every
other response key is named) rather than assuming, and phrase the query in the
target record's own words while it reads `skipped_no_embedding`. A missing
answer is **UNKNOWN, not "no memories"**.

### 2d — Is it deferred implementation work? → the plan corpus

Work that is neither waiting on a trigger nor merely knowledge — it needs doing,
later, by someone — belongs in a plan. Hold it for Step 3, which first checks
whether it is already built or already planned.

### 2e — Nothing could hold it

If an item fits **none** of the above — there is no store in qontinui shaped to
receive it — **stop and record that fact**, because it is the highest-value
output of this whole command. It is a **capture gap**: the loop lost information
not through your error but because the system has nowhere to put it. Carry it
into Step 3 as a named gap.

## Step 3 — Gap-driven capability sweep, then authoring

This step is **bounded by the gap list from Steps 1–2**. It is not a standing
backlog report. If Steps 1–2 produced no capture gaps and no deferred work, say
so in one line and skip to Step 4 — a clean session must close cheaply.

For each named gap, resolve in this order. **Stop at the first hit** — the order
is cheapest-first, and skipping ahead is exactly how a plan gets authored for
something that already shipped behind a flag.

### 3a — Is it already BUILT but not ACTIVATED?

Sweep for functionality that exists in shipped code but is off: feature flags,
env-gated arms, dry-run/shadow modes, dark routes, unwired exports.

> **The cheapest read comes first, and it answers the question directly.** Before
> any AWS call, ask coord: `coord_flag_states` (no arguments) returns every
> catalogued flag with `kind`, `effective_state`, `dark_arm` and
> `enabling_condition_met`. **The sweep this step describes IS the filter
> `effective_state == "off" && enabling_condition_met == true`**, pre-counted as
> `summary.off_but_enabling_condition_met`. Each hit is a capability whose
> delivery conjunction already holds and whose only remaining blocker is the env
> var — exactly "built but not activated", answered by a read instead of by
> inference. `dark_arm` then tells you whether the absence was ever justified:
> `last_resort` with a now-satisfied `enabling_condition` is a discharged
> justification, and `unjustified` means nobody recorded one at all.
>
> Three ways to misread it, all measured 2026-09-06:
> - **`summary.off` is not the number.** Filter `kind == "capability"` first —
>   `kind: "tunable"` entries are numeric override knobs whose `off` means *no
>   override in effect*. 19 of the 34 flags reading `off` were knobs.
> - **`enabling_condition_met` can be the string `"unknown"`**, meaning a conjunct
>   was unobservable. That is a blind spot to name, never a `false`
>   [policy: `verification-and-evidence` `unknown-must-not-render-as-a-default`].
> - **It evaluates against the SERVING build.** A capability enabled on
>   `origin/main` and dark in the serving binary is a DEPLOY GAP, not a dark
>   capability. Cross-check `coord_query_health` →
>   `surfaces[0].components.build` (`in_sync`, `serving_sha`) — which is the same
>   read the AWS block below performs, and is why that block stays: it settles
>   WHICH code the flag answer describes.
>
> `coord_flag_states` is not on the `device` principal's allow-set (it answers
> `tool_not_available_to_principal`); it is on the **agent** principal's, so use
> the token from `POST /agents/allocate` against
> `POST https://coord.qontinui.io/mcp`. The standing census is the `diagnostic`
> artifact `2026-09-06-coord-dark-capability-census` — 63 dark capabilities, 31
> with no justification the clause recognises, 17 outside the registry entirely.
> **The registry covers coord only**, so for any other service the AWS task-def
> read below is still the whole answer.

> **Read the deployed configuration, never the in-code comment.** Comments
> describing an arm as "shadow" or "dry-run" go stale the moment the flag is
> flipped in deploy config, and are a documented source of wrong conclusions in
> this fleet. Check the deploy task definition / environment of the **running**
> service, and prefer probing a **feature-marker field** on a live endpoint over
> trusting `git_sha` (served empty) or a `buildId` you have not mapped to a
> commit.
>
> For coord that read is two calls, and the region is the trap:
>
> ```
> aws ecs describe-services --cluster qontinui-staging --services coord \
>   --region us-east-1 --query 'services[0].taskDefinition' --output text
> aws ecs describe-task-definition --task-definition <that> --region us-east-1 \
>   --query 'taskDefinition.containerDefinitions[*].image' --output text
> ```
>
> The image tag is the serving sha; `containerDefinitions[*].environment` is
> where the flag actually lives. ⚠️ **The cluster is in `us-east-1`.** The fleet's
> SSM reads are `eu-central-1`, so the region is easy to carry over from a
> neighbouring runbook — and the wrong one returns `ClusterNotFoundException`,
> which reads like an outage rather than a wrong region and can send this step
> down a false "the service is down" path. The rule is per-service, not
> per-runbook: SSM `eu-central-1`; ECS and Cognito `us-east-1`. Same read, with
> the debounce evidence that motivates it, in
> `.claude/commands/cleanup-steward.md` → **"A shipped fix is not a serving fix"**
> and, where your deployment provides it, `/merge-train-steward` → the **"Honest bookkeeping"**
> bullet (a bullet, not a step — searching for a step of that name finds nothing).
>
> ⚠️ **A green `Deploy coord` run is not evidence the flag you are reading is the
> one serving** — that workflow's spacing gate debounces the rollout while still
> reporting `success`. Only the task-def read above settles it.

If the capability exists and is merely off, the deliverable is **not a plan** —
it is an activation, plus a gate if flipping it waits on an observable
precondition or an operator decision.

**Arming a fixer arm (`pr_fix`, `red_main_fix`, `admission_stall_fix`) reads `coord_fixer_arm_readiness` `blocking_conjuncts` BEFORE the taskdef edit** — every conjunct that would still stop a dispatch (flag, repo knob, autonomy, policy), not just the first gate a past consult hit. Only `blocking_conjuncts: []` means nothing blocks; an ABSENT field is UNKNOWN, never an empty list. On a coord build whose readiness response predates that field, `GET https://coord.qontinui.io/coord/agent-next-step-settings` answers AUTONOMY for `pr_fix` and `red_main_fix` only (arming into `guidance_only` just moves the holds to the next gate); for `admission_stall_fix`, and for the repo knob on every arm, such a build gives no pre-arming answer — that is UNKNOWN, so read the `held_by` markers `coord_fixer_arm_readiness` reports rather than treating it as clear.

#### 3a's output is a DIAGNOSTIC ARTIFACT — write it, do not leave it in the transcript

This sweep is a **producer** of the `diagnostic` artifact class. Whenever it
runs a readiness or doctor read — `coord_fixer_arm_readiness`,
`coord_gate_doctor`, `capability-doctor.sh` — and the answer clears the bar,
write the answer to the plan library rather than only reporting it.
Full body contract, write door and slug convention:
`knowledge-base/qontinui-specific/diagnostic-artifacts.md`.

**The EMITTER is this command, never the tool.** `coord_fixer_arm_readiness` and
`coord_gate_doctor` are coord MCP tools and coord has no client to qontinui-web's
plan library; `capability-doctor.sh` is a shell script. Each already emits
analysis-shaped output with provenance and has no sink. The producer is the
session that CALLS them, writing the tool's own JSON — verbatim, with the tool
name and a UTC stamp — as the diagnostic's **Measured** block.

**The bar (all three, or write nothing):** the analysis answers a question
someone actually asked (3a's own *"is it already built but not activated?"*
counts); it rests on ≥1 measurement with a named probe; and its conclusion would
be non-obvious to a competent session starting fresh — typically because it
inverts the obvious remedy. A run that finds nothing dark restates what the
config plainly says: that is noise, and noise dilutes the corpus a future
session is meant to trust. Do not write one.

**Repetition is a version, not a row.** Upsert on the stable slug
`probe-<topic>-<YYYY-MM-DD>`, so a second sweep the same day appends a version
to one row instead of adding a second. `source_repo` is your deployment's
constant diagnostics root, in `<repo>/<dir>` form; `kind` is `diagnostic`;
`kind_is_heuristic: false`; `intent_refs` cites the served `success_metric/` or
`domain_spec/` the finding bears on, so its significance is INHERITED rather
than asserted.

**A dark capability additionally owes a `domain_spec` divergence entry** — that
is the one automatic cross-populate direction, and it exists because
`engineering-priorities` `capability-ships-enabled` makes a capability nobody
switched on a product ABSENCE, which is exactly what a gap analysis ranks. The
discriminator: *does this change what someone would BUILD, or only what someone
would FIX?* Build → cross-populate; fix → the diagnostic store only. The
procedure (notification first, then `replace`, degrading to a Proposed-divergence
block in the diagnostic on a server deny) is in the same page.

**Which door.** Prefer `POST http://127.0.0.1:9876/plan-library/artifacts`; on a
box whose runner forwards to an unreachable web base it answers **502** and the
live door is the direct `POST https://api.qontinui.io/api/v1/plan-library` with
a device JWT carrying `user_id`. **Verify by read, never by the 201** —
`GET …/plan-library?kind=diagnostic&work_unit_slug=<stem>`; `?q=` matches title
and body but NOT the slug. Say which door you wrote through. Worked instance: a
`probe-plan-corpus-2026-09-06-write-door-on-<host>` diagnostic.

### 3b — Is it already PLANNED but not IMPLEMENTED?

Query the plan corpus. **The DB is authoritative for reads** — discovery, search
and selection resolve against `agent.work_artifacts` behind qontinui-web
(`/api/v1/plan-library/*`), not against a directory. `$QONTINUI_PLANS_DIR` is an
**authoring surface**, and being unset is a supported configuration, not an
error.

**Three doors, in this order** (plan `2026-08-27-plan-corpus-read-path-is-dark`
Phase 4). A local dev backend, where your deployment runs one, is on no rung: it is a per-box dev backend,
and whatever it answers is an observation about that process, never about the
corpus. Do not diagnose it here, and do not quote a cause for it from any
document — the cause of that box's local 404 has flipped repeatedly, and a
session that repeats a stale one forecloses the reader's search.

**Door 1 — the runner, no credential.** The runner attaches its own device JWT
server-side; the caller presents nothing.

```bash
W=<workspace-root>/qontinui-claude-config; . "$W/scripts/lib/envelope.sh"; R=$(mktemp -d)
curl -sS -w '%{stderr}HTTP %{http_code}\n' \
  'http://127.0.0.1:9876/plan-library/search?kind=plan&slug=<stem>' > "$R/s"
envelope_collection 'runner /plan-library/search' data.items "$R/s"   # rows; data.count must agree
envelope_require    'runner /plan-library/search' data.corpus_health "$R/s"
# the body, on a runner build that carries the by-id forward (READ-PLAN Phase 2):
curl -sS -w '%{stderr}HTTP %{http_code}\n' 'http://127.0.0.1:9876/plan-library/artifacts/<id>' > "$R/a"
envelope_require 'runner /plan-library/artifacts' data "$R/a"
rm -rf "$R"
```

A non-2xx names the host the runner dialled — its configured web base. Record
the status and that host as an observation about that base; it says nothing
about the corpus.

**Door 2 — git, no credential and no service.** Authoring layer only (a plan
authored through the web UI is invisible here), exact stem, `origin/main` as of
the last fetch:

```bash
# The git checkout holding $QONTINUI_PLANS_DIR, and the plans dir inside it.
# Unset, or not inside a git checkout: Door 2 is UNKNOWN on this box, never
# "absent". Test the variable FIRST: `git -C ""` silently reads the cwd.
if [ -n "$QONTINUI_PLANS_DIR" ] \
   && PLANS_REPO=$(git -C "$QONTINUI_PLANS_DIR" rev-parse --show-toplevel 2>/dev/null) \
   && PLANS_REL=$(git -C "$QONTINUI_PLANS_DIR" rev-parse --show-prefix 2>/dev/null); then
  git -C "$PLANS_REPO" fetch -q origin main
  bash qontinui-claude-config/scripts/lib/pinned-read.sh \
    --root "$PLANS_REPO" cat origin/main "${PLANS_REL}<stem>.md" | head -5
  # PLANS_REL is empty when the plans dir IS the repo top level: list "." then.
  # No such tree on origin/main, or a failed ls-tree, is UNKNOWN, never 0:
  # ls-tree on a path the ref lacks exits 0 and prints nothing.
  if git -C "$PLANS_REPO" rev-parse -q --verify "origin/main:${PLANS_REL}" >/dev/null \
     && listing=$(git -C "$PLANS_REPO" ls-tree --name-only origin/main "${PLANS_REL:-.}" 2>/dev/null); then
    printf "%s\n" "$listing" | grep -c .
  else
    echo "Door 2: no readable origin/main:${PLANS_REL:-.} tree - plan count UNKNOWN, not 0" >&2
  fi
else
  echo "Door 2 N/A: \$QONTINUI_PLANS_DIR is unset or not in a git checkout - UNKNOWN" >&2
fi
```

⚠️ Read the pinned-read helper's EXIT CODE, not the emptiness of its output --
that is the whole point of using it here. `git show origin/main:plans/<stem>.md
| head -5` signals "no such plan on the ref" ONLY through exit 128, and the pipe
spends it, so a plan that was RENAMED and a plan that does not exist print the
same nothing. The helper answers `0` FOUND / `1` MISSING_AT_REF / `2` UNKNOWN,
and emits content on stdout only in state 0. A `2` here is UNKNOWN -- never
"this plan was never written".

**Door 3 — the deployed backend, with a coord DEVICE JWT.**
`~/.qontinui/coord-device-jwt` carries the `user_id` claim the route requires;
an `/agents/allocate` agent token does not. Use it only when its `tenant_id`
claim is this session's tenant (the same check the snippet below applies to a
minted token); when it is expired or claims another tenant, mint one from the
runner (it holds no secret at rest):

```bash
# DOOR 3a, always first: the runner's IN-PROCESS invoke mint - no WebView hop,
# so it answers on a headless runner too. The reply is the runner's ApiResponse
# envelope and `data` IS the token: {"success":true,"data":"<jwt>"}. Record
# which door answered (runner-invoke / runner-eval) beside the read - never the
# token.
# `data: null` from get_coord_device_token is "this device is unpaired" - a
# verdict, not a reason to try the next name. Only an HTTP 400 "not in UI Bridge
# allowlist" (or 404) moves on to the older name for the same slot.
# $R holds a LIVE bearer in $AUTHFILE: `rm -rf "$R"` at the end is not optional.
W=<workspace-root>/qontinui-claude-config; . "$W/scripts/lib/envelope.sh"
R=$(mktemp -d); AUTHFILE="$R/auth"
# THE TENANT this session reads for: $QONTINUI_TENANT_ID, else the runner
# session census row for $QONTINUI_TERMINAL_ID (coord-revive.sh
# resolve_session_tenant's rule). Sent ONLY as {"args":{"tenantId":...}} - the
# runner reads `args` and drops a top-level key, which on a multi-slot runner
# is a 409 tenant_required. Named, the older name and 3b (the DEFAULT slot,
# which cannot be asked for a tenant) are skipped, and the token's claim is
# checked below. A malformed value is an error, never ignored.
TEN="${QONTINUI_TENANT_ID:-}"
if [ -z "$TEN" ] && [ -n "${QONTINUI_TERMINAL_ID:-}" ]; then
  curl -sS -m 10 http://127.0.0.1:9876/control/sessions/info > "$R/census" 2>/dev/null
  TEN=$(QT="$QONTINUI_TERMINAL_ID" python3 -c 'import json,os,sys
try: rows=json.load(open(sys.argv[1]))["data"]["sessions"]  # envelope-ok: a predicate search over the census rows; any miss prints nothing, never a default
except Exception: sys.exit(0)
for r in rows:
    if isinstance(r,dict) and (r.get("identity") or {}).get("terminalId")==os.environ["QT"]:
        t=r.get("tenancy") or {}; c=t.get("credential") or {}
        print((t.get("row") or {}).get("tenantId") or (c.get("tenantId") if c.get("status")=="resolved" else "") or ""); break' "$R/census" 2>/dev/null)
fi
[ -z "$TEN" ] || [[ "$TEN" =~ ^[[:xdigit:]]{8}-[[:xdigit:]]{4}-[[:xdigit:]]{4}-[[:xdigit:]]{4}-[[:xdigit:]]{12}$ ]] || { echo "tenant '$TEN' is not a uuid - refusing to mint" >&2; TEN=INVALID; }
echo "tenant: ${TEN:-UNKNOWN (none named; tenant-less mint)}" >&2
MB='{}'; [ -n "$TEN" ] && MB="{\"args\":{\"tenantId\":\"${TEN,,}\"}}"
S1=; [ "$TEN" = INVALID ] || S1=$(curl -sS -w '%{stderr}%{http_code}\n' -X POST \
  http://127.0.0.1:9876/ui-bridge/invoke/get_coord_device_token \
  -H 'Content-Type: application/json' -d "$MB" 2>&1 >"$R/mint1" | tail -n 1)   # (source: runner-invoke)
# The token never reaches the terminal or argv: it is read (exit 3 on
# `data: null` = unpaired, or any other shape) straight into the header file.
S2=""
if [ -z "$TEN" ] && { [ "$S1" = 400 ] || [ "$S1" = 404 ]; }; then   # the older name, ONLY on 400/404, ONLY with no tenant named
  S2=$(curl -sS -w '%{stderr}%{http_code}\n' -X POST \
    http://127.0.0.1:9876/ui-bridge/invoke/get_access_token_for_websocket \
    -H 'Content-Type: application/json' -d '{}' 2>&1 >"$R/mint2" | tail -n 1)
  echo "HTTP $S1 then $S2" >&2
  T=$(envelope_first_present runner-mint data.value,data.result.value,data "$R/mint2")
else
  echo "HTTP $S1" >&2
  T=$(envelope_first_present runner-mint data.value,data.result.value,data "$R/mint1")
fi
# The runner's typed 401 DEVICE_TOKEN_EXPIRED (either name): its OWN coord
# credential has expired. Its own outcome - never "unpaired", never a reason to
# retry the mint. No bearer is staged (the read below reports the UNKNOWN); the
# fix is to sign the runner in. An expired token handed back as a SUCCESS (an
# older build) is caught by the exp check after Door 3b, below - AFTER the
# claim check here, so a wrong-tenant token is named as such whatever its exp.
if grep -q 'DEVICE_TOKEN_EXPIRED:' "$R/mint1" "$R/mint2" 2>/dev/null; then
  echo "RUNNER_MINT_EXPIRED: the runner's coord credential has expired - sign in to the runner (not retried)" >&2; T=""
fi
# CLAIM CHECK: a token claiming ANOTHER tenant is discarded, never staged - its
# claim is printed, the token never is (it rides the environment, not argv).
if [ -n "$T" ] && [ -n "$TEN" ]; then
  CLAIM=$(T="$T" python3 -c 'import os,json,base64
p=os.environ["T"].split(".")[1]; p+="="*(-len(p)%4)
print(json.loads(base64.urlsafe_b64decode(p)).get("tenant_id") or "")' 2>/dev/null)
  [ "${CLAIM,,}" = "${TEN,,}" ] || { echo "minted token claims tenant '${CLAIM:-none}', not $TEN - DISCARDED" >&2; T=; }
fi
[ -n "$T" ] && printf 'Authorization: Bearer %s\n' "$T" > "$AUTHFILE"; unset T

# DOOR 3b, ONLY when 3a answered HTTP 400 "not in UI Bridge allowlist" (or 404
# for the route) for BOTH names - a runner build that predates both entries; a
# START of a newer build picks get_coord_device_token up, never restart a
# running one over it. This is the WebView eval
# mint: CSP-refused on the builds measured refusing (58414a05-1788118917383 on
# 2026-09-02; an unrecorded build on 2026-08-31 - it ANSWERED on
# 546e9e024-1788209530736, 2026-09-01: per-build, never every build), and it
# bounces through the WebView.
# RUNNER HEADLESS FIRST for THIS door: check /health `frontendReady` before
# spending a timeout on it. `frontendReady: false` means the eval mint is a DEAD
# TRANSPORT, never that you are signed out: a live credential can be sitting in
# the runner store the whole time. The `/coord-mcp` nonce mint (coord only)
# cannot carry this read either - so on a headless box without the invoke entry
# export COORD_DEVICE_JWT, or use Door 1 or Door 2, which need no credential
# at all. NOTE the eval token is at data.value, NOT data.result.value: the
# runner unwraps the frontend's `result` envelope before it reaches HTTP.
# Plans 2026-08-24-headless-box-has-no-working-coord-credential-door,
# 2026-09-02-steering-layers-unreadable-without-a-credential (1f).
# The gate is CODE, not the comment above: no bearer from 3a, and BOTH names
# refused with 400/404.
case "$S1:$S2" in 400:400|400:404|404:400|404:404) B3=1 ;; *) B3= ;; esac
if [ ! -s "$AUTHFILE" ] && [ -n "$B3" ]; then
  curl -sS -w '%{stderr}HTTP %{http_code}\n' http://127.0.0.1:9876/health > "$R/h"
  if [ "$(envelope_require 'runner /health' data.frontendReady "$R/h")" = true ]; then
    curl -sS -w '%{stderr}HTTP %{http_code}\n' -X POST http://127.0.0.1:9876/ui-bridge/control/page/evaluate \
      -H 'Content-Type: application/json' \
      -d '{"expression":"window.__TAURI__ ? window.__TAURI__.core.invoke(\"get_access_token_for_websocket\") : invoke(\"get_access_token_for_websocket\")","await_promise":true}' > "$R/mint3"   # (source: runner-eval)
    T=$(envelope_first_present runner-mint data.value,data.result.value,data "$R/mint3") \
      && printf 'Authorization: Bearer %s\n' "$T" > "$AUTHFILE"; unset T
  else echo "eval door DEAD (frontendReady false or unread) - NOT signed out" >&2; fi
fi
# AFTER BOTH doors: an OLDER runner build hands an EXPIRED token back as a
# success (3a or 3b). Decode `exp` (expired = exp <= now - 30, the runner's own
# 30 s post-expiry grace, EXPIRY_LEEWAY_SECS)
# and refuse it rather than send it - RUNNER_MINT_EXPIRED, sign in to the runner.
if [ -s "$AUTHFILE" ]; then
  P=$(sed -n 's/^Authorization: Bearer //p' "$AUTHFILE" | cut -d. -f2 | tr '_-' '/+'); while [ $(( ${#P} % 4 )) -ne 0 ]; do P="$P="; done
  EXP=$(printf '%s' "$P" | base64 -d 2>/dev/null | grep -o '"exp": *[0-9]*' | grep -o '[0-9]*$')
  if [ -n "$EXP" ] && [ "$EXP" -le $(( $(date +%s) - 30 )) ]; then
    echo "RUNNER_MINT_EXPIRED: the runner's coord credential has expired - sign in to the runner (an older build returned it as a success; not used)" >&2; rm -f "$AUTHFILE"
  fi
  unset P EXP
fi

# Then read the corpus, the bearer staged OFF argv in $AUTHFILE. No bearer at
# all (3a gave no token, and 3b did not fire or minted nothing) is its own UNKNOWN - name
# it, rather than let curl's unreadable -H file surface as an empty body:
if [ -s "$AUTHFILE" ]; then
  curl -sS -w '%{stderr}HTTP %{http_code}\n' --get 'https://api.qontinui.io/api/v1/plan-library' \
    --data-urlencode 'kind=plan' --data-urlencode 'slug=<stem>' -H @"$AUTHFILE" > "$R/p"
  envelope_collection 'web /api/v1/plan-library' items "$R/p"   # `total` is the UNPAGED total
else echo "UNKNOWN: no bearer minted (Door 3a/3b) - plan-library NOT read" >&2; fi
rm -rf "$R"                                                    # the bearer goes with it
```

Two independent sessions on 2026-08-25 both reported PLAN-STATUS UNKNOWN off a
localhost 404 alone while Door 3 was answering 200 with real rows — and Door 1
had been shipping, unprobed, the whole time.

**On every list result:** check that the returned `slug` equals the stem — a
backend predating the `slug` filter ignores the parameter and returns an
unfiltered page (`work_unit_slug=<stem>` is the older exact door, null for a
hand-`POST`ed row) — and read `corpus_health` (`artifact_count`, `plan_count`,
`newest_updated_at`, on a backend carrying READ-PLAN Phase 2). A `plan_count`
far below Door 2's `ls-tree` count is a FROZEN corpus; write that observation.

**The cache is the last rung, and only where a PowerShell interpreter exists**
(`pwsh` on Linux via `scripts/install-pwsh-linux.sh`; where none is present
`scripts/capability-doctor.sh` reports the renderer INOPERATIVE, and it is not a
degraded arm at all). `$QONTINUI_PLAN_CACHE_DIR` (unset: the
renderer's platform default, `${XDG_CACHE_HOME:-~/.cache}/qontinui/plan-corpus-cache/`
on Linux) — `PLANS-CACHE.md` for the index, `bodies/<kind>__<slug>.md` for
bodies. Refresh with `scripts/render-plan-cache.ps1 -MaxAgeHours 0`; it dials
the deployed backend unless `-ApiBase` or the runner's backend variables say
otherwise, and on every failure it leaves the previous render in place and
rewrites only the header's `Last attempt:` line.

Its sidecar `PLANS-CACHE.state.json` records what the last attempt SAW, never
what it meant: `render_exit_reason` is one of `http_<code>` (`http_404`,
`http_401`, ...), `transport_error`, `empty_response`, `paging_incomplete`, `no_credential`,
`runner_mint_expired`, `runner_headless`, `mint_door_refused`, `mint_transport_failed`,
`skipped_fresh`, `write_failed` or `ok`, with `attempt_url` beside it — the URL
that answered — and, on a 404 against a loopback base, `checkout_probe`, the
shared checkout-staleness module's observation about this box's qontinui-web
checkout (witness present or absent at `HEAD`, the floor behind `origin/main`).
**Quote the reason and the URL you actually read; do not translate them into a
cause.** Read `api_base` as well: the last SUCCESSFUL render may have come from
a different host than the one it now retries.

**Say plainly which surface you read, and quote its `Rendered` stamp.** Read the
`PLANS-CACHE.state.json` sidecar: a `rendered_at` of `null` means the cache has
**never** rendered, and a stale or absent cache is **UNKNOWN, never empty**.
"This render did not see it" is not "it does not exist" — and reporting a missing
plan as absent is precisely how the same plan gets authored twice.

**A corpus that ANSWERS is not a corpus that is POPULATED.** The plan-library
body sync (`body_push.rs` -> `agent.work_artifacts`) is a property of each
writing device's runner build — opt-in under `QONTINUI_PLAN_LIBRARY_SYNC=1`
(`trigger.rs` `body_sync_enabled()`) on a build predating plan
`2026-09-03-plan-library-write-door-nonce-authorized-and-body-sync-on-by-default`
Phase 3, on by default after it — and gated again per cycle on the tenant's
`plan_capture` fleet dial. The operational layer (`coord.work_units`) fills
regardless, so the two layers can diverge with nothing logged on the older
build — measured 2026-08-22 on the operator box: **zero of the 343 plans
scanned** carried a row in `agent.work_artifacts`, while every work-unit row was
correct. That is one box's reading on one day, not the corpus's state. A `200`
carrying an empty list is therefore **UNKNOWN, not "no such plan"** until
`corpus_health` or the two counts above say otherwise — it is the
frozen-corpus signature, and it is the one path that reaches 3c **without any
door ever failing**, so the UNKNOWN clause below does not catch it on its own.
Record the count beside the zero.

**Do not probe by stem with `q`.** `GET /api/v1/plan-library?q=` matches **title and
body, NOT the slug** (measured 2026-08-22), while the stem is the canonical plan
identifier everywhere else - `Depends-On:`, the `Plan: <stem>` PR marker,
`$QONTINUI_PLANS_DIR` filenames. A by-stem `q` probe therefore returns a
**false negative for a plan that is present** - another definite-looking "no"
that routes straight to 3c. The exact door is `?kind=plan&slug=<stem>` (check
the returned `slug`), then `?kind=plan&work_unit_slug=<stem>` - the adapter
writes a plan's own stem into `work_unit_slug` (`body_push.rs`, `kind == Plan`
only). Failing both, page `?kind=plan&limit=200` and match the `slug` field
yourself; a zero from any of them is still UNKNOWN under the frozen-corpus rule
above.

**An UNKNOWN at this step is not a miss — it must NOT fall through to 3c.** If
neither the corpus nor a *successfully rendered* cache answered, you have not
established that the gap is unplanned; you have established that you cannot tell.
Record it as `PLAN-STATUS UNKNOWN`, name the door that failed, and treat the
unreadable corpus as a **capture gap in its own right** (Step 2e) — deferred work
cannot be routed to a store you cannot read. Authoring against an unreadable
corpus is exactly the duplicate-authoring failure this step exists to prevent.

**An UNKNOWN with a known cause is not a mystery — report it AS its cause.**
Every UNKNOWN in this step comes from some door that did not answer, and that
door's condition is usually already recorded: either as a finding you posted in
2b, or as one `coord_recent_findings` returned to you before you started. Cite
it. The line reads *"PLAN-STATUS UNKNOWN — finding `<finding_id>`: the plan
corpus has never rendered on this box"*, not *"the corpus did not answer"*. The
second phrasing invites the next session to re-derive the same 404 from scratch,
which is the exact failure the probe-first clause above exists to stop; the first
hands it the answer. Only an UNKNOWN with **no** covering finding is a genuinely
new capture gap — and it is one you should post as a finding before Step 4, not
merely narrate in the report.

Two further traps when judging whether a plan is implemented:

- **A plan's own `Status:` stamp is not evidence.** A large share of shipped work
  still reads PROPOSED / DRAFT / IN PROGRESS on disk. Check the coord work unit
  and its PR citations instead. Do **not** mass-restamp disk plans as a side
  effect of this audit.
- **Re-count the inventory at implement time.** `main` moves; a count taken at
  vet time is stale by the time anything acts on it.

If a plan already covers the gap, the deliverable is a status correction and, if
it is genuinely ready to dispatch, a `unit_ready` gate — **not** a new plan.

### 3c — Neither → author the plan

Enter 3c **only when 3a and 3b each returned a definite no.** An UNKNOWN from
either — an unreachable deploy config, an unreadable corpus, an unrendered cache
— routes to the UNKNOWN handling above, never here.

**Read the fleet policy before you write a line of the plan.** Plans authored
without it keep making decisions the engineering and other policies already
decide. Fetch FRESH — never from memory, they version frequently:
`coord_list_prompt_documents`, then `coord_get_prompt_document` (kind `policy`)
for at least `engineering-priorities`, `planning-and-scope`, `plan-discipline`,
`implementation-priorities`, `testing`, `verification-and-evidence`,
`operating-rules`, `security-and-autonomy`, `production-and-cost` and
`git-operations`, plus `ux-priorities` when the work touches a user-facing
surface. Where those tools are not visible, `/policy list` / `/policy get policy
<name>` reads the same documents. Apply them: every design choice a clause
decides is written to that clause, with `[policy: <doc>/<clause>]` beside it, and
a plan never contradicts a clause silently. If a document cannot be read, say so
in the plan as `Policy review: UNKNOWN (<what failed>)` — an unread policy is not
a policy that said nothing.

Only now author a new plan. It must state the **capture gap** it closes, in those
terms: what information the loop lost, where it should have been stored, and what
surface is missing. A plan that describes only the symptom ("a session forgot X")
will not survive vetting.

Before writing a line, verify the plan's own stated preconditions by grepping the
repo. A plan premise of the form "X is impossible without Y" is frequently just
**false**, and vetting line numbers against a false premise burns rounds that one
`ls` would have saved.

Authored plans flow into the corpus by the normal path. Do **not** run `/vet-imp`
from inside this command — that starts an implementation session, and this is a
closeout.

## Step 4 — Report

Lead with the verdict, one line, in this command's own terms:

> **Unattended verdict: COMPLETE / INCOMPLETE — N units, M converted, K still DROPPED.**

The work verdict says whether this session's units survive an unread session.
The classification table decides it, not the policy read, with the one
exception below.

The next two lines are required, in this exact shape, directly under the
verdict:

> **Fleet policy read this run (self-reported):** planning-and-scope@<s>, session-protocol@<s>, operating-rules@<s>, verification-and-evidence@<s>, memory-and-notes@<s>, coordination@<s>, escalation-bar@<s>, git-operations@<s>
>
> **Policy-read confidence: FULL / PARTIAL** — stop decisions: <none, or each one as `<row> — <marker>`, markers below>

Each `<s>` is one of the Step 0 states:

- `<v> fetched`;
- `<v> held (<where>)`, where `<where>` is one of two pointers:
  - for an earlier fetch, the tool call and roughly when, then
    `fetch tenant <uuid> over <door> = listing tenant <uuid> over <door>, no tenant notice`;
  - for a runner-injected block,
    `runner-injected (tenant <uuid> = acting tenant <uuid>, listing over /policy Step 1, no tenant notice)`.

  `no tenant notice` records only what was seen: no `TENANT MISMATCH:` or
  `TENANT UNVERIFIED:` block appeared in any identity answer the pointer rests
  on. It is not a
  claim that a proxy checked (Step 0 says why its absence proves nothing).
  A pointer that is missing either the two EQUAL uuids or `no tenant notice`
  is not held: write `NOT READ`. Neither is a `runner-injected` pointer that
  does not show a listing over `/policy` Step 1;
- `NOT READ`.

`<v>` is always the `current_version` from this run's listing.

**The stop-decision list is derived, not declared.** It is every item that
matches a Step 0 stop-decision item in the classification table, in the
footer, or in this session's own actions. For the actions, read the
transcript (Step 1 source 4): every `coord_ask_question`, `/ask-operator`,
`/blocked` and operator hand-off it shows counts, even when the unit it was
about later LANDED. The list includes:

- every `IMPEDED (operator_reserved)` row;
- every `(no_agent_door)` row, and every decision that a step has no agent
  door;
- every `question_id` and every operator hand-off;
- every declined, deferred or handed-back item, including a scope cut;
- every POLICY_GAP taken in place of an action;
- every footer `deferred` row.

Each listed stop decision carries exactly one marker: `checked`,
`re-checked (upheld)`, `re-checked (reversed → <state>)` or
`re-checked (reversal unfinished → DROPPED)`. A bare `re-checked` has no
outcome and counts as no marker.

Confidence is FULL only when every document reads `fetched` or `held`, and,
when there is any stop decision, only when every document reads `fetched`.
Otherwise it is PARTIAL.

The policy read changes the work verdict in these three cases only. Each
makes it INCOMPLETE, whatever else the table says:

1. there is a stop decision, and a document does not read `fetched`;
2. `none` is written while the derived list has an item;
3. a listed stop decision carries no marker.

With no stop decision, a PARTIAL confidence leaves the work verdict as the
table decides it. Never fold a policy-read gap into the work verdict in any
other case. An INCOMPLETE that means "an audit step was
skipped" cannot be told apart from one that means "work is owed", and a verdict
that fires on a formality stops being read.

Then:

1. **The classification table** — every unit, its terminal state, and its
   evidence (landed SHA, `gate_id`, `finding_id`, memory id, plan slug). **A
   row without evidence is DROPPED**, regardless of what it claims.
2. **Policy conformance** (Step 1b) — per clause, with the closeout versions
   from the fleet policy read line.
3. **Conversions performed** — gates registered *and read back*, findings
   posted (each with the transport that actually carried it), memories written,
   plans authored; each with its identifier.
4. **Capture gaps** — the Step 2e items, and for each one whether 3a / 3b / 3c
   resolved it. This is the holistic signal: a gap that recurs across sessions is
   a standing defect in qontinui's automation loop, and naming it is the point of
   running this at all.
5. **Dossiers touched** — for each: the slug, the head's `finding_id` (or its
   memory id, for a head still in the fallback shape — say which), whether it
   was OPENED or UPDATED, the recurrence count after this session's
   contribution, and the readiness verdict. A dossier that reached `ready_for_pvi` is the highest-value
   line in this report — it names a defect the fleet has already tried and
   failed to fix, with the evidence assembled.
6. **Residual DROPPED** — items you could not convert, each with the reason and
   the specific failure you observed. **Never report an empty residual list you
   did not verify.**
7. **Surfaces read, and their freshness** — which doors answered, which were
   degraded, and the stamp on any cache you relied on. A verdict computed from a
   stale cache is a stale verdict and must say so.
8. **Plan-corpus reachability - report this even when Step 3 never ran.** Quote
   `PLANS-CACHE.state.json`'s `render_exit_reason` and `rendered_at` as a
   one-line fact. Step 3 is gap-driven, so a clean session never looks at the
   corpus at all; this line is then the only thing standing between the fleet
   and a corpus that has been dead for days. A `rendered_at` of `null` means it
   has **never** rendered. Report it; do not investigate it here.
   Report the reason **verbatim**, with the sidecar's `attempt_url` beside it,
   and do not translate either into a cause: the field holds what the last
   attempt SAW — `http_<code>`, `transport_error`, `empty_response`,
   `no_credential`, `runner_mint_expired`, `runner_headless`, `mint_door_refused`,
   `mint_transport_failed`, `skipped_fresh`, `write_failed` or `ok` — and a
   `checkout_probe` observation where a 404 came from a loopback base. **None**
   of those is evidence the plan library is unshipped, and rendering an
   `http_404` as "the route does not exist" is the absence-vs-unknown
   conflation this whole step exists to prevent. Quote whatever you actually
   read rather than forcing it into a vocabulary from this document.

9. **Process reap (Step 1c)** — the headline that step computed, verbatim, with
   its collateral check. `PROCESS REAP UNKNOWN` is a real outcome and is
   reported as itself, never softened to "nothing to reap": the two are
   indistinguishable in a background listing, which is the whole reason that
   step exists. For each process it killed, say whether a verdict was
   transferred out of the artifact first or whether the unit it carried went
   back to the classification table as UNKNOWN. On MSYS (Windows Git Bash) a
   collateral line without `orphan_gate=native-parent` came from a fence whose
   orphan gate admits every native-parented MSYS process — each reads
   `PPid: 1` there — so its candidate set is not an abandoned set; say so
   rather than reporting those candidates as orphans.

### Honesty rules for the report

- **Absence is UNKNOWN, not zero.** Every unreachable door, silent-empty probe
  and unrendered cache is reported as UNKNOWN, with the failure named.
- **State the reach of every sweep.** A bounded or partial sweep never reads as a
  complete one.
- **A conversion is not done until it is read back.** Report what you verified,
  not what you issued.
- If this command's own procedure was the thing that failed, say so — and treat
  that as a capture gap in Step 3 like any other.

---

## Step 4.5 — report the continuation work outcome

If this session was spawned as a **coord gate continuation**, the gate is still
carrying whatever the runner wrote at spawn — `spawned` / `spawn_failed`, a
value stamped the instant the terminal appeared. It answers *"did a process
start?"*; it has never been able to answer *"did the work happen?"*. This
session is the only actor that can, and Step 1 has already computed the answer.

**Do not form a second judgement here.** The outcome is a projection of the Step
1 classification and nothing else — the same predicate Step 5's finish gate
uses, so the two writes can never disagree:

| Step 1 outcome | Outcome to post |
|---|---|
| every unit LANDED / WATCHED / RECORDED | `work_completed` |
| any unit IMPEDED, RECEIPTED-UNVERIFIED or DROPPED | `work_abandoned`, detail = the reason |

A residual DROPPED item you could not convert counts as DROPPED here exactly as
it does in Step 5. An audit that classified everything as converted **because**
it wanted to post `work_completed` has inverted this step; the classification is
upstream and is not revisited.

**The precondition is two environment variables, and you read them BY NAME:**

```bash
GATE_ID="$(printenv QONTINUI_GATE_ID)"
GATE_DEVICE_ID="$(printenv QONTINUI_GATE_DEVICE_ID)"
```

Never an `env` dump — the session environment carries plaintext passwords, and
the habitual `JWT|KEY|TOKEN|SECRET` redaction filter matches no variable named
`PASSWORD`. The runner injects both **only for a genuine gate continuation**:
coord's payload slot is overloaded, and a work-unit DAG dispatch reuses the same
frame with a `dispatch_id` and no `coord.gates` row at all. **Either variable
absent means there is no gate to report to — skip this step silently.** Never
guess a gate id and never substitute a device id from another source: the
outcome UPDATE carries `AND continuation_consumed_by = $3`, so a device id that
is not the consuming one writes nothing and reports nothing. Absent variables
are "not a continuation", which is **not** the same as UNKNOWN and needs no
escalation.

**The call** — coord's unauthenticated device-keyed data-plane ack, so no bearer
(`$COORD_HTTP_URL` defaults to `https://coord.qontinui.io`):

```bash
W=<workspace-root>/qontinui-claude-config; . "$W/scripts/lib/envelope.sh"; R=$(mktemp -d)
: "${COORD_HTTP_URL:=https://coord.qontinui.io}"
# Both calls DECLARE their rung - coord's agent routes, reached directly -
# and this command as the reporter (plan
# 2026-09-20-first-rung-coord-reachability-is-unmeasured-then-unfixed).
# every unit LANDED / WATCHED / RECORDED
curl -sS -w '%{stderr}HTTP %{http_code}\n' -X POST \
  "$COORD_HTTP_URL/coord/gates/$GATE_ID/continuation-consumed" \
  -H 'Content-Type: application/json' \
  -H 'x-qontinui-transport: http_agent_door' -H 'x-qontinui-reporter: unattended' \
  -d "{\"device_id\":\"$GATE_DEVICE_ID\",\"outcome\":\"work_completed\"}" > "$R/o"
envelope_require 'POST /coord/gates/<id>/continuation-consumed' outcome_recorded "$R/o"   # what coord PERSISTED

# any unit IMPEDED, RECEIPTED-UNVERIFIED or DROPPED - detail is ONE line, naming the items
curl -sS -w '%{stderr}HTTP %{http_code}\n' -X POST \
  "$COORD_HTTP_URL/coord/gates/$GATE_ID/continuation-consumed" \
  -H 'Content-Type: application/json' \
  -H 'x-qontinui-transport: http_agent_door' -H 'x-qontinui-reporter: unattended' \
  -d "{\"device_id\":\"$GATE_DEVICE_ID\",\"outcome\":\"work_abandoned\",\"detail\":\"<the IMPEDED/RECEIPTED-UNVERIFIED/DROPPED items and why>\"}" > "$R/o"
envelope_require 'POST /coord/gates/<id>/continuation-consumed' outcome_recorded "$R/o"   # compare by PREFIX
rm -rf "$R"
```

`work_completed` is persisted **bare** — coord carries no detail on it, so the
transition guard can compare it exactly; sending one is discarded.
`work_abandoned` is persisted as `work_abandoned: <first line of detail,
trimmed to at most 200 chars>`, so spend that line on the items themselves, e.g.
`2 DROPPED: page-health probe unconvertible (findings door 503), spec update`.

**Read the response — the 200 is not the answer, `outcome_recorded` is.** coord
echoes what it actually persisted. Compare `work_completed` by equality and
`work_abandoned` by **prefix**, never equality on the bare marker. A non-2xx, a
missing `outcome_recorded`, or a value that is not the one you sent is **a
failure to report** — this command's own honesty rules apply to it unchanged: a
write is not done until it is read back, and a producer that reads a 200 as
success is the silent-success defect this route was fixed to expose. coord
permits exactly one `spawned → work_*` transition and refuses `work_* → work_*`,
so a refusal means an outcome already stands; name the value that stands rather
than claiming yours landed.

**Best-effort, never blocking, and never a substitute for Step 5.** A missing
variable, an unreachable coord or a refused write never blocks the report, the
conversions, or the finish write. Add one line to the Step 4 report:

> **Continuation outcome** — gate `<gate_id>`, `outcome_recorded: <value>`.

or, when it did not land:

> **Continuation outcome NOT reported** — `<the failure you actually saw>`.

or, when both variables were absent:

> **Continuation outcome** — not applicable; this session is not a gate
> continuation.

---

## Step 4.9 — Closeout verdict

Step 2's conversions commit and push, which changes the answer Step 1 source 6
gave. So re-run source 6's checks on every tree now, then declare the hand-offs,
then emit the verdict. It describes the trees as they are left.

**The verdict: one headline, then one line per tree that is not clean.**
Precedence is fail-closed, highest first:

- `NOT SAFE TO CLOSE — <k> trees`, when ANY tree has something only on disk,
  then `  <tree>: <what exists only there>` per such tree;
- else `UNKNOWN — <k> trees could not be checked`, then `  <tree>: <why>` per
  tree;
- else `SAFE TO CLOSE — <n> trees checked, nothing only on disk`.

`SAFE` requires every tree checked AND a complete tree enumeration; an
unreadable enumeration is `UNKNOWN`. Peer state in a shared tree (source 6) gets one
informational line, `  peer state (not this session's): <tree>: <what>`,
under the headline. It never changes the headline. Every headline ends with
`; hand-off declared for <m>`, and nothing is ever appended after it. Each
failed declaration gets its own line under the headline instead,
`  hand-off not declared: <tree> (<exit / reason>)`, because a negation on the
headline line reads as a veto of the whole message to `/close-finished-sessions`.
A failed declaration leaves a slot held and loses nothing, so it never changes
the headline.

The verdict is the operator's signal to exit. A `NOT SAFE` or `UNKNOWN` line
names what to resolve first. It never blocks the operator from closing; it
does block the finished record (Step 5's gate). **Re-print the
verdict line as the LAST line of this command's output**, after Step 5's line,
because that is where an operator looks before closing.

The headline line and its re-print are the only places this command's output
states the closeout verdict (Step 5's UNFINISHED line names `NOT SAFE` or
`UNKNOWN`, never the phrase). Do not restate it in a bullet, in bold or inside a
sentence, and write the headline exactly as the grammar above gives it, on its
own line with no label in front of it:
`/close-finished-sessions` reads a negated, conditional, hedged or questioned
use of the verdict phrase anywhere in the final message as a veto of the whole
message, and the `NOT SAFE` headline is the only veto this command means to
emit.

### The hand-off declaration — Step 4.9's last action, per tree

For every tree that verified clean in this step and whose branch is pushed:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/worktree-handoff.sh --path <tree> --pr '<owner/repo#n>'   # omit --pr when the tree has no PR
```

It runs `allocate-worktree.sh --done --path <tree>` **without** `--abandon`,
and `--path`, never `--branch`: sibling allocations share one branch, and
`--branch` would stamp them too. It verifies the answer by `matched>=1`. Then it makes sure coord holds this session's transcript,
and records one `Coord-Handoff-Transcript:` trailer on the PR when there is
something to say: `not saved: <code>` (a refusal or a failure),
`not saved: unverified: <code>` (the outcome is UNKNOWN), or
`saved; older history truncated` (saved, but the runner deliberately capped the
older prefix). It never forks or guesses this session's coord row. A runner-hosted session
lets the runner bind its own row. Otherwise, when this device already owns
active rows and none is provably this session's, the answer is
`coord_row_unbound` (or `coord_row_split`): a non-save, never a prompt to pick
one of those rows, which may be a peer's. Its header carries the procedure and the exit codes. Read its three
output lines:

| `declaration:` | Means |
|---|---|
| `declared matched=<n> trigger_signal=agent_done` | counts toward `hand-off declared for <m>`; `matched>=1` is the real check (coord echoes `agent_done` as a constant) |
| `nothing-to-declare` (`allocate-worktree.sh` exit 5) | a shared checkout or a hand-made worktree; not a failure, not counted |
| `FAILED` (exit 6 / 7) or `UNKNOWN` | a `hand-off not declared` line under the headline |

**What the declaration means — say this, and no more:** the tree stops counting
toward the device worktree cap once coord's hand-off slot relief lands (pending
in plan
`2026-09-28-an-author-session-holds-its-worktree-slot-until-its-pr-lands-so-idle-sessions-starve-coord-fixers`).
Its build sinks (`target/`, `node_modules/`) become rejunction-eligible now; no
source is touched. Pin the tree if its private target must stay. Editing the
tree again re-occupies it. The session still owns its PR branch.

A `transcript:` line other than `saved` is appended under the verdict, beside
that tree's line. It never changes the headline. With no runner to ask, a
transcript coord already holds is `UNKNOWN: already_present_unverified`: a
chunk in coord proves a prefix reached it, not that the transcript is
complete.

> ⚠️ **In a SUBAGENT, declare only trees the subagent itself allocated.** A
> subagent inherits its parent's session id and cannot be told apart
> mechanically (Step 5's subagent arm). A tree the parent allocated is the
> parent's to hand off, and the parent may still be working in it.

---

## Step 4.9b — leave the subproject's note

coord groups the sessions, gates, work units and PRs that serve one piece of
work into a **subproject**, whose page says whether anything is still moving it
(`knowledge-base/qontinui-specific/subprojects.md`). The one part of that page
a session authors is the subproject's `next_steps_note`: what remains, and the
single next action. This step runs after Step 4.9's verdict and before Step 5,
and it writes the note whether or not Step 5 then finishes the session, because
a session left unfinished is the one whose note matters most.

> ⚠️ **In a SUBAGENT, write nothing.** The agent door takes its caller from the
> verified `X-Coord-Caller-Session` header, and a subagent's header carries the
> PARENT's inherited id (Step 5's subagent arm says why the two contexts cannot
> be told apart), so its note would replace the parent's under the parent's
> name. Render it as its own row and continue:
>
> > **Subproject note — OWED BY THE PARENT.** This `/unattended` ran in a
> > subagent context; the parent's own `/unattended` writes the note.

**Do not form a second judgement here.** The note projects what this command
has already decided. Compose one short paragraph from it:

- every IMPEDED, RECEIPTED-UNVERIFIED and residual DROPPED item from Step 1's
  classification as Step 2 left it, with what blocks it;
- every tree Step 4.9 named `NOT SAFE` or `UNKNOWN`, with what exists only on
  disk there or why it could not be checked;
- every WATCHED item with the `gate_id` that watches it, so a reader sees that
  no session owes it;
- every RECORDED item that went to the plan corpus as deferred work (Step 2d,
  Step 3c), by its plan slug;
- then `Next action:` and the one action, naming who takes it: the first owed
  item's remedy, or `none` and what fires next when nothing above is owed.

Then follow `/finish-session` Part A step 4 from its "Read, re-read, write,
read back" paragraph on, with this paragraph as the note: its read of the
current note (keep every item that note names which this session cannot show
resolved), its re-read just before the write, its write through
`coord_subproject_update` (the native tool, else `coord-revive.sh call`), its
read-back through `coord_subproject_get`, and its outcome table. The recipe
lives there, once; do not copy it here. That step's own skip rule covers
`/finish-session` entered from Step 5 below, so the note is written once, here.

**Best-effort, never blocking.** A tool the serving build does not carry yet
(the runner proxy's `METHOD_NOT_ALLOWED` until its allowlist names the
subproject tools, then coord's `unknown tool` error until its build serves
them), a `schema_migration_pending`, a `caller_session_unproven`, a
`subproject_is_a_scheduler_bucket` (this session sits in a coord producer's
standing `scheduled:<label>` bucket, whose note no member may write; coord
refuses it 422 as well), an `origin_unknown`, a `note_moved` that survived the
one retry `/finish-session` allows (another closer is writing the same
subproject), or a dead transport records its code and moves on to Step 5. An
`if_note_at: UNKNOWN` suffix (a coord predating the precondition) is reported
beside the written line, never as a failure.
On the bucket arm the paragraph is still owed to its work: put it in Step 2's
durable stores (the plan's status block, or a gate with a continuation), as
`/finish-session` Part A step 4's bucket arm says. None of them changes the
classification, the work verdict, Step 4.9's verdict or Step 5's gate. Add one
line to the Step 4 report, after the continuation outcome:

> **Subproject note:** next_steps_note written — subproject `<id>`, read back.

or, when it did not land:

> **Subproject note:** next_steps_note NOT written: `<code>`.

The code is a refusal code or an exit, never the note's text. Never paste the
note into the report, and spell it `next_steps_note`, never "next step" or
"next steps": `/close-finished-sessions` reads the end of the final message
for wording that says work remains or asks the operator to act ("next step"
among it, and either spelling in the policy footer), and a note is made of
that wording on purpose.

**Then re-tag the subproject's topics.** Follow `/finish-session` Part A step
4's "Then re-tag the subproject's topics" paragraph over the same door: read
the current topics, confirm or add through `coord_subproject_update
{"topics": [...]}` (ADD only, slugs from this session's `coord_declare_intent`
`topic_suggestions` first), remove a wrong one through `coord_topic_member
{"action": "remove", ...}`, record each kept topic's one-line contribution as
its `note`, and read the membership back, and send none of it unless the note's
origin check passed (a bucket or unknown origin skips the topics too). The
recipe and its outcome lines live there, once. The contribution line projects Step 1's classification
(what LANDED or is WATCHED for that topic), not a second judgement. The
subagent rule above covers it: in a subagent, re-tag nothing. Best-effort and
never blocking, like the note. Add that paragraph's `topics re-tag:` line to
the Step 4 report, after the subproject note:

> **Topics re-tag:** `<n>` confirmed/added, `<m>` removed — read back.

or, when it did not land, `/finish-session`'s `UNKNOWN (<code>)` or
`NOT written: <code>` form of that line. In a subagent, where nothing is
written, render instead:

> **Topics re-tag — OWED BY THE PARENT.** This `/unattended` ran in a
> subagent context; the parent's own `/unattended` re-tags the topics.

A subagent's skipped re-tag is neither `UNKNOWN` nor `NOT written`: nothing was
attempted, and the row says who owes it.

---

## Step 5 — record the session as finished

The audit is done and reported. This step writes the one durable fact that makes
the report matter operationally: **whether anyone needs to come back here.**

A finished session is dropped from the runner's resume set, so after the next
runner rebuild it does not reappear among the sessions asking to be resumed.
That is the whole point — an operator rebuilding a runner should be handed the
work that is still open, not everything that ever ran.

### A session finishes before its plan does

The authority is served policy `finished-criteria`; read it live, this section
only applies it. A **plan** is finished when every PR implementing it is merged
or closed. A **session** that authored PRs is finished once those PRs are
**pushed and nothing it can act on right now remains**, and each is in coord's
hands [policy: `finished-criteria` `session-finished-at-green-not-at-merged`,
tightened by operator decision 2026-10-17: checks still RUNNING on the last
push no longer hold the session open]. Waiting is never owed work: the session
does not poll CI, wait for a merge, or stay alive to watch. Coord observes
check results by webhook and pushes red to the author — its `ci_rework` prompt
to a live author, its `pr_fix` fixer lane for a dead one — merges, and
dispatches `stuck_pr_nudge`; `/babysit-prs` is a separate activity in its own
session [policy: `finished-criteria`
`finishing-is-a-handoff-not-an-abandonment`].

So, per PR this session opened:

- **Pushed, not yet merged** (checks still running or queued on the last push,
  green, queued for land, BEHIND, or UNSTABLE because `main` moved — a
  textual conflict, an uncleared agent escalate hit and a PR for other work
  that the "Opened for other work" bullet makes owed are the owed cases
  below, not this one)
  → **WATCHED**, once Step 1's evidence holds: a read-back `pr_merged` gate
  (register one if none exists). It never holds the session open.
- **Red, but not a code error** → also **WATCHED**, not IMPEDED, when EVERY
  failing check is one of: a job refused before it ran (`runner_name: ""`,
  `steps: 0`), a job abandoned or starved in a queue, or a real failure that a
  pristine-`main` control proves pre-existing
  [policy: `finished-criteria` `a-red-check-is-not-automatically-a-code-error`].
  Name the class in the row, and cite the `finding_id` or `alert_key` that
  records the shared condition (a refused pool, a red `main`) as a RECORDED
  companion: a `pr_merged` gate behind a broken `main` may never fire, and a
  chat mention is not durable [policy: `escalation-bar`
  `surface-unchased-anomalies`].
- **Red for a code reason in this session's diff** — a check its OWN push
  turned red, already concluded when you look — or a defect in it this
  session knows of → owed. Fix it in this session and push; the PR is then
  classified again by these bullets.
- **Textual conflict** — `coord_pr_status` reads
  `rebase_block_disposition: author_acts` → owed, **not** watched: coord never
  proposes a conflicting PR, so no lane acts and no `pr_merged` gate can fire.
  Rebase and push once — that is not babysitting — and the PR is then
  classified again by these bullets
  [policy: `finished-criteria` `a-textual-conflict-is-owed-not-watched`].
  `mergeable: false` alone decides nothing. When the branch's author session is
  gone, adopt by route-around [policy: `git-operations`
  `abandoned-pr-branch-is-adoptable-by-route-around`].
- **Agent-clearable escalate hit not yet cleared for the current head** — the
  PR's `coord_pr_status` `blockers` carry an `escalate-path hits` entry with an
  `agent:` disposition (read it even when it is "pending behind `<code>`"; do
  NOT route by `rebase_block_disposition`, which reads `none` here) → owed,
  **not** watched: no fixer lane acts on it, so no `pr_merged` gate can fire.
  A current coord never shows the line beside a passing verdict (`none`); an
  entry still reading "pending behind `none`" is the older build's display
  defect `/babysit-prs` describes: re-evaluate once (`coord_reevaluate`) and
  treat the hits as owed only if the fresh code is `escalate-path-matched`. The
  PR is **clear of the hit** only when the card carries no such entry, or when
  `~/.qontinui/review-arm/<session-id>.json` holds an `escalate_evidence[]` row
  for that PR whose `head_sha` equals the card's current `head_sha`, whose
  `evidence_ref` and `cleared` are non-empty and whose `not_cleared` is empty or
  absent (`/implement-plan` Step 4.8 writes
  it). While another tier masks the escalate one, the card keeps listing a hit
  after its evidence is accepted, so the artifact row, not the card line, is the
  proof; a head that moved (including
  coord's own back-merge) voids it. Owed: run `/implement-plan` Step 4.8's
  submission now (a session that did not run `/implement-plan` follows
  `/babysit-prs`'s `escalate-path-matched` recipe directly, reads the
  registry's `code-reviewer` row and takes its arm per `/implement-plan`
  Step 4.4 item 3's arm table, then takes its independence evidence per
  `/implement-plan` Step 4.8 item 2's arm-to-independence mapping, and records the
  receipt through the recorder call `/implement-plan` Step 4.8 item 3 shows, an
  `escalate_evidence` patch)
  and the PR is then classified again by these bullets. A refusal that survives
  the fixes it names is classified by `/implement-plan` Step 4.8 item 4 — `IMPEDED
  (environment)` or `IMPEDED (operator_reserved)`, each with that cause's evidence
  from the Step 1 table above — and a PR whose uncleared hits are all
  `operator:` is `IMPEDED (operator_reserved)`, not WATCHED
  [policy: `finished-criteria` `an-agent-clearable-escalate-hit-is-owed-not-watched`].
  With no session id the receipt cannot be kept: the PR stays owed (UNKNOWN,
  never cleared) and ends DROPPED at close.
- **Opened for other work, yet naming this work unit** — a PR that does not
  implement this work unit, but holds a line coord cites the work unit from
  (in its body, or, until the PR lands or closes, in a commit message) or is
  listed by the work unit's `coord_work_unit_list_citations` → owed until
  each such line and citation is undone by its route below
  [policy: `plan-discipline`]; no served clause names this duty yet
  (POLICY_GAP `9926fe1b`). The PR is then classified again by these
  bullets, where a line or citation already undone no longer names the
  work unit. A PR the listing serves with
  `document_citation: true` is not owed: coord does not count it as
  delivery, and its `Plan:` line, as on the PR that lands this plan's
  stamped document, is how coord indexes it. A `null` there is unknown, not
  `false`, and coord counts such a PR as delivery (once it lands, with an
  evidence gap naming it): run `coord_citations_reenrich` and read the
  listing again.
  While it stays `null` the PR is owed, unless `gh api --paginate` on
  `pulls/<n>/files` lists at least one file and each is a `.md` file
  directly in a directory named `plans`, which is coord's own test for a
  plan document: that PR keeps its line, and its row records the `null` as
  UNKNOWN. A `commit_message` or `legacy_backfill` citation does not make
  the PR owed: the missing door that would remove it is its own unit, which
  Step 1's `(no_agent_door)` rule classifies, as its route says. Nor does a
  `pr_body` citation the listing serves with `merged: false` and
  `closed_unmerged: true`, when the `delivery` that
  `coord_work_unit_refresh_citations` returns names the PR in no
  `evidence_gaps` entry: coord has retired it, so it neither blocks nor
  counts as delivery, and a body line on that closed PR needs nothing
  either. Read that on the refresh's answer, not the listing's: the
  listing never reads live, so it can keep naming such a citation in a
  `STALE cached row` entry however often the refresh runs. Take
  `closed_unmerged` from a listing read after the refresh, not before
  it: a listing read before it can still show `true` for a PR reopened
  since, while a refresh that reads the PR live names it in no entry.
  While an entry in the refresh's answer names the PR, or its
  `refresh.refresh_errors` is not empty (some rows behind the answer are
  then the cached ones), this exception does not apply, and the PR takes
  the body route, which works on a closed PR. The refresh's live read can
  clear a `STALE cached row` or `NEVER OBSERVED` entry from its own
  answer, but not an `UNPROBED CONTENT-LAND` one: coord raises that for
  such a PR while the work unit has not shipped, even after a live
  re-read, and its text says no door runs the probe that would settle it.

**An owed PR is never WATCHED.** A `pr_merged` gate on it does not make it
WATCHED: on a conflict or an uncleared escalate hit no land can fire it, on a
code-red head it waits on work nobody else owes, and on a PR for other work
that names this work unit the land it waits for is itself the harm. An owed PR
still unfixed at close is **DROPPED**, and so holds the session open through
the gate below. Step 2 cannot convert it either: no gate, finding, memory or
plan discharges an owed PR. Only the fix or the rebase does, or the route below
that undoes a naming line or citation, or an IMPEDED row that meets Step 1's
own evidence rules.

A plan whose PRs are all pushed but unmerged is **not** stamped SHIPPED by this
session. The plan stays IN PROGRESS; coord's land plus the work-unit citations
derive `shipped` [policy: `plan-discipline`]. What this session still owes is a
citation on its work unit for every PR it opened that implements the work unit
[policy: `plan-discipline`], so that derivation can happen
[policy: `finished-criteria` `finishing-is-a-handoff-not-an-abandonment`];
that clause does not yet limit its "every PR" to the PRs that implement the
work unit (POLICY_GAP `c8b16c73`). A missing citation is a DROPPED unit
until it is recorded.

A PR this session opened for other work, such as a fix to a command document it
found on the way, is not cited on this work unit (a PR that implements another
work unit is cited on that one), and leaving it uncited is not a missing
citation: `plan-discipline`'s Closeout asks for every PR that implemented the
plan. coord cites a work unit from any line that begins, after leading
whitespace and in any case, with `Plan:`, `Work-Unit:` or `Unit:`. It takes
the next word, strips quotes, backticks and parentheses from its ends,
everything up to its last `/` and a trailing `.md`, and lowercases it. After
`Work-Unit:` or `Unit:` the result must equal the work unit's slug. After
`Plan:` coord keeps only its leading date and the hyphen-joined letters and
digits after it, so a `Plan:` line whose next word is the slug followed by
`.`, `,`, `_v2` or `.md` cites the work unit, while one with `-more` added
cites another. It cites from the PR's body once its webhook sees the line,
and from a commit message once a webhook reports the PR merged. coord counts
a PR so cited as delivery unless it has seen the PR's changed files and
every one is a plan document, so a cited incidental PR holds `shipped` false
while it is open, and once it lands coord can derive `shipped` for a work
unit whose own work never landed. So for each such PR the closeout reads its
body (`gh api` on `pulls/<n>`), its commit messages (`gh api --paginate` on
`pulls/<n>/commits`) and the work unit's `coord_work_unit_list_citations`,
and undoes what it finds:

- a line in the body: build the new body from the live one by deleting only
  the lines coord cites this work unit from, diff the two, and publish the
  new body through the body-edit door of `/implement-plan` Step 4.5's
  Re-review rule. Add `--allow-shrink` only when that door refuses and the
  diff shows that only those lines went: the flag lifts the door's size and
  `Coord-*` checks as well as its `Plan:` check. coord keeps a `pr_body`
  citation, holding `shipped` false, until the PR lands, when it deletes it,
  or closes unlanded, when it retires it (still listed, no longer blocking).
  It records the drop in `retracted_citations`, from the `edited` webhook:
  `state: pending` until the land (an unlanded close leaves it so), and
  `applied` once the PR has landed. So just before the edit, record the
  PR's `updated_at` (`gh api` on `pulls/<n>`) in the PR's row, and after
  the edit read the citations again, a minute apart for up to ten minutes,
  until coord has had that webhook. The line and its citation are undone
  once the door's read-back shows the body without the line and
  `retracted_citations` holds a row for the PR, `pending` or `applied`,
  whose `body_updated_at` is later than that recorded `updated_at`; an
  older row, or one `withdrawn`, `superseded` or `ambiguous`, does not
  count. When the listing before the edit served no `pr_body` citation for
  the PR, the read-back alone settles it. A `null` `retracted_citations`,
  or no such row by the last read, is UNKNOWN: the PR stays owed, and its
  row records that last read. A `pr_body` citation the listing still
  serves after its line left the body some other way (before the
  closeout, or after an earlier run's last read) is undone once
  `retracted_citations` holds a `pending` or `applied` row for the PR:
  coord turns a `pending` row `withdrawn` when the line comes back. With
  no such row, the PR stays owed, and its row records the read: coord
  re-derives an open PR's body on the PR's next `pull_request` webhook.
  A closed PR may get none until its body changes again, so it stays
  owed until such a row comes, or until the `closed_unmerged` exception
  in the "Opened for other work" bullet applies to it, its reads made as
  that bullet says: coord raises no `UNPROBED CONTENT-LAND` entry for it
  once the work unit ships. The session may change the body itself,
  through the same body-edit door, for instance by adding a line saying
  that the citing line was removed. The edit must change the body: one
  that leaves it as it was may bring no webhook. After it, read the
  citations again, a minute apart for up to ten minutes, as above.
- a line in a commit message, until the PR lands or closes (item 5's landed
  check says when it has, since coord can leave a landed PR open): rebuild
  the PR's branch as one commit without the line
  [policy: `git-operations` `own-artifact-lifecycle`] (POLICY_GAP `dffe7036`
  asks that clause to name this rebuild). The push moves the head, so
  `/implement-plan` Step 4.5's Re-review rule applies, with its landed check
  before the push as well as after it, and so does the paragraph just above
  that rule, which runs the repository's pre-push stage when the checkout
  does not. Until item 7 below is done, the PR stays owed. The route does not
  hold the PR off the merge train meanwhile. A land can come first, as it can
  before the route starts. When a webhook reports that land merged, coord
  cites the work unit from the commit message, and the last bullet below
  classifies that `commit_message` citation. A land GitHub reads as closed,
  as it reads a coord land that rewrote the PR's commits, leaves no such
  citation, and the PR is classified again by these bullets. A hold would
  narrow that window without closing it, and one left behind by a session
  that dies mid-route would keep the PR's own change from landing until it is
  released.
  1. Work in the session's own worktree for the PR, allocated first when it
     has none. When the allocation fails, the route does not run: the PR
     stays owed, and its row records what the allocator printed. Hand back
     each ledger row the allocator says exists or is live, with
     `--done --branch <allocated branch>`, adding `--abandon` where its
     message does. A failed `git worktree add` leaves its row live and says
     nothing of it: hand that row back with `--abandon` as well, unless the
     allocator printed that the branch is NOT this call's own. Then hand
     back nothing on that branch, whatever else it printed, and never hand
     back a row the allocator reports as a stale allocation: either may be
     another session's. The allocated branch is the one the allocator
     printed; when it printed none, nothing can be handed back. The PR's
     row records what each hand-back printed, or why none was made.
     Four things must hold before anything else:
     `git symbolic-ref -q --short HEAD` names a branch, which you record;
     `git status --porcelain` prints nothing; no other worktree has
     `<branch>`, the PR's branch, checked out
     (`git worktree list --porcelain`); and no open PR has `<branch>` as its
     base (`gh pr list --base <branch>`). When one does not hold, or its
     command fails, the route does not run: the PR stays owed, and its row
     names that check and what it printed.
  2. Fetch the base branch and the PR's branch, each with a full refspec (a
     bare fetch can leave a ref stale), and read the head that
     `gh pr view <n> --json headRefOid` names. A push between the fetch and
     that read leaves it naming a head the checkout lacks, so check that the
     checkout holds it (`git cat-file -e <that headRefOid>^{commit}`). When a
     fetch, that read or that check fails, or a later command in this item
     fails by exiting other than with an answer this item or item 6 names,
     stop there, with nothing moved: the outcome is UNKNOWN, the PR stays
     owed, and its row records the failure. When a local `<branch>` exists,
     `git rev-list <that headRefOid>..<branch> --not --remotes` must print
     nothing but commits item 5 calls superseded. Any other commit it prints
     is unpushed, and the route waits until Step 2 has carried it. Step 2
     never carries a commit on a branch Step 1 does not read, as `<branch>`
     is when it is neither HEAD nor the branch the allocation reserved: while
     such a commit is there, the PR stays owed, and its row names the commit.
     Then, when that head is the commit the PR's row records an earlier run
     built (item 5), or descends from it (item 6; when
     `git cat-file -e <the built commit>` exits 1, the checkout lacks that
     commit, so that head, which the checkout holds, does not descend from
     it), and `git log --format=%B <the fetched base>..<that headRefOid>`
     prints no such line, that run's push took and left nothing to fold: go
     on at item 6. Otherwise item 3 folds every commit from `<merge base>`,
     which is `git merge-base <that headRefOid> <the fetched base>`, to that
     head into one commit this session authors. So each of them must be this
     session's, by Step 1's owner rule, or a merge whose second parent the
     fetched base holds;
     `git log --format='%H %P %(trailers:key=Session-Id,valueonly)'` over
     `<merge base>..<that headRefOid>` lists them. Folding any other commit
     would put this session's name on work that may not be its own, so while
     one is there the route does not run: the PR stays owed, and its row
     names the commit and any `Session-Id:` it carries.
  3. Check out that head, detached; it may hold a commit only the remote has,
     such as coord's back-merge. Then `git reset --soft` to `<merge base>`,
     and `git commit -F <file>`, with `<file>` in a private `mktemp -d`
     directory outside the worktree. `<file>` opens with a
     `<type>: <summary>` subject for the PR's change. Then come the folded
     commits' messages, oldest first and merges left out
     (`git log --reverse --no-merges --format=%B` over item 2's range),
     without the line and without their `Session-Id:`, `Session-Name:`,
     `Co-Authored-By:` and `Claude-Session:` lines, in any case and after any
     leading whitespace. It ends with the trailers every commit keeps
     [policy: `git-operations` `commit-trailers-are-the-harness-s`], so each
     of those four lines appears only there. The fleet's `prepare-commit-msg`
     hook adds `Session-Id:`, and `Session-Name:` when the session has a
     name, only to a message that holds no well-formed `Session-Id: <uuid>`
     line. Step 1 reads a commit's owner from the trailer block at the
     message's end. coord reads it from the first line anywhere in the
     message that, trimmed, starts with `session-id:` in any case and carries
     a valid uuid, so a folded line in another case, or indented, which does
     not stop the hook, would name another author to coord. Neither command
     opens an editor. When a hook refuses the commit, item 3 fails. A hook
     that reads the message needs a `<file>` it accepts the next time the
     route runs. One that reads the staged files has read the PR's own
     change, since `git reset --soft` left the head's tree staged over
     `<merge base>`, so its fix goes onto the PR first, through the Re-review
     rule.
  4. `git rev-parse HEAD^{tree}` must print what
     `git rev-parse <that headRefOid>^{tree}` prints.
  5. Record in the PR's row the head item 2 read, as the old head, and the
     commit item 3 built, as a full sha (`git rev-parse HEAD`), since item 2
     reads an exit of 1 from `git cat-file -e` on it as a commit the checkout
     lacks, and git answers so only for a full sha: an abbreviation of a
     missing commit exits 128. Once the PR's branch on the remote holds the
     built commit, the old head, and each commit it reaches that no remote
     branch holds, is superseded rather than unpushed: Step 1's
     unpushed-commits check leaves it out, and Step 2 does not carry it.
     Then, when the checkout does not run the repository's pre-push stage,
     run it as the paragraph named above says; when it is red, push nothing.
     Then run the landed check, last, so that a land during the stage is
     seen before the push: when it says the PR still carries a push, push
     `HEAD` to the PR's branch with
     `--force-with-lease=<branch>:<that headRefOid>`; when it says
     otherwise, or cannot say, push nothing. A push can take and
     still exit non-zero, so when it does, read the branch on the remote
     (`git ls-remote <remote> refs/heads/<branch>`): at the built commit, or
     a commit that descends from it (item 6), the push took, so go on at item
     6; at the old head nothing was pushed; when the read prints nothing, the
     branch is gone and the lease pushed nothing, so run the landed check
     again; at any other commit, or when the read fails, the outcome is
     UNKNOWN. A pre-push stage that is red, here or as the push runs it, is
     met as item 3 meets a refusing hook.
  6. Move the worktree to the built commit
     (`git switch -C <branch> <the built commit>`). When git refuses, because
     another worktree took `<branch>` after item 1, leave the worktree where
     it is: detached at the built commit, which the remote holds, when items
     3 to 5 ran, and on the branch item 1 recorded when item 2 went straight
     to item 6. Name in the PR's row the worktree that took `<branch>`. Then
     check that the PR's head is the built commit or descends from it (after
     fetching the PR's branch,
     `git merge-base --is-ancestor <the built commit> <the PR's head>` exits
     0 when it does and 1 when it does not), and that no commit
     `pulls/<n>/commits` lists holds such a line; that list includes any
     commit pushed after the built commit. Read both again a minute apart for
     up to ten minutes, running the landed check with each read. When that
     check reports that the PR has landed or closed, stop reading: the PR is
     classified again by these bullets. Otherwise, until both hold, the PR
     stays owed, and its row records the last read. A head descends from the
     built commit when GitHub's update-branch merges the base over it, as
     coord does to bring the PR up to date, or when anyone pushes a commit on
     top of it: whoever made such a commit, the line test decides whether the
     PR stays owed.
  7. Finish the Re-review rule, with its fresh-branch path when the PR no
     longer carries the push, re-run `/implement-plan` Step 4.4b and add
     its newly rendered `Coord-Arming-*` block in the same body edit,
     re-render any handoff record the body carries as `/implement-plan`
     Step 4.5's handoff-record block says, and run this command's Step 4.9
     again for that tree.

  When item 3 or 4 fails, or item 5 pushed nothing or its outcome is
  UNKNOWN, record in the PR's row which item stopped and what it printed,
  a hook's or the pre-push stage's output included, then go back with
  `git switch --discard-changes <the branch item 1 recorded>`. Item 1 found
  the worktree clean, so that discards only what the route staged or
  committed. When git refuses that switch, because another worktree took
  that branch after item 1, add `--detach`: the worktree then holds that
  branch's commit, clean, and the PR's row names the worktree that took
  it. When the landed check said the PR no longer carries a push, the PR
  is classified again by these bullets; otherwise the PR stays owed, and
  the route may run again from item 1. A worktree the route left
  detached, here or at item 6, first goes back to the branch item 1
  recorded (`git switch <that branch>`) once no other worktree has that
  branch checked out, since item 1 needs a branch.
- a citation whose source is not `pr_body`, `commit_message` or
  `legacy_backfill`, such as a caller's `manual_backfill`:
  `coord_work_unit_remove_citation` removes it, and it is undone once the
  listing, read again, no longer names that source for the PR.
- a `commit_message` or `legacy_backfill` citation (the latter folded from
  older rows by a migration): no door removes it, for an agent or for the
  operator, since coord's compiled protection keeps it out of
  `coord_work_unit_remove_citation`, and no served clause reserves its
  removal to the operator. A compiled default is not an operator's
  closure, so this is a missing door: under `operating-rules`,
  every action is agent-performable unless the operator closed it. No
  session bypasses it by deleting the row with SQL or by hand, so Step 1's
  `(no_agent_door)` rule classifies it [policy: `operating-rules`], and the
  operator is never asked to run the removal
  [policy: `operating-rules` `operator-asks-are-decisions-never-api-calls`].

### The gate

**Mark the session finished UNLESS Step 1 classified any unit as IMPEDED,
RECEIPTED-UNVERIFIED or DROPPED.**

Those are exactly the states that mean a human must return. LANDED, WATCHED
and RECORDED are all "this is in a durable store and will be picked up without
me"; IMPEDED and DROPPED are not, and neither is RECEIPTED-UNVERIFIED until a
session with a read-back door confirms the id. So:

| Step 1 outcome | Action |
|---|---|
| every unit LANDED / WATCHED / RECORDED (an open pushed PR that is not owed — green, or with checks still running — counts as WATCHED once its `pr_merged` gate is read back; an owed PR never does) AND Step 4.9 headline `SAFE TO CLOSE` | **finish** the session |
| any unit IMPEDED, RECEIPTED-UNVERIFIED or DROPPED | **leave it unfinished**, and say which items held it open |
| Step 4.9 headline `NOT SAFE` / `UNKNOWN` | **leave it unfinished**, and name the trees |

**An open PR is not a reason to leave the session unfinished** (operator
instruction 2026-10-08, now served as `finished-criteria`). The per-PR rules
are in "A session finishes before its plan does" above: what holds the session
open is only an owed PR (the bullets above), a missing work-unit citation, or
the other states in the table. Do not keep a session
alive to poll CI, to wait for running checks to conclude, or to wait for a land:
a wait is a gate, never a kept-alive session.

A residual DROPPED item you could not convert (Step 2) counts as DROPPED here —
converting it is what would have cleared the gate, and reporting it as converted
when it was not is the failure Step 4's honesty rules already forbid.

**The gate also requires Step 4.9's headline to read `SAFE TO CLOSE`.** A
`NOT SAFE` or `UNKNOWN` headline leaves the session unfinished, with that
headline as the reason. A session whose trees still hold unrecorded work is
never recorded as finished.

### How

> ⚠️ **FIRST: are you a SUBAGENT? If so, do NOT run `/finish-session` here.**
>
> A Claude Code subagent inherits its parent's `$CLAUDE_CODE_SESSION_ID` — it is
> a context inside one harness session, not a session of its own — so the finish
> below lands on the **parent**, which is very likely still working. `finished`
> trips coord's universal prompting gate (`qontinui-coord` `sessions.rs`,
> `prompting_allowed_decision`), so it silences every coord-originated prompt
> into that live parent while returning success to you.
>
> Instead: render the closeout as its own row in the Step 4 final-state table —
>
> > **Session closeout — OWED BY THE PARENT.** This `/unattended` ran in a
> > subagent context under session `<the inherited id>`; finishing that id would
> > finish the parent. The parent's own `/unattended` owns this step.
>
> — and continue. Everything else in Step 5 is skipped, not failed. The two
> contexts are **not separable by any mechanical signal** (measured 2026-09-04:
> identical environment, identical pid, no per-context marker), so you are the
> only thing that knows; `/finish-session` Part A step 0 carries the same arm and
> its step 0.5 is the identity-free backstop. Plan
> `2026-09-04-closeout-commands-have-no-subagent-arm-and-finish-their-parent`.

A plan reserve this session still holds is released by the closeout that took
it, through `scripts/plan-reserve-release.sh release --repo <owner/name>`, which
withdraws the plan's `implement→ship safety net` first, under the tenant proven
to own the repo (at most about 90 s); never by a hand-rolled `/claims/release`.
Exit 7 `RELEASE_WITHHELD` released nothing: the net it names is still armed, so
fix the cause and release again before finishing (`/implement-plan` Step 0.48).

Run **`/finish-session`** with a reason naming the audit result, e.g.
`--reason "unattended: 7 units, all landed"`, and enter it at **Part A** —
never past it. Part A's steps 0 / 0.5 / 1 / 1a (the subagent stop, the
live-claims fence, the ownership check) run BEFORE any write, and a
path-addressed door finishes exactly the id it is given, so a wrong id, or a
session still holding claims, is still a wrong finish. `/finish-session` then
runs the transport cascade, and its first rung (Part B Step 1) is the runner's
path-addressed door: the target is the URL path, and it names no work unit.

That rung is shown here for reference only, so the door is visible from this
step. **Do not run it yourself** — `/finish-session` Part B Step 1 makes exactly
this call, behind a `/health` probe, after Part A:

```text
POST http://127.0.0.1:9876/sessions/<your-own-harness-session-id>/finish
     {"reason": "unattended: <N> units, all landed"}      # --undo: {"finished": false}
```

Its answer is read by `/finish-session` Part B Step 1's table, not by its
status line, branching on `changed` first. `changed: "marker"` with
`coord.queued: true`, read back `finishSynced: true` (after the table's
wait-and-re-read when the first read-back shows the write re-queued), and a
`"none"` / `"reason_only"` with `finishSynced: true` read back (already
finished), mean only that the runner says coord ACKed — confirm with `/finish-session`'s coord
bullet of *Read back before you report*; on `session_status` null or not
`finished`, run its Step 2's (or Step 3's) write and re-read, and if its Step 2 is
refused its Part A step 1b runner-hosted arm applies (dossier
`finish-synced-true-while-coord-unfinished`). On a runner build whose read-back
carries `coord.observed.sessionStatus`, `"finished"` there is done by itself.
As the answer to the finish POST itself, a `"none"` / `"reason_only"` with
`finishSynced: true` means the runner sent coord nothing this time, and the table
sends it on to Step 2. `"reason_only"` comes only from a runner build predating
plan
`2026-10-23-coord-records-a-session-finished-but-not-when-so-a-revival-cannot-be-told-from-a-re-finish`
Phase 3. A build carrying that phase answers a reasoned re-finish with
`"marker"` and restamps the mark, so the `"marker"` arms here read it. A `404`, a `"marker"` with `coord.queued: false`, a
`"none"` / `"reason_only"` with `finishSynced: false` and `coord.queued: false`,
a `finishSynced` still false after that re-read, a body with no `coord` key, or any other status or an empty
body means the coord half is still owed, and the cascade continues. `9876` is the primary runner's port; Part B Step 1 says when to use
another.

If you write the coord half directly with `coord_report_status` instead, make
it progress-only (`session_status` plus the id, no `work_unit_id`,
`correlation_topic` or `status_text`). If that is refused
`missing required argument`, pass all three for what this session was actually
working on, never a placeholder. And **pass `claude_code_session_id` explicitly**,
and pass **your own** — not whatever `~/.qontinui/agent_session_id` happens to
hold, which is box-global and has twice been measured pointing at a live peer.
An unscoped call is refused outright (`harness_session_id_required`); there is no
device-wide fallback left to reach for, and there must not be — falling back to
the device-wide pick would mark somebody else's session done and remove it from
their resume set. The write takes `claude_code_session_id` and `session_status`,
not `session_id` / `status`. When the tool's schema is not in your prompt, load
it first.

**When that scoped write is refused, read WHICH refusal you got.** Since
`qontinui-coord#2052` there are two strings with two different remedies:
`caller_owns_no_active_session` (absence — as served at `qontinui-coord`
`07a192bae`: *"Register one YOURSELF: call `coord_bind_self_session` with that
same `claude_code_session_id` and `create_if_absent: true`, then re-report"*,
and it warns that hand-registering through `POST /sessions` takes device and
tenant from the request body, so a guessed value makes a row your own reads
never see) and `session_not_owned_by_caller` (you own rows, this id
resolved to none — *"a row whose `claude_code_session_id` is still NULL is
invisible to this resolver, and is repaired by `coord_bind_self_session` (or its
HTTP twin `POST /coord/sessions/bind-harness-session`)"*). The second no longer
means "owns no row for this device"; that gloss predates `#2052`. Either way the
next move is the same. For a runner-hosted session whose `/finish-session`
run has NOT already taken the runner rung, take it (through `/finish-session`,
not by hand), which does not consult this predicate. When that rung left the
coord half owed, a runner-hosted session does NOT create a row — `/finish-session`
Part A step 1b's runner-hosted arm is the terminal state. An operator-launched
session **binds its own row, then re-issues the write** — the same step 1b. Both strings are expanded, with the remedy and
the terminal state that remains, in the two-failure split at the end of this step.

**Where you read that the session is finished: the work axis, by any of three doors.**
This is served policy `finished-criteria` `a-finish-is-read-back-from-the-work-axis`;
`ux-priorities` `a-status-signal-must-observe-the-state-it-names` is why. The
doors are:

- over HTTP, `GET /coord/sessions/work-status?claude_code_session_ids=<id>`
  (`statuses[<id>].session_status`);
- over MCP only, `coord_orient {claude_code_session_id: <your own harness id>,
  session_only: true}`. Check `your_session.session_status == "finished"`, with
  `last_progress_at` / `state_started_at` for when it was recorded. A
  `reason: session_not_active` still carries the row's `session_status`, so a
  finished session that has since gone stale or closed reads `finished` there;
- the write's own reply. `coord_report_status` returns `session_outcome
  {result, reason, session_status, last_progress_at, state_started_at,
  read_back}`, and its `session_status: "finished"` is sufficient by itself.
  `result: restamped` (reason `finish_restamped`) is a finish over an
  already-finished row, not a failure.

Two things are **not** that read:

- `coord_resolve_session`'s `liveness` (and its legacy top-level `status`) is
  heartbeat state, and a finished session that is still running reads `live`.
- The runner's `finishSynced` is its local ACK flag. **`false` is not evidence
  coord is unfinished** (a finish written straight over MCP never moves it), and
  `true` is not proof coord is finished.

`/finish-session`'s *Read back before you report* spells out each read.

### What this step is NOT

- **It does not close the session.** Finishing is metadata; the session keeps
  running until it exits on its own. This command must never terminate the
  session it is reporting from.
- **It is not a verdict on the work.** `/unattended`'s verdict is COMPLETE /
  INCOMPLETE and lives in Step 4. This records only whether anyone must return.
- **It is reversible.** `/finish-session --undo`.

### Reporting it

Add one line under the Step 4 verdict, after its two policy-read lines:

> **Session marked finished** — carried by <rung>, read back <where>.

or, when the gate held:

> **Session left UNFINISHED** — <N> IMPEDED / <R> RECEIPTED-UNVERIFIED / <M> DROPPED: <the items>.

or, when Step 4.9 held it:

> **Session left UNFINISHED** — Step 4.9 headline `<NOT SAFE | UNKNOWN>`: <the trees>.

All of these, and the terminal lines further down ("Session NOT finished — bind
attempted and failed" and, runner-hosted, "Session coord half NOT written —
runner-hosted, own row unbound"), are complete outcomes. When the runner rung
marked the session but coord was not told, add *"resume set corrected locally;
coord NOT told"* to whichever line you write. A session left unfinished because work genuinely
remains is this step working, not failing.

**Bookkeeping, so it never blocks.** This write is visibility, not correctness.
When it cannot be made, record that it was skipped, say why, and finish the
report. Do not raise a credential escalation for it. But do not claim it either:
a session reported finished on the strength of an unverified write is exactly
the false-completeness this whole command exists to prevent.

⚠️ **"Every rung probed and unavailable" is not one failure — say which of two
you hit.** `/finish-session`'s cascade is **three** rungs, runner-local first:
`POST /sessions/<id>/finish` on the runner, then `coord_report_status` natively,
then the same tool over the loopback proxy. The dated history: the runner route
was absent from every build on 2026-09-05, so plan
`2026-09-03-a-finished-session-cannot-record-that-it-finished` removed it from
the commands. It landed on 2026-09-10 as `qontinui-runner` `44870ff25` (#1271).
Plan
`2026-09-20-the-one-finish-door-that-names-its-target-in-the-path-is-disowned-by-both-closeout-commands`
put it back first, and makes it coord-reaching and self-describing on a runner
build carrying that plan's Phase 1. An older build answers with no `coord` key,
and its coord half is UNKNOWN. The last two
rungs carry the SAME tool to the SAME server over different transports. So once
the runner rung is absent (`404`, not runner-hosted) or has left the coord half
owed, a cascade that ends without a coord write means one of two things, with
different remedies and different write-ups. When the runner rung answered
`coord.queued: false`, say *"resume set corrected locally; coord NOT told"*
beside whichever of the two it was:

- **A transport floor** — no door answered. Run `/coord-revive`, re-issue over
  the door it reports LIVE, and treat a `"Command failed with no output"` write
  as presumed **LOST**. Only after that is the floor real, and only then is
  "exhausted cascade" the honest phrase.
- **An authorization verdict** — a door ANSWERED and refused. Retrying is
  pointless (`coordination` `briefing-mandated-door-that-answers-disabled`), and
  dropping the session id to make it succeed would write a PEER's row — served
  policy `coordination` `report-status-must-name-its-own-session` refuses it for
  that reason. **Since `qontinui-coord#2052` this is TWO reason strings with two
  different remedies; name which one you got.** Quote coord's own hint rather
  than paraphrasing it — the wording carries the remedy:

  - **`caller_owns_no_active_session`** — absence. Your device + tenant own **no**
    active `coord.sessions` row at all, so nothing here is a permission problem.
    Coord's own hint: *"this is ABSENCE, not an authorization violation: there is
    no peer's row you reached for … The usual cause is a session that was not
    runner-spawned, so coord was never told it exists. **Register one YOURSELF:
    call `coord_bind_self_session` with that same `claude_code_session_id` and
    `create_if_absent: true`, then re-report.** … Do NOT retry without the
    argument."* (as served at `qontinui-coord` `07a192bae`). Never hand-register
    a row through `POST /sessions`: it takes device and tenant from the request
    body, and a guessed value creates a row your own reads cannot see. On the
    runner-hosted arm, `/finish-session` step 1b still does not create (it says
    why); the remedy above is the operator-launched arm's.
  - **`session_not_owned_by_caller`** — you own rows; this id resolved to none of
    them. Coord's own hint (served from `qontinui-coord` `59fcdb564` and still served
at `07a192bae`, until qontinui-coord#2608 lands): *"If you
    DO own an active session, check whether its row is simply UNBOUND before
    assuming you mistyped the id: a row whose `claude_code_session_id` is still
    NULL is invisible to this resolver, and is **repaired by
    `coord_bind_self_session` (or its HTTP twin
    `POST /coord/sessions/bind-harness-session`)** NAMING THAT ROW as
    `coord_session_id` — not by re-sending a different UUID."* That same hint
    goes on to argue against the create arm on the strength of
    the device owning rows at all. The device's rows are not the question; an
    unbound row belonging to THIS session is, and only a runner-hosted session
    can have one. The discriminator is the `$QONTINUI_RUNNER_CONTEXT` branch
    before the call and `unbound_sibling_rows` after it — `/finish-session`
    Part A step 1b.

  ⚠️ **This string no longer means "owns no row for this device."** That was true
  before `#2052` (landed `3014d7c6`, 2026-09-09) split absence out, and it is the
  gloss this file used to carry. A build predating `#2052` cannot emit
  `caller_owns_no_active_session` at all, so on such a build
  `session_not_owned_by_caller` carries **no** diagnostic weight and the split
  above does not apply — check the serving build before reading it as "owns rows".

**On the authorization verdict, BIND FIRST — this is a CHECKED step, not
prose.** When either refusal came back for your own `$CLAUDE_CODE_SESSION_ID`,
first make sure the runner rung above was tried if you are runner-hosted. A
`coord.queued: true` there, read back `finishSynced: true` and confirmed by
`/finish-session`'s coord read-back (`session_status: "finished"`, or
`coord.observed.sessionStatus: "finished"` on a build carrying it), settles the
coord half with no bind and no fork risk. Otherwise run `/finish-session` Part A
step 1b before writing any outcome line. In one
line: branch on `$QONTINUI_RUNNER_CONTEXT` (empty: call
`coord_bind_self_session` with `create_if_absent: true`, read `unbound_sibling_rows`
in the answer and name a non-zero value as a possible fork; non-empty: do NOT
create — the runner binds its own row, as Step 4.9 says — and report the session
not finished, runner-hosted, own row unbound (or `runner-hosted, own row not active`
when the refusal is `session_not_active`), unless Step 1 answered `"none"` /
`"reason_only"` with `finishSynced: true` to the finish POST itself, where step 1b
says what to report).
Never bind a row picked out of
`coord_orient`'s `session_activity` — those rows carry no harness id, so a pick
can bind a PEER. Read the binding back with `coord_orient`
(`your_session.coord_session_id` non-null), re-run Step 4.9's
`worktree-handoff.sh` for any tree it reported `coord_row_unbound` (and re-print
the verdict with the re-run's `transcript:` line in place of the old one), then
re-issue the finish. The full recipe — including the `coord-revive.sh call` fallback and its
cwd trap — lives there, once; do not copy it here.

**The terminal state is what remains after that attempt**, and it has four
shapes: the session is runner-hosted (no create, by rule), the bind itself was
refused, no door carried it, or the bind answered and yet the read-back after
it still does not resolve `your_session` (including a
`subject_already_registered: true` whose row is not yours to write). Name that
fourth shape "bind's read-back did not resolve" in the line below. The outcome line
is then:

> **Session NOT finished — bind attempted and failed.** `<session id>` on device
> `<device id>`; the finish write was refused `<reason>`, and
> `coord_bind_self_session` was then <refused `<its reason>` | not carried:
> `<the door failure>` | answered, but its read-back did not resolve:
> `<coord_orient's your_session.reason>`>. Dossier
> `finish-session-no-safe-rung-for-unregistered-session`.

On the runner-hosted arm, where no bind is attempted, the line is instead:

> **Session coord half NOT written — runner-hosted, own row unbound.** `<session
> id>` on device `<device id>`; runner rung: `<Step 1's answer — coord.reason or
> status; "resume set corrected locally; coord NOT told" when it marked>`; the
> finish write was refused `<reason>`, and the runner's own row is not bound to
> this harness id. No row was created (Step 4.9's rule).
> Dossier `finish-session-no-safe-rung-for-unregistered-session`.
> When the refusal was `session_not_active`, the headline reads `runner-hosted, own
> row not active` and the body says the row exists but is not active (name its
> `state` as `/finish-session` Step 4 reports it); still no row was created.

A bind that succeeded on the operator-launched arm but reported a non-zero
`unbound_sibling_rows` is not a terminal state — it is a finished session with a
possible fork to name in the report beside it.

Only then, record it on that dossier as the next occurrence — a finding ON the
dossier, not a fresh unattached one; this condition has recurred across devices
and an unattached finding starts the count over. Quote the finish write's reason
string, the bind's reason or door failure, the serving build id, and the
transport that carried each call. A dossier occurrence recorded **instead of**
attempting the bind is the failure this step exists to stop.

⛔ **Do not reach for `~/.qontinui/agent_session_id` to make the write succeed.**
It is box-global and has twice resolved to a LIVE peer; `/finish-session` step 1a
refuses it for exactly this reason, and finishing a peer silences every
coord-originated prompt into it while returning success to you.

Writing the authorization verdict up as an exhausted transport cascade hides a diagnosable
defect behind a transport excuse, and it is the reading that let this condition
recur across two devices before anyone planned it.
