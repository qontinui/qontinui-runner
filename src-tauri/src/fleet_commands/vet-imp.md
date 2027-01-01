# Vet & Implement Plan

Run `/vet-plan` on a plan, then — once it's stamped VETTED — immediately run
`/implement-plan` on the same plan. One command for the full
**vet → implement** lifecycle in a single session, no stop in between.

This is a thin orchestrator: it does not re-implement any of the vetting or
implementation logic. It invokes the two canonical skills in order and passes
the resolved plan path through. All coord wiring (status publication, claim
pre-flight, `unit_ready` gate registration, the VETTED/IN PROGRESS/SHIPPED
stamps — applied where the plan lives) is owned by those two skills — do
not duplicate it here.

What it does check for itself is the **presence** of what a skill was required
to produce. Step 5 will not report the chain complete when the implement half
opened PRs and left no pre-PR-review artifact behind. That is a **gate on the
hand-off**, not a second copy of the review: the registry read, the four
disposition branches and the artifact write all live in `/implement-plan`, and
re-stating any of them here would create exactly the divergeable second copy
this rule exists to prevent.

**One exception, and it exists because this command mutates first.** Step 1
commits and pushes an untracked plan file *before* `/vet-plan` is ever invoked,
so this command has a write of its own ahead of both skills. Exclusion must
precede mutation, so the **plan reserve** (Step 1.1) is taken here, by the
orchestrator, on the same key the two skills use. `/vet-plan` re-issues the
same call and gets a **renewal**, not a conflict, because the owner token is the
same harness session — so one reserve spans the push and the vet instead of two
fighting over it. **It does not span the implement half once a vet→implement net
is armed:** Step 3 hands it off — releases it, so `/implement-plan` Step 0.48's
own acquire answers `granted` and that skill owns the reserve from there. A
reserve the chain kept past its own net is what made the net's rescue session
meet `held` and stand down (plan
`2026-11-13-a-vet-imp-plan-reserve-outlives-its-chain-so-its-own-safety-net-implementer-cannot-start`).

It also **labels the session** so the vet → implement run is easy to find in
the session list: a provisional plan-slug label at the start (Step 1.5), then a
final PR-numbered name at the end via the `/name` command, once implementation
has opened the PRs (Step 5). A run inside a **subagent** writes no title — it
inherits its parent's session id — and reports a `/rename` line for the parent
instead (Step 1.5's subagent arm).

## Arguments

- `$ARGUMENTS` — Path to the plan file (relative or absolute). Optional. If
  omitted, resolve the plan the same way `/vet-plan` does: look for the most
  recently modified `*.md` under `$QONTINUI_PLANS_DIR` (see below) and the
  working-tree root, and confirm the choice with the user before vetting.

  Any trailing flags `/implement-plan` understands (e.g. `--wait-timeout=<Nm>`)
  are forwarded verbatim to the implement step; they are ignored by the vet
  step. **`--phase N` is the one exception** — on a phase-claimable plan
  (`/preflight` §0c's parsed declaration, not inferred), forward it to BOTH
  halves: `/vet-plan --phase N <path>` at Step 2 and
  `/implement-plan --phase N <path>` at Step 4, so the phase-scoped reserve,
  the scoped status-line edit, and the skipped whole-plan registry/gates
  (`/vet-plan` §0.21) line up with the SAME phase claim `/implement-plan`
  Step 0.6 already takes for that number.

  **`--lane <owner/repo>/<name>`** is an implement flag like any other: forward
  it verbatim to `/implement-plan` at Step 4 only, never to `/vet-plan`
  (`/implement-plan` "Lane mode (`--lane`)"; plan
  `2026-12-12-plans-land-in-lanes-so-one-pr-carries-several-plans`).

## Plan directories

This command does not resolve plan directories itself — `/vet-plan` and
`/implement-plan` each document the full contract, and Step 1 hands both of them one
already-resolved **absolute** path. The only directory this command touches is the
omitted-argument fallback above:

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

- **`$QONTINUI_PLANS_DIR`** — the directory plans live in. The qontinui runner injects
  it into agent sessions from its `paths.plans_dir` setting; a session launched outside
  the runner will not have it. **If it is unset, ask the user once where plans live, or
  DISCOVER one: from the workspace root, `ls -d plans */plans 2>/dev/null` and use the
  directory that actually exists** — say which, and ask when it finds none or more
  than one. Never fall back to a directory you have not confirmed is there; a named
  fallback fails silently on every machine that does not have it. Never assume an
  absolute path from another machine.

Where a plan file finally *lives* after shipping — stamped in place by default — is
`/implement-plan` Step 6's call, not this command's. Do not move plan files here.

## Instructions

### Step 1 — Resolve the plan path once

Determine the single plan file this run operates on (from `$ARGUMENTS`, or via
the most-recently-modified fallback above, confirmed with the user). Hold this
resolved absolute path; both downstream skills receive the **same** path so the
vet stamp and the implement run can never drift onto different files.

If that file is still untracked in git, publish it — stamped `DRAFT` — before
Step 2, with the shared helper (below), never by committing in the
primary/shared checkout. `/vet-plan`
documents the same precondition: `VETTED` is an attested status a non-owner
session must be able to read, so vetting a file no peer can see defeats the
attestation. **That publication is a mutation, so it happens AFTER Step 1.1's
reserve, not here** — resolve the path in this step, reserve in Step 1.1, then
publish.

⚠️ **Where you commit does not decide where the plan LANDS, and only the second
one satisfies the reason above.** A worktree sits on its own branch, so a bare
`git push` there puts the plan on that branch and nowhere else — still a file
no peer can see, which is precisely the failure this precondition exists to
prevent. Publish it with:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/land-plan-stamp.sh --based-on new \
  "<plans-repo-root>" "<repo-relative plan path>" "<local plan file>" \
  "docs: add <plan-stem> (DRAFT)"
```

`--based-on new` asserts the file is not on origin yet; exit 7 (STALE BASE)
means it is, so the local untracked copy is not the plan peers read — vet the
origin copy instead (`_status-writers.md` → "Publishing a stamp — the
compare-and-swap").

The helper is the one implementation of what this step used to spell out by
hand: it fetches the default branch with an explicit refspec, builds the commit
by plumbing (lib/plumbing-commit.sh) on a private index against a base resolved once (so the shared
tree, index and worktree list are never touched), pushes without force with a
non-fast-forward retry, and **reads the file back** — a content comparison of
the file's hash against the default branch's blob at its path, with the
non-empty guard, because existence alone passes on an earlier version already
at that path. Its single stdout line — `LANDED <commit|unchanged> <blob>` or
`PROPOSED <pr-url|branch> <branch>` — is the evidence the plan is published.
`/implement-plan` Step 6 item 3 carries the `closeout-push` authority for it. A
non-zero exit means the plan is NOT published and not vettable yet — say so
rather than proceeding to Step 2.

**Whether the plans repo needs a PR is decided by the helper's ruleset probe,
not by this command.** With no PR-requiring rule on the default branch it lands
directly; with one, or when the probe cannot tell, it cuts a FRESH branch, opens
a NEW PR with `gh pr create` (the only opener it runs; a line-anchored
`Plan: <stem>` marker ends the body) and prints `PROPOSED`. To open it with
`coord_create_pr` instead, run the helper with `LAND_PLAN_STAMP_NO_PR=1` — it
pushes and reads back the branch, prints it, and opens nothing — then open the
PR with `coord_create_pr`, falling back to `gh pr create`. When stderr carries a `SUPERSEDES_SUFFIX` line, append its value (it begins with a space; keep it) to the title you open the PR with; when it carries a `SUPERSEDES_BODY_LINE` line, put that line's value on its own paragraph just above the body's `Plan:` line. A `PROPOSED` stamp that declares supersession (its title ends `(supersedes #…)`, including a suffix you appended from `SUPERSEDES_SUFFIX`, or its body carries the `Supersedes (earlier stamps of this plan by this session)` line) obliges you to park each named predecessor and register its close, per `git-operations` `park-the-predecessor-while-its-successor-is-in-flight`. It never pushes to an existing
branch, so a later stamp cannot ride a branch whose PR coord already landed
(plan `2026-09-10-stamp-pushes-reuse-a-landed-branch-and-strand-the-first-pr-unobserved`).
A pushed branch with no pull request never reaches `main`: measured
2026-09-02, **9** plan stems were pushed to `origin` and never proposed at all —
no PR in any state, on any branch carrying the stem. So on the `PROPOSED` arm,
read the PR back with
`gh pr list --repo <owner/repo> --head <branch> --state all --json number,state,headRefOid`.
Every NON-stamp push to an existing branch — the implementation PRs this chain
opens — stays governed by `knowledge-base/qontinui-specific/coord-ff-lands.md` →
"Pushing to a branch whose PR may already have landed": before each such push,
and again after it, and when it says no PR carries the push, take its
fresh-branch path and open the new PR — **`coord_create_pr` first, then
`gh pr create`** — with a line-anchored `Plan: <stem>` marker in the body,
carrying the DELIVERY SCOPE for the phases this PR actually implements
(`Plan: <stem> phases: 2,3` — `/implement-plan` Step 4.5 has the grammar and the
reason). Open it in `/implement-plan` Step 4.5b's served door order (the
runner's loopback door sits between the coord door and the `gh` fallback), then
READ it back — `gh pr list --repo <owner/repo> --head <branch> --state all
--json number,url,state,headRefOid` — and take the PR number only from a row
whose `headRefOid` is the head you pushed, never from the create call's exit
status or output. **Where this skill used to WITHHOLD a citation because the PRs deliver
only part of the plan, cite it with a scope instead.** Withholding never worked:
the webhook auto-captures the `Plan:` marker from the PR body and those captures
are not removable, so a withheld citation was recorded anyway — measured
2026-09-05 on 40 partially-delivered plans, all 40 auto-cited. A scoped citation
is the supported way to say "this PR delivered phases 2 and 3 and no more"
*(plan `2026-09-13-coord-delivery-cannot-express-partial-delivery`)*.
**Never `gh pr merge`, never `--admin`** — coord is the sole merge authority.
The marker is an **indexability** claim, not a delivery one: now that plan
`2026-09-04-docs-only-plan-marker-prs-derive-shipped` Phase 1 is deployed
(qontinui-coord#1924, `483659578` on `origin/main`; the plan is stamped SHIPPED
2026-09-07), coord classifies a citation whose PR changed only plan documents as
a *document citation* (`document_citation: true` on
`coord_work_unit_list_citations`), which neither derives nor blocks `shipped` —
so marking a plan-file-only PR cannot forge it.
Runbook:
`knowledge-base/qontinui-specific/bodyless-work-units-and-stranded-plans.md`.

### Step 1.1 — Reserve the PLAN in coord (before the first write)

The plan path is resolved and nothing has been written yet. Reserve the plan
**now**, before Step 1's untracked-plan commit-and-push and before either skill
runs. Everything after this point mutates.

This is the same reserve `/preflight` step 0 specifies
(`.claude/skills/preflight/SKILL.md` → "0. Reserve the plan (free today — do this
FIRST)"), on the same key `/vet-plan` step 0.2 and `/implement-plan` Step 0.48
use. Wiring all three lifecycle commands to one protocol makes **`/preflight`
load-bearing for the entire plan lifecycle** — the accepted trade: one
implementation to keep correct beats four that drift.

**Granularity.** The key is the **plan**, not a phase: `plan:<plan-stem>` means
*"this document is mine to move."* `/implement-plan` Step 0.6's
`plan:<plan-stem>:phase:<n>` claim is a nested second granularity meaning *"this
phase's agent is mine to spawn."* A vetter and an implementer share no phase
number, so only the plan key can ever see them collide — measured 2026-08-25,
**14 strict duplicate-PR pairs in 60 days** (one MERGED + one CLOSED-unmerged,
< 4 h apart, ≥ 2 shared files, Jaccard ≥ 0.50). **On a phase-claimable plan
this chain forwards `--phase N` to both halves rather than reserving the phase
key itself** — see the Arguments section above. `/preflight` §0c is the ONE
implementation of the phase-key mechanics (spelling, `kind: "phase"`, the
advisory-vs-STOP split between the plan key and the phase key); `/vet-plan`
§0.21 and `/implement-plan`'s "Phase-scoped runs (`--phase N`)" section cite it
rather than re-deriving it.

#### Resolution

1. **`<plan-stem>`** — the Step 1 path's filename without `.md` or directory
   prefix. The canonical cross-agent key `coord.plans`,
   `coord.sessions.plan_slug`, `unit_ready` gates, the `Plan: <stem>` PR marker
   and `Depends-On:` all use. It is also the Step 1.5 slug's input, before the
   date prefix is stripped — reserve on the **full** stem, date included.
2. **Machine UUID** — env `QONTINUI_MACHINE_ID` first; else
   `~/.qontinui/machine.json` parsed for **`"device_id"`** (canonical
   post-unified-devices), falling back to `"machine_id"` if present (legacy
   shape). **The wire field does not follow the local key:** `/claims/*` takes
   `machine_id`, `POST /coord/status` takes `device_id`. Send the same UUID under
   whichever field the route names.
3. **`AGENT_SESSION_ID`** — resolve once, here, and reuse for the release:

   ```bash
   AGENT_SESSION_ID="${QONTINUI_AGENT_SESSION_ID:-${CLAUDE_CODE_SESSION_ID:-}}"
   ```

   The two skills resolve the identical value from the identical env vars in the
   same harness session, which is exactly why a nested re-reserve renews rather
   than conflicts — `/vet-plan`'s always, and `/implement-plan`'s whenever Step 3
   did not hand the reserve off. If both are empty (older Claude Code), omit the field; never send an
   empty string.
4. **Coord HTTP base** — `COORD_HTTP_URL`, else `https://coord.qontinui.io`.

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
    "skill": "vet-imp"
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
match on it, and the client-side config change sends it) fixed for phase claims. It is
also what makes the nested renewals below work at all: without an owner token,
`/vet-plan`'s own reserve would be indistinguishable from a peer's.

#### Branch on the result

- **`granted` / `claimed`** — a fresh reservation. **This chain is the OWNER and
  therefore the releaser** — at Step 3's hand-off when a vet→implement net is
  armed, otherwise at Step 5. Proceed to Step 1's push, then Step 1.5.
- **`renewed`**, or a **`held` whose `current_holder_session` equals your own
  `$AGENT_SESSION_ID`** — this session already holds it. Proceed, and leave the
  release to whoever acquired it.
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
- **`held` by a DIFFERENT owner — STOP.** Do not push, do not invoke `/vet-plan`.
  Report the holder and surface to the operator via `AskUserQuestion` (header
  `Plan reserved`, options **Abort** / **Wait** — poll every 30 s, then
  re-acquire). When `holder` equals THIS machine and
  `current_holder_session` differs, say so explicitly rather than implying a
  different box:

  ```
  Another session on THIS machine (session <current_holder_session>) already
  holds plan:<plan-stem>.
  ```

  **Coordinating with the holder on the session bus — how a SENDER sees the
  reply.** `coord_send_message` returns a `message_id` in its receipt; watch
  THAT message with `coord_message_status {message_id}` (sender-only; once served, it returns
  `delivered_at`, `read_at`, `acked_at` and `ack_response`). Do **not** poll
  `coord_inbox` for the answer: it is recipient-scoped and never shows a sender
  the ack on its own message — on 2026-09-17 a sender watched it for 22 minutes
  while the peer's "still implementing" ack sat on the message. Until
  `coord_message_status` is served (absent from your tool list, or
  `GET /coord/session-messages/<message_id>` answering 404 for a `message_id` your own receipt holds — that one 404 also covers wrong device, wrong tenant and unknown id), the ack is UNKNOWN,
  and silence is never consent to proceed or to adopt (`/vet-plan`, "Case 2
  across machines": a positive signal stands in for the transcript-tail check
  only, IN ADDITION to the worktree, PR and branch checks). Send under the plan's tenant: on a `recon-tenant.sh`
  `MULTI`, over `POST https://coord.qontinui.io/mcp` with the plan tenant's
  bearer — and then read `coord_message_status` back over that SAME bearer. Once
  served, a message is visible only to its sending tenant and device (the plan's
  D1 design), so a status read over any other door or tenant 404s, which is
  UNKNOWN, not "no ack". Delete the
  bearers when done (`rm -rf` the directory the printed bearer paths sit in —
  recon-tenant.sh's own per-run directory).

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
  do and it names siblings, name them in the Step 5 report and pass them into
  `/vet-plan` as context. If an older coord build still answers `fork_risk` or a
  non-empty `forking_siblings`, read it as the advisory overlay it always was —
  name the siblings and pass them through — never as a hard holder.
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

**Second, a timed-out WRITE is not a write that did not happen.** The
lost-write doctrine elsewhere in this fleet is written for a *dead transport*
(`"Command failed with no output"`), where presuming the write LOST and
re-issuing is right. A **client-budget timeout is a different failure**: the
request reached coord, coord committed it, and only the response was lost. On
2026-09-03 a `register-gate` POST in this chain exceeded its client budget with
no body, and read-back showed the gate had been created — `created_at`
`09:15:55.745`, 1.1 s after the call. Presuming that LOST and re-issuing would
have written a **second gate on the same anchor**, which §5.4's own
"refresh, don't duplicate" rule exists to prevent.

So for any coord **write** in this chain that times out with no body — the
reserve here, and the work-unit upsert, status transition and gate
registration the two sub-skills issue — **read it back BEFORE re-issuing**, and
branch on the row, not on the absent response. The reserve itself is safe
either way (a re-acquire by the same owner token returns `renewed`), but the
sub-skills' writes are not: a duplicate gate, or a transition replayed over a
peer's, is a real defect. `"Timed out"` is UNKNOWN, and UNKNOWN is resolved by
reading, never by assuming either direction — served policy
`verification-and-evidence` `unknown-must-not-render-as-a-default`.

> **Coord unreachable** (connection error, timeout, non-2xx, unparseable body)
> on a device that DID resolve a machine UUID: this is **UNKNOWN, not free.** Do
> not push and do not invoke `/vet-plan`. Report the transport failure verbatim,
> run `/coord-revive`, and re-issue over the door it reports LIVE. If no door is
> live, surface to the operator via `AskUserQuestion` (**Abort** / **Proceed
> uncoordinated**) — proceeding is a decision someone makes, never a default
> reached by falling through an undocumented branch.

**Skip-and-warn only when there is no machine UUID at all.** If neither
`QONTINUI_MACHINE_ID` nor `~/.qontinui/machine.json` supplies one, emit a
single-line warning (`⚠️ plan reserve skipped: no machine_id available — running
the chain without reserve coordination`) and proceed. The asymmetry is
deliberate: a device with no machine UUID **cannot participate in coordination at
all** (permitting it is a stated trade), whereas a registered device that merely
cannot *reach* coord is a full participant whose peers are invisible — the case
where proceeding is most dangerous. Same observable ("no reserve acquired"),
**opposite** correct response. Collapsing them is the `silent-empty-is-unknown`
class (served policy `verification-and-evidence`) applied to a mutex.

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

#### Keep the reserve ALIVE — start the heartbeat, on `claimed` only

A `semantic_resource` reserve has a finite TTL and coord evicts it when nothing
heartbeats it. A `/vet-imp` chain routinely runs longer than that TTL, so the
reserve this step just took **lapses mid-chain unless something heartbeats it** —
and the first symptom is a `not_held` at Step 5, by which point the plan has been
unprotected for hours and a peer could have taken it.

`scripts/coord-claim-heartbeat.sh` owns that loop. Start it **only when the
reserve returned `claimed` / `granted`** — the acquirer owns the heartbeat
exactly as it owns the release. On `renewed` (or a `held` whose
`current_holder_session` is your own) do **nothing** here: the chain that
acquired the reserve is already heartbeating it, and a second loop on one key
only doubles the request rate.

```bash
# Ledger path — resolve ONCE here and reuse for remove / stop / status below.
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
# A live chain no longer needs a long value: session 93078f26 lapsed five
# hand-raised ceilings (12h .. 168h) on one twelve-day effort, which is the
# guess the extension retires. 604800 here would equal the hard bound, so the
# loop could never extend and an UNKNOWN-owner orphan would hold the plan
# reserve for seven days.
bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh start --ledger "$CLAIM_LEDGER" --max-runtime 86400
```

`start` detaches a background loop that re-heartbeats each row when THAT row
falls due — every min(max(its own TTL/3, 60 s), TTL/2) since its last ok —
replaying the owner token
`<machine_id>:<agent_session_id>` on every request — coord matches on that pair,
so a heartbeat without it does not renew anything and the claim ages out
regardless. On a coord predating qontinui/qontinui-coord#2206 the heartbeat
never answered `not_held` (that was only the release door's word):
`HeartbeatResult` (`claims.rs`) was `ok` or `stolen`, so the discriminator
is `current_holder`, not the verdict word: a NAMED holder is a token mismatch or
a theft (drop the owner token and coord names *you*, since you are still the
stored owner), while `current_holder: null` is a claim that had already expired.
`scripts/coord-claim-heartbeat.sh` makes that split and records the null case
`lapsed`. Opposite recoveries - fix the owner token, versus re-`acquire` - so
read `current_holder`. That is a coord PREDATING qontinui/qontinui-coord#2206;
#2206 landed 2026-09-17 and is deployed, and a current coord answers the expired
case `not_held` here, with a named holder always on `stolen`. `hb_row` maps both
spellings.

Read the loop at any point with `status`, which prints one line per row plus a
verdict on its **exit code**: `LIVE` (0), `STALE` (3), `DEAD` (4), `STOLEN` (5),
`LAPSED` (7), `EMPTY` (8), `MAX_RUNTIME` (9 — the loop ended on its own
runtime bound: the `--max-runtime` cap with the owner's liveness UNKNOWN, or the
`--max-runtime-hard` ceiling; not a coord verdict; re-`add` then `start`),
`OWNER_GONE` (11 — the owning session is gone: its pid died, its transcript went idle or missing, or coord closed or finished the session; the loop released every row).

```bash
bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh status --ledger "$CLAIM_LEDGER"
```

`TRANSFERRED` (12) and `TRANSFER_UNKNOWN` (13) mean `/resume-foreign` handed (or, on 13, may have
handed) the reserve to a successor session: **stop** rather than re-acquire, and name the
successor in the Step 5 report.
Anything else but `LIVE` means the reserve is **UNKNOWN, not held** — the same
`silent-empty-is-unknown` reading the fail-closed arm above applies to the
acquire. Say so in the Step 5 report rather than assuming the reserve survived.

#### Refresh the agent token — (a) after the reserve, (c) before every closeout write

A bare agent JWT expires on its own clock, and that clock is shorter than a long
chain: the reserve succeeds, hours pass, and the closeout writes 401 against a
token that was valid when the chain started.
`scripts/coord-agent-refresh.sh` renews it **in place** — it mints no new
identity. Run it, with no arguments, at exactly two points in this command:
**(a)** here, immediately after the reserve, and **(c)** immediately before each
of Step 5's closeout writes (the release, plus any gate attestation, work-unit
transition or finding that report carries).

```bash
bash <workspace-root>/qontinui-claude-config/scripts/coord-agent-refresh.sh
```

It prints exactly one verdict line. `PROXIED` (the runner refreshes for you),
`FRESH <exp> <ttl>` and `REFRESHED <new_exp>` all exit 0 and mean carry on.
`CREDENTIAL_ONLY <exp>` (exit 6), `EXPIRED <exp>` (exit 7) and
`REFUSED <status> <body>` (exit 8) each mean the next coord write will fail
authentication: report the verdict verbatim and follow the next step the helper
names. **Never** call `POST /agents/allocate` to work around one — that door is
prohibited as a credential rung, and the helper exists so nobody needs it.

Every coord bearer this command reads resolves **file first**
(`$HOME/.qontinui/agent-jwt/<AGENT_SESSION_ID>`), then `$COORD_AGENT_JWT` — the
file is what the helper rewrites, so an env-first read would keep sending the
stale token after a successful `REFRESHED`.

#### Release — the acquirer releases

Fire this at ONE of two points, never both. **Step 3's hand-off** fires it when
`/vet-plan` armed a vet→implement net and Step 4 is next; that records
`RESERVE_HANDED_OFF`, and from then on the reserve is `/implement-plan`'s to
take, heartbeat and release. **Otherwise Step 5** fires it, in the same
try/finally so it also runs on every abort path (a `/vet-plan` abort at Step 3,
an operator **Abort** above, a failed chain, a VETTED-HELD or no-net chain).
**Release through the one door, then `stop` the loop.** `plan-reserve-release.sh
release` withdraws the plan's open implement→ship net (`/implement-plan` Step 0.5)
FIRST, then `remove`s the heartbeat row, then POSTs `/claims/release`: a release
with the net still open clears it and dispatches a duplicate session. Pass
`--net-gate` when the implement half reported the net's `gate_id`, and `--repo
"<owner/name>"` for the plan's repo, so the net is read and withdrawn under the
tenant proven to own it (on a device bound to several tenants the session's
default tenant may not see it at all). It finds the
session's ledger itself (no `--ledger`) and runs at most about 90 s, inside the
Bash tool's 120 s default (its RUNTIME header):

```bash
bash <workspace-root>/qontinui-claude-config/scripts/plan-reserve-release.sh release \
  --stem "<plan-stem>" --repo "<owner/name>" --reason "<why>"
# Only after reading its final line: NOT on exit 7, 2 or 64 (below).
bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh stop --ledger "$CLAIM_LEDGER"
```

`remove` of the last row stops the loop by itself and `stop` is idempotent
**once the ledger is empty**, so running `stop` after the script is safe. Both are
skipped on `renewed`, exactly as the release is — this chain neither started that
loop nor owns it.

⚠️ **`stop` REFUSES (exit 6) while rows remain — report it, do not `--force`
past it.** The ledger is keyed on `$CLAUDE_CODE_SESSION_ID`, which a subagent
**inherits**, so one file is shared by every context under one harness session
and this loop is the sole renewer of every row in it. Rows still present mean the
script's `remove` did not run, or a sibling context still holds claims. Note the
`renewed` skip does **not** cover the subagent case: a subagent running this
chain on its own plan reserves a key the parent never took and gets `granted`
(measured 2026-09-04). Plan
`2026-09-04-closeout-commands-have-no-subagent-arm-and-finish-their-parent`.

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

The script prints a line per net it found, then ONE final verdict line: quote it
in the Step 5 report. `RELEASED` (exit 0) is clean; `RELEASE_WITHHELD
<id|unknown>` (7) means the net read or a withdraw failed, a `--net-gate` was not
this plan's net, or the 60 s retire budget ran out, so NOTHING was released and
the heartbeat row was kept: do not `stop` the loop, fix the cause and run it
again (`/implement-plan` Step 0.48 has the remedies), passing
`--release-with-unretired-net` only after a named remedy failed. Under that flag
the same failure reads `NET_UNRETIRED <id|unknown>` (3): the release ran, so a
redundant session is expected; `NET_FIRED <id>` (6) means the net `--net-gate`
names had already dispatched one (a consumed net it does not name is read as a
predecessor's, `NET_INERT`); `NOT_HELD` (4) is the lapse below, and `holder=other`
on it means another owner holds the reserve now; `RELEASE_UNKNOWN` (5) got no
readable answer. `UNKNOWN` (2) and a usage error (64) did nothing and released
NOTHING: the reserve is still held, so fix the cause and run it again. A
`NET_CANCELLED <id>` line saying the withdraw was refused as not-the-registrant is
a net whose continuation was cancelled (never muted): the release clears it
inert. Name each id in the report (the final line's `--` note lists them).

The release MUST carry the SAME `agent_session_id` used at acquire — the owner
token is the match key, so omitting it returns `"not_held"` and leaves the
reservation to TTL out (the script resolves the pair as the acquire above does;
`--machine-id` / `--session-id` override it). **Skip the release entirely if this step returned
`renewed`** — something outside this chain acquired the reserve and owns it.
**Skip it at Step 5 when Step 3 recorded `RESERVE_HANDED_OFF`** — the reserve
was released there, and whatever holds it now (normally this session's own
`/implement-plan`, which releases it at its Step 6 item 5) is not this chain.

⚠️ **A `not_held` release is evidence the lock LAPSED. It is not a no-op.** The
route is idempotent, so nothing downstream breaks — which is exactly why this
answer used to be waved through as "fine". It is not fine. With the owner token
sent correctly (above), there are only two ways to reach it: the reserve expired
because nothing heartbeated it, or another session stole it. Either way this plan
was **unprotected for some part of the chain**, which is the window a duplicate
PR pair is born in. So:

- **Report it** in the Step 5 report as a lapse, naming the plan key — never as
  a clean idempotent release.
- **Say SINCE WHEN.** Read the ledger:
  `bash <workspace-root>/qontinui-claude-config/scripts/coord-claim-heartbeat.sh status --ledger "$CLAIM_LEDGER"`. Each
  row's last-ok timestamp is the last moment the reserve is *known* to have been
  held, so the lapse window is from there to now; a `STOLEN` verdict names a
  theft rather than an expiry, `LAPSED` says a row's grant is gone (an expired
  answer, aged past its TTL, never confirmed, or a malformed TTL), `EMPTY` says the loop
  lived but the ledger held no row to renew (an `add` was refused or never ran),
  and `DEAD` says the loop was not running at all. If the ledger itself is
  missing, the window is UNKNOWN — say that, rather than reporting a number you
  do not have.
- **Recover before any further work that needs the reserve.** Re-acquire it,
  re-`add` it with `--ttl` set to the new response's `ttl_seconds`, then run
  `start` (idempotent, and required whenever the loop has ended — `DEAD`, or
  `STOLEN` with no live pid), then re-read `status` and require `LIVE`.

### Step 1.5 — Provisionally label the session with the plan slug

At the start of the run no PRs exist yet, so label the session with the plan
slug as a provisional identifier. Step 5 replaces this with the final
PR-numbered name from `/name` once implementation has opened the PRs.

Derive a session label from the resolved plan filename — the basename with the
folders, the leading `YYYY-MM-DD-` date prefix, and the `.md` extension stripped
(e.g. `<plans-dir>\2026-06-18-coord-cancelled-ci-not-main-red.md` →
`coord-cancelled-ci-not-main-red`; the backslashes are deliberate — the snippet
below normalizes Windows separators) — and set it as this session's title.

> ⚠️ **FIRST: are you a SUBAGENT? If so, write NO title — report a `/rename`
> line instead.**
>
> A Claude Code subagent inherits its parent's `$CLAUDE_CODE_SESSION_ID` — it is
> a context inside one harness session, not a session of its own — so the
> transcript the snippet below finds is the **parent's**. A `/vet-imp` run inside
> a batch subagent would retitle the orchestrator with its own plan slug, and
> every later subagent would overwrite the one before. The two contexts are
> **not separable by any mechanical signal** (measured 2026-09-04: identical
> environment, identical pid, no per-context marker), so you are the only thing
> that knows — the same arm `/unattended` Step 5 and `/finish-session` Part A
> step 0 carry. In a subagent, derive the slug (the block's first four lines)
> but skip the transcript append, here and in Step 5, and put the name you would
> have written in your report as a ready-to-paste `/rename <name>` line for the
> parent to apply. Plan
> `2026-10-12-vet-imp-session-label-writes-the-parent-transcript-from-a-subagent`.

The built-in `/rename` command can't be invoked from inside a slash command, so
write the same record `/rename` writes: a `custom-title` entry appended to the
current session's transcript JSONL. Run this once, substituting the resolved
absolute plan path for `<PLAN>`:

```bash
PLAN="<PLAN>"
plan_norm="${PLAN//\\//}"                       # normalize Windows backslashes
slug="$(basename "$plan_norm" .md)"
slug="${slug#[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]-}"   # drop YYYY-MM-DD- prefix if present

# Append the same entry /rename writes, to THIS session's transcript.
# Best-effort only — never block the vet → implement chain if it can't run.
# Transcripts live under $CLAUDE_CONFIG_DIR/projects when Claude Code runs with
# a per-account config dir (this fleet does: accounts.json), else under
# $HOME/.claude/projects. Search both, in the root order
# the vet-imp Stop hook's continuation guard uses, plus backslash normalisation of
# CLAUDE_CONFIG_DIR, skipping an unset one.
if [ -z "${CLAUDE_CODE_SESSION_ID:-}" ]; then
  echo "label not written: CLAUDE_CODE_SESSION_ID unset (searched nothing)"
else
  cfg="${CLAUDE_CONFIG_DIR:-}"; cfg="${cfg//\\//}"
  sf=""; searched=""
  for root in "${cfg:+$cfg/projects}" "${HOME:+$HOME/.claude/projects}"; do
    [ -n "$root" ] || continue
    searched="${searched:+$searched, }$root"
    [ -d "$root" ] || continue
    sf="$(find "$root" -maxdepth 2 -name "$CLAUDE_CODE_SESSION_ID.jsonl" -print -quit 2>/dev/null)"
    [ -n "$sf" ] && break
  done
  if [ -z "$sf" ]; then
    echo "label not written: no transcript for $CLAUDE_CODE_SESSION_ID (searched ${searched:-nothing})"
  else
    # A distinct uuid per entry: python3 first (the only Python on many Linux
    # boxes), then python, then the kernel's generator; the constant is the
    # last resort, because a constant repeated across entries is a defect.
    uuid="$(python3 -c 'import uuid;print(uuid.uuid4())' 2>/dev/null \
      || python -c 'import uuid;print(uuid.uuid4())' 2>/dev/null \
      || cat /proc/sys/kernel/random/uuid 2>/dev/null \
      || echo "00000000-0000-4000-8000-000000000000")"
    ts="$(date -u +%Y-%m-%dT%H:%M:%S.000Z)"
    # JSON-escape the title before it goes into the printf: drop control
    # characters (a tab or newline is invalid in a JSON string), then escape
    # backslash and double quote (Step 5 passes the /name result through here
    # too), which would otherwise end the string early.
    title="$(printf '%s' "$slug" | tr -d '\000-\037' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g')"
    # 2>/dev/null goes BEFORE >>: redirections apply left to right, so a failed
    # >> would print the shell's own open error (e.g. "Permission denied")
    # before stderr was muted.
    if printf '{"type":"custom-title","customTitle":"%s","sessionId":"%s","uuid":"%s","timestamp":"%s"}\n' \
         "$title" "$CLAUDE_CODE_SESSION_ID" "$uuid" "$ts" 2>/dev/null >> "$sf"; then
      echo "session labeled: $slug"
    else
      echo "label not written: append to $sf failed (searched $searched)"
    fi
  fi
fi
```

This sets the **persisted** title — it shows immediately in the session list and
the resume picker. It does **not** live-refresh the title bar of the already
running session (that value lives in process memory and only the interactive
`/rename` updates it); the label takes visible effect on the next render of the
session list / on resume. If a live title-bar update is wanted this run, mention
the derived slug in the Step 5 report so the operator can paste `/rename <slug>`.

This step is best-effort and never blocks vetting: if `$CLAUDE_CODE_SESSION_ID`
is unset or the transcript file isn't found, proceed — but do NOT skip silently.
Carry the miss into the Step 5 report as `label not written: <reason> (searched
<roots>)`, which is the line the snippet prints. A silent skip is what hid the
config-dir miss above for as long as it lasted.

### Step 2 — Vet the plan

Invoke `/vet-plan` via the **Skill tool**, passing the resolved plan path as the
argument:

```
Skill: vet-plan
Args: <resolved plan path>
```

**Effort and ultracode for every Agent call, Workflow agent or continuation
this chain spawns:** read `agent_playbook/spawn-effort-profiles`
(`/policy get agent_playbook spawn-effort-profiles`, in the tenant that owns
the repo) and apply it. This file sets no level.

Let `/vet-plan` run to completion — it audits the claims, edits the plan in
place, resolves open questions via its Decision policy, and stamps the plan
`Status: VETTED <date>` (and, under this chain, registers the `time_elapsed`
safety-net gate — **not** a `unit_ready` record gate; see the table below —
unless it took its §5.4 step 6 **hold-gate skip**, which registers neither, or
its **delivery skip**, which registers neither and makes no `→ vetted` transition,
or its step 6 **no-withdraw-door skip**, which registers no net because this
session could never withdraw it). Do
not short-circuit any of it. Its own step 0.2 reserve answers `renewed` against
Step 1.1's hold, so it never releases; whether the net got armed is what decides
Step 3's reserve hand-off.

**Collect its report; do not emit it.** `/vet-plan` Step 6 produces a complete,
standalone-looking report. Under this chain that report is an **intermediate
result**: hold it, and fold it into the single combined report at Step 5. Do NOT
render it as a finished deliverable here, and do NOT let it end the turn —
`/vet-plan` Step 6 has the matching instruction on its side.

The reason is mechanical, not stylistic. A finished-looking deliverable at the
midpoint is a **stop cue**: it reads as "the job is done", and the chain has been
observed to end right there with Steps 3-5 never reached (diagnosed 2026-07-28,
reproduced live). Nothing report-shaped may exist between the VETTED stamp and
the `Skill: implement-plan` call — removing that mid-chain terminal beat is the
point, so do not reintroduce it as a "quick summary of the vet" either.
(`/implement-plan` still emits its own report at the end of its run; the rule is
about the MIDPOINT, not a cap on output.)

**`/vet-plan` registers exactly ONE gate for a `/vet-imp` run — the net
(changed 2026-09-04) — or NONE when it takes its §5.4 step 6 hold-gate skip,
its step 6 no-withdraw-door skip, or §5.4 delivery skip**
(the plan is held behind a live trigger gate that already dispatches back to
it; see Step 3's VETTED-HELD arm; or, under the delivery skip, the plan landed
mid-vet and Step 3's arm-1 read routes to closeout; or, under the no-withdraw-door
skip, this session holds no withdraw door, so a net would be a
guaranteed redundant spawn). If this chain drops after vetting, coord dispatches a
fresh visible session to implement the plan instead of leaving it stranded —
**except under the no-withdraw-door skip**, where no net exists: a chain that
drops then is recovered only by `/vet-imp-sweep` finding the `VETTED` stamp, and
the vet report says `NO NET (no withdraw door: …)` so the gap is visible.

| Gate | `phase_name` | Predicate | Continuation | Registered under `/vet-imp`? |
|---|---|---|---|---|
| **Record** | the plan title, or `"vet→implement handoff"` | `unit_ready` `{work_unit_id, ready_status}` | **NEVER** — unconditional | **NO — standalone `/vet-plan` only** |
| **Net** | `"vet→implement safety net"` | `time_elapsed` `{duration_secs: 1800}` | the dispatching `continuation_spawn`, **carrying a brief** | **YES — always**, except under `/vet-plan` §5.4's delivery skip, step 6's hold-gate skip or step 6's no-withdraw-door skip |

> **The net's continuation carries a brief; `/vet-plan` §5.4 shows the shape in
> step 5 and step 6 registers it.** The session coord dispatches has never read the plan and does
> not know this chain existed: without a brief it gets
> `run /implement-plan <path>` and only what coord adds itself. This is the
> untagged `continuation_spawn` shape, which has no `hint` field, so the brief
> is appended to `initial_prompt` after
> a blank line — byte-identical to what coord builds from a typed `hint`, less
> the closing `/unattended` line coord adds only to a typed `run_skill`.
> Canonical: `_gate-registration` → "The brief — a continuation with no `hint`
> is a fresh agent with no context" — keep copies in sync.

> ⚠️ **Why the record gate is not registered under this chain.** Its predicate
> holds only while the unit is at its vetted status with no unmuted sibling
> open. The net above is registered on the same `work_unit_id` seconds later
> and pins it `Open`; `/implement-plan` Step 0.5 then transitions the unit to
> `in_progress` **before** it withdraws that net — so the window in which the record
> gate could clear is closed by this chain's own next step, and the gate fails
> **OPEN** with no alert until the 7-day stale sweep. Measured 2026-09-04 over
> 26 work units: **6 of 25 `unit_ready` gates (24%) ended unclearable**; the rest
> survived only by winning a several-second race against the sweep. Under
> `/vet-imp` the gate advertises dispatchable work to a chain already doing it,
> so it has no consumer — dropping it removes the coin flip and costs nothing.
> Plan: `2026-09-04-vet-imp-leaks-an-unclearable-unit-ready-gate-every-run`.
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

> ⚠️ **Do not "simplify" this back into one gate with a continuation on
> `unit_ready`. That configuration cannot work, and coord now refuses it at the
> door.** `/vet-plan` §5.4 mandates transitioning the unit to `vetted`
> *before* registering the record gate keyed on `vetted`, and
> `ready_verdict` is a bare `status != ready_status` compare — so
> `status == ready_status` **by construction** and a freshly-upserted unit has no
> open siblings. `Cleared` is the only reachable verdict from the first
> evaluation onward, and the 10 s `run_gate_sweep` clears it and consumes the
> continuation within ONE tick. Measured 2026-08-26 (gate `87e8e72b`):
> dispatched, `consumed_outcome: "spawned"` 509 ms later, while
> `/implement-plan`'s cancel arrived minutes afterwards to a
> `409 already_consumed` — a redundant terminal on **every completed run**, not a
> residual. Coord now answers such a registration with the
> `continuation_dropped_born_cleared` steer: the gate is created, the
> continuation is silently **not armed**, and the chain has no net at all.
>
> Reproduced live 2026-09-02 in a `/vet-imp` run on a machine whose
> `.claude` checkout was **45 commits behind `origin/main`** and so loaded the
> pre-2026-08-30 `/vet-plan`: the record gate came back
> `continuation_dropped_born_cleared`, and the run finished with no net armed.
> Staleness is the delivery risk here — this fix cannot help a session reading an
> old checkout, so a `git status` in the checkout that supplies this session's
> `.claude/` is worth a glance when a documented mechanism does not behave as written.

The net's window is genuinely unsatisfied for its whole 30 minutes, which is the
property `unit_ready` could not provide: it is false the instant it is armed and
becomes true only if nobody picks the plan up.

`/implement-plan` Step 0.5 retires the net when it stamps IN PROGRESS (as do
Step 0.45 (d), when it holds the plan behind a live peer, and Step 0.47's
step 6, once the repo-intake cap holds the plan and a usable hold gate carries
its re-run) — by
**withdrawing** the `"vet→implement safety net"` gate specifically:
`coord_withdraw_gate {gate_id, reason}`, or its HTTP twin, the bare device-authed
`POST $COORD_HTTP_URL/coord/gates/<gate_id>/withdraw` `{reason}` (no `/agent/`
infix exists for withdraw), with reason
`safety net retired: implementation taken over by session <id>` (Step 0.45 (d)
uses `safety net retired: plan held behind <owner/repo#n>`; Step 0.47's step 6
uses `safety net retired: plan held by the repo-intake cap`, then each held repo
and its hold gate). One call sets
the terminal, non-clear, non-paging `withdrawn` verdict, cancels a
dispatched-but-unconsumed continuation itself, and takes the row out of the open
set (`withdraw_gate_core`, qontinui-coord `gates.rs:9131`). It replaced *cancel,
then mute* on 2026-09-27: for `open_sibling_gates` and `all_unit_gates_cleared`
the two are identical, but a muted gate stays `open` and the sweep skips it, so
it never clears — **mute is for noise, not retirement** (plan
`2026-09-27-gate-backlog-is-unretired-gates-not-slow-spawns`). The pre-dispatch
cancel (`coord_cancel_continuation {gate_id, reason}`, or the REST twin
`POST $COORD_HTTP_URL/coord/gates/<gate_id>/agent/continuation-cancel`) may
precede the withdraw as a race optimisation; and when the withdraw answers
`NotRegistrant` (not the registrant — MCP error or HTTP 403; causes: `_gate-registration` → "Continuation cancel + refresh", point 2) Step 0.5 falls back to that
cancel alone — never a mute, since a cancelled net still clears on its own
predicate, dispatching nothing — and names the gate id in its closeout. At that
stamp the
**expected** row state is `continuation_spawn != null ∧ dispatched_at == null`
— pre-dispatch and armed, which is precisely what a 30-minute window exists to
produce; a withdrawn gate never clears, so it never dispatches. A consumed
continuation (the optional cancel's `409 already_consumed`) now means the chain
took **longer than the window** to reach Step 0.5, not that the race is
unwinnable; the withdraw still follows, and the residual is then a **visible**
redundant terminal that should stand down at
`/implement-plan` Step 0.45 / Step 0.6 — never a silent strand.

This is a **backstop, not a licence to stop here**: a stalled chain that gets
rescued by coord still burns a session and delays the work.

### Step 3 — Gate: confirm the plan is actually VETTED

After `/vet-plan` returns, re-read the top of the plan file and confirm its
status block now reads `Status: VETTED`. `Status: VETTED (self)` passes this
gate too: it is `/vet-plan`'s stamp for a vet whose fresh-context reviewer
could not be spawned. It is still VETTED, only without independence, so proceed
and carry the qualifier forward. This gate exists because the two
states that legitimately stop the lifecycle must stop it here too:

- **`/vet-plan` aborted** because the existing block was `SHIPPED` /
  `SUPERSEDED` / `OBSOLETE` (its Step 0.25 stops on a closed plan BEFORE editing
  it — the §5 paragraph that also states the rule runs too late to refuse
  anything), because the
  block read `IN PROGRESS` and its conditional guard refused (the work has
  landed, or a live peer holds it — see `/vet-plan`'s
  "`IN PROGRESS` is CONDITIONALLY overwritable"), because its own §0.25
  delivery read landed on
  **arm 1** — `shipped: true` ∧ `evidence_complete: true` with the phase axis
  corroborating it, the arm all three readers carry — and routed to closeout
  instead of vetting, or because it judged the plan's **overall
  architectural direction wrong** and surfaced that instead of editing. In any of
  those cases do NOT proceed to implement — relay the vet skill's reason to the
  user and stop.
- **The work has ALREADY LANDED.** Independently of the stamp, read the derived
  delivery before proceeding:
  `coord_work_unit_list_citations(<plan-stem>) -> .delivery`. **STOP** and
  route to closeout — do not implement — only when EVERY one of these seven
  holds:

  1. `shipped: true`
  2. `evidence_complete: true`
  3. no top-level `merged_degraded_reason`
  4. `phases_declared` is **not `null`**
  5. `phases_remaining == []` — the LITERAL empty list, never `null`
  6. that `[]` is **corroborated by the same response** (the corroboration rule
     below: a non-empty `phases_declared_indices`, and either
     `phases_complete_scope` the literal `true` or every declared index covered
     by `phases_delivered` or by a resolved `phases_attested` entry, with at
     least one declared index in `phases_delivered`)
  7. `evidence_gaps` carries no `NO PHASE ATTRIBUTION` entry

  **Before routing to closeout, retire this run's net.** If Step 2's `/vet-plan`
  registered a `vet→implement safety net` (its §5.4 step 6) that is still OPEN —
  its `gate_id` is in `/vet-plan`'s step-6 report and step-8 read-back row
  (`phase_name` `vet→implement safety net`), or read
  `coord_gate_list {work_unit_id, open_only: true}` — withdraw it — `coord_withdraw_gate {gate_id, reason}`, or the bare
  device-authed `POST $COORD_HTTP_URL/coord/gates/<gate_id>/withdraw {reason}`;
  on `NotRegistrant`, cancel only and never mute, exactly as `/implement-plan` Step 0.5 —
  and name its `gate_id` in full in the Step 5 report. Left armed, it
  dispatches an implement session onto delivered work in 30 minutes; nothing
  else on this path retires it.

  Short of all seven it is a fall-through, not a stop. Read the response
  through `/vet-plan`'s arm table in its stated order — **4, 3, 2, 1, 5, then
  6** — with these seven as arm 1 here (a NON-EMPTY `phases_remaining` beside
  `shipped: true` is `/vet-plan`'s one non-inconclusive arm-6 sub-case: the
  implement case below), so the UNKNOWN arms 3 and 2 are ruled out
  before the closeout STOP of arm 1 is taken. An `IN PROGRESS` stamp is not
  re-decided here: `/vet-plan` Step 0.25 already applied its
  "`IN PROGRESS` is CONDITIONALLY overwritable" section, including its
  **unidentified default**
  (an `IN PROGRESS` stamp with no session marker, or one that cannot be
  positively attributed at all, is a STOP, not an overwrite; a marker naming a
  probed-dead peer is case 2, adopt; a probed-dead peer that left pushed work
  is case 2c, adopt by route-around; or the hold gate's own continuation is
  case 2b, adopt), before it rewrote the stamp.

  **Conjunct 3 is carried explicitly even though that arm order already
  enforces it** — `/vet-plan`'s arm 3 pre-empts arm 1 on a
  `merged_degraded_reason` *"whatever `delivery` says"* — so that the seven
  read correctly on their own, without the arm table beside them. On today's
  code it is redundant with conjunct 2 (the degraded probe pushes its gap before
  `evidence_complete = evidence_gaps.is_empty()` is computed, from the same
  `merged_predicate_degraded_by` that fills the envelope field), but `/vet-plan`'s
  own arm-3 text asserts the DECOUPLED reading — the field is *"present even when
  the verdict could not be derived at all"* — and on that reading a reader
  applying the other six without the arm table would STOP where `/vet-plan` answers
  UNKNOWN. Naming it keeps the list safe to read on its own.

  `phases_remaining: null` is UNKNOWN on
  the phase axis, DISTINCT from `[]`: it falls through to the stamp arms, and you
  say so plainly in the Step 5 report. Test
  `null` BEFORE you test emptiness — a truthiness or emptiness test reads `null`
  as falsy-empty and reproduces the exact false STOP plan
  `2026-09-18-coord-fabricates-a-phase-declaration-and-silences-its-own-gap`
  exists to prevent, so do not "simplify" the three-way read back to two.

  Treat `evidence_complete: false`, or a top-level
  `merged_degraded_reason`, as **UNKNOWN rather than "undelivered"**, and a
  `no work-unit with that slug` error as *not-found* (say so; proceed) — **but
  only for the tenant the read answered for.** The read is tenant-scoped, and on
  a device bound to several tenants the session's credential resolves the DEFAULT
  binding while the unit may sit under any bound tenant, so first run
  `bash <workspace-root>/qontinui-claude-config/scripts/recon-tenant.sh <owner/repo>...` (every one of the plan's Repo(s))
  from the same cwd whose `.mcp.json` serves this session's coord tools, and
  record every tenant consulted beside the verdict. Under `MATCH` read the one
  answer as written. Under `MULTI` re-issue this delivery read in EVERY listed
  tenant (each printed `bearer <tenant>=<path>`,
  `POST https://coord.qontinui.io/mcp`, `-H "@<path>"`), classify each answer
  by its RESPONSE SHAPE with `/vet-plan` §0.25's shape table (a not-found body
  or a clean arm-5 body is `clear`; a body meeting all seven conjuncts — `shipped: true` ∧ `evidence_complete: true` ∧ no top-level `merged_degraded_reason` ∧ `phases_declared` not `null` ∧ `phases_remaining` the LITERAL `[]` ∧ that `[]` corroborated by the same response (a non-empty `phases_declared_indices`, and either `phases_complete_scope` the literal `true` or every declared index in `phases_delivered` or in a resolved `phases_attested` entry, with at least one declared index in `phases_delivered`) ∧ no `NO PHASE ATTRIBUTION` gap — is `found`; any body carrying a top-level
  `merged_degraded_reason` is `unknown` whatever else it says; anything else or no answer is `unknown` — by shape, not by the arm
  rows, whose recon conjunct applies only to the folded result), and fold with
  `recon-tenant.sh --union --tenants <…> --set <h>`. `FOUND` is the closeout STOP above, and it wins over
  any UNKNOWN; `CLEAR` means proceed; `UNKNOWN` is arm 6. A clean "not
  delivered" from the session's tenant alone is not a clean "not delivered"
  while another bound tenant may hold the `shipped` unit. Until every tenant has
  answered — and under recon `UNKNOWN` — a not-found or a single-tenant "not
  delivered" is `/vet-plan`'s **arm 6 (UNKNOWN), never "the unit does not
  exist"**. Arm 6 gives this delivery read NO permission to proceed and is not
  evidence either way: fall through to the stamp arms only, and say in the
  Step 5 report that the delivery read was inconclusive across tenants, naming
  each tenant that could not be read (or that the tenant set itself could not
  be established). Delete the bearers afterwards (`rm -rf`
  the directory the printed bearer paths sit in — recon-tenant.sh's own per-run
  directory). Even a `CLEAR` across
  every listed tenant cannot see a peer writing under a tenant this device is NOT
  bound to, so it is never adoption evidence.
  A `DELIVERY CANDIDATE UNCONFIRMED` or `BODY CLAIMS DELIVERY UNCITED` gap
  names its own repair — apply `/vet-plan` §0.25 arm 2's action for it, then
  re-read `delivery` and classify again from the top.
  **Everything else is UNKNOWN too — that is the DEFAULT, not a gap.** Any other
  error (coord's `citation surface unavailable for work-unit …`, whose own text
  says it is NOT "this unit has no citations"; its generic
  `citation list failed: …`), any unparseable or non-2xx body, a
  `citations_error` / `delivery_error` key, an absent `delivery`, or the tool
  masked / absent / on a dead transport (`"Command failed with no output"`) must
  never be read as "not delivered". **On any UNKNOWN, do not treat the delivery
  read as evidence in either direction**: run **`/coord-revive`** if the
  transport is dead and re-issue over the live door; if it still cannot be
  answered, say so plainly in the Step 5 report and let the stamp arms decide.
  Never let an unanswerable read silently license implementing. This mirrors
  `/vet-plan`'s arm 6 — keep the two in sync — and the STOP rule above must stay
  in sync with `/vet-plan` §0.25 arm 1 and `/implement-plan` Step 0.5's
  `IN PROGRESS` rule, which are the same contract read twice more.

  > ⚠️ **The corroboration rule — what entitles a literal `[]` to stop.** The
  > literal `[]` may stop **only when the same response corroborates it**:
  > `phases_declared_indices` is non-empty, and **either**
  > `phases_complete_scope` is the literal `true` **or** `phases_delivered` names at least one declared index and
  > every declared index is **covered** — it appears in `phases_delivered`,
  > **or** it appears in `phases_attested` **and** `phase_attestations` carries
  > an entry with that `phase_index` whose `resolution` is `"resolved"`. When
  > `phases_complete_scope` is not `true`,
  > `phases_declared_indices` is non-empty and that union does not cover it,
  > `[]` contradicts its own neighbours — coord is claiming nothing remains while
  > neither a landed attribution nor a live attestation covers every declared
  > phase — so read
  > it as UNKNOWN and fall through. An EMPTY `phases_declared_indices` is not
  > corroboration either: there is nothing for the `[]` to be the answer to, so
  > that is UNKNOWN as well — and so is a `null` one, which is how a coord build
  > carrying the coord-fix plan's Phase 3 spells a declaration it could not
  > establish (the coord-fix plan is `2026-09-18-coord-fabricates-a-phase-declaration-and-silences-its-own-gap`
  > throughout this arm — not the plan you are running).
  >
  > **The attested arm, and its bounds — the same rule as `/vet-plan` §0.25.** A
  > phase whose output is not a PR (an evidence record, a measurement, a
  > decision) is closed by a phase attestation, and coord serves it as
  > `phases_attested` beside `phase_attestations` (only `resolution:
  > "resolved"` rows reach the former). coord unions it into `phases_remaining`
  > and `shipped`, and served policy `finished-criteria` counts an attested phase
  > as finished — so a PR-only test left such a plan at UNKNOWN forever (coord
  > finding `426553fc`). An index without a matching `resolved` row, a
  > `retracted` / `vanished` / `unreadable` row with no `resolved` row beside it
  > for that index, a missing or malformed `phase_attestations`, an attested index outside the declaration, or a coord
  > serving no `phases_attested` at all, contributes NOTHING — the phase stays
  > uncovered, which is UNKNOWN, never permission. At least one DECLARED index
  > must appear in `phases_delivered`, so a stop never rests on attestations
  > alone — and it must be a declared one, because coord does not clip
  > `phases_delivered` to the declaration: a PR scoped to an undeclared phase
  > (an off-by-one between 0- and 1-based numbering) leaves it non-empty while no
  > declared phase has a landed PR. Erring that way is a false negative that
  > falls through to the stamp arms, which still guard. `PHASE
  > ATTESTED WITHOUT A PR` in `evidence_gaps` is a disclosure, not a blocker —
  > conjunct 7 names `NO PHASE ATTRIBUTION` only.
  >
  > **`phases_complete_scope: true` satisfies the coverage half by itself** (a
  > non-empty `phases_declared_indices` is still required). coord (qontinui-coord#3873,
  > landed in `fa8e64d8b`) serves it `true` only when a LANDED, non-document citation's `Plan:`
  > marker declared `delivers: complete` — a landed PR attributed the whole
  > plan, so the stop still rests on a PR, not on attestations. Its residue —
  > an author over-declaring `complete` — is the same trust as a wrongly scoped
  > `phases:` marker, and the "bound, not a proof" paragraph below covers it.
  > Only the literal `true` counts: a coord serving no `phases_complete_scope`
  > (one predating that field) keeps the stricter reading above, so an ABSENT
  > field is never read as `true`.
  >
  > **This test is deliberately BUILD-INDEPENDENT, and that is why it is the
  > test.** `phases_declared_indices` and `phases_delivered` are already served
  > beside `phases_remaining` by the coord build running today, so the rule needs
  > no deployment tell (the attested arm is additive: a build serving no
  > `phases_attested` reduces the union to `phases_delivered`, the old, stricter
  > answer; the complete-scope branch is additive too: on a coord serving no
  > `phases_complete_scope` it never fires and the test reduces to its prior
  > reading) — no version probe, no "has the nullable contract reached
  > this tenant yet" question you would have to answer before you could read the
  > field at all. It returns the same verdict on a PRE-contract coord (which
  > spells every non-established state `[]`) and on a post-contract one (which
  > spells them `null`), because on both it is the neighbours that decide.
  > Verified against the measured shape: a live read of the work unit for plan
  > `2026-09-18-coord-fabricates-a-phase-declaration-and-silences-its-own-gap`
  > on 2026-09-18 returned `phases_declared: 5`,
  > `phases_declared_indices: [1,2,3,4,5]`, `phases_delivered: []` and
  > `phases_remaining: []` — declared indices non-empty, delivered covering none
  > of them, so the `[]` is UNCORROBORATED and there is **no stop**. That is the
  > correct outcome on either build. **What that example does and does not
  > show:** the same read also returned `shipped: false`, so conjunct 1 had
  > already ruled out a stop — it shows how the fields look, not that
  > corroboration decided it. (On a build carrying the coord-fix plan's Phase 3
  > the same unit reads `phases_remaining: null`, not `[]`; the verdict is the
  > same, the spelling is not.)
  >
  > **What the rule costs — stated so you do not "fix" it.** A genuinely
  > complete unit whose completeness was asserted some OTHER way fails
  > corroboration and falls through to the stamp arms instead of stopping. (A
  > phase closed by a resolved attestation is no longer one of those ways, and
  > nor is a landed citation declaring `complete`, which `phases_complete_scope`
  > now carries.)
  > **One spelling remains:** landed citations carrying **no phase scope at
  > all**, which leaves `phases_delivered` empty. For a declaration of two or
  > more phases that spelling costs nothing new — coord raises the
  > `NO PHASE ATTRIBUTION` gap there and the gap conjunct already blocked the
  > stop. It bites on a **single-phase declaration**, where that gap is
  > withheld on the build serving today (coord's Gap-5 arm requires
  > `d.len() > 1` until the coord-fix plan's Phase 2) and the stop therefore
  > used to fire: that is likely a large share of genuinely-complete one-phase plans on today's
  > fleet, not an edge case. It is a FALSE NEGATIVE, and it is **not free** —
  > say what actually catches it. The stamp arms do not read `origin/main`: in
  > `/vet-plan` they read the status block captured from disk at §0.25 item 1,
  > and here the stamp is the `VETTED` this chain's own Step 2 just wrote. A
  > `SHIPPED`, `SUPERSEDED` or `OBSOLETE` stamp, or a foreign `IN PROGRESS`
  > whose session left PRs (unless `/vet-plan` case 2b adopts it — the stamp
  > is gate-delegated and this run is that hold gate's continuation — or case
  > 2c adopts a verified-dead owner's pushed work by route-around),
  > still stops at `/vet-plan`'s pre-edit capture; a
  > complete plan still stamped `VETTED` or `DRAFT` (or legacy `PARTIAL` /
  > `NOT STARTED`) is re-vetted and re-implemented, and the only remaining MECHANICAL
  > guard is `/implement-plan` Step 0.45 check 2 — a `git log origin/main -20`
  > grep that misses anything older — though `/vet-plan` §2's claim verification
  > may also notice the plan's premises are already met. That cost
  > is accepted because a false STOP is worse — it abandons live work on a read
  > where every field looked healthy, with no guard after it at all. Do not trade
  > that protection away to buy back the false negative.

  > ⚠️ **`shipped: true` with a NON-EMPTY `phases_remaining` is NOT a stop — it
  > is the single most valuable row this read can return.** coord is saying: at
  > least one cited PR landed, and these declared phases have no landed
  > evidence. IMPLEMENT THOSE PHASES. *(Plan
  > `2026-09-13-coord-delivery-cannot-express-partial-delivery`, Phases 3 and 5.)*
  >
  > `shipped` has never meant *"all phases done"* — it is *"≥1 cited PR landed ∧
  > none blocking"*, narrowed by coord's phase gate only when a landed citation
  > carries a phase attribution on a declaration of two or more phases — so a
  > genuine Phase-1 PR carrying no phase scope on a six-phase plan derives it and
  > the remaining five are never dispatched again. Measured 2026-09-15: **295
  > units** read `shipped` against a non-terminal `origin/main` stamp, **277**
  > with stated or structural residue. `phases_remaining` is the field that makes
  > that condition readable instead of inferrable from prose.
  >
  > **An empty `phases_remaining` is not proof of completeness, and `null` is
  > not empty.** The field is empty in four different situations and only one of
  > them is "everything landed": the unit declares no phase list, a declaration
  > exists but coord could not parse it, **no landed citation carries a phase
  > attribution at all**, or coverage really is total. That fourth situation has
  > two spellings and both count as total — every declared index carries a
  > landed attribution, or **a single landed citation declared `complete`**,
  > which satisfies coord's coverage gate whatever the declared count is. The
  > corroboration rule above is what separates them: the first spelling
  > corroborates through `phases_delivered`, the `complete` spelling through
  > `phases_complete_scope: true` (absent on an older coord, where it falls
  > through to the stamp arms). Under the nullable contract *(plan
  > `2026-09-18-coord-fabricates-a-phase-declaration-and-silences-its-own-gap`,
  > Phase 3)* the first three render **`null`** — coord could not establish the
  > phase axis — and only the fourth renders **`[]`**: coord looked and nothing
  > remains.
  >
  > **Two fields, not one, and the names are close enough to mislead.**
  > `phases_declared` is a **count** (`Option<usize>` — `null` exactly when coord
  > never knew the plan's phase shape). The declared INDICES are a separate
  > field, `phases_declared_indices`, and `phases_delivered` is the attributed
  > union. So wherever this page says `phases_declared: null`, it is the COUNT that is null — do
  > not go looking for a list under that name.
  >
  > The third situation is the common case today, and coord discloses it —
  > `evidence_gaps` then carries a `NO PHASE ATTRIBUTION` entry. On the build
  > serving today that disclosure is **withheld when the declaration has length
  > 1**; the coord-fix plan's Phase 2 makes it unconditional, so do not read the
  > conjunct as already-guaranteed cover. The SECOND situation — a declaration
  > coord could not parse — has **no named gap on the build serving today**; a
  > build carrying the coord-fix plan's Phase 5 names it (`UNREADABLE PHASE
  > DECLARATION`, and `NO PHASE DECLARATION` for the first situation). The rule
  > never keys on either name, so it gives the same verdict whichever build
  > answers — do not add a conjunct that tests for them.
  >
  > On the serving build that second situation reads `phases_declared: null`
  > beside `phases_remaining: []`; after the coord-fix plan's Phase 3 it reads
  > `phases_remaining: null` and the `null` test catches it too. Conjunct 4
  > (`phases_declared` is not `null`) is **implied by conjunct 6 on both
  > builds**: a null count comes with an EMPTY `phases_declared_indices` today
  > (coord renders the indices with `.unwrap_or_default()` off the same
  > `Option`) and a `null` one after Phase 3, and corroboration refuses both. It
  > is kept as a NAMED restatement of the state, not because anything depends on
  > it alone; `/vet-plan`'s arm 1 omits it for exactly that subsumption reason.
  >
  > What neither catches is a declaration coord MIS-parsed through the
  > positional fallback, so `1..=len` is fabricated. **On the build serving
  > today** that is any list whose every index is UNREADABLE, which is not the
  > same as unnumbered: the key may be absent, or PRESENT and rejected
  > (`from_metadata`'s `>= 1` filter rejects `0`, and a string, a negative or an
  > overflow is rejected too) — so do not rule the fallback out just because you
  > can see an `index` key. For a single-entry list (the `cf9ae0b2` shape) it
  > renders a non-null `phases_declared: 1` / `phases_declared_indices: [1]`
  > and only corroboration catches it; for two or more entries the
  > `NO PHASE ATTRIBUTION` gap also fires when nothing is attributed. **On a build carrying the coord-fix plan's
  > Phases 1, 3 and 5**, index 0 is read as `0` and a present-but-rejected index
  > is UNKNOWN (rendered `null`), so the fallback survives only for a list with
  > NO `index` key at all — and that build names it:
  > `phases_declaration_provenance: "positional"`.
  >
  > **Check the GAP LIST itself, never the `evidence_complete` flag.**
  > `evidence_complete` is computed BEFORE the phase gap is appended
  > (`evidence_complete = evidence_gaps.is_empty()`, and only then is the gap
  > pushed), deliberately, so that a phase gap discloses without dropping the
  > flag. `evidence_complete: true` beside a NON-EMPTY `evidence_gaps` is
  > therefore reachable BY DESIGN — and both the identity `/vet-plan` states and
  > the serving build's coord docstring (*"Empty iff `evidence_complete`"*;
  > a build carrying the coord-fix plan says "NOT 'empty iff'") describe the
  > pre-push moment, not the object in front of you. A reader who trusts either
  > one will "simplify away" the gap conjunct. Read the list.
  >
  > Why the gap tell alone was not enough, and why `null` had to be distinct: on
  > unit `cf9ae0b2` a single-entry `[{"index":0}]` declaration was parsed as a
  > phantom `{1}`, the `len == 1` exemption silenced the `NO PHASE
  > ATTRIBUTION` gap, and `phases_remaining: []` rendered *"nothing remains"* on
  > a plan with four phases outstanding — every field of this arm read healthy
  > and it STOPped a live chain. A defence keyed on a gap that the defect itself
  > suppresses is not a defence; that is why the stop now turns on the
  > corroboration rule, which the defect cannot fabricate **from silence**.
  >
  > **Bound that claim there, because corroboration is not proof.** It tests
  > coord's own numbers against each other, not the declaration against the
  > plan, so a declaration that is wrong *and* covered still corroborates.
  > Constructible today: the same phantom `{1}` plus one landed citation whose
  > marker carries `phases: 1` gives `phases_declared_indices: [1]` ⊆
  > `phases_delivered: [1]`, `phases_remaining: []` and no gap — **corroborated,
  > and it STOPs**, on a plan with phases outstanding. An attestation on a
  > wrong-but-declared index corroborates the same way (the attest door requires
  > `phase_index` to be one of `phases_declared_indices`). Same shape for any
  > thinly-parsed multi-phase plan whose single landed PR cites the one index
  > that was parsed. It is rare today only because phase attribution is rare,
  > and the direction of travel is to make attribution common. That residue is
  > not closed by any single phase, and not by this arm. The coord-fix plan's
  > **Phase 1** closes only the present-but-rejected-index arm of the positional
  > fallback (`[{"index":0}]` then reads `[0]`, and an unreadable index reads
  > `null`). A thin but CORRECTLY numbered parse — the runner writing one entry
  > for a five-phase plan, split to plan
  > `2026-09-19-runner-detect-phases-misses-plans-that-list-phases-in-a-table-or-prose`
  > — corroborates the same way, and coord cannot detect it at all: after Phase 1
  > a `{0}` declaration beside one landed `phases: 0` citation STOPs just as the
  > phantom `{1}` did.
  >
  > One last consequence for how you READ the field: never collapse `null` and
  > `[]` when serialising the read. A `jq` `// []` default or a Python `or []`
  > does exactly that, and re-arms the false STOP.

  > **This arm exists because Step 3 cannot catch the class on its own.** Step 3
  > re-reads a stamp that **this chain's own Step 2 just wrote**, so the gate is
  > self-satisfying by construction: whatever `/vet-plan` stamped, Step 3 confirms.
  > Worse, the overwrite is not merely a missed guard — it **destroys the evidence
  > the downstream guard reads**. `/implement-plan` Step 0.45 check 1 surfaces a
  > foreign `IN PROGRESS` stamp to the operator, so a standalone
  > `/implement-plan` would at least have paused there; under `/vet-imp` it
  > cannot, because the stamp is `VETTED` by the time Step 0.45 looks. Do not
  > over-credit that check even when it does run: it offers a **Proceed anyway**
  > option rather than stopping. The delivery read is the only signal in this
  > chain that no earlier step can overwrite.

- **The stamp is missing** for any other reason. Do not implement an unvetted
  plan; report what `/vet-plan` actually produced and stop.
- **The plan is VETTED but HELD — `/vet-plan` took §5.4 step 6's hold-gate
  skip.** The fresh stamp defers every remaining phase behind a named gate that
  is open and armed to come back to this plan. There is nothing to implement,
  and the plan's own text forbids implementing it. So do **not** invoke
  `/implement-plan`: go to Step 5 and report the chain as **VETTED-HELD**,
  quoting the hold `gate_id`, its verdict and `will_dispatch` as `/vet-plan`
  read them. This is the one VETTED outcome that ends the chain here, and it is
  a stand-down, not a stall. Only the hold-gate skip `/vet-plan` actually
  reported qualifies — never your own reading that the work "looks deferred".
  The Backstop hook below may block once because the stamp still reads
  `VETTED`; answer it with this reason in one line.

If the status block reads `VETTED` and the plan is not held (above), proceed to
Step 4. A defect count > 0 in the
VETTED summary is **not** a blocker — `/vet-plan` auto-fixes what it can and only
surfaces genuine product/scope calls; those are reported, not gating.

**Then hand the plan reserve to the implement half — when, and only when, a net
is armed to rescue it.** Run this when all three hold:

1. the stamp passed every arm above and Step 4 is next;
2. `/vet-plan`'s step-8 read-back shows an armed `vet→implement safety net`
   row with a `gate_id` — not the hold-gate, delivery or no-withdraw-door skip,
   which arm no net;
3. Step 1.1 returned `granted` / `claimed`, so this chain is the acquirer. On
   `renewed` the reserve was never this chain's to hand.

```bash
bash <workspace-root>/qontinui-claude-config/scripts/plan-reserve-release.sh release \
  --stem "<plan-stem>" --repo "<owner/name>" --reason "handed to implement half / vet→implement net armed"
```

**Exit 7 (`RELEASE_WITHHELD`) here has its own arm.** This release runs before
any implement→ship net can exist, so a `RELEASE_WITHHELD unknown` (no named id:
the gate read could not be made) is re-run AT ONCE with
`--release-with-unretired-net`, and reported as such. Withholding here would keep
the reserve and make the vet→implement net's rescue meet `held` again, the
stall the hand-off exists to prevent. A `RELEASE_WITHHELD <id>` naming a net
withholds as normal: some earlier run left an implement→ship net open, so name
it and resolve it before the hand-off.

Run the release ALONE, read its final line, and only then decide on the `stop`
(below) — never put the two in one call, because on exit 2 or 64 the loop must
keep running.

Then record `RESERVE_HANDED_OFF`, and keep the release's final verdict line for
the Step 5 report. Why: the net exists for a chain that stalls between here and
`/implement-plan` Step 0.5. If this chain still holds the reserve when it fires,
the `/implement-plan` it dispatches is a different session, so its Step 0.48
answers `held` and stands down — the rescue loses to the very stall it was armed
for (plan
`2026-11-13-a-vet-imp-plan-reserve-outlives-its-chain-so-its-own-safety-net-implementer-cannot-start`;
findings `edf9e0c2` and `22b15e55`). Released here, the reserve goes to whoever
acquires next. Normally that is this session's own Step 4, whose Step 0.48
answers `granted`. If the chain stalls, the net's rescue takes it instead. A
peer `/vet-plan` or `/vet-imp-sweep` might also win; any later session then
reads `held`, so there is still one implementer.

`RELEASED` is the expected verdict. The door touches only `claim_terminal`
`implement→ship safety net` rows, and none exists yet. It leaves this
`time_elapsed` net armed (the release door's own test suite pins this, section 8), so
no `NET_*` line is expected; name any that appears. Any other verdict: name it
in the Step 5 report and branch on it per Step 1.1's release section.
**Decide the hand-off on the final line's `release=` field, never on the
verdict word, and let the implement half's Step 0.48 answer settle it.** The
script's exit is the first of 7, 3, 6, 5, 4 that applies, so a `NET_UNRETIRED`
(3) or `NET_FIRED` (6) line can sit on top of a release that never landed, and a
`RELEASE_WITHHELD` (7) line reads `release=withheld` (handled by the arm above).

- `release=released` or `release=not_held` (the lapse Step 1.1 describes; the
  chain holds nothing either way): record `RESERVE_HANDED_OFF`, then run
  `coord-claim-heartbeat.sh stop --ledger "$CLAIM_LEDGER"`.
- `UNKNOWN` (2) or a usage error (64): nothing was released AND the heartbeat
  row was not touched. Record nothing, skip the `stop`; Step 5 releases as
  before.
- Any other `release=` value (`unreachable`, `http_<code>`, `unreadable`): the
  release may or may not have landed. The door runs `drop_ledger_row` before
  `release_reserve`, so read the final line's `heartbeat=` field: normally
  `removed` (the row is gone and nothing renews the reserve now), but
  `no_ledger`, `no_heartbeat` or `rc_<n>` mean the row and loop may still be
  there. Do NOT run `stop` on this arm. Record `RESERVE_HANDOFF_UNKNOWN` and
  let Step 0.48 below decide; its `renewed` recovery is safe either way
  (`add` is an upsert and `start` respects a running loop).

**The implement half's Step 0.48 answer is the authority** on whether the
hand-off landed, because it is coord's own read of the key:

- `granted` / `claimed` — the reserve was free, so the hand-off landed.
  Promote `RESERVE_HANDOFF_UNKNOWN` to `RESERVE_HANDED_OFF`;
  `/implement-plan` now owns heartbeat and release.
- `renewed` — this chain still holds the reserve, so the hand-off did NOT land
  (whatever was recorded). `/implement-plan` skips its heartbeat and release on
  `renewed`, and the door removed this chain's heartbeat row, so nothing renews
  the key. Drop any hand-off record, re-`add` the row with `--ttl` set to that
  0.48 answer's `ttl_seconds`, `start` the loop, re-read `status` and require
  `LIVE` (Step 1.1's "Recover" bullet) BEFORE the implement half proceeds, and
  let Step 5 release.
- `held` by a DIFFERENT session — the reserve was free and someone else took
  it: the hand-off landed. Promote `RESERVE_HANDOFF_UNKNOWN` to
  `RESERVE_HANDED_OFF` and take Step 4's late-chain arm.

Either way the run goes straight on to Step 4. The release adds
no turn: release, then the Skill call, in this same turn, with no narration
between them.

The hand-off narrows the exposure, it does not close it: `/vet-plan` §5.4 arms
the 30-minute net before Step 3 ends, so a chain that parks between that arming
and this release still holds the reserve when the net fires, and that rescue
still meets `held`. Run this release as the first action after the checks above,
not after any further work. If a compaction or resume loses the recorded
`RESERVE_HANDED_OFF`, re-derive it from this release's verdict line (its
`release=` field). When that line cannot be found either, first establish
whether a hand-off was even possible: Step 1.1 returned `granted` / `claimed`
AND a `vet→implement safety net` row exists on the unit (`coord_gate_list`,
`open_only: false`). If either is false, no hand-off ever ran — the ledger row is
this chain's own Step 1.1 hold — and Step 5 releases it as usual. Only when both
hold is the hand-off UNKNOWN: apply Step 5's read-before-release rule rather than
releasing on a guess.

**Confirming VETTED and invoking `/implement-plan` happen in the SAME assistant
turn, with the Skill call last** — for every VETTED outcome except the
VETTED-HELD arm above, which goes to Step 5 in that same turn instead. Do not confirm the gate in one turn and plan to
invoke in the next — there is no next turn; the turn ends and the chain is dead.
If you have just written the words that confirm the stamp, the very next thing
you emit is the Step 4 Skill call, not a summary and not a hand-off sentence.

### Step 4 — Implement the vetted plan

Invoke `/implement-plan` via the **Skill tool**, passing the same resolved plan
path (plus any forwarded implement-only flags from `$ARGUMENTS`):

```
Skill: implement-plan
Args: <resolved plan path> [forwarded flags]
```

Args carries the path and flags only; chain state (a reserve handed off, a net
armed) is never passed as Args, because a hold gate copies Args into its
continuation and the state is stale by the time it resumes (`/implement-plan`
Step 0.47 step 3).

`/implement-plan` takes over from VETTED: it runs its own dependency gate,
concurrent-work reconnaissance, claim pre-flight, the IN PROGRESS stamp, the
phase agents, manual testing, commit, and the SHIPPED stamp. Because
Step 2 just stamped the plan VETTED in this same session, `/implement-plan`'s
Step 0.5 will see a fresh VETTED block and start cleanly — it will NOT warn that
the plan was never vetted.

**Who owns the reserve in this half depends on Step 3.** When Step 3 recorded
`RESERVE_HANDED_OFF`, `/implement-plan` Step 0.48's own acquire answers
`granted`. That makes `/implement-plan` the owner: it starts the heartbeat, arms
its implement→ship net on its own hold, and releases at its Step 6 item 5 or on
its stop paths. Without a hand-off it reads `renewed` and leaves all of that to
this chain, as before.

**The late-chain arm — a hand-off this chain arrives too late for.** A chain
that recorded `RESERVE_HANDED_OFF` and then parked past the net's 30 minutes
(a rate limit, say) can return to find `/implement-plan` Step 0.48 answering
`held` by a DIFFERENT session. That means the net's rescue, a sweep or a peer
took the plan in the window the hand-off opened, which is what the hand-off is
for. So stand down. Do NOT run Step 0.48's `AskUserQuestion` conflict flow and
never offer **Steal**. Report `implementation taken over by session
<current_holder_session>` (or the bare `holder` when no session is served), and
leave the vet→implement net alone: read its row (`coord_gate_list` on the unit,
`open_only: false`) and name it in the report. Consumed, or withdrawn by an
implementing holder at its Step 0.5, it is done. Still open and armed (the
holder is a peer `/vet-plan` or `/vet-imp-sweep`, or took the plan inside the
30-minute window), it stays as the backstop: if the holder implements, the
rescue meets its `held` and stands down; if the holder releases without
implementing, the rescue is what picks the plan up. `/implement-plan` ends there as a stand-down that wrote nothing:
it skips Steps 0.5–6.5, still runs its own Step 7 (`/unattended`), and then this
chain goes to Step 5, which has nothing to release. This arm needs the
recorded hand-off. A foreign `held` without one is still Step 0.48's STOP.

**Once `/implement-plan` returns with its PRs open and their branches pushed,
declare each PR worktree's hand-off** — `/unattended` Step 4.9's declaration
step, one call per worktree:
`bash <workspace-root>/qontinui-claude-config/scripts/worktree-handoff.sh --path <worktree> --pr <owner/repo#n>`.
It releases the worktree slot early (once coord's relief lands) and saves this
session's transcript to coord for a later fixer. Report its three output lines
in Step 5. In a subagent, declare only worktrees the subagent itself allocated.

### Step 5 — Final session name + report

First, derive the **final session name** by invoking the `/name` command via the
**Skill tool** (no arguments — let it auto-detect):

```
Skill: name
```

`/name` detects the open PRs this run just opened and returns a name of the form
`<pr-numbers> <descriptive words>` (e.g. `614,615 coord gate robustness`),
emitted as a ready-to-run `/rename <name>` line. This supersedes the provisional
plan-slug label from Step 1.5 — now that implementation has opened PRs, the
PR-numbered name is the better identifier.

Persist that name as the session title using the **same transcript-append
mechanic as Step 1.5** (substitute the name `/name` produced for `$slug` in that
bash block) — **unless you are a subagent**: then Step 1.5's subagent arm
applies here too, so write no title and carry the `/rename <name>` line in the
report for the parent. Same best-effort rules apply: if `$CLAUDE_CODE_SESSION_ID`
or the transcript file is missing, proceed and report `label not written:
<reason> (searched <roots>)`. If `/name` finds zero open PRs (e.g. the run
deferred to a gate without opening a PR), fall back to the Step 1.5 plan slug.

**Before writing a word of the summary, compute the chain's verdict.** When the
`/implement-plan` half opened PRs it also took the pre-PR-review arm for them
and recorded which one at `~/.qontinui/review-arm/<session-id>.json`, keyed on
the `AGENT_SESSION_ID` resolved once in Step 1.1 —
`${QONTINUI_AGENT_SESSION_ID:-${CLAUDE_CODE_SESSION_ID:-}}`, the same value in
both halves of the same harness session, which is the whole reason this half can
read back what the other one wrote. Look for it under that id:

```bash
ARM_FILE="$HOME/.qontinui/review-arm/${AGENT_SESSION_ID}.json"
```

**PRs opened and no `review-arm.json` under that id ⇒ the chain is INCOMPLETE,
and this command refuses to report it complete.** Open the summary with that
verdict instead of burying it: name the artifact path you looked for, the
session id you looked under, and the PRs that are therefore uncovered. An empty
`AGENT_SESSION_ID` is the same verdict and not an excuse — the implement half
writes nothing without one, so there is nothing to read back; say the id was
empty. An artifact that exists but covers none of the PRs this run opened is
INCOMPLETE for the ones it omits, and saying so is the point: an arm nobody can
name is the failure this gate exists for.

This is a **presence check on the hand-off, not a review**. Do not read the
registry, do not select an arm, do not write the artifact and do not review the
diff from here — `/implement-plan` owns all four, and a second copy of that
branch in this file is a second thing to diverge. Step 5 asserts only that the
artifact the other half was required to produce is there.

**Then corroborate it against the one signal the implementer did not write**
*(plan `2026-09-03-every-verification-signal-is-written-by-the-implementer`
Phase 3)*. Presence proves the review gate ran; it cannot prove the commit it
reviewed is the commit on the PR. coord's status card can, and it was written by
no session — or, when the card's head has moved past the reviewed one, it can
prove the PR differs from the reviewed commit only by recorded clean base-sync
steps (a merge of main pushed by coord's merge orchestrator, say), which is a
different and weaker claim. Run the same script `/implement-plan` Step 4.7 runs — it is one
implementation, invoked from two places, not a second copy of the check:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/review-arm-corroborate.sh --artifact "$ARM_FILE" --tree-root <a live worktree of the repo named like the reviewed checkout>
```

**Run it in the background.** Door calls and tree re-measures are serial, each bounded by `REVIEW_ARM_CORROBORATE_TIMEOUT` (default 600 s), so a run can take up to (N+1+T) × that budget (N PRs, the coverage call, T checkouts re-measured). Start it with the Bash tool's `run_in_background` (or watch it with Monitor) and read the verdict line when it exits — a foreground call under the tool's 120 s / 600 s timeout is killed with no verdict.

Branch on its exit code, exactly as Step 4.7 documents it:

- **`0` CORROBORATED** — every PR's coord `head_sha` equals the artifact's
  `reviewed_head_sha` — or differs from it only by **proven base-sync steps**
  (`head_relation: base_sync`: clean merges of the base branch, or empty
  commits, after the reviewed head, each recorded in `head_relation_steps`;
  counted by the verdict line's ` base_sync=K` token, which an all-equal-head
  run does not print) — the re-measured tree equals the artifact's
  `reviewed_tree` (or, on a `base_sync` row, advanced clean onto one of its
  proven steps from a tree recorded clean at the reviewed head), and the
  coverage read found no PR coord attributes to
  this session that `prs[]` omits. Say so, per PR — naming a `base_sync` row as
  such, never as "the reviewed commit is the commit on the PR" — **and quote the
  `coverage=` half of the verdict line as well.** The coverage read needs a
  session-scoped identity that a device-JWT session does not hold, so it
  routinely reads `coverage=UNKNOWN` on this fleet; that is reported beside the
  head verdict, never folded into it, and never written up as "coverage checked".
  A `base_sync` corroboration does **not** satisfy coord's `require_review`
  record: coord compares the `Coord-Reviewed-Head:` trailer with the PR's
  current head by equality, and this script does not rewrite the trailer.
- **`2` CONTRADICTION** — head drift (`contradiction_head_drift`, its
  `head_relation` naming the measured fault: `new_commit`, `conflicted_merge`,
  `evil_merge`, `foreign_merge` or `rewritten`), a **working
  tree that moved since the review measured it** (`contradiction_tree_moved` —
  the arm a commit-only identity is blind to, because an uncommitted edit moves
  no sha at all), or an uncovered PR. **The chain is
  INCOMPLETE**, the same verdict as a missing artifact, and for the same reason:
  a review whose subject is not the code on the PR is a review nobody can name.
  Quote the `corroboration[]` / `coverage` row that failed. A
  `contradiction_head_drift` also
  means the PR body's `Coord-Reviewed-Head:` line is stale — coord's
  `require_review` gate reads that line, not the artifact — so the re-review
  must edit the body (`pr-body-publish.sh <owner>/<repo> <n> <file>`,
  `/implement-plan` Step 4.5 — never `gh pr edit`, which fails before writing) as well as re-record.
- **`3` UNKNOWN** — the door did not answer (`unknown_door` — it refused;
  `unknown_door_timeout` — its curl gave up with exit 28, its connect bound or
  its `COORD_REVIVE_CALL_TIMEOUT` total bound, and the detail quotes the bound the
  door named, or says UNKNOWN-bound when the door's line names none; `unknown_budget_expired` — this
  script's `REVIEW_ARM_CORROBORATE_TIMEOUT` expired before the door exited; the
  row's detail names the budgets involved and the elapsed time), the card reads `confidence:
  unknown`, the artifact predates `reviewed_head_sha`
  (`unknown_no_reviewed_head`) or `reviewed_tree` (`unknown_no_reviewed_tree`),
  a head that differs could not be classified (`unknown_head_relation`; the
  detail names the read that failed — no `--tree-root` whose origin names the
  repo, a shallow or partial-clone store, a commit absent after the bounded
  fetch, a git too old for the read), coord's card is behind the review
  (`unknown_card_behind_review` — its head is a strict ancestor of the reviewed
  one), or the tree could not be compared (`unknown_tree`; the row's detail names
  which), for example: no `--tree-root` covers the row's repo (the `$PWD`
  default from a subdirectory, or from a directory not named like the
  reviewed checkout, leaves every row here);
  no worktree stood at the reviewed head at the recorded time — reaped, or
  never offered, and a same-named checkout is never treated as a substitute;
  ANY candidate worktree's HEAD reflog cannot answer (logging off, an
  unreadable or gapped log, a gc-emptied log on a worktree standing at the
  reviewed head or a newer commit, a review older than the reflog expiry)
  or a root git could not list, which blocks the row even when the reviewed
  worktree is intact; the row's `measured=` time or its `reviewed_tree` line
  cannot be parsed; two or more were bound and now disagree; the producer
  refused or timed out; or a line carries the unresolved sentinel — two
  unresolved measurements are string-equal and must never compare SAME).
  One `--tree-root` per repo is enough (repeat it per repo, each a checkout's top
  directory named like the reviewed checkout); you do not need to offer the specific
  worktree a row was reviewed in. Report *"corroboration
  UNKNOWN"* with the row's detail, never "corroborated"
  [policy: `verification-and-evidence` `silent-empty-is-unknown`,
  `unknown-must-not-render-as-a-default`]. UNKNOWN does not by itself make the
  chain INCOMPLETE — it makes the report say what could not be established.
- **`4` USAGE** — no artifact: the presence verdict above already covers this.
- **Any other exit** (1, 129/130/143, …) — UNKNOWN: the run did not complete and
  the artifact may or may not have been rewritten. Report it as corroboration UNKNOWN, never corroborated.

The rows the script appends (`corroboration[]`, `coverage`) are merged into the
same artifact, so a later reader finds the implementer-written half and the
coord-observed half in one document and can tell them apart by `source`.

**Then read the arming record the same way — a presence check, not a proof.**
*(Plan `2026-09-20-a-landed-change-is-never-observed-to-run-on-the-population-it-was-written-for`
Phase 3.)* `/implement-plan` Step 4.4b declared and proved, for each PR it
opened, that the change is observed to reach the population it was written for,
and wrote that to `~/.qontinui/arming/<session-id>/<tree-key>.json` (one record per tree) under the same
`AGENT_SESSION_ID`. Read it — do not re-run it:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/arming-record.sh show
```

**PRs opened and no arming record under that id ⇒ the chain is INCOMPLETE, and
this command refuses to report it complete** — name the path looked for and the
session id, exactly as for a missing review-arm artifact. `show` with no
`--root` lists ONE record per tree (each with its `arming_tree` line), and each
holds the LAST head declared in that tree: match each PR's head against the
listed records, and read each PR's own evidence from the
`Coord-Arming-Head:` block in its body; a PR whose body carries none must say
`arming UNKNOWN: <detail>` or `arming ABSENT` there, and the summary quotes it.
Never report a PR as armed on the strength of a record whose head is not that
PR's head. And never report the trailers as observed by coord: coord
harvests `Coord-Arming-*` and serves `arming_coverage` only once the
qontinui-coord Phase 1 change of plan `2026-09-20-a-landed-change-is-never-observed-to-run-on-the-population-it-was-written-for` lands — until then they are inert
text in the body. Declaring and proving belong to `/implement-plan` alone; a second
copy of that step here is a second thing to diverge.

**Then read the escalate-hit state the same way — a presence check, not a
proof.** *(Plan `2026-11-07-implement-plan-never-clears-its-own-prs-agent-escalate-hits`
Phase 2.)* `/implement-plan` Step 4.8 cleared, for each PR it opened, every
`agent:` escalate-path hit and recorded the receipt in the review-arm artifact
(`~/.qontinui/review-arm/<session-id>.json`) `escalate_evidence[]`. For each PR
the chain opened, read `coord_pr_status(repo, number)`: when its `blockers` carry
an `escalate-path hits` entry with an `agent:` disposition, the PR is clear only
if `escalate_evidence[]` holds a row for it whose `head_sha` equals the card's
current `head_sha`, with a non-empty `evidence_ref` and `cleared` and an empty or
absent `not_cleared` (the card can
keep listing the hit after acceptance while another tier masks the escalate one,
and coord's own back-merge can move the head, so the artifact row and the head
comparison are both required). An entry still reading "pending behind `none`"
comes from a coord build with `/babysit-prs`'s card display defect: follow
Step 4.8 item 1 (re-evaluate once, `coord_reevaluate`; owed only if the fresh code
is `escalate-path-matched`).

**A PR not clear of an agent escalate hit ⇒ the chain is INCOMPLETE, and this
command refuses to report it complete** — name the PR, the hit path(s), the head
the card shows and the head (if any) the artifact row recorded. An `operator:`-only
hit does not make the chain INCOMPLETE by itself (this command reports the chain's
hand-off, not whether the session may finish: `/unattended` classifies that PR
`IMPEDED (operator_reserved)` and keeps the session unfinished); report it with a
recommendation. Within this chain, submitting the evidence belongs to
`/implement-plan` Step 4.8 alone; this step never submits it, because a second
copy of that submission here is a second thing to diverge.

**The refusal changes the REPORTED STATUS ONLY.** It is a verdict computed here,
never an early return out of Step 5: everything below it still runs. It must not
suppress the `/name` call above it — labeling is best-effort and non-gating by
this file's own rule — and it must never skip the reserve release below (the
one skip is a release Step 3 already made, `RESERVE_HANDED_OFF`). A
refusal that returned early would strand the Step 1.1 reserve for its full TTL
and hand the operator "I cannot vet my own plan", a worse failure than the one
it was reporting. **INCOMPLETE *and* released** is the correct end state.

Then give one short summary tying the two halves together: what the plan was
about, the vet outcome (defects found / auto-fixed / surfaced), and the
implement outcome (phases shipped, commit SHAs, anything deferred to a gate)
— or, for a VETTED-HELD plan, the hold instead: each hold `gate_id`, its
verdict and `will_dispatch` as `/vet-plan` read them, and that
`/implement-plan` was deliberately not run. When `/implement-plan` itself
stopped at its Step 0.45 held check (a cited hold gate still open but not
usable as a trigger — unarmed, armed toward another target, or claim-anchored —
so `/vet-plan` took no skip), say that instead, with the same gate
fields — and name the unarmed gate as a missing trigger. When it held the plan
behind a live peer instead (Step 0.45's live-peer hold), report the peer
`<owner/repo#n>`, the resume `gate_id`, the non-dispatch script's verdict and
the unit status it read back at the hold's step (c), and the safety-net row its
step (d) withdrew (or that none was found), as `/implement-plan` reported it.
When it stopped at Step 0.47 (the repo-intake cap held a target repo), report
its `SKIPPED … (gated <gate_id>)` line, each hold gate's verdict and
`will_dispatch`, and its `vet net:` lines. Such a run reserved nothing, so it
quotes no release line, and that absence is not an interrupted implement half:
after `RESERVE_HANDED_OFF` the ledger read below normally finds no
`plan:<plan-stem>` row (the hand-off's release removed it); run it anyway,
because a release line reading `heartbeat=rc_<n>` or `no_heartbeat` can
leave the row. With `RESERVE_HANDOFF_UNKNOWN` the implement half never reached Step
0.48, so the hand-off is still UNKNOWN: apply the read-before-release rule
below. With neither, this chain still holds the reserve and releases it as
usual.
**Fold in the vet report you collected at Step 2** — it was never emitted, so
this is its only appearance; dropping it loses the vet outcome entirely. For the
implement half, defer to `/implement-plan`'s own report rather than repeating it
verbatim.

⚠️ **When reporting that PRs shipped/landed, don't take `gh pr checks` alone
as proof of landability.** `gh pr checks` enumerates checks that EXIST on the
head — a required status-check context that never produced a check run at all
(its workflow died at `startup_failure`, or the workflow simply never
triggered on this branch) contributes NO ROW, not a red one, so the command is
systematically biased toward looking green. Before repeating "landed" in this
final report, cross-check coord's PR-status surface (`coord_pr_status` /
`/pr-status` skill) — it distinguishes a genuinely satisfied required-check
state from one that was simply never established, which a clean `gh pr checks`
read cannot tell apart.

Surface the `/rename <name>` line from `/name` in the report so the operator can
update the live title bar of the current session if they want it (persisting the
title does not live-refresh the running session's title bar). In a subagent that
line is the ONLY label this run produces — for the parent to apply. Quote any
`label not written: …` line Step 1.5 or this step printed, too.

Finally, **release the plan reserve** taken at Step 1.1 — the call and the
acquirer-only rule are documented there. Do this in the same try/finally that
covers the whole chain, so an abort at Step 3 or a failed implement half releases
it too; a reserve stranded until TTL is the first operator-visible symptom of
getting this wrong ("I cannot vet my own plan"). **The release is the `finally`;
the verdict above is the `try`** — an INCOMPLETE chain releases on exactly the
same line a complete one does. There is no branch of Step 5 that reaches its end
without this call having run — **except a chain that recorded
`RESERVE_HANDED_OFF` at Step 3.** That chain already released the reserve
before Step 4. Skip both the release and the `stop`, and quote the Step 3
release's final verdict line in this report instead. Whatever holds the reserve
now is not this chain: normally `/implement-plan`, whose report quotes its own
release, or a session that took over (Step 4's late-chain arm). Releasing again
here would drop a hold this chain does not own, and a same-session
`/implement-plan` hold carries this chain's own owner token, so coord could not
refuse it. **But read before skipping:** `/implement-plan` releases on every path
it controls, so its report should quote its own release verdict line. When that
line is absent (an interrupted or crashed implement half), run
`coord-claim-heartbeat.sh status --ledger "$CLAIM_LEDGER"`. If the
ledger still lists the row `semantic_resource` with the EXACT key
`plan:<plan-stem>` (never a `:phase:<n>` row) in state `live` or `late`, the
implement half left its hold behind
and its heartbeat loop would keep renewing it for up to 24 h. First read the
plan's gates (`coord_gate_list`, `open_only: false`) for an open, armed
`claim_terminal` `implement→ship safety net` row, and in the same read the
`vet→implement safety net` row. **No implement→ship net:** release through
`plan-reserve-release.sh release` and `stop`, and name the unfinished work and
the vet net's ACTUAL state in the report. If the vet net is still open and armed,
it is the queued rescue and the release lets it acquire the plan. If it is
consumed or withdrawn (it is `time_elapsed`, so it fires at 30 minutes whether
or not anyone holds the reserve, and a phase-scoped or no-withdraw-door run
withdrew it and armed no implement→ship net by design), say plainly that no
automatic rescue remains for the unfinished work. The exception is a vet net
that `/implement-plan` Step 0.47's step 6 withdrew or cancelled (its withdraw
or cancel reason begins `safety net retired: plan held by the repo-intake
cap`): the open hold gates that
reason names, whose `phase_name` begins `repo_intake hold`, are the rescue,
so name each, with its verdict and `will_dispatch`. Read the reason off the
door that serves it. A withdraw's reason is on `verdict_reason`, which every
gate read serves. A net Step 0.47 only cancelled (it was not the registrant,
or the net had cleared first) keeps its verdict, and its reason is
`continuation_cancel_reason`, which only the HTTP list door serves
(`GET $COORD_HTTP_URL/coord/agent-gates?work_unit_id=<id>`):
`coord_gate_list` and `coord_gate_inspect` omit it, so a net they show
cancelled (its continuation's `cancelled_at` set) is read again there. When
that door cannot be read, report the reason UNKNOWN rather than reading the
net as outside this exception, and name any open hold gate on the unit.
**One exists, or the gate read cannot be made** (an unreadable read is never
"none": the door's own read could then withdraw a live net): do NOT release it:
the release door would withdraw that run's implement→ship net first, cancelling
the only rescue for the unfinished work. Instead end the renewal —
`coord-claim-heartbeat.sh remove --ledger "$CLAIM_LEDGER" --kind
semantic_resource --key "plan:<plan-stem>"` (removing the last row ends the
loop) — so the key expires at its TTL and the `claim_terminal` net clears and
dispatches the rescue. Name the leftover hold, the unfinished work and the net's
`gate_id` in this report. A row in a terminal state (`stolen`, `owner_gone`,
`lapsed`, `max_runtime`) is renewed by nothing: report it and leave it — the net
already clears on its own (and for `stolen` another owner holds the key). The same read applies
when the hand-off itself is UNKNOWN (Step 3).

**Before the release, confirm the implement→ship net is withdrawn.**
`/implement-plan` Step 0.5 arms a `claim_terminal` net on this same
`plan:<plan-stem>` key. Its Step 6 item 4a and its stop paths withdraw it, but a
chain that aborted between that arm and those withdrawals leaves it open. Releasing
then CLEARS the net and dispatches a duplicate session. Step 1.1's release door
does this check itself: `plan-reserve-release.sh release` reads the plan's gates
with `open_only: false`, withdraws every open `claim_terminal` row whose
`phase_name` begins `implement→ship safety net` and that THIS device registered
before it releases, and prints one line per `gate_id`. A net another device
registered, or one the reserve's current holder owns when that is not this
session, is skipped and named (`NET_INERT`), not withdrawn, unless `--net-gate`
names it. Quote those lines, and its final line, in the report.
`holder=unknown` on that final line means the holder read failed and the script
fell back to device-wide selection, so a net of another holder on this same
device may have been touched: check the per-net lines before you report.

Two things wrap that release, both specified in Step 1.1:

- **Before any closeout write** — the release itself, and any gate attestation,
  work-unit transition or finding this report carries — run
  `bash <workspace-root>/qontinui-claude-config/scripts/coord-agent-refresh.sh` once and act on its verdict line. This is
  rule (c); hours have passed since rule (a) ran at the reserve, and the token
  that authenticated then may not authenticate now.
- **Inside the same try/finally**, the release door `remove`s the
  `plan:<plan-stem>` row from the heartbeat ledger before its release call;
  `stop` the loop after it. A loop
  still running past the release re-arms a key this chain no longer owns.

If the release answers `not_held`, report it as a **lapse** per Step 1.1 — with
the since-when read out of the ledger — not as a clean idempotent no-op.

## Rules

- **Thin orchestrator only — with one deliberate exception.** Never re-implement
  vetting or implementation logic inline. Call the two skills; let each own its
  coord wiring and stamps. The exception is the Step 1.1 **plan reserve**: this
  command writes (Step 1's untracked-plan push) before either skill runs, and
  exclusion must precede mutation, so the reserve is taken here on the same key
  both skills use. `/vet-plan`'s re-reserve renews under the same owner token.
  Once `/vet-plan` has armed its vet→implement net, Step 3 releases the reserve
  (`RESERVE_HANDED_OFF`). `/implement-plan` then acquires it fresh and owns it,
  so a stalled chain never blocks its own net's rescue. Without a net, the chain
  keeps the reserve and `/implement-plan` renews it. **That
  stays the only exception** — Step 5's pre-PR-review check is not a second one,
  because it implements nothing: it asks whether the artifact `/implement-plan`
  owes exists for this session's id and reports INCOMPLETE when it does not. A
  gate on the hand-off is thin; a copy of the arm logic would not be.
- **Report the gate, do not enforce it by stopping.** The Step 5 refusal is a
  status, not a control-flow exit. It never suppresses the `/name` call and never
  skips the reserve release (a `RESERVE_HANDED_OFF` chain made it at Step 3) — reporting a missing artifact by stranding a reserve
  would trade a disclosed gap for an undisclosed one.
- **Reserve before the first write.** A `held` by a different owner is a STOP —
  except at the implement half after a recorded `RESERVE_HANDED_OFF`, where it is
  a silent stand-down (Step 4's late-chain arm: no `AskUserQuestion`, no
  **Steal**) — and a reserve coord could not answer is UNKNOWN — fail closed. The only branch
  that proceeds unreserved is a device with no machine UUID at all.
- **Same path through both halves.** Resolve the plan path once in Step 1 and
  pass that identical path to both skills. The Step 1.5 session label is derived
  from that same resolved path.
- **Labeling is best-effort, never gating.** Neither the Step 1.5 provisional
  label nor the Step 5 `/name` final label may block, slow, or abort the vet →
  implement chain. A **subagent** writes no title at all — it inherits the
  parent's session id, so any write lands on the parent's transcript — and
  reports a `/rename <name>` line instead (Step 1.5's subagent arm). If the
  session id or transcript file is missing, proceed and report
  `label not written: <reason> (searched <roots>)` — never skip silently; if
  `/name` finds no PRs, keep the Step 1.5 slug.
- **Never narrate the hand-off.** Do not write "proceeding to
  `/implement-plan`", "now implementing", "moving on to implementation", or any
  equivalent as the last text of a turn. Narration is not action, and this
  substitution is the single most common way this command fails: the agent
  stamps VETTED, writes the sentence, and ends the turn without ever calling the
  Skill tool (diagnosed 2026-07-28, reproduced live in the diagnosing session).
  **The Step 3 VETTED confirmation and the Step 4 `Skill: implement-plan` call
  MUST occur in the SAME assistant turn, with the Skill call LAST** — except on
  Step 3's VETTED-HELD arm, where there is no Step 4 and Step 5 follows in the
  same turn. If you find
  yourself about to write that sentence — **call the tool instead.** The tool
  call IS the sentence.
- **No finished-looking report before implementation completes.** `/vet-plan`'s
  Step 6 report is collected as an intermediate result (Step 2), never emitted
  mid-chain — a finished-looking deliverable at the midpoint is a stop cue. This
  is a rule about the MIDPOINT, not a cap on output: `/implement-plan` still
  emits its own report at the end of its run, and Step 5 adds the combined
  summary on top. What must not exist is a report between the VETTED stamp and
  the `Skill: implement-plan` call.
- **The VETTED gate is mandatory.** Never run `/implement-plan` from this
  command unless Step 3 confirms a fresh `Status: VETTED` block. A vet abort
  (closed plan, or wrong architectural direction) stops the chain, and so
  does a VETTED-HELD plan (Step 3), which ends at Step 5 with nothing to implement.
- **One session, no stop between halves.** Like `/implement-plan` itself, the
  vet → implement chain runs end-to-end without handing back to the operator
  between the two — except for the escalations the underlying skills already
  define (operator-resource needs, oversize-plan handoff, a vet abort) and a
  VETTED-HELD plan, which ends at Step 5 without handing back.

## Backstop

A `Stop` hook (`scripts/vet-imp-continuation-guard.sh`, registered in
`.claude/settings.json`) catches a chain that stalls anyway. On each stop it
checks whether this session invoked `/vet-imp` and whether the plan it operated
on is still stamped `Status: VETTED` — i.e. `/implement-plan` never reached its
Step 0.5 IN PROGRESS stamp — and if so returns `{"decision":"block"}` telling the
agent to invoke `Skill: implement-plan` now.

It fires **at most once per session** (latched by
`~/.qontinui/vet-imp-guard/<session-id>`, created before the block is emitted)
and **fails open on everything else**, so it can nag but never trap. Treat it as
the last line of defence: the rules above are what should prevent the stall, and
a hook block means they were ignored. If the block is genuinely wrong (the vet
aborted, the operator stopped the run, Step 3's VETTED-HELD arm ended the
chain because the plan is held behind a live trigger gate, or `/implement-plan`
Step 0.45 stopped on a held plan or held it behind a live peer), state that
reason in one line and stop — it will not ask twice.
