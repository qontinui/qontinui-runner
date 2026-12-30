---
description: "Shepherd this session's PRs to landed — act on CI red, conflicts and holds now and gate the rest, fix red in-session, diagnose green-but-stuck PRs via coord's pr-merge events, merge a diagnosed coord defect directly through the one notifying door (scripts/agent-direct-merge.sh; served policy git-operations direct-merge-with-notification, operator decision 2026-10-16), then write a remediation plan and run /vet-imp on it so coord itself gets fixed."
argument-hint: "[repo#123 ...] [--threshold=45m] [--no-merge] [--no-remediate] [--once] [--round=<k>] [--rechecks=<n>] [--attest-intent=<gate_id|none>]"
allowed-tools: Read, Write, Edit, Bash, PowerShell, Grep, Glob, Monitor, Skill, ToolSearch, TaskCreate, TaskUpdate, Agent
---

# Babysit PRs — shepherd session PRs to landed: act on what is actionable now, gate the rest

Automates the previously-manual loop: *review the stuck PRs → diagnose why coord
didn't land them → recover → write a remediation plan → vet-imp it*. The core
invariant: **admin-merge is recovery, not routine** — it is reached only when
the diagnosis shows a coord defect (not a legitimate hold), and every such
diagnosis MUST produce a remediation plan so the defect gets fixed. This
keeps CLAUDE.md's "coord is the sole merge authority" rule intact: coord is
bypassed only when coord is provably the thing that's broken, and the bypass is
always paid for with a fix.

⚠️ **Since 2026-10-16 the bypass IS yours to perform, through ONE door.**
Served policy `git-operations` `direct-merge-with-notification` (operator
decision 2026-10-16) made a direct merge take-and-notify: on a diagnosed coord
defect, the agent merges, and
`<workspace-root>/qontinui-claude-config/scripts/agent-direct-merge.sh` posts
the operator notification (`force_merge`) after the merge. The raw spellings
stay denied: the shared `.claude/settings.json` denies `Bash(gh pr merge)` /
`Bash(gh pr merge:*)` (PR #328), and `git-guard.sh` blocks the `gh api` REST and
GraphQL merge routes (#353), because each would skip the notification. From
2026-08-21 until 2026-10-16 this step ended in an operator hand-off; Step 6
states what replaced it.

⚠️ **Since 2026-10-24 the expedited door comes before that merge, wherever it
serves the PR.** Served policy `git-operations` `expedited-land-request`
(operator-approved 2026-10-24, finding `df77afe8`) lets an agent ASK coord to
land a red-main remedy, and coord's door accepts the request only from the PR's
authoring session. Coord re-derives every condition and lands
the PR itself. Where that door served the PR, it comes before Step 6's direct
merge, under the recovery condition the clause names. Otherwise, Step 6 is
unchanged. Step 5a carries the procedure.

## Arguments

- `$ARGUMENTS` — `[pr-refs...] [flags]`, all optional:
  - **pr-refs** — explicit PRs as `owner/repo#N` or `repo#N` (owner defaults
    to `qontinui`). When omitted, auto-detect the session's PRs (Step 1).
  - `--threshold=<dur>` — how long a fully-green PR may sit unmerged before
    the diagnosis ladder fires. Default `45m`. Accepts `30m`, `2h`.
  - `--no-merge` — never admin-merge; diagnose, remediate the cause, and
    report only. Use when you want the investigation without the recovery.
    Since 2026-10-16 it gates YOUR merge again: without it, a diagnosed coord
    defect is merged through `scripts/agent-direct-merge.sh` (Step 6); with it,
    you diagnose, remediate and report, and neither merge nor ask the operator
    to. (From PR #328 on 2026-08-21 until 2026-10-16 agents had no merge, so the
    flag only suppressed the hand-off request.) The audit comment is owed
    either way; under `--no-merge` write it as a diagnosis-only record.
  - `--no-remediate` — skip the remediation-plan + `/vet-imp` step (recovery
    only). The defect evidence is still written to the PR comment.
  - `--once` — single pass (no in-turn wait at all): assess, act, report, exit.
  - `--round=<k>` — how many fix pushes a dedicated shepherding lineage has
    already made on this PR (default `0`). A continuation is a fresh session
    with no memory of the last one, so this argument is how Step 3's 3 fix
    rounds count ACROSS invocations. It counts fix pushes only: Step 3's 2
    infra re-runs stay a per-HEAD budget, read off the head's own runs
    (`run_attempt`), and are never counted here. Step 2's dedicated exit writes
    `--round=<k+1>` into the continuation args when this invocation pushed a
    fix, else `--round=<k>`. **At `--round=3` a further red is handed off, not
    fixed** (Step 3's cap rule), and no `pr_ci_red` is registered for it:
    `pr_ci_red` is one-shot, and its registrant caps the rounds
    (`_gate-registration.md`, `pr_ci_red`).
  - `--rechecks=<n>` — how many consecutive `time_elapsed` re-check wakes this
    lineage has spent without pushing a fix (default `0`). Step 2's dedicated
    exit registers such a re-check where nothing else would wake the run (its
    item 4, gate (e), names each case) and writes `--rechecks=<n+1>` into it; any
    invocation that pushes a fix writes `--rechecks=0`. An `author_acts`
    rebase push is not a fix push: it neither advances `--round` nor resets
    `--rechecks`. **At `--rechecks=3` no
    further re-check is registered**: the run hands the PR to coord (Step 2's
    dedicated exit, item 4) and records a finding.
  - Every non-default flag a dedicated run was invoked with (`--threshold`,
    `--no-merge`, `--no-remediate`) rides the continuation args beside
    `--round` and `--rechecks`, so the continuation runs with the same flags.
  - `--attest-intent=<failed gate_id | none>` — an intent-attestation hand-off (`none` when no
    failed gate watches the duplicate). It comes with exactly two pr-refs: the CLOSED duplicate
    first, then its LANDED successor. Step 1 sends the pair straight to the intent-attestation
    block in Step 6 item 2.

## Step 1 — Collect the session's PRs

**An intent-attestation hand-off skips collection.** With `--attest-intent=<failed gate_id | none>`
and exactly two pr-refs, the first is a CLOSED duplicate and the second is its LANDED
successor. A gate continuation that met an unserved attestation door names them this way. Do
not collect or watch PRs, and do not read the closed PR as terminal: it is the work. Run the
block "When the successor carries the duplicate's intent with DIFFERENT content" in Step 6
item 2 for that pair and that failed gate (with `none`, its (v) reads back the PR alone), from
the block's first paragraph, and stop at the outcome it reaches.

Same detection as `/name`: for each git repo this session has touched (current
worktrees, recent commits), intersect local branches with open PRs:

```bash
gh pr list --repo <owner/repo> --state open --head "$BRANCH" --json number,title,headRefName,labels,isDraft
```

Include PRs the session opened via stacked worktrees. Build a table:
`repo | PR | branch | head_sha | labels | deps` — record `coord:stacked-on=` /
`coord:upstream-of=` labels as dependency edges (parents land before children).
Skip drafts, **and skip PRs coord reports held**: read each PR's card with
`coord_pr_status {repo, number}` and apply the hold-read rule. A `hold` object
(`{held_by, reason, kind, since}`, placed with `coord_set_pr_hold`) is held;
`hold: null` is not held. A card with `hold_unknown: true`, or no card at all, is
UNKNOWN. A card with NO `hold` key depends on whether COORD serves the hold —
check ONCE whether coord's own `tools/list` offers `coord_set_pr_hold`, read
through a door that does not filter it. Your session's visible tool list does
not answer this: a runner proxy filters it through its own allowlist, so a tool
absent there may still be served. Ask that proxy what it withheld:
`GET <proxy base>/coord-mcp/tool-policy` — `coordMcpDrift.driftedTools` names
the tools coord granted and the proxy filtered (trust it only when its
`observedAt` is after you started the check, i.e. before your own
`tools/list`), and `deliberateExclusions` /
`deliberateExclusionPrefixes` name the ones it filters on purpose, which leave
the answer unknown. If coord's list is read and lacks it, no PR can be
coord-held, so the missing key means not held and a draft is the hold signal;
if coord serves it (whether or not your door passes it), or you cannot tell,
the missing key is UNKNOWN. Treat every UNKNOWN as held, never as releasable, and
say so in the table. Once the GitHub Free downgrade is in effect a draft no longer
exists on a private repo, so `isDraft` alone misses every hold there. A
held PR is not stuck: do not "recover" it, and never release a hold you did not
place. If zero PRs found and none given, report and exit.

**Then declare the hand-off of each PR's worktree** once its branch is pushed,
so a session that waits days on the train stops holding a worktree slot. Run
`/unattended` Step 4.9's declaration step once per worktree:

```bash
bash <workspace-root>/qontinui-claude-config/scripts/worktree-handoff.sh --path <worktree> --pr '<owner/repo#n>'
```

Report its three output lines; that step says what each one means and what the
declaration does and does not give up. Nothing here changes Step 3: a red PR is
still fixed here, and editing the tree re-occupies it. In a subagent, declare
only worktrees the subagent itself allocated.

## Step 2 — Read each head, act on what is actionable now, gate the wait

⚠️ **No loop survives the turn.** Every invocation, closeout or dedicated, reads
each PR's head, acts on what can be acted on NOW, then hands every remaining
wait — CI still running, a land, a clock still aging — to a coord gate whose
continuation does the follow-up, reads the gate back, and stops [policy:
planning-and-scope/dependency-wait-and-resume]. A wait is not owed work, and a
session kept alive to watch CI or the train holds a slot and RAM doing nothing
the gate's continuation will not do [policy:
planning-and-scope/pr-session-finished-at-push-closed-at-first-verdict]. The two
exits below are where each use stops.

⚠️ **Do not hand-write the poll. Invoke `scripts/watch-until.sh`.** Two of the
three watcher failures of 2026-09-06 (coord finding `952fafad`) were loops
written against the instruction that used to start this step, and the ~90 lines
of trap prose below are now that skeleton's RATIONALE rather than a checklist
you have to satisfy by hand:

```bash
bash <config-repo>/scripts/watch-until.sh --pr <owner/repo>#<n>
# and, once, before you trust its silence:
bash <config-repo>/scripts/watch-until.sh --pr <owner/repo>#<n> --prove
```

It reads coord's check-run API through `scripts/lib/pr-checks.sh` rather than
the `gh pr checks` state column (which renders a merge gate HOLDING the PR as
`skipping`), it prints every `EMPTY`/`UNMARKED`/`TOOL_ERROR` poll instead of
reading it as calm, and its default condition requires `rows=[1-9][0-9]*`, so a
head with zero checks cannot satisfy it — the vacuous green this step warns
about below. Background and the three transcripts:
`knowledge-base/qontinui-specific/watcher-honesty.md`.

**It is a BOUNDED in-turn wait, never a cross-turn one.** Use it for one
evaluation, for the `--prove` self-check, or to wait out a run that is already
in flight in THIS turn and that this session's own next action needs (a re-run
Step 3 just started, say) — under a timeout, inside the turn. One evaluation is
`--timeout 0 --max-unobserved 1`: one poll, then exit 0 when the condition
holds, 1 when it did not hold on that poll, and 3 when the poll could not be
read. The script has no `--once` flag and refuses one (exit 2); `--once` is
this command's own argument. Exit 0 is not green: the `--pr` default condition
also holds for a red head, an all-skipped head and a merged or closed PR, so
read the whole line its `reason=` carries, `pr_state=` included. Never
leave it, or a Monitor, running past the turn to wait for CI, a land or a
clock: that wait belongs to the gates the two exits below register. The
skeleton is single-probe by design, so a bounded multi-PR read still goes
through the Monitor tool — one `watch-until.sh --pr` per PR, or the hand-rolled
loop below if you genuinely need one table across PRs, ended inside the turn.
Whichever you use, the traps below still apply.

**Closeout exit — when the authoring session runs this on its own PRs** (see
the scope rule under "Rules"). Closeout mode does **not** loop and does not
wait: read each PR's head — the head this session last pushed — once. Two
shapes keep the session here, because each is something it can do right now: a
check on that head that has already concluded red for a code error in this
session's diff (send it to Step 3), and a textual conflict — `coord_pr_status`
reads `rebase_block_disposition: author_acts` — which coord will not propose, so
rebase and push once [policy: a-textual-conflict-is-owed-not-watched]. Every
other head shape exits now (operator decision 2026-10-17, tightening [policy:
pr-session-finished-at-push-closed-at-first-verdict]: checks still running on the last
push no longer hold the session open):

- Checks still `pending` — `pr-checks.sh` reports `queued` and `in_progress`
  alike as `pending`, and `pending=` also counts a workflow run that has not
  created its jobs yet (or sits between a `needs:` job and its dependents), so
  `pending=1` beside all-settled rows is a workflow still to start, not a
  settled head; `pr-checks.sh runs <owner/repo> <n>` names it. Coord observes
  their results by webhook and pushes a later red to the author: its
  `ci_rework` prompt to a live author, its `pr_fix` fixer lane for a dead one.
  Waiting for them is not owed work.
- The head's check history shows a fully green moment: on that head, at
  least one non-skipped check passed and every non-skipped check that ran has
  a passing attempt (`pr-checks.sh` rows, or coord's check rows, read across
  run attempts). A later red flip, or a red that appeared because `main`
  moved, does not un-green it for this test. The derived
  `first_fully_green_at` below exists only while the head is green, so it
  cannot answer this test; it serves Step 4's clock, not this exit.
- Red only for a cause that is not a code error: refused before it ran,
  starved or abandoned in a queue, or a real failure that a control on pristine
  `main` proves pre-existing [policy:
  a-red-check-is-not-automatically-a-code-error]. Record which class applies.
- `no-ci`, all-skipped, all-cancelled, BEHIND or UNSTABLE because `main`
  moved, or queued for land. These are coord's to carry rather than this session's to
  wait on.

For each exiting PR that has no live gate yet, register a `pr_merged` gate
through `/gate` and READ IT BACK [policy: gate-read-back]. A gate that is not
read back leaves the unit DROPPED under `/unattended`'s rules, not WATCHED. A
`pr_merged` gate on a PR that no longer carries the commit does not watch it:
see `/unattended`'s `pr_merged` hazards. Report the PR as
`handed-to-train (gate <id>)`, naming its check state (`green`, `pending`, or
the non-code red class). That is the state `/unattended` calls WATCHED and the
session-protocol footer calls `in-train`, and the session owes nothing further
on it [policy: finish-to-zero-means-zero-owed-by-this-session].

In closeout mode the time tick, Step 4's diagnosis and `--threshold` do not
apply: nothing is waited on, so nothing ages. `--once` behaves the same.

**Dedicated exit — when a dedicated shepherding session runs this** (see the
scope rule under "Rules"). Landed is its goal, reached ACROSS invocations: each
invocation acts on what is actionable now and hands the rest to gates whose
continuation re-runs this command [policy:
finished-criteria/finishing-is-a-handoff-not-an-abandonment]. It never keeps a
loop alive to get there [policy: planning-and-scope/dependency-wait-and-resume].

1. **Read the PR's state, then claim it.** Read `coord_pr_status` first: on
   a MERGED or CLOSED PR do not claim (coord answers `head_not_current` to a
   claim on a PR that is not open) — take the retire-and-exit branch below
   directly. On an open PR, `coord_adopt_pr` with `action: "claim"` on the
   current head, as Step 3's claim block spells it. This one claim covers the
   whole invocation up to a fix push (which releases it at once, item 3), and
   any Step 6 foreign-branch adoption it makes (both claim blocks say how they
   defer to it); it serialises two continuations that clear together.

   **The lineage tag.** Every continuation this command registers carries a
   `hint` whose first line is exactly `babysit-prs lineage <owner/repo>#<n>`,
   with any further context on the lines after it. A **live lineage gate**,
   for this item and item 2, is an open gate whose continuation skill is
   `babysit-prs` AND whose `hint_head` (as `coord_gate_list` serves it, the
   hint's first line, trimmed) EQUALS that marker line for this PR (never a
   prefix test, which matches `#120` for `#12`), on any device, with its
   continuation `armed`
   and `will_dispatch`; one whose continuation was cancelled does not count.
   A gate without the marker — `/handoff-stuck-pr`'s `claim_terminal`
   hand-off, a `/dev-ops-steward` hand-off, a peer shepherd's gate — is not
   this lineage's: leave it alone and never cancel it. Transition: an armed
   `babysit-prs` gate naming this PR whose `hint_head` carries no marker and
   that was registered before the tag existed (e.g. #3126's
   `b5c49cac-96ef-449f-9930-efd2a83b1c1d`) is treated as this lineage's ONCE —
   retired in item 2 and replaced by a marked one — unless it is a
   `/handoff-stuck-pr` `claim_terminal` gate or another skill's hand-off.
   "Before the tag existed" is an operational test, not a judgement: the
   gate's predicate kind is `pr_ci_red`, `pr_conflicting` or `time_elapsed`
   (never `claim_terminal`), and its `registered_at` is earlier than the
   commit that added the lineage marker to this file on the default branch
   (the first line of `git -C <config checkout> log --reverse -S
   'babysit-prs lineage' --format=%cI origin/main --
   .claude/commands/babysit-prs.md`, after a fetch: the committer date of the
   commit that introduced it, which on a fast-forward land precedes the land
   itself). A gate that fails either half, or a date that cannot be read, is
   not this lineage's: leave it alone (it fires at most once).
   - On **`held_by`** — another run, a coord fixer, or this lineage's own
     pushed-head observe marker while its fix's CI runs — or on an **UNKNOWN**
     answer (`not_visible`, an error, or no answer through any door), make no
     change to the PR and leave every gate in place: the holder's gates still
     watch. When no live lineage gate remains (the one that spawned you has
     cleared; find them as item 2 does), register item 4's re-check,
     gate (e) (`time_elapsed`,
     `duration_secs` = `--threshold`, same `--round`, `--rechecks=<n+1>`) and
     read it back; at `--rechecks=3`, register none and take item 4's cap
     hand-off instead. On an UNKNOWN answer, also record a finding
     (`coord_post_finding`) naming the PR, its head and the answer. Then exit.
   - On `head_not_current`, re-read the head and claim once more. On
     `capped`, take item 4's cap hand-off.
   - On a **merged or closed PR** (read above, never claimed), retire this
     lineage's gates (item 2), its `time_elapsed` ones above all, without a
     claim — nothing can race on a landed or closed PR — then exit.
2. **Only after `claimed` (or on a merged or closed PR), retire this
   lineage's earlier gates.** Find them by their marker, not by an anchor.
   `coord_gate_list` matches `resource_key` exactly, and lineage gates sit
   on many anchors:
   - the lineage anchor item 4 registers on;
   - the bare `<owner/repo>#<n>`;
   - other suffixes (`#<n>:ci-red`, `#<n>:babysit-conflict-3`, ...);
   - `claim_kind: "babysit"`;
   - work-unit anchors (item 3's predecessor park).

   Measured on 2026-12-03 across all 4465 open gates in the authoring
   tenant: of 25 lineage-marked gates, 11 sat on the bare key, 1 on the
   lineage anchor, and 13 on neither.

   So page `coord_gate_list {open_only: true, limit: 100, offset: <k>}` with
   NO anchor filter until `truncated` is false. The list is newest first and
   moves while you page: a gate on a page already read that leaves `open`
   pulls a row past the next page boundary unread. So step `offset` by 90,
   not 100, and dedupe the rows by `gate_id`. A page counts as read only when
   all of these hold:
   - the answer's `isError` is `false`;
   - its `structuredContent.truncated` is a boolean;
   - for every page after the first, its first row is a `gate_id` you
     already hold. If it is not, more rows left than the overlap covers.

   `coord-revive.sh call` exits 0 on a tool error, so the exit status does
   not show any of this.

   The rows are at `.structuredContent.gates[]`, and the marker is at each
   row's `continuation.hint_head`. Keep only the rows that pass item 1's
   test: those are the live lineage gates. The device is NOT part of the
   test, since a continuation may run on another device.

   That was 45 pages and 41 s on 2026-12-03, so run it outside your context:
   - one bounded call per page, `COORD_REVIVE_CALL_TIMEOUT=<M> timeout -k 5
     <N>`, with N above M plus the door's own resolution time (the script's
     usage text);
   - the loop itself under a deadline that ends its whole process tree.

   A page that was not read leaves the census UNKNOWN, never empty. On an
   UNKNOWN census:
   - retire the live lineage gates the pages you did read show;
   - name the unread page in a finding (`coord_post_finding`);
   - in item 1's held_by arm, count it as a live lineage gate remaining, so
     nothing is registered there.

   The gate that spawned you has already cleared, so it is not among the live
   lineage gates. For each live lineage gate,
   `coord_cancel_continuation`, then `coord_withdraw_gate`, and read the gate
   back (`withdrawn`). Withdraw is registrant-only
   (`_gate-registration.md`, "Withdraw is registrant-only"): where it is
   refused (NotRegistrant: another device registered it, or the same device
   under a different agent id), the cancel is all this lineage can do to
   the continuation: read it back and never mute the gate (served `coordination`
   `gate-lifecycle-end`). The cancel does not end the gate; it stays open,
   inert, until its own predicate clears. One that can never clear goes to
   `coord_retire_gate` where coord serves it; where coord does not, leave it
   for coord's terminal-anchor retirement and record a finding naming the
   gate id and the evidence (`_gate-registration.md`, "Continuation cancel +
   refresh", point 2). Name its id in
   the closeout. Coord's auto-registered `pr_merged` gate is
   never this lineage's. Retire before registering: a `time_elapsed` gate is
   NOT withdrawn on land, unlike `pr_ci_red` and `pr_conflicting`, so a merged
   or closed PR still owes this retirement, then releases any claim it holds
   and exits cleanly.
3. **Act on everything actionable NOW**, still holding the claim. **A run
   makes at most ONE push** — a fix or an `author_acts` rebase, never both,
   so two pushes never move the head in one run; a rebase-then-fix takes the
   next invocation. The claim is head-scoped, so **release it IMMEDIATELY
   after that push, whichever kind it is**, with `pushed_head` set to the
   FULL sha pushed: coord's observe marker then lands on the new head, and a
   later claimant gets `held_by` (tier 14), which item 1 handles. The rest of
   the run proceeds without a claim.
   - Step 3 on a settled code red it may fix (its own PR, or one adopted per
     the "Rules" bullet) while `--round` is below 3;
   - a Step 3 infra re-run while the head's per-head re-run budget lasts;
   - one rebase and push on `rebase_block_disposition: author_acts` [policy:
     finished-criteria/a-textual-conflict-is-owed-not-watched] — not a fix
     push: it neither advances `--round` nor resets `--rechecks`. Only on a
     PR this session authored, the test the "Rules" bullet sets for a fix
     [policy: git-operations/own-artifact-lifecycle]. That excludes the
     original of any adoption, whose branch is never pushed to (Step 6). It
     also excludes a successor an earlier round opened: its author is that
     round's session. Any other PR is foreign:
     - when an open `/handoff-stuck-pr` gate for this PR already reads back,
       it carries the PR. Do not re-run the skill; a re-run registers again.
       That gate is a `claim_terminal` on the author's session claim, not
       on the PR, so a PR-keyed `coord_gate_list` misses it. Read
       `coord_gate_list {open_only: true, claim_kind: "session"}` until
       `truncated` is false, and count a row only when all of these hold:
       predicate `claim_terminal`; no lineage marker in its `hint_head`;
       `continuation.args[0]` is this PR; and the continuation is `armed`
       and `will_dispatch`;
     - otherwise run `/handoff-stuck-pr` and act on its exit. Pass
       `--no-message` when the hint that spawned this run records a message
       an earlier run sent (its `Tried:` line), because a plain re-run sends
       it again:
       - exit 0 or 5: its gate carries the PR. On exit 5, deliver the
         message as the skill's exit-5 row says;
       - exit 2: re-issue the one write its `NEXT:` line names. A gate that
         then reads back counts as exit 0; otherwise register gate (e);
       - exit 3 or 4: the author session is gone. The conflict is owed, not
         coord's fixer lane's (the clause above), so adopt it per Step 6
         "Adopting a foreign branch" [policy:
         git-operations/abandoned-pr-branch-is-adoptable-by-route-around].
         Gate the new successor PR as item 4's foreign-red paragraph says.
         When Step 6's reservation reads `ADOPTED`, the work is already
         adopted: register no (a), (c), (d) or (e) on this PR, and report it
         beside the PR or PRs that line names;
       - exit 6 (author UNKNOWN) or exit 1: neither rebase nor adopt.
         Register gate (e).

     An adoption pushes only its new branch. That is not this item's one
     push, and the original PR's claim is released with no `pushed_head`
     (item 4's last bullet). Measured: two lineage rounds of
     qontinui-coord#4772 rebased in place a branch whose author session was
     not theirs, with the author's liveness unmeasured (finding `57fd4d91`);
   - escalate evidence for an agent-clearable `escalate-path hits` blocker
     (4d's `escalate-path-matched` table) [policy:
     finished-criteria/an-agent-clearable-escalate-hit-is-owed-not-watched];
   - a predecessor park [policy:
     git-operations/park-the-predecessor-while-its-successor-is-in-flight];
   - Step 4 → 7 when any Step 4 entry clause's durable stamp (below) has
     ALREADY aged past `--threshold`.
4. **Gate the rest, still holding the claim.** For each PR still open,
   register through `/gate` only the gates whose predicate coord would NOT
   find met at registration — judged by coord's own predicate, not by this
   command's colour words. A gate born met either respawns at once with the
   same args (an unbounded chain) or drops its continuation
   (`continuation_dropped_born_cleared`) and wakes nothing. Read each back by
   its `gate_id` [policy:
   coordination/gate-read-back]. The continuation is
   `{"action":"run_skill","skill":"babysit-prs","args":["<owner/repo>#<n>","--round=<k>","--rechecks=<n>", <non-default flags>],"hint":"babysit-prs lineage <owner/repo>#<n>\nPlan: <plan-stem>\nWhy: <2 sentences at most>\nPR: <owner/repo#N>\nBlocked: <block_reason_code>[ xN since <ISO8601>]\nResource-keys: <key>[, <key>...]\nTried: <what this run did, and did NOT do>"}`,
   with the values "Arguments" gives. The hint's first line is item 1's
   lineage tag; below it go the labelled brief lines of `_gate-registration.md`
   → "The brief" (`Plan:` / `Why:` / `PR:` / `Blocked:` / `Resource-keys:` /
   `Tried:`), each omitted when there is no value, within its 2000-character cap.

   **Anchor every gate below except (b) on the lineage anchor**:
   `claim_kind: "pr"`, `resource_key: "<owner/repo>#<n>:babysit-lineage"`.
   Coord matches an anchor by exact `claim_kind` and `resource_key`, so this
   key is not the auto-PR hook's `<owner/repo>#<n>` anchor, the one the
   `claim:pr` hazard in `/gate` A2 and `_gate-registration.md` is about. Coord
   dedups a registration on tenant + anchor + predicate. Only (a) and (d) can
   dedup: (c) and (e) carry `since` = registration time, so their predicates
   never repeat. An (a) or (d) that an earlier run could only cancel, not
   withdraw, stays open until its predicate clears or the PR lands or
   closes. That happens when another device registered it, or the same
   device under a different agent id. Such a row always answers `dropped`: a
   cancel leaves its continuation on the row, and adoption needs a row with
   none. So read the reply's `warnings[]` before the read-back:
   - On `continuation_adopted_dedup_hit`, your continuation was armed onto
     that row. Read that row back as the gate.
   - On `continuation_dropped_dedup_hit`, the row is open but carries no
     continuation of yours, so that gate is NOT registered. Name the row's
     `gate_id` on the `Tried:` line of the next continuation-bearing gate
     this run registers, if any, and always in the exit report. A dropped (a)
     also holds no `stuck_ci_red` lane, so coord's fixer may take the next
     red.
   - On `continuation_unconfirmed_dedup_hit`, `coord_gate_inspect` that row.
     A continuation of yours armed on it is the adopted case, and none is the
     dropped case. An unreadable answer is UNKNOWN: name it as the dropped
     case says, and treat it as dropped for the rule below. Never register
     that gate again elsewhere before the inspect answers, because coord's
     own warning says that can arm two continuations. (e) is not that
     re-registration: it is a different predicate.

   When a gate dropped and no other gate this run registers would wake it (no
   (c), no (e)), register ONE (e) for the run, under the cap. One fixed key is
   a deliberate trade: while a row an earlier run could only cancel, of the
   same predicate, stays open on it, each later run's (a) or (d) drops to
   this (e). That run then
   loses its red or conflict wake until the next re-check, and spends a
   `--rechecks` step.

   - (a) `pr_ci_red {repo, pr_number}` with the continuation above — the
     author's claim on the next fix (`_gate-registration.md`, `pr_ci_red`). Coord
     clears it once every check on the current head is completed and at
     least one is in its failure set — `ci_conclusion_is_failure`:
     `failure`, `cancelled`, `timed_out` or `action_required`
     (qontinui-coord `gates.rs`) — so a cancel-only, timed-out or
     `action_required` head meets it too. Register it only when (i) this
     session may fix the PR's red — its own PR, or one adopted per the
     "Rules" bullet — and `--round` is below 3, AND (ii) the head has at least
     one check still in flight, or no checks yet, or every settled check
     passed or skipped with none in that failure set. After a re-run this run
     started, read the head back and confirm a check is in flight before
     registering. A `RunSkill` `pr_ci_red` holds coord's `stuck_ci_red` fixer lane,
     so on a PR this session may not fix (a foreign PR, the cap) it is never
     registered and the fixer stays free. It is head-following: after a fix
     push it watches the new head and the run stops; the fix's first verdict
     is not waited on [policy:
     planning-and-scope/pr-session-finished-at-push-closed-at-first-verdict].
     Coord withdraws it on land (`pr_landed_watch_moot`).
   - (b) the read-back `pr_merged` gate: read back coord's auto-registered one
     (the "auto gate on every PR" of Step 6 item 2) and register one only if
     none exists. It carries no follow-up continuation of its own; the re-run
     rides (a), (c), (d) and (e) [policy:
     git-operations/a-distinct-landing-follow-up-must-not-ride-a-pr-merged-continuation].
   - (c) when ANY Step 4 entry clause's stamp has not yet aged past
     `--threshold` (green, `no-ci`, cancel-only, queued), `time_elapsed` with
     `duration_secs` = the threshold minus that stamp's age (the smallest such
     remainder), same continuation, same `--rechecks`. Nothing else re-wakes a
     stationary head, and this wake is bounded by the stamp itself.
   - (d) `pr_conflicting {repo, pr_number}` with the same continuation, only
     when the head is NOT conflicting right now. Then it is required: a later
     textual conflict is owed work and nothing else re-wakes the session. It
     is learn-only and dedups against coord's fixer (`_gate-registration.md`,
     `pr_conflicting`).
   - (e) the **re-check**: `time_elapsed` with `duration_secs` = `--threshold`,
     same continuation, `--rechecks=<n+1>`, registered under the cap in each
     case where nothing above would wake the run:
     - the head is settled red and this run did not change it — a non-code
       red (Step 3's classes) whose per-head re-run budget is spent, or a red
       a control on `main` proves pre-existing;
     - the head is settled with a `cancelled`, `timed_out` or
       `action_required` check and no code red this run may fix (coord's
       failure set meets (a) there, so (a) is not registered);
     - the head is conflicting now and `rebase_block_disposition` is not
       `author_acts` (coord's conflict lane owns it);
     - a foreign `author_acts` conflict that item 3 neither handed off nor
       adopted: `/handoff-stuck-pr` exit 6 or 1, or an exit 2 whose gate did
       not read back. It also covers an adoption Step 6's reservation refused
       (`HELD`, `RENEWED` or UNKNOWN; a `RENEWED` straight after this
       session's own UNKNOWN is released first, as the script's header
       says). An `ADOPTED` reservation registers no (e) (item 3). Whichever
       path reached this arm, record any `MESSAGE=<id>` the skill sent on
       the gate's `Tried:` line, so the next round re-runs with
       `--no-message`;
     - a 4d **Transient** class after Step 4 has run, when (c) no longer
       applies because the stamp has already aged;
     - a red this session may not fix and no `/handoff-stuck-pr` gate carries
       it: a foreign PR whose author is gone and that coord's fixer lane
       owns, or a PR at `--round=3`.

     For a foreign red whose author is LIVE, run `/handoff-stuck-pr`; when its
     hand-off gate is already open for this PR, that gate carries the PR, so
     do not re-run it (a re-run registers again, and a plain one re-sends;
     `--no-message` is the re-run after an exit-3 or exit-6 send). It registers a gate
     only on exit 0 (handed off) or exit 5 (gate registered, message
     unaddressed); on those, that gate carries the continuation, so register
     no (a) and no (e). On exit 4 (the author already closed), act on the PR
     yourself as that skill instructs — Step 3, through Step 6's "Adopting a
     foreign branch". That adoption opens a NEW successor PR, which is this
     session's own: gate it through the closeout exit (its `pr_merged`
     read-back) and name it in the report beside the original. On any other
     exit, register gate (e), recording any `MESSAGE=<id>` the skill sent on
     its `Tried:` line so the next round re-runs with `--no-message`.
     **At `--rechecks=3`, register no (e)** — the cap hand-off, taken from item
     1 as well: hand the PR to coord — its merge
     train, fixer and `stuck_pr_nudge` lanes, with (b) read back — report it
     `handed-to-train (gate <pr_merged id>)` with the reason, and record a
     finding (`coord_post_finding`) naming the PR, its head, the last block
     code and the three re-checks spent.
   - A run that did NOT push releases the claim only now (`action:
     "release"`, no `pushed_head`). Releasing before the gates are read back
     would let a sibling continuation claim and withdraw the gates just
     registered. A run that pushed — a fix or an `author_acts` rebase —
     already released at that push (item 3).
5. **Report and finish.** Report each PR as `handed-to-train (gates <ids in
   full>)` with its check state [policy: coordination/record-gate-ids-in-full],
   naming any gate item 2 could only cancel, and declare the session
   `finished`, naming those gates [policy:
   planning-and-scope/a-fully-gated-wait-declares-finished]. A gate not read
   back does not carry its item.

A partial precursor of this shape (2026-11-27): a session registered a
`pr_ci_red` gate (`b5c49cac-96ef-449f-9930-efd2a83b1c1d`) with continuation
`run_skill babysit-prs` (args `<owner/repo>#<n>`) beside coord's
auto-registered `pr_merged` gate (`c04ab810-f2f0-4e71-a1a1-f4f9b98f1f80`), and
stopped. It carries no `pr_conflicting` gate and no `--round`, and it was
registered, not yet exercised end to end: both gates then read `open`, with
continuations `never_dispatched`.

With `--once`, skip any in-turn wait and evaluate immediately.

**Durable clocks.** A continuation is a fresh session with no memory of an
earlier poll, so **a continuation never stamps a clock from its own first
poll**: Step 4's stamps are DERIVED from durable observations, re-derived on
every invocation.

- `first_fully_green_at` = the newest `completed_at` among the CURRENT head's
  passing non-skipped checks (`pr-checks.sh` rows, or `coord_pr_status`
  `.checks[]`), defined only when the head is fully green by the predicate
  below.
- `no_ci_since` = the head commit's push time (`coord_pr_status`'s head
  observation, else the head commit's committer date), defined only when the
  head carries zero non-skipped checks, under the rules below.
- The cancel-only and queued entry clauses (Step 4) age from the same durable
  stamps: the head's push time, or the newest `completed_at` among its settled
  checks.

⚠️ **A transition-only filter cannot deliver the two stationary classes this step
tracks, so any loop needs a TIME tick as well as an event one — and across turns
that tick is a `time_elapsed` gate.** This applies to every bounded in-turn loop
above, and it is why the dedicated exit registers gate (c): Step 4's clock is a
durable stamp plus a `time_elapsed` gate, never a transition.
`pass`/`fail`/`MERGED`/`CLOSED` are
*transitions*; a head whose CI **never fired** emits none of them, ever, and
neither does a head whose only non-passing check is a **`cancel`** once that
cancel has settled. Both are stationary states, not events. With transitions as
the only wake-up, nothing about such a PR ever re-invokes the session, so
`no_ci_since` is never re-examined after the poll that stamped it and **Step 4's
entry clauses fire only by accident** — when some *other* PR in the same watch
happens to transition and drags the whole table into a re-evaluation. On a
single-PR watch, or a night when the others are quiet, they never fire at all.
Either way the clock exists and nothing advances it: a threshold that is only
reached when an unrelated PR moves is not a clock.

⚠️ **This starves EVERY Step 4 entry clause, not just the `no-ci` one** — do not
read it as a `no-ci`-only defect. Each clause ages a stamp against a threshold,
and a transition can only ever deliver the *stamping* moment, never the elapsing
one: the flip to green wakes you at `first_fully_green_at` itself, when the clock
is by definition zero, and nothing wakes you again; a settled `cancel` is
stationary by the argument above. Green-then-stuck is starved exactly as
never-fired is.

So: a bounded in-turn loop emits a line on each transition — covering ALL
terminal states, `pass`/`fail`/`MERGED`/`CLOSED`, because a filter that only
matches success signals is a silent-failure bug — **and** on a fixed time tick
while any PR is in a non-terminal state, whatever its checks are doing. Across
turns the same bound is met by gate (c)'s `duration_secs`. ⚠️ **State that tick's
bound in SECONDS, not in polls.** "Every Nth poll" and "Step 4's threshold" are
different units, and an agent that sets `N` to the threshold's *number* produces
a tick 60× too slow at a 60 s poll while believing it satisfied the bound. The
bound is `N × poll_interval ≤ Step 4's threshold`. This is the
"filter that only matches success signals" warning above applied one level up —
a filter that only matches *changes* is silent about a PR that has stopped
changing, which is precisely the stuck PR this command exists to find.

Track per-PR: `first_fully_green_at` — **≥ 1 non-skipped check that PASSED, and
no non-skipped check that has not passed, on the CURRENT head**. ⚠️ Do not
shorten that to *"all non-skipped checks pass"*: that phrasing is **vacuously
true on a head with zero checks**, which is the defect the *"ZERO checks is not
green"* warning below exists to close, and shortening it here reintroduces that
defect at the point of definition — where a reader who skims to the parenthetical
and stops will find it. The diagnosis clock (Step 4) starts there and RESETS
whenever the head changes or a check flips red. Track **`no_ci_since`** beside it — the
head's push time (see "Durable clocks" above), stamped only once a read of the
CURRENT head **succeeded** and showed it carrying **zero non-skipped** checks. ⚠️ **"Zero non-skipped", not "zero" — otherwise
tightening the green predicate opens a fresh hole.** A head whose checks all
conclude `skipped` has *check rows*, so a literal zero-rows clock never stamps;
it also has no non-skipped check that passed, so `first_fully_green_at` never
stamps; nothing failed, so Step 3 is out; and nothing is in the `cancel` bucket.
Under the old vacuous wording that head was (wrongly) stamped green and at least
went somewhere; a rule that only fixes the green side strands it in silence
instead. Neither is acceptable — and note the old behaviour was not merely
"different": that false green also fed Step 6's admin-merge precondition, which
is why silence is the lesser of the two only now that Step 6 carries its own
independent bar. Counting *non-skipped* checks puts this head in the same class
as the zero-row one. ⚠️ **The two-arm discriminator below does NOT sort it as
written** — skipped checks are rows, so both of that signature's counters are
non-zero; see the *THREE causes* warning below, whose third and fourth **rows**
are what actually sort it. Do not read this sentence as "and then it is handled".
⚠️ **Rows, not arms.** That warning has three arms because it names three
*causes*; its table needs a fourth *row* only because the third cause splits on
whether the skip can be TRACED, and row 4 returns `UNKNOWN` — a verdict about
the trace, not a fourth cause. Step 4d says "rows 3 and 4" for the same pair.
Step 4's second entry clause ages against it; without it that
clause would name a threshold with no origin to measure from, and would never
fire. ⚠️ **A poll that errored, was rate-limited, or could not be completed is
UNKNOWN — do not stamp from it.** "Observed zero" and "failed to observe" are
different facts, and only the first may set this clock; suppressing the error
into a value is how a healthy PR acquires a `no-ci` stamp it never earned.

⚠️ **`no_ci_since` MUST clear the moment the head carries ≥ 1 non-skipped check**
— not only
on a head change. **Every** PR passes through a zero-check window: workflows take
seconds to minutes to be scheduled after a push, so a poll landing in that window
stamps `no_ci_since` on a perfectly healthy PR. With head-change as the only
reset, that stamp then stands as a false statement about the current head while
CI runs, and the threshold can elapse *while checks are green-in-progress*,
dragging a well-behaved PR into Step 4. Two resets, then: **≥ 1 non-skipped check
appears**, or the head changes. Relatedly, a head younger than the repo's own scheduling
latency is **not yet** `no-ci` — it is simply new.

⚠️ **ZERO checks is not green — "all non-skipped checks pass" is VACUOUSLY TRUE
on a head that has none.** A PR whose CI never fired has no failing check *and*
no pending check, so a predicate that only counts reds stamps
`first_fully_green_at` immediately, the diagnosis clock starts on a lie, and the
PR goes on to satisfy Step 6's *"CI is fully green on the CURRENT head"*
precondition without a single job having run. **Require ≥ 1 non-skipped check
before stamping it**, and record a head with zero as `no-ci` — which enters
Step 4 in its own right (see that step's entry clause), never a green and never
an admin-merge precondition. ⚠️ **Read that requirement as "≥ 1 non-skipped check
that PASSED", not "≥ 1 non-skipped check EXISTS"** — the shorter form is satisfied
by a single check that is still `pending`, which is not green either. The
definition above is the binding one; this sentence is its summary, not a weaker
alternative. **Measured** 2026-08-24 across the fleet's plans repo:
**4 of 9** stuck PRs had zero CI runs, so the head shape this predicate misreads
is common. The misread itself is **derived from the predicate's wording, not
observed** — do not cite the 4-of-9 figure as evidence that a session actually
stamped a false green.

⚠️ **A head with no passing check, and no FAILED and no CANCELLED check either,
has THREE causes and only one of them is a defect — do not collapse them.**
(The scope matters: a head whose check **failed** has no passing check but belongs
to Step 3, and a head whose checks were **all cancelled** belongs to Step 4's third
entry clause, whose remedy is a rebase. Neither is in the table below, and tracing
`on:` blocks will never explain either — this warning is about heads where nothing
ran, or nothing was required.) A PR whose workflows are all filtered out by `on: paths` (a
docs-only PR in a path-filtered repo) produces no check runs at all, from
an entirely benign cause, and a rule that parks every such head as `no-ci`
would bar that PR from Step 6 **forever**. The **never-fired** class is the
defect one: zero checks **plus** `input_freshness.ci_check_row_count: 0` **plus**
`actions/runs?head_sha=<FULL 40-char sha>` → `total_count: 0`. The
**no-baseline** class is coord's `required-checks-missing` question,
not this one, and `/merge-train-steward` (where your deployment provides it) handles it under `no-baseline:<workflow>`.

⚠️ **The third cause is the ALL-SKIPPED head, and the 3-part signature above does
NOT sort it** — this is one warning with three arms, not a two-arm rule with a
correction bolted on. `no_ci_since` stamps on zero *non-skipped*
checks (Step 2), so an all-skipped head reaches this discriminator — and then
matches neither of the first two arms, because skipped checks **are** rows:
`ci_check_row_count` is non-zero and `total_count` is non-zero (the runs exist;
they skipped). Taken as two arms only, this moves the stall from Step 2 to 4d
rather than closing it. The full table, four rows because the untraceable case is
its own answer:

| Head shape | `ci_check_row_count` / `total_count` | Class |
|---|---|---|
| No check rows and no runs at all | both `0` | **never-fired** |
| No check rows because every workflow is path-filtered off | both `0` | **no-baseline** |
| Rows exist but **every** one concluded `skipped`, and each skip is explained by its workflow's own `on:` (branch/paths/event) | both **non-zero** | **no-baseline** — the same question, reached by a different route |
| Rows exist, all `skipped`, and you **cannot** establish why | both **non-zero** | **UNKNOWN** — do not sort it; say so |

The third row is `no-baseline` only when the skip is traced to the workflow
declining this commit — which is what path-filtering looks like once a workflow is
triggered rather than filtered out. **The trace is the test, and it is required:**
open each skipped check's producing workflow and confirm its `on:` block (event,
`branches`, `paths` — all three, not `paths` alone) excludes this head. ⚠️ A
`skipped` also comes from a job-level `if:` and from a `needs:` whose dependency
skipped; neither is `no-baseline`, and neither is measured here. If the trace does
not close, row 4 is the answer — **UNKNOWN is a verdict this table can return**,
and returning it is correct. Never default an untraced skip into the benign arm.

## Step 3 — CI red → fix in-session

When a check fails on a PR this session authored, fix it here (do not spawn).
**Classify from the failed job's STEPS before you read anything else** — the
first bullet below is that test, and the log is the second one, not the first.
Only once the classification says “real” do you read the failing run log
(**coord first** — `coord_ci_job_log_tail {repo, job_id}`;
`gh api repos/<owner>/<repo>/actions/jobs/<job_id>/logs` is the labelled fallback,
see "Coord doors for job and log reads" below — **never** `gh run view --log-failed`,
which on some gh builds prints nothing, exit 0, for a job that failed), and then
only for what it sends you to fix:

- **Transient infra** (rate-limit fetching a tool version, runner eviction,
  network, a self-hosted runner losing its GitHub session mid-job):
  `gh run rerun <id> --failed`. At most 2 reruns per head before treating as
  real.

  ⚠️ **`--failed`, never `--job`.** A run's check rows are its LATEST attempt's,
  so re-running one job of a run that also carries a required check can delete
  that check's green row: measured once, on `qontinui-coord#3551`, and it held
  the PR about 4 h. A `--failed` re-run also makes a new attempt; no case of one
  deleting a green row is recorded, which is not proof it cannot. An orphaned
  advisory job beside a green required one is left alone, or handled by a fresh
  head. Read the run's job list before any re-run. Diagnosis and recovery:
  `/merge-train-steward` (where your deployment provides it), its *A required
  check VANISHED* row.

  ⚠️ **Identify this class from the job's STEPS — `cancelled` is the minority
  shape.** Most infra kills on this fleet arrive as `conclusion: failure`, which
  is indistinguishable from a genuine regression at the RUN level, so the run
  conclusion cannot make this call and neither can a log grep. Fetch the jobs of
  the red run, once. `steps` is OPTIONAL on GitHub's job object, so the `// []`
  matters: a bare `.steps[]` aborts the whole filter mid-stream on exactly the
  job Tier 2 exists to catch, printing a partial list that reads like a complete
  one. `--paginate` matters for the same reason — one page silently
  truncates a wide matrix — and `per_page=30` because GitHub can answer a 100-job
  page of a large run HTTP 502. **Empty output is UNKNOWN, not “real failure”**: it
  means no `failure`/`cancelled` job on this run, so go back and re-read the
  run's own conclusion before concluding anything.

  **Coord first:** `coord_ci_run_jobs {repo, run_id, include_steps: true}` returns
  the same jobs without spending the shared user token (free from coord's
  observations when it has the run; otherwise one paced App read). Select the jobs
  whose `conclusion` is `failure` or `cancelled`; `steps[]` is present only with
  `include_steps: true`, and `steps_error` set means steps are ABSENT (UNKNOWN,
  not "no failed step"; `failed_step_count` still holds). A typed error
  (`github_app_budget_refused`, `github_app_unavailable`, `github_not_found`, …) or
  a tool that answers METHOD_NOT_ALLOWED / not found is "coord could not answer",
  not "no jobs" — use the fallback and say so.

  ```bash
  # FALLBACK (spends the shared user token) — only when coord_ci_run_jobs could not answer.
  gh api --paginate "repos/OWNER/REPO/actions/runs/<run_id>/jobs?per_page=30" --jq '.jobs[] | select(.conclusion == "failure" or .conclusion == "cancelled") | {name, conclusion, steps: [(.steps // [])[] | {name, conclusion}]}'
  ```

  **Coord doors for job and log reads.** Plan `2026-11-05-agent-github-reads-go-through-coord-not-the-shared-user-token`
  Phase 1e. Two read tools replace the REST reads above:
  `coord_ci_run_jobs` (jobs of a run id) and `coord_ci_job_log_tail` (a BOUNDED
  tail of one job's log: ≤200 lines and ≤64 KiB, anchored on the last `##[error]`
  line). Find the job id from `coord_ci_run_jobs` or `coord_pr_status`
  `.checks[].check_id`.

  - **Partial reads are partial.** `log_complete: false` / `fetch.read_capped`
    means the log was NOT read to its end and `total_lines`/`total_bytes` are
    null; `truncated` / `line_cut` mean the window was cut. Treat the tail as a
    partial view: a missing `FAILED` line is not evidence of its absence, and
    an empty/404 log keeps its existing meaning below (steps are the evidence).
  - **Steps gate the tier table.** Tier 1/2 below apply only when
    `include_steps: true` was passed AND `steps_error` is unset. Otherwise the
    steps are UNKNOWN: an absent or empty `steps` is NOT the Tier 2 “steps is
    empty” signal. Re-read via the fallback before classifying. `failed_step_count`
    alone never substitutes for the step scan.
  - **Log-dependent rows.** The Tier T remedy (“a test the log names
    `... FAILED`”) and Tier 3 (string grep) read a bounded tail; a miss there is
    not a miss in the log. Do not take it for “my diff touches no named test”.
  - **Argument types.** `run_id` and `job_id` are integers, not strings, e.g.
    `coord_ci_run_jobs {"repo":"owner/name","run_id":123,"include_steps":true}`;
    pass a `check_id` from `coord_pr_status` as an integer. `job_id` comes from
    the jobs read. The coord list states no page cap: if the job count looks short
    of the workflow's matrix, treat it as possibly truncated and use the fallback.
  - **Reachability.** Through a runner whose proxy allowlist predates these
    tools both answer METHOD_NOT_ALLOWED (`cause=drift`; qontinui-runner#2666).
    That is "the proxy could not carry it", not "coord has no answer": call
    coord's direct `/mcp` door with a device JWT, or fall back.
  - **Label the fallback.** Whenever you use `gh run view` / `gh api …/jobs` /
    `…/logs`, write one line in your status naming it as the fallback and why
    (`<the coord tool that failed>: <error or METHOD_NOT_ALLOWED>`), so the shared-token
    spend stays attributable.
  - `gh pr list --head` is **not** switched here: its coord field (Phase 2d,
    qontinui-coord#3823) is not yet served.

  ⚠️ **`(.steps // [])` is load-bearing, and CI guards the bracket
  spelling of it and nothing else.**
  `scripts/lint-command-frontmatter.py` **check #23** fails on the
  bracket-iteration spellings of the bug — including the trap family, where a
  `?` placed BEFORE the `[]` suppresses only the field access, leaves the null
  to be iterated, and still exits 5 while *looking* null-safe (`.steps?[]`,
  `.steps? []`, `.steps?.[]`). The `?` protects the iteration only when it lands
  AFTER the brackets. But the check guards `[]` iteration and **nothing else**:
  `steps` is just as null under `map`, `sort`, `keys`, `add`, `join`,
  `to_entries`, `any`, `all`, `flatten` and `group_by` — all re-measured to
  abort (jq 1.8.2), none guarded. Rewriting the projection above as
  `steps: (.steps | map({name, conclusion}))` reads as a tidy-up, aborts
  identically on the Tier-2 job, and **CI stays green** (measured). So reach for
  `(.steps // [])` whenever you change how the array is *consumed*, not only
  when you type brackets — a green run is **not** a proof this filter is
  null-safe. Full scope: check #23's docstring.

  | Tier | Predicate on the failed job | Reading | Remedy |
  |---|---|---|---|
  | **1 (primary)** | `conclusion == "failure"` ∧ `steps` non-empty ∧ **NO step has `conclusion == "failure"`** | infrastructure kill | **re-run it** |
  | **2** | `conclusion == "failure"` ∧ `steps` is **empty** | infra-unknown | re-run it |
  | **T (declared step timeout)** | `conclusion == "failure"` ∧ the job's check-run annotations carry a title containing `TIMED OUT` **and** `(not a verdict on this PR)` — read with `gh api "repos/OWNER/REPO/check-runs/<job_id>/annotations" --jq '.[] \| (.title // "") \| select(test("TIMED OUT.*[(]not a verdict on this PR[)]"))'` (an Actions job id IS its check-run id; match both words, not the one contiguous string — a build-phase kill was titled `TIMED OUT IN THE BUILD (not a verdict on this PR)` before coord unified its titles under the one marker, and older runs still carry it) | step killed at its `timeout-minutes` bound: the suite did **not** complete (a build-phase kill ran **no test at all**), the run is **inconclusive** | **re-run it** (counts against the 2 reruns); fix in-session only if your diff touches the file of a test the log names `... FAILED` |
  | **3 (confirmatory only)** | log contains `The runner has received a shutdown signal` or `lost communication with the server` | corroborates Tier 1/2 | **never sufficient alone** |
  | **none — deliberately untiered** | `conclusion == "cancelled"` (the jq above selects it, so it *will* appear in this output) | **no verdict reached** — the tiers are all keyed on `conclusion == "failure"`, and a cancel must not fall through them into "otherwise → genuine" | **Scope-dependent — read the note below before acting.** On a **PR head**: do not count it as a red. On a **main baseline**: the infra-cancelled class — apply the *matching* row of the steward's red-main remedies table (two remedies, each conditioned) |

  ⚠️ **`cancelled` is NOT `failed` — it reached NO verdict, and that is why it
  gets no tier.** The jq selects `cancelled` so you can *see* it; treating what
  you see as a red is the error. A cancel is a **stop**, not a verdict — the stop
  can come from a concurrency-group supersede, a `fail-fast` sibling, a manual
  stop, or the infra kill named above, and **none of those is a statement about
  your code** (mechanism, not a fleet measurement — do not cite this list as
  observed causes). Reading a cancel as a failure **hides PRs that are actually
  fixable**. Measured 2026-08-22:
  `qontinui-runner#1062` and `#1055` were both passed over as *"has failures
  beyond `security`"*, but those extras were `Clippy diff-scoped (advisory) →
  cancel` and `test (ubuntu-22.04) → cancel` — the latter cancelled after a
  **6 h** run. Both PRs were genuinely `security`-only (the stale-base class) and
  both went **fully green after a rebase**, #1055's previously-cancelled ubuntu
  job reaching a real verdict in **51 m**. So: when deciding whether a PR "has
  failures", filter on the **`fail`** bucket and report `cancel` **separately**;
  the remedy for such a cancel is normally a rebase onto current `origin/main`,
  not `gh run rerun`.

  ⚠️ **SCOPE — the paragraph above is about a PR's OWN head. On a MAIN
  baseline the remedy is the opposite, and this step serves both.** 4d's
  Legitimate-hold row routes `main-red` *into this classifier*, and there a
  `cancelled` job **is** the infra-cancelled class — it stays `RED(cancelled)` in
  the verdict vocabulary, and it never self-heals by waiting. **Which**
  remediation applies is conditioned; see the caveat below, and do not infer it
  from this paragraph. Coord's `auto_fix_red_main` is what the steward cites for
  the **case-1** shape; whether it also covers case 2b is **not stated there**, so
  do not treat it as a general answer for this class either. You
  cannot rebase `main`; looking for a rebase target there is looking for something
  that does not exist, and the red never clears. **The cancel is the same event on either ref — what differs is what you
  can DO to that ref, so the discriminator is WHOSE run is red, not the
  `cancelled` token:**

  | Where the cancelled job sits | Reading | Remedy |
  |---|---|---|
  | The **PR's own head** | no verdict reached; **both measured cases** (#1062, #1055) were the stale-base class | do not count as a red — rebase onto current `origin/main`, which you *can* do to a PR branch — run `landed-since.sh check` first (Step 4a.5). The rebased head is a push to that PR's branch, so the ⚠️ carries-the-push check under **Real failure** below runs before and after it, re-testing the PRE-rebase head |
  | **`main`'s baseline** (you got here from 4d's `main-red`) | `RED(cancelled)`, the infra-cancelled class | **you cannot rebase `main`** — go read the steward's red-main remedies table and apply the row that matches, **do not re-run reflexively** |

  ⚠️ **Do not shorten the main-baseline arm to "re-run it".** That table opens by
  warning that **two** remedies clear a red main and picking the wrong one proves
  nothing: `rerun_failed_jobs` is right only for a run that went red **at the tip**
  (case 1), while a run that went red at an **older** sha on a **path-filtered**
  workflow (case 2b) needs `gh workflow run <wf> --ref main` — a re-run there
  re-adjudicates the *stale* sha and tells you nothing about the
  tip. Row 1 is also **not reached by reading the run `conclusion`**. The condition
  travels with the citation, so cite the table rather than copying a remedy out of it.

  Both halves live in `/merge-train-steward`, where your deployment provides it: the PR-head half
  is the **"`cancel` bucket misread as a failure"** row; the main-baseline half is
  **row 1 of the red-main remedies table** (`RED(cancelled)`) and the verdict
  vocabulary beside it.

  ⚠️ **A flat job duration of ~600s / ~601s or ~902s with a step frozen at
  `completed_at: null` is GitHub's abandoned-job reaper, not a `timeout-minutes`
  expiry.** Do not read that round number as a configured timeout, and do not
  “fix” it by raising one.

  **The log grep is ranked last deliberately, and must never be the test.** It
  costs a full download per job; the GitHub-hosted OOM emits the **identical**
  string; and it is **blind to one of the two death shapes outright** — when the
  runner vanishes before flushing, `GET /actions/jobs/<id>/logs` **404s** and the
  frozen step is visible ONLY in the `steps` array. So an empty log read
  decides nothing in either direction. A 404 from the jobs endpoint is the
  vanished-runner shape (infra), and on some gh builds `gh run view --log-failed`
  prints nothing, exit 0, for every failed job it reads (gh 2.46.0, 2026-11-15:
  empty for all 9 failed Frontend CI runs read, while the jobs endpoint above
  served each failed Unit-test job's log it was asked for — finding `7f3d5ae8`). The `steps` array
  decides; read the log through the jobs endpoint.

  **ANY failed step means a genuine failure of that step** — Tier 1 requires
  ZERO, so the count that separates the two causes is zero-vs-nonzero. **The
  one carve-out is Tier T**, and it is checked BEFORE this rule: a step-level
  `timeout-minutes` expiry concludes as a plain `failure` (GitHub reports
  `timed_out` only at JOB level), so a killed step has exactly the shape of a
  genuine one and only the job's own annotation tells them apart. The job
  measures elapsed time against the bound and emits the marker itself
  (`qontinui-coord` `ci.yml`, `coord-db-tests`; coord's `ci_rework` nudge reads
  the same title). Do **not** read a `... FAILED` line in such a run as an
  artefact: the suite is serial, so it is a real recorded failure whose
  message the kill destroyed — the re-run is how you get it back. Plan
  `2026-09-23-a-coord-db-tests-step-timeout-reports-a-passing-test-as-failed`. The
  GitHub-hosted OOM is the nonzero case with exactly one (the build step, exit
  143), and it is **futile to re-run**: it needs a resource fix, not another
  attempt.

  If the re-run comes back with a genuinely **failed step**, the Tier-1/2
  classification was wrong: stop re-running and treat it as real. (Classify the
  re-run with the same table first: a Tier-T job ALWAYS has one failed step, so
  a repeat Tier-T annotation is still inconclusive and spends the 2-rerun bound —
  it is not the genuine failure this sentence means.) But a repeat
  **zero-failed-step** death is *still* infra — `qontinui-coord` run
  `32336379112` died the same way on attempt 2 (2026-08-20, both jobs on
  `msi-wsl`), so a re-run is not a guaranteed escape while the host is in that
  state. It just spends the second of your 2 permitted reruns, after which
  report the PR as **blocked-on-infra**, not as a code failure. Full derivation,
  counts and validation live in `/merge-train-steward` (where your deployment provides it) →
  “The `failure`-side discriminator is STEP-LEVEL”.
- **Real failure**: fix in the PR's worktree, commit, push. Bounded to ~3
  fix rounds per PR (per `feedback_autonomous_commit_ship`), counted across a
  dedicated lineage's invocations by `--round`; if still red, surface to the
  operator with the evidence and stop touching that PR.

  ⚠️ **Does that PR still carry the push?** A PR you are shepherding can land
  under you between one invocation and the next (or between your read and your
  push), and coord's ff-land normally leaves
  the branch in place — so the push succeeds and nothing carries the fix
  toward `main`. That includes the shape a re-read most easily misreads: an
  ff-land that leaves the PR **OPEN** (phantom-open) and moves its head to
  your new commit, which passes a naive re-check. Decide it by
  `knowledge-base/qontinui-specific/coord-ff-lands.md` → "Pushing to a branch
  whose PR may already have landed" — check before the push and again after
  it, re-testing the head you checked BEFORE pushing, and take that section's
  fresh-branch path when the PR carries nothing. A fix pushed onto a landed
  PR's branch consumes one of the ~3 rounds and changes nothing CI sees —
  which is why the check runs before the push, not after it.
- **Stale-green trap**: a PR can be green while main moved under it (e.g.
  alembic sibling heads — two migrations sharing one `down_revision`). When
  main has advanced since the PR's checks ran, re-verify the union: for
  migration-bearing PRs check `alembic heads` against PR ∪ main; a conflict
  here is a REAL failure to fix now (re-parent onto the new chain tip),
  because coord's speculative CI will hit it even though the PR looks green.

**Claim the PR before the first commit of every fix round** — the
`Transient infra` re-run above changes no head and needs no claim; a `Real
failure` fix and a stale-green re-parent do. Authorship does not keep coord's
own fixers off a head: coord's `pr_fix` dispatch, a Merge
Shepherd on another machine and a peer running this command all read one
exclusion, the reserved claim `coord_adopt_pr` writes (plan
`2026-11-18-merge-shepherd-subagents-and-cross-machine-anti-overlap` D3.3). So,
once Step 3 has decided to change the PR and before you commit:

In a dedicated exit (Step 2), the invocation's claim, taken in that exit's
item 1, already holds the head and covers this fix: skip the claim below,
push, and release that claim immediately after the push with `pushed_head`
(the exit's item 3), so the observe marker lands on the new head. Its `held_by` / UNKNOWN rule
(item 1) is the one that applies. The claim below, and its answer rules, are
for a closeout run, which holds no invocation claim.

```
coord_adopt_pr {repo: "<owner/repo>", pr_number: <N>, head_sha: "<current head, full sha>", action: "claim"}
```

- **`claimed`** — you hold the head. Fix, commit, push, then release:
  `{..., head_sha: "<the head you claimed>", action: "release", pushed_head: "<the FULL 40-character sha you pushed>"}`.
  With `pushed_head`, coord holds your pushed head with an observe marker while
  its CI runs, so no other worker picks up a head whose fix is already in CI. An
  abbreviated sha is refused, so read it with `git rev-parse HEAD`. If the
  release is refused because `pushed_head` is an unknown argument (a coord that
  predates it), release again without it.
- **`held_by`** — another worker holds this head (a coord fixer agent, or a
  session at `session:<uuid>`, which `coord_send_message` reaches). Do not push
  to the branch. Wait and claim again in a later round. `held_by` at tier 14 is
  someone's pushed head whose CI is still running.
- **`head_not_current`** — re-read the head and claim once more.
- **`capped`** — the PR's shared attempt budget is spent. Stop fixing it and
  report it as `blocked-legitimate` with the answer quoted.
- **`not_visible`**, an error, or no answer at all — if every door fails to
  carry the call (`coord-revive.sh call coord_adopt_pr '<json>'` is the
  fallback) — UNKNOWN.
  Make no commit to the PR this round; say so in the exit report.

Release every claim you still hold before you exit, whatever the outcome
(`action: "release"`, no `pushed_head` when nothing was pushed).

## Step 4 — Green-or-no-CI past threshold → diagnose via coord

⚠️ **Before concluding a PR is merely stuck, ask whether a REBASE-LAND would
even reproduce it.** If `git rev-list --merges origin/main..HEAD` is non-empty,
the branch carries a back-merge and coord's rebase land discards it — so the
resolution inside it is not in what lands. Run the oracle:

```sh
RO_BASE=origin/main RO_HEAD=<pr head> bash qontinui-claude-config/scripts/rebase-oracle-check.sh
```

`DIVERGENT-CONFLICT` (rc 1) says coord will park the PR **while GitHub reports
it CLEAN** — GitHub tests a merge, coord performs a rebase — which is a
diagnosis, not a stall. `DIVERGENT-SILENT` (rc 1) is worse and is why this
check belongs here: nothing anywhere reports it, the land looks clean, and the
pre-merge text ships. `NO-MERGES` or `EQUIVALENT` (rc 0) clears the question
and Step 4 proceeds normally; rc 2 is UNKNOWN and clears nothing. The remedy in
either divergent case is `git rebase origin/main` plus hand resolution, never
another back-merge — run `landed-since.sh check` before it (Step 4a.5). Detail:
`knowledge-base/qontinui-specific/coord-merge-train.md` → "Why a back-merge is
not a fix".

**Entry — at least two ways in, not one.** Enter on `first_fully_green_at` aged
past the threshold, **or** on a **`no-ci`** head whose `no_ci_since` (Step 2) is
aged past the same threshold. The
second clause is load-bearing: Step 2 forbids stamping `first_fully_green_at` on
a zero-check head, and Step 3's entry is "a check **fails**" — so without it a
never-fired PR satisfies neither step's entry and falls into a gap between them,
which is the exact silent stall 4d's `ci-pending` note exists to catch.

A clause whose stamp has not yet aged past the threshold is not waited on: it
is handed to the `time_elapsed` gate (c) of Step 2's dedicated exit (item 4), whose
continuation re-derives the stamp and enters here once it has aged [policy:
planning-and-scope/dependency-wait-and-resume].

**Third clause — a `cancel`-only head, and it is TERMINAL.** Enter also on a head
whose only non-passing check is in the **`cancel`** bucket, aged past the same
threshold. It matches neither of the two clauses above: it is **not green** (a
cancelled check is neither skipped nor passed, so `first_fully_green_at` never
stamps) and it is **not `no-ci`** (non-skipped check rows exist, so `no_ci_since`
never stamps); and Step 3's *"when a check **fails**"* entry does not admit it,
because Step 3 itself forbids reading a cancel as a failure.

⚠️ **This clause is an ENUMERATION, not the only door — do not justify it as
"otherwise the PR is invisible".** The catch-all below already admits this head
under its own predicate: a cancel is, in Step 3's words, *"no verdict reached"*,
and the catch-all says to enter Step 4 on any such shape. What this clause adds
is the **remedy** — the catch-all's advice is shaped for a check still pending,
and a settled cancel needs a rebase, not a wait. Where both read on the same
head, **this clause wins**: it is the more specific, and its remedy is the
actionable one.

⚠️ **Do not fold it into the `queued` shape below — the difference is what you
DO.** A `queued`-forever check has not settled, so "wait and re-read" is at least
coherent; a settled `cancel` has reached its final state and **waiting is
unbounded by construction**. It is also not hypothetical: it is the class
measured 2026-08-22 on `qontinui-runner#1062` and `#1055` (Step 3's `cancelled`
row), both of which went fully green after a rebase — so the PRs that reach this
clause are the *fixable* ones, which is exactly why leaving them undetected
costs the most. Diagnose at 4d as usual, but the remedy is normally the Step 3
`cancelled` row's — rebase onto current `origin/main` — not a re-run.

⚠️ **"At least" is deliberate — this list is NOT known to be exhaustive.** A head
carrying **any check that never reaches a verdict** — the clearest case being a
`queued` check run for a self-hosted label with **no runners** — is not green (a
check that never reaches a verdict means "all non-skipped checks pass" is never
satisfied, and **other checks passing does not help** — 4 green + 1 queued-forever
is still this class, so do not read the green ones as a reason the class does not
match), not `no-ci` (**non-skipped** check rows exist, so the 3-part signature
fails and `no_ci_since` never stamps — say *non-skipped*, since an all-skipped
head has rows too and IS routed by `no_ci_since`), and does not meet Step 3's "a check **fails**" entry.
It sits in the same gap, one class over. Coord's name for that shape is a
`ci-pending` hold with a **non-zero** `ci_check_row_count` — note this is a
*different* block reason code from `merge-state-unsettled` (checks incomplete vs.
GitHub's merge state not settled); do not treat the two as interchangeable names.
⚠️ **The adjacent "required context never reported" shape is NOT unenumerated —
do not double-count it.** 4d's **Coord defect** row already owns it as the
*phantom required-context wedge* (`merge-state-unsettled` dwell > 2× threshold on
a fully-green head, **coord#638**); route that one there, not here.
Enter Step 4 on the unenumerated shape too, aged past the threshold, and diagnose
at 4d. Named here rather than left silent: an unenumerated stall is the failure
mode this whole
step exists to prevent.

Never conclude "coord is thinking." Diagnose in this order; stop at the first
explaining cause.

⚠️ **Before running 4a–4d: "no red on `gh pr checks`" is not "this PR can
merge."** `gh pr checks` enumerates checks that EXIST on the head — a required
status-check context that never produced a check run at all (its workflow
died at `startup_failure`, or the workflow simply never triggered on this
branch) contributes NO ROW, not a red one, so the command's output is
systematically biased toward looking green: the failure mode **deletes**
evidence instead of adding it. `gh pr view --json mergeable` does not close
the gap either — `mergeable: MERGEABLE` reports the absence of a textual
conflict, never the satisfaction of a required-check ruleset. Treat "required
context missing/never reported" as its own stuck class here, distinct from
both **red CI** (Step 3) and **green but stuck for some other reason** (queue,
stacked dependency, coord itself wedged — the rest of 4d's table). The block
code alone does not settle the row. `required-checks-missing` is that row of 4d,
a **Legitimate hold**. `merge-state-unsettled` is Transient while young; past the
dwell it is the phantom arm of 4d's **Coord defect** row, except that a context
whose workflow died at `startup_failure` or never triggered on this head is a
**Legitimate hold**, by the two causes named below. Any other code, such as
`ci-pending`, is not settled by this split. Whatever the code, it is never a
lesser severity than a visible red — a PR can carry zero failing checks and still be
unmergeable. Where coord's PR-status surface (`coord_pr_status` / `/pr-status`)
is available, a `blockers` entry naming an unestablished required-check state
is the actionable signal here (a companion coord change is adding this
wording); treat it with the same urgency as a red check, not lower, since
`gh pr checks` alone will never surface it. Once the missing context is
identified, `startup_failure` (the workflow started and died) and "never
triggered" (the trigger/path filter excludes this branch) are different,
actionable causes — name which one you found rather than treating them as
interchangeable. Fix the trigger/path filter for the latter. For the former,
**do not re-run, `--failed` included**: the default is to move the head. The one
exception is a single full re-run (`gh run rerun <id> -R <repo>`, outside Step
3's 2-rerun bound) of a PR-head run whose latest attempt is `startup_failure`
with zero jobs, after an earlier attempt of that same run dispatched jobs that
ran steps. Read each attempt's jobs
(`GET repos/<r>/actions/runs/<id>/attempts/<n>/jobs`) to test that. Every other
shape stays un-re-run: the re-run is one-way on an undispatched run, and whether
`startup_failure` behaves the same is deliberately unmeasured
(`/merge-train-steward`, where your deployment provides it: the NEVER DISPATCHED
section and the *A required check VANISHED* and *Runs EXIST but none of them can
ever conclude* rows). Move the head only on a branch this session owns, otherwise
hand back to the author; run the carries-the-push check under **Real failure**
first, and Step 4a.5 if the push is a rebase. If the new head also ends in
`startup_failure`, treat the cause as not per-run: stop pushing, read the workflow file
and the run's annotations, and report the PR `blocked-legitimate`.

**4a. GitHub-side sanity** — `gh pr view --json isDraft,mergeable,mergeStateStatus,labels`:
draft, DIRTY (textual conflict → rebase it yourself), or a `coord:blocked` /
dependency label pointing at a still-open parent all explain the hold.
**Record `mergeable` as well as `mergeStateStatus`** — they are different fields
with different vocabularies (`DIRTY` is a `mergeStateStatus` value;
`MERGEABLE`/`CONFLICTING`/`UNKNOWN` are `mergeable` values), and 4d's `ci-pending`
note needs the `mergeable` one.

**4a.5. Before ANY rebase this command sends you to** — this DIRTY one, Step 3's
stale-base / `cancelled` remedy, the rebase-oracle's divergent case, and the
Step 6 recovery alike — ask whether a peer already LANDED the work *(plan
`2026-09-05-a-verification-report-never-states-the-tree-it-read` Phase 5)*:
`bash <workspace-root>/qontinui-claude-config/scripts/landed-since.sh check`.
Exit `1` names the commits, files and PR numbers that landed into the recorded
paths since the baseline — read them first, because the conflict may be a peer's
shipped copy of this PR's work, and resolving it re-proposes a duplicate. Exit
`3` is INCOMPLETE and never an all-clear. The baseline is keyed on the session
id (`$QONTINUI_AGENT_SESSION_ID`, else `$CLAUDE_CODE_SESSION_ID`) of whoever ran
`record` at `/preflight` step 4b or `/implement-plan` Step 0.45, so a
continuation or babysitting session reads no baseline and gets `3` (or `2` with
no id at all) — pass `--baseline ~/.qontinui/landed-since/<recording-session-id>.json`
when you know that id, and otherwise report the probe as UNKNOWN rather than
reading it as clean.

**4b. Coord liveness** — sample `https://coord.qontinui.io/health` 4–8×:
exactly one replica must report `is_leader: true`. No leader = coord outage →
skip to Step 6 with class `coord-down`. **This is no longer a "CLAUDE.md
hand-merge exception"** — that phrasing cited text CLAUDE.md no longer carries.
A `coord-down` PR enters Step 6, where the merge is yours through
`scripts/agent-direct-merge.sh`. Its notification is coord-carried, so with coord
fully down the merge can exit 5 (merged, not notified) when the HTTP twin is
down too. Post the notification by hand once coord answers.

**4c. Coord's verdict** — read the event stream through the AGENT door. Never mint
an operator credential for it: `GET /pr-merge/events/<owner>/<repo>/<pr>` and its
sibling `GET /pr-merge/verdict/<owner>/<repo>/<pr>` are FLEET routes (coord gates
them on `FleetPrincipal`), so any coord device or agent JWT reads them. Over MCP,
`coord_pr_merge_verdict {repo, pr_number}` serves the same verdict derivation. The
SSM-password Cognito mint this step used to carry is RETIRED (served policy
`coordination` `operator-bearer-for-tenant-scoped-reads`, amended after coord finding
`67bbd8ce-9ed2-4e54-9938-15980cd8447e`): it put the operator's own password into an
agent's process for a read that never needed it.

```powershell
# Any LIVE coord device or agent JWT. Never echo it; the header stays in-process.
function Test-JwtLive([string]$t) {
  if ($t -notmatch '^[\w-]+\.([\w-]+)\.[\w-]+$') { return $false }
  $p = $Matches[1].Replace('-', '+').Replace('_', '/'); $p += '=' * ((4 - $p.Length % 4) % 4)
  $exp = ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($p)) | ConvertFrom-Json).exp
  return ($exp -gt [DateTimeOffset]::UtcNow.ToUnixTimeSeconds() + 60)
}
$tok = $env:COORD_DEVICE_JWT
if (-not (Test-JwtLive $tok)) {
  $tok = Get-Content -Raw "$HOME/.qontinui/coord-device-jwt" -ErrorAction SilentlyContinue
  if ($tok) { $tok = $tok -replace '^\s*(Bearer\s+)?', '' -replace '\s+$', '' }
}
if (-not (Test-JwtLive $tok)) {
  # The anonymous bootstrap mint: a device-subject agent JWT, no secret at rest.
  # Device id in the fleet order: $env:QONTINUI_MACHINE_ID, then machine.json
  # `device_id`, then its legacy `machine_id`. No id means no POST.
  $m = $null
  $mf = "$HOME/.qontinui/machine.json"
  if (Test-Path -LiteralPath $mf) {
    try { $m = Get-Content -Raw -LiteralPath $mf | ConvertFrom-Json } catch { $m = $null }
  }
  $dev = $env:QONTINUI_MACHINE_ID
  if (-not $dev -and $m) { $dev = if ($m.device_id) { $m.device_id } else { $m.machine_id } }
  if ($dev) {
    $req = @{ device_id = "$dev" }
    if ($m -and $m.active_tenant_id) { $req.tenant_id = "$($m.active_tenant_id)" }
    try {
      $tok = (Invoke-RestMethod -Method Post -Uri 'https://coord.qontinui.io/agents/credential' `
        -ContentType 'application/json' -Body ($req | ConvertTo-Json -Compress)).token
    } catch {
      # No bearer rides on this request, so its error body carries no secret.
      # A 422 tenant_ambiguous here is the case the note below tells you to act on.
      Write-Warning "bootstrap mint refused: HTTP $($_.Exception.Response.StatusCode.value__) $($_.ErrorDetails.Message)"
      $tok = $null
    }
  }
}
if (Test-JwtLive $tok) {
  $h = @{ Authorization = "Bearer $tok" }
  Invoke-RestMethod -Uri "https://coord.qontinui.io/pr-merge/events/<owner>/<repo>/<pr>" -Headers $h
} else {
  Write-Warning 'no live coord token from any rung: the coord verdict is UNKNOWN (run /coord-revive)'
}
```

A leading `Bearer ` is stripped so a token file saved with that word does not
produce a malformed header. A device bound to several
tenants may get `422 tenant_ambiguous` from the bootstrap mint when
`machine.json` names no `active_tenant_id`: set `$req.tenant_id` to the tenant
that owns the repo. On such a device every rung's token acts in ITS tenant, not
necessarily the repo's, so an empty or `pr_not_found` answer is UNKNOWN until
the token is re-issued under the tenant proven to own the repo. When no rung yields a
live token, the read is UNKNOWN — run `/coord-revive`, which walks the same doors
and names the dead one; never fall back to an operator password.

From the newest events read: the latest `predicate_eval`'s
`block_reason_code` + `detail`, any `unlandable_cycle` rows (and their
`cycles` counter), and whether the newest `hydration.head_sha` matches the
PR's CURRENT head (mismatch = stale ingest). Also useful, on the same token:
`coord_pr_status` `dep_edges` for the PR's dependency edges, and
`GET /merge/queue` (an in-flight proposal means coord is actively landing it —
WAIT, do not race it). `GET /pr-merge/graph` is tenant-scoped: it answers a
device or agent JWT `403 tenant_not_resolved`, so it is not an agent read.

**4d. Classify** the `block_reason_code`. `<session-workdir>` is the coord-revive skill directory's root: the session
workdir the runner provisioned the skill into, else — for a hand-started session
whose cwd carries no copy, as most agent worktrees do not — a checked-out copy
of your deployment's agent config. Substitute it; an unsubstituted
`<session-workdir>` produces `No such file or directory`, which is a paste
error, not a missing door.

| Class | Codes / signals | Action |
|---|---|---|
| **Transient — wait** | `ci-pending` (**only once you have PROVEN CI actually fired — see the note under this table**), `below-green-dwell`, `merge-state-unsettled` (young), in-flight proposal in `/merge/queue` | Nothing in-session. Reset no clocks; hand the re-check to Step 2's dedicated-exit re-check, gate (e): a `time_elapsed` of `--threshold` carrying the continuation, bounded by `--rechecks` (at 3: hand the PR to coord and record a finding), never to a live wait. |
| **Legitimate hold — fix the cause, NEVER bypass** | `ci-not-green`, `main-red` (except on the red-main fix PR itself, labelled `coord:red-main-fix`: it is the one PR that cannot pass a red main, so ask coord's expedited door for it first (Step 5a). Where the door did not serve it, in parallel with the door and unchanged, `scripts/agent-direct-merge.sh` may merge it as before, under `direct-merge-with-notification`. Where it did serve it, the script may merge it only under Step 5a's recovery condition), `main-status-unknown`, `not-open`, `required-checks-missing`, `behind-main-or-unstable` (DIRTY), `auto-merge-disabled`, `dry-run-mode`, `escalate-path-matched`, `has-cross-repo-dependency` via `stacked-on` with parent still open, `has-cross-repo-dependency` whose detail reads `waits-on:<repo>#<n> (declared upstream via that PR's coord:upstream-of label; …)`, `dependency-upstream-closed` (both: see the `waits-on:` note under this table) | Fix in-session (rebase, fix CI). For `escalate-path-matched`, read what coord is actually waiting on and fix THAT — see the note under this table; never route around it (no recovery merge, no override you arrange yourself). ⚠️ For `ci-not-green` **and `main-red` alike, run Step 3's step-level classifier on the failed job FIRST**: a Tier-1/2/T kill is not a cause to fix, it is a re-run — of main's own run in the `main-red` case — and it will **never** self-heal on its own. A `main-red` hold is a legitimate hold either way, but the remedy is not the same one. |
| **Coord defect — recover + remediate** | `unlandable_cycle` spinning (cycles > ~5) with all members green (unless its code is `has-cross-repo-dependency` or `dependency-upstream-closed` -- a stale or retracted dependency row: clear it at its source with Step 5 lever 2, because Step 6's door refuses both codes); `merge-state-unsettled` dwell > 2× threshold on a fully-green head (phantom required-context wedge, coord#638 — **unless the missing required context's workflow DID run on this head and that run's latest attempt is a 0-job `startup_failure`, or the workflow never triggered on this head because its own `on:` filter excludes it: that is no coord defect but a Legitimate hold, so follow the matching arm of Step 4's preamble**); latest hydration `head_sha` ≠ current head for > 1h (stale ingest); predicate `result: pass` with no landing and no queue entry for > 1h; `has-blocking-label` on a live PR (retired code — should be extinct) | Step 5 → 6. |
| **Coord down** | no leader across 4–8 health samples, **and** `bash <session-workdir>/.claude/skills/coord-revive/coord-revive.sh --floor-claim` printed a `FLOOR-CLAIM:` block reading `verdict=FLOOR` — paste it into the report. `verdict=UNKNOWN` (exit 5: sampled under this box's own load) is NOT this class; wait for the builds to finish and sample again | Step 6 directly — the merge through `scripts/agent-direct-merge.sh`; expect exit 5 (merged, notify later) while coord is down. |

**A `waits-on:` from an upstream's `coord:upstream-of=` label is a hold,
never a coord defect.** The label on `<repo>#<n>` orders this PR after it.
The labeled upstream never shows a code for its own `upstream-of` label,
which is Neutral. Read this PR's `coord_pr_status` → `dep_edges` entry for
the upstream (`kind: "upstream_of"`, `self_waits: true`):

- **Upstream open:** shepherd `<repo>#<n>`. This PR lands after it.
- **Upstream closed without landing** (`parent_state: closed`,
  `satisfied` not `true`; the code and the detail do not change): coord keeps it
  as a parent on purpose, fail-closed. `dependency-upstream-closed` reports
  the same state for a closed `stacked-on`/`downstream-of` parent. Re-anchor
  the label onto the successor PR or, when the dependency is obsolete, drop
  it. Either way, remove it from `<repo>#<n>` with Step 5 lever 2's
  mechanics: setting it on the successor alone leaves this PR stranded. For
  `dependency-upstream-closed` the label sits on this PR instead. Removing
  it on GitHub, plus any `Coord-Downstream-Of:` / `Coord-Stacked-On:` body
  line, is enough for a `downstream-of`, because hydration then prunes that
  row from every source after a grace window. A `stacked-on` also leaves an
  edge this PR owns, and hydration does not re-sync it, so afterwards fire
  one `pull_request` event on THIS PR (lever 3's no-op label touch).
- **The two PRs wait on each other:** the declarations contradict. Usually
  one PR carries both `coord:upstream-of=X` and `coord:downstream-of=X`, and
  its card shows `direction_conflict: true`. Two `downstream-of` labels naming
  each other also deadlock, and no flag shows it. Remove the wrong one, an
  `upstream-of` with lever 2's mechanics, a `downstream-of` as just
  described.

Never recover-merge past any of these. Step 6's `--override-gate` is not a
remedy for a declared ordering.

**`escalate-path-matched` is a hold with a named pending gate — read it before
deciding who acts.** `coord_pr_merge_verdict {repo, pr_number}` returns an
`escalate` block for exactly this code — `category`, `disposition`,
`pending_gate` and a precise `reason` — and `pending_gate` decides the next
step. It is never bypassed, whatever it says: no recovery merge (Step 6 does
not apply to this code), no override arranged by the agent.

| `pending_gate` | What coord is waiting on | Action | Exit state |
|---|---|---|---|
| `migration_classifier` | the migration failed coord's additive-safety classifier (`qontinui-coord` `crates/coord/src/pr_merge/migration_classifier.rs`); `reason` names the op | Fix the named op in the migration and push — `auto_if_provably_safe` then lands it with no human. If the op is fine and the CLASSIFIER is wrong, fix the classifier in qontinui-coord (plan → `/vet-imp`) and file a finding; the PR waits on that fix — or, if the op is intended, clear it through the evidence door as an `agent` hit (step 6 below) | `fixed-and-gated` (migration fixed, or evidence bundle accepted and the hit cleared) or `blocked-legitimate` (classifier fix in flight) |
| `reversal_gate` | the repo's `Migration Reversal Gate` check at the head is absent or not green | Fix that check | `fixed-and-gated` |
| `migration_disposition` | coord could not EVALUATE the migration (fetch failure, no GitHub App client, file missing at head) — not a check | Fix the cause `reason` names; if transient, re-evaluate (`coord_reevaluate`) | `fixed-and-gated` |
| `secret_scan` | the secret scan must pass, and THEN an operator override is still required | Get the scan green, then ask the operator — secrets is closed-list item 1 | `operator-escalated` |
| `awaiting_operator_override` | category `infra` / `dependencies` / `other`, any disposition — and also a `migrations` hit whose policy is `block_hard` / `block_soft`, or any hit on coord's secret floor. ⚠️ **Off the floor, the string predates coord's evidence door and does NOT mean operator-only** — coord's own `next_action` names the door for those hits, migrations included; only for a floor hit does it say operator-only, and mean it | Read the per-hit `clearable_by` table (next note) and act per hit: `agent` → submit an evidence bundle (a `migrations` hit adds the conditions in step 6 below); `operator` → ask the operator with a recommendation (closed-list item 2) | `fixed-and-gated` (bundle accepted, every hit cleared) or `operator-escalated` (an `operator` hit remains) |

**Read `clearable_by` per HIT before deciding anyone but you acts — the
verdict's `escalate` block does not carry it.** Coord appends a per-hit table
(`path | glob | category | disposition | clearable_by`) to the merge-gate check
run, and the same content flattened into `coord_pr_status` `blockers`
(`escalate-path hits: agent: …; operator: …`). It is computed from the head's
FILES (`qontinui-coord` `pr_merge::escalate_evidence::clearable_by` /
`escalate_hit_rows`), so it is present even while an earlier tier masks the
escalate one — the line then reads "pending behind `<code>`". That names a
masking tier only when `<code>` is a real block code; then clear that tier
first. **`none` is not one:** coord renders the verdict code `none` as a masking
tier (`qontinui-coord` `mcp/tools.rs`, the `masking` match beside the
`hit_table_blocker_line` call, which treats only `escalate-path-matched` and an
absent code as unmasked; an absent code renders no line at all), so ``pending behind `none` `` names no tier at all.
`none` is the PASS code: the predicate has already decided those hits do not
block, and the line beside it is a card display defect. Do not wait for a
`none` tier to clear (it never will), and do not spend a review on those hits
for this reason — if the PR still does not land, re-evaluate it once (Step 5,
lever 1) and treat the hits as blocking only if the fresh code is
`escalate-path-matched`. The steward's Step 2 row **Green candidates discarded
at the land seam** is the same case seen from the train. One PR can carry hits with different values; each is handled on its own:

- **`agent`** (`infra`, `dependencies`, `other`, `migrations`, off the secret
  floor, in every disposition including `block_hard`) — you clear it. Call `coord_submit_escalate_evidence` (on the device default tool
  set; HTTP twin `POST /pr-merge/repos/:repo/pulls/:number/agent/escalate-evidence`;
  both run the one core `pr_merge::escalate_evidence::submit_escalate_evidence`).
  Arguments `{repo, pr, head_sha, hits, review, independence, category_proof?}`
  — note `pr`, not the verdict tool's `pr_number`. Gather, for the CURRENT head:
  1. `head_sha` — the PR's head now; a push after submission invalidates it.
  2. An independent review of THIS head, recorded as a
     `Coord-Reviewed-Head: <sha>` line in the PR body. Coord harvests that
     trailer into a `coord:reviewed-head=` label and reads it itself
     (`predicate::review_evidence`) rather than trusting `review`, which is
     just your reference to it.
  3. One `hits[]` entry per `agent` hit — evidence is all-or-nothing per head
     (`hits_uncovered`). Each `disclosure` must QUOTE, verbatim, a line from
     that file's diff at this head and say why the change is acceptable; coord
     checks the quote mechanically. A `category_proof` does NOT replace that
     grounding (`check_hit_evidence`) — quote the diff anyway. Coord builds
     predating qontinui-coord#2642 (`d2bcce3be`) still describe the tool as if it did.
     The quoted line is a changed (`+`/`-`) line of 12 or more non-whitespace
     characters, matched after whitespace is collapsed and never case-folded;
     in a file that has any such line, only such a line grounds. A file whose
     changed lines are ALL shorter (a one-line `.gitignore` reading `/target`,
     or, once step 4's audit is met, a `"libc",` `Cargo.lock` edit) cannot be
     grounded on a coord build that does not serve qontinui-coord#3435: it is
     refused `disclosure_unverifiable` with cause `no_quotable_lines` (over
     MCP, a message that opens "could not be obtained" but says the section
     "has no quotable changed line" — this cause, not a fetch failure). On a
     build that serves it, quote one short changed line that holds a letter or
     digit WHOLE — in backticks, single quotes or on a line of its own, EQUAL
     to the line, never a substring — and name its hunk's `@@ -a,b +c,d @@`
     range copied exactly as the diff prints it, in a disclosure of at most
     4096 bytes that names no more hunk ranges than the file has hunks
     (`escalate_evidence::disclosure_is_grounded`). A short line with no letter
     or digit (`}`, `};`) never grounds, on any build. Whether the serving
     build has #3435: its land commit — #3435's, or that of a PR adopting it
     (`coord_pr_status` `merge_commit`, once `land_stamp` reads `terminal` or
     `current_head`) — must be an ancestor of the `build_sha` that
     `GET https://coord.qontinui.io/health` serves; then
     `git merge-base --is-ancestor <merge_commit> <build_sha>` in a fetched
     qontinui-coord checkout exits 0 when it is, 1 when it is not, and 128 (a
     sha the clone lacks, or a `build_sha` of `unknown`) is UNKNOWN. No build
     has it until #3435, or a PR adopting it, lands. The refusal tells too: a
     file whose changed lines are all short, at least one holding a letter or
     digit, is refused `no_quotable_lines` only by a build without #3435 (a
     punctuation-only file is refused that way by every build).
  4. A `dependencies` hit additionally needs a `category_proof` (version-only,
     first-party provenance) or `package_audit` entries
     `{package, publisher, verified}`; without one it is `dependency_not_audited`,
     and the block carries your recommendation to the operator instead.
  5. `independence` `{claim, verified, against}`, all non-empty. A subagent
     handed the diff and not your reasoning qualifies, sharing your device
     credential included — the recorded claim is the control.
  6. A `migrations` hit — a migration the classifier REJECTED (a planned
     `DROP`, a rewrite), or one under a `block_hard` / `block_soft` policy the
     classifier never ran on — additionally needs: the `Migration Reversal
     Gate` green at this head (coord reads it itself, and re-reads it at every
     evaluation); ONE migration file per bundle, and not a merge revision; and
     no change on the same head to what defines the gate (CI workflows or
     actions, the alembic config). An additive migration the classifier
     CLEARED is not a blocking hit, so the bundle does not cover it.
     (`qontinui-coord` `escalate_evidence::clearable_by`, since
     qontinui-coord#2869, `26fef6b6` + `86fde506`; builds before it answered `classifier` here and
     refused the hit `not_agent_clearable`.)

  The credential must be holder-issued (the anonymous `POST /agents/credential`
  mint is refused) AND carry the `introspect` scope — the anonymous
  `POST /agents/allocate` mint is holder-issued but lacks it, and is refused
  too. Read the credential's claims before submitting, not after a refusal
  (over MCP these two credential refusals come back as a message with no code;
  every refusal from the shared core reads `<code>: <message>`). Coord recomputes the hits,
  announces the clearance to the operator feed, and only then writes the marker
  itself. Refusals name the failed check: `head_moved` (re-submit against
  `current_head`), `review_not_for_head` (add the trailer), `disclosure_not_grounded`
  (quote the diff as step 3 says), `dependency_not_audited`, `reversal_gate_not_green`
  (retryable once the gate runs green — but when coord could not READ the gate
  (the Unknown arm) read the cause before retrying: over MCP it is in the prose,
  `(cause: job.read http_status=403)`; over HTTP it is the body's `cause` /
  `http_status` when present; and it is structured on `coord_pr_status`
  `last_escalate_refusal` (`null` = UNKNOWN). Do NOT loop: on "not retryable"
  / `needs: coord_fix` (the same cause recurred across re-read windows) report
  the coord defect instead of resubmitting; on a wait — the prose "after
  <time>", a `coord_query_outbound_budget` pointer or `retry_after_secs=<n>`, the body's
  `cooldown_until` / `retry_after_secs` — wait that long before one retry),
  `reversal_gate_untrusted` (the head
  also changes the gate's definition — land that separately first),
  `migration_not_singular` (split the migrations, one per head),
  `not_agent_clearable` (an `operator` hit was named), `notification_failed`
  (retryable; no marker was written), and `disclosure_unverifiable` (no marker
  was written; whether a retry helps is decided by its cause, never assumed —
  the HTTP twin's JSON body carries `cause` and `retryable`, while over MCP
  the refusal is the one line `<code>: <message>`, whose message says
  `retryable` or `not retryable` and names the cause in prose). Two of its
  causes, `patch_unavailable` and `not_in_listing`, read differently on a
  coord build that serves the mirror change (the coord PR citing plan
  `2026-11-03-escalate-evidence-mirror-grounds-patchless-files`; see the
  next paragraph). On a build without it, only `fetch_failed` whose last read
  failed transiently answers `retryable: true`: resubmit, and on a cool-down
  (the body's `cooldown_until`) resubmit the SAME bundle unchanged when the
  message says.
  Every other cause comes back unchanged on resubmission. A file refused
  `no_quotable_lines` whose changed lines are all short, at least one holding
  a letter or digit, grounds only by step 3's whole-line quote once a build
  serving qontinui-coord#3435 is live; until then no bundle clears it, so the
  PR is `blocked-legitimate` (the coord fix is in flight), or, if it cannot
  wait, ask the operator as below. On a build without the mirror change,
  `not_in_listing` is GitHub's 3,000-file listing cap — split the PR.
  A non-retryable `fetch_failed` means coord could not read the diff at all
  (`unified_cause` / `files_api_cause`, or the message, name the failed read;
  nothing in your bundle caused it). That, `patch_unavailable` on a build
  without the mirror change (binary, or the file's own diff too large),
  `not_in_diff`, `ambiguous_section`, and a `no_quotable_lines` file with
  nothing to quote (binary, rename, mode change, punctuation only) leave no
  disclosure that can ground the hit — ask the operator for the override with
  a recommendation (closed-list item 2), naming the failed read where that is
  the cause.

  **On a coord build that serves the mirror change, a file GitHub serves no
  patch for is grounded on coord's own mirror: `patch_unavailable` or
  `not_in_listing` alone sends it to neither the operator nor a split.**
  GitHub serves no `patch` for a file whose own diff is too large or that
  falls past the PR's cumulative diff limit, and its listing stops at 3,000
  files. A build serving the coord PR citing plan
  `2026-11-03-escalate-evidence-mirror-grounds-patchless-files` reads such a
  file's section from coord's bare mirror instead — the PR's pinned head
  against its merge base, in GitHub's patch format — and grounds the
  disclosure on it by step 3's rules, unchanged. On such a build:

  - Quote the file from its section of the whole read
    `git fetch origin <base> && git diff --unified=3 --inter-hunk-context=1 --find-renames -l1000 origin/<base>...<head>`
    (`git fetch origin pull/<n>/head` first when your clone lacks `<head>`).
    For a file whose changed lines are all short, name the `@@` range THAT
    command prints: git's default `--inter-hunk-context=0` splits hunks
    GitHub fuses, so a range copied from it can differ, and a range that
    differs is refused. The exception is a section coord grounded during
    its own GitHub cool-down: it reads at `--inter-hunk-context=0`, so a
    refusal there names that command, and you quote from it. Read the PR
    whole; never narrow a renamed file to
    `-- <path>` alone, which turns it into a whole-file add — use
    `-- <previous path> <path>`. `coord_submit_escalate_evidence`'s own
    description says the same on such a build.
  - Read `patch_unavailable` / `not_in_listing` together with their `mirror`
    field, the code naming why coord's mirror could not stand in for that
    file: the HTTP twin's body carries it beside `cause`, and the MCP line's
    message names it. `retryable` is derived from that code, so resubmit on
    `retryable: true` — the transient codes `no_mirror` (coord has begun a
    background clone, which can take minutes), `fetch_failed`,
    `fetch_timed_out` and `diff_failed` (coord's own git against its mirror,
    not a GitHub read), and `busy` (another grounding holds coord's permit).
    `head_absent` is `retryable: true` as well, but resubmit only after
    re-reading the head, as the next bullet says; if `head_sha` is unchanged,
    the same bundle is the right resubmission.
  - On `mirror: head_absent`, coord's fresh fetch lacks the head you named:
    GitHub's pull ref lags, or the head moved. Re-read `coord_pr_status` and
    resubmit at its `head_sha` (a head that moved needs steps 1-3 again).
    Never ask the operator for it.
  - Ask the operator only when `mirror` names a non-retryable miss (for
    example `too_large`, `disagrees_with_github` or `not_in_mirror_diff`), and
    name that code in the ask — closed-list item 2, with a recommendation.
  - A `disclosure_not_grounded` or `no_quotable_lines` refusal carrying
    `section_source: "mirror"` was judged against the mirror's section; its
    message names the command and the `merge_base` coord read, so re-quote
    from that output. A binary file's mirror section still offers nothing to
    quote, so it stays the operator's, as above.

  Whether the serving build has the mirror change: that coord PR's land
  commit — or that of a PR adopting it (`coord_pr_status` `merge_commit`, once
  `land_stamp` reads `terminal` or `current_head`;
  coord's work-unit citation list for that plan stem names the PR) — must be
  an ancestor of the `build_sha` that `GET https://coord.qontinui.io/health`
  serves, read with `git merge-base --is-ancestor <merge_commit> <build_sha>`
  exactly as for #3435 above (exit 0 it is, 1 it is not, 128 UNKNOWN). No
  build has it until that PR, or a PR adopting it, lands. The refusal tells
  too, one way only: a `patch_unavailable` / `not_in_listing` refusal that
  carries a `mirror` code came from a build with it. One without the code
  settles nothing — read the build as above.

  Verify by read — re-read `coord_pr_merge_verdict` — never by the call's own
  success.
- **A migration the classifier rejected** — two remedies, and the choice is
  yours. If the op is avoidable, fix it in the migration and push (the
  `migration_classifier` row above). If it is intended, clear it through the
  door as an `agent` hit (step 6). Under `block_hard` / `block_soft` the
  classifier never runs, so the door is the remedy; coord's own `next_action`
  (`merge_verdict::escalate_next_action_on_floor`) names it, with an operator
  override or an `auto_if_provably_safe` policy change as the alternatives.
- **`operator`** — a `secrets` hit is the `secret_scan` row (get the scan green,
  then ask the operator). A non-secrets hit on coord's compiled-in secret floor
  has no scan step and is an operator override only. The floor is empty
  today; the rule is by class.

**The override is a human decision by design, not a mechanical act.**
`coord_attest_escalate_override` requires the `strategy_admin` scope precisely
so that no device or agent token can self-clear its own escalation
(`crates/coord/src/mcp/tools.rs`, the override tool's authorization comment).
Where the table says ask, the ask is the review decision itself — "review this
change, then override or reject" — never a request to press a button, and
never a reason to build an agent-clearable path around it. Coord's evidence door above is not such a path: it is coord's own, it grants no
scope, and coord writes the marker; the override tool stays operator-only.

**When an ask is owed is served policy, not this file** — read it fresh
(`/policy`) rather than from a copy here: [policy: `escalation-bar`
`escalation-closed-list`] (whose anti-triggers include "high blast radius
alone, when a verification gate exists") and, for migrations, [policy:
`production-and-cost` `pipeline-deploys-are-not-adhoc-mutation`]. Ask through
`/ask-operator`, with a recommendation, naming the closed-list item.

This note replaced an unconditional "surface to the operator via
`/ask-operator`". On 2026-09-18 that sent an additive migration PR
(qontinui-web#1393) to the operator when coord's `pending_gate` was
`migration_classifier` — a rejection the author could fix (finding `bff69ae4`).

⚠️ **`ci-pending` is transient only if CI actually FIRED. When it never fired
it is PERMANENT, and waiting on it is an unbounded wait on a state that cannot
change.** A **CONFLICTING** PR gets no new `pull_request` workflow runs *at all*
— GitHub cannot compute `refs/pull/N/merge`, so it schedules nothing: not
queued, not skipped. No runs ⇒ no check rows ⇒ coord parks the PR in
`ci-pending` forever. The trap is that such a PR has **no FAILING checks**, so
any sweep that counts reds reports it healthy. 4a's `DIRTY` triage does catch the
**CONFLICTING** half — but the **never-fired-yet-not-conflicting** half passes 4a
clean and arrives *here*, where this table would have you wait on it forever.
Prove which one you have *before* handing the PR to a gate as transient:

- `/reevaluate` reports `input_freshness.ci_check_row_count: 0`, **and**
- `gh api "repos/<owner>/<repo>/actions/runs?head_sha=<FULL 40-char sha>"`
  returns `total_count: 0`. ⚠️ Use the **full 40-char** sha — a short sha
  returns a silent `200` with `total_count: 0` and fakes this exact symptom.

⚠️ **Both counters non-zero does NOT settle it — that is a third answer, not a
"no".** An **all-skipped** head has rows and runs (they skipped), so this two-part
proof returns neither `never-fired` nor its negation, and an agent instructed to
"prove which one you have" is left with a test that cannot produce an answer for
the head Step 2 just routed here. Read the counters as: **both zero** → the
never-fired proof holds, continue below; **both non-zero with ≥ 1 non-skipped
check** → CI did fire, this note does not apply; **both non-zero with EVERY check
`skipped`** → go back to Step 2's *THREE causes* table, whose rows 3 and 4 sort it
(`no-baseline` when each skip traces to its workflow's own `on:`, UNKNOWN when it
does not). Do not force that head into either arm here.

Then split on the `mergeable` value 4a recorded. ⚠️ **That field is TERNARY.**
GitHub's GraphQL `MergeableState` enum is exactly `MERGEABLE | CONFLICTING |
UNKNOWN` — verified 2026-08-25 by reading the live schema, so this is checkable
rather than remembered:

```bash
gh api graphql -f query='{ __type(name: "MergeableState") { enumValues { name } } }' \
  --jq '.data.__type.enumValues[].name'
```

`UNKNOWN` is the not-yet-computed state, and **a two-armed split silently routes
it into whichever arm you wrote first.** How OFTEN this class reads `UNKNOWN` is
**not measured** — #347 recorded no `mergeable` values for the 9 dev-notes PRs —
so do not reach for the third arm expecting it; handle it because the enum has
three values and a missing arm is a silent misroute:

- **`CONFLICTING`** → **resolve the conflict; CI follows.** `gh pr close && gh pr
  reopen` is a **no-op** here — it succeeds and schedules nothing (verified on
  plans-repo PRs #203, #84 and #78). Do not go hunting for disabled
  Actions or a missing workflow file; that is the wrong diagnosis.
- **`UNKNOWN`** → **not an arm — re-read it.** Poll `mergeable` again after a
  short delay and act only on a settled value. `UNKNOWN` is UNKNOWN, never a
  quiet synonym for `MERGEABLE`; guessing costs you a close/reopen that does
  nothing and leaves the PR exactly as stuck.
- **`MERGEABLE`** with CI simply never fired → `gh pr close <n> && gh pr reopen
  <n>` fires `reopened` and schedules it, with no content change, no new commit
  and the same head sha (verified on plans-repo PR #153: green in ~20 s,
  which then let coord reach its real verdict, `[already-landed] — close this
  PR`). ⚠️ A `MERGEABLE`/`CLEAN` read is **GitHub's merge test passing**, never
  "coord can rebase this" — measured 2026-08-19, plans-repo PR #148 read
  `mergeable: MERGEABLE, mergeStateStatus: CLEAN` while coord held a **terminal
  `conflict`**, stuck 30.8h (steward, **Green-but-dirty** row). That caveat bears
  on a coord *rebase* hold, **not** on an absent workflow run — GitHub's merge ref
  computes fine in the #148 class, so CI is scheduled there normally. If
  close/reopen schedules nothing, re-check the two things that actually cause
  that — a short sha on the runs query, and the workflow's own `on:` triggers.

Either way this is a **legitimate hold you can clear** — not a coord defect, and
not something to wait out. Measured 2026-08-24: **4 of 9** stuck
plans-repo PRs were in this state. Full row, where your deployment provides
`/merge-train-steward`: its **"Conflicting PR gets NO new CI —
coord parks it in `ci-pending` forever"**.

## Step 5 — Sanctioned recovery levers (before any admin-merge)

Try cheapest-first. Re-read the block once after each, inside the turn (a
bounded in-turn wait, Step 2); a lever whose effect has not shown by then is
handed to Step 2's dedicated-exit gates (item 4), not waited on:

1. **Force re-evaluation**: `coord_reevaluate`, or its HTTP twin
   `POST /pr-merge/prs/<owner>/<repo>/<pr>/reevaluate` — runs one predicate eval
   immediately. Cures stale snapshots. The HTTP twin takes a holder-issued device
   JWT carrying the `introspect` scope (else `403 missing_introspect_scope`).
   The anonymous `POST /agents/credential` token from 4c never gets that far:
   coord's bootstrap-mint write guard refuses every write it carries with `403`
   and code `bootstrap_credential_scope`.
2. **Remove the defective input** when the diagnosis identifies one — e.g.
   a `coord:upstream-of=` label that 4d's `waits-on:` note found obsolete or
   contradictory is retracted from the upstream PR (once coord re-syncs that
   PR's edges, the `upstream_of` edge is gone and the PR the label names
   stops waiting on it).

   ⚠️ **First read which coord rows declare it, and each row's `source`:**
   `coord_pr_status(repo, number)` on the upstream PR → `labels` (`labels:
   null` is UNKNOWN, not "no row"). Read every `coord:upstream-of=` row whose
   value names the downstream PR, in any spelling: a short `<repo>#<n>`
   (which takes the upstream's owner), an owner-qualified one and a body
   trailer can each declare the same edge. The
   dependency graph derives edges from labels of any source, so the edge
   stands until every such row is gone. Coord's GitHub-label reconcile
   (webhook and hydration) deletes `github` rows only, and hydration's
   source-agnostic dependency prune covers only `coord:stacked-on=` and
   `coord:downstream-of=`. Each source therefore needs its own remedy:

   - `source: github`: the GitHub DELETE below; the `unlabeled` webhook then
     re-syncs the edges. If the body also carries a `Coord-Upstream-Of:` line
     for the same PR, that same webhook re-inserts the label as
     `coord_trailer`, so take the line out first. Follow the next arm only
     when the read already shows a `coord_trailer` row.
   - `source: coord_trailer` (a `Coord-Upstream-Of:` line in the PR body):
     take the line out of the body, because every webhook re-inserts a
     trailer row the body still declares. No sanctioned agent door deletes
     the row itself. It needs the operator's admin-gated
     `DELETE /pr-merge/labels/<owner>/<repo>/<pr>/<label>` (`<label>`
     `@uri`-encoded, as below; `.claude/skills/coord-pr-label/SKILL.md` →
     "Removing a label you set" lists it), so surface it to the operator
     with that recommendation. That DELETE does not re-sync edges, so
     afterwards fire one `pull_request` event on the upstream PR with lever
     3's no-op label touch.
   - `source: coord_skill` (what `/coord-pr-label` writes): retract it
     through coord's label door, `.claude/skills/coord-pr-label/SKILL.md` →
     "Removing a label you set". That door is replace mode, which deletes
     every `coord_skill` row on the PR that you leave out, so post every other
     `coord_skill` label as the keep set, and read its caveats first. It
     re-syncs the edges itself and strips the GitHub label, except a label
     set in the short `<repo>#<n>` form (its caveats say why).

   Remove a `github` label over the REST labels
   route, **not with `gh pr edit --remove-label`**, which cannot run here at
   all: `gh pr edit` prefetches `repository.pullRequest.projectCards` over
   GraphQL, GitHub refuses that under the Projects-classic sunset, and it exits
   1 **before** the label is touched — reproduced on gh 2.46.0 2026-09-04, the
   same cause `.claude/skills/coord-pr-label/set-label.sh` documents for the
   add side.

   ```bash
   LABEL='coord:upstream-of=qontinui/qontinui-runner#1229'
   gh api -X DELETE \
     "repos/<owner>/<repo>/issues/<pr>/labels/$(jq -rn --arg l "$LABEL" '$l|@uri')"
   ```

   ⚠️ **The `@uri` encode is load-bearing, not tidiness.** The dep-label grammar
   is `[<owner>/]<repo>#<n>`, so a real label carries `/` and `#`, and neither
   survives an unencoded path segment. **Measured both ways 2026-09-04 on a live
   PR**: unencoded, `gh api -X DELETE .../labels/zz-probe2/a#1` answers
   `404 {"message":"Label does not exist"}` and the label is **still on the PR**
   — a failure that exits non-zero but looks like "already gone" if you do not
   read it; `@uri`-encoded (`zz-probe2%2Fa%231`) the same call succeeds and the
   label is removed. And do **not** reach
   for `PATCH .../issues/<n>` with a `labels` array instead — that route
   **replaces the whole label set**, stripping every other `coord:*` edge on
   the PR, which is the same clobber hazard `-f body=` carries on the body.

   Then read it back:
   - GitHub's labels on the upstream PR: run the DELETE above if the label is
     still there.
   - `coord_pr_status` on the upstream PR: `labels` holds no row naming the
     downstream `<repo>#<n>`.
   - `coord_pr_status` on the PR the label names: `dep_edges` holds no entry
     with `kind: "upstream_of"`, `self_waits: true` and `other` = the
     upstream's owner-qualified `<owner>/<repo>#<n>`. If one remains with
     `source: "label"`, that PR carries its own `coord:downstream-of=` for the
     upstream, which also holds it. An empty `dep_edges` is not evidence: the
     field reads `[]` when coord could not read it.

   Then run lever 1's reevaluate on the named PR and read the newest
   `predicate_eval` (Step 4c): the confirmation is a detail that no longer
   reads `waits-on:<the upstream> (declared upstream via …`. If it still does,
   fire one `pull_request` event on the UPSTREAM PR with lever 3's no-op label
   touch (the edge belongs to the upstream, and hydration never re-syncs
   edges), then reevaluate again. A `waits-on:` that now says `(derived
   migration stack: …` is a derived alembic ordering, not this edge. The same
   touch clears an orphaned edge, one with no declaring row
   left: fire it on the PR that owns the edge, the upstream for
   `kind: "upstream_of"` and this PR for `kind: "stacked_on"`.
3. **Fresh hydration**: a no-op label touch, or a new head push if you have a
   legitimate commit to add (never an empty commit just to poke coord). A head
   push here is subject to the same carries-the-push check as Step 3's —
   `coord-ff-lands.md` → "Pushing to a branch whose PR may already have
   landed". Hydrating a PR that already landed strands the commit and moves
   nothing.

If a lever clears the block (predicate flips to `pass`/`ci-pending`), go on to
Step 2's dedicated exit, item 4 (its closeout exit in closeout mode) — coord
lands it, no admin-merge.

## Step 5a — Expedited land: ask coord first (red-main remedy only)

Served policy `git-operations` `expedited-land-request` governs this step. Read
it live (`/policy get policy git-operations`) before you act. This page
deliberately does not restate its conditions, its reason codes, or its
definition of when the door *served* a PR. The clause owns all three. Its only
arm is `red_main_remedy`, and it decides two things here:

- whether you may ask coord to land a PR on the expedited path, and
- whether a PR coord could not land may then reach Step 6's direct merge.

**When to ask.** Ask only when that arm's condition holds for this PR. That is
typically the red-main fix that 4d's `main-red` row holds behind its own red
main, labelled `coord:red-main-fix`. Do not ask with `coord_stall`. The clause
does not cover that arm.

Coord accepts the request only from the PR's authoring session. A shepherding
session that did not author the PR gets `not_author_session`, which is a
not-served outcome. In that case Step 6 applies unchanged, and all of its
preconditions still gate it. That includes the served clause's bar on merging
the PR of an author who is live and has not asked you to. In that case, message
the author and ask it to file the expedited request itself. Merge only if it
asks you to, or once it is no longer live.

**How to ask.**

- **MCP:** `coord_request_expedited_land`, with `{repo, pr, head_sha, reason:
  "red_main_remedy", disclosure, independence, remedies_jobs?,
  idempotency_key?, wait_secs?}`. `independence` is an object, `{claim, verified,
  against}`.
- **HTTP twin:** `POST /pr-merge/repos/:repo/pulls/:number/agent/expedite`.
  Use it where the runner's proxy masks the tool, which it does on purpose: the
  tool is a deliberate exclusion there.
  - `repo` and `pr` go in the PATH, not the body. The body is `{head_sha,
    reason, disclosure, independence, remedies_jobs?, idempotency_key?, wait_secs?}`, and
    the door rejects unknown fields.
  - Send a device JWT for the tenant proven to own the repo. Get it with
    `ctc_owner_tenant`, then `ctc_stage_for_tenant`, from
    `scripts/lib/coord-tenant-credential.sh`. Pass the bearer as `-H @file`.
  - Also send `X-Coord-Caller-Session` set to your COORD session id. That is
    `$QONTINUI_AGENT_SESSION_ID`, or, outside the runner, the `session_id`
    that `coord_bind_self_session {create_if_absent: true}` returns. Never
    send the harness id (`$CLAUDE_CODE_SESSION_ID`): coord matches the header
    against `agent_sessions.id` and answers `requester_unresolved`.
- **What the request must carry.** The `disclosure` quotes at least one changed
  line of this head and names each remedied job. The `independence` claim
  comes from a fresh-context reviewer who was given the diff and not your
  rationale.
- **Read it back** with `coord_expedited_land_status {request_id}`, or `GET
  /pr-merge/agent/expedite/:request_id`.
- **Record the `request_id`** in the PR audit comment and in the exit report.
  A refusal raised before coord writes the request row carries no
  `request_id`, so record its `refusal.code` instead. That covers credential,
  ownership, requester, `pr_busy` and rate-limit refusals. A switch refusal
  (`disabled`) does carry one, so record both.

**What to do with the answer.** Follow `refusal.body`, and branch on
`refusal.handoff_class`, never on prose. Judge whether the door served the PR
against the clause's definition. Read `refusal.code` before the class: `shadow`
and `proposal_voided{shadow}` have their own row. A request in one of coord's
live states is coord's to finish, so do not race it. The live states are
`LIVE_STATES` in `pr_merge/expedite/door.rs`. Read that list rather than this
page, but today it is `pending`, `evaluating`, `admitted`, `land_unconfirmed`
and `land_unknown`.

| How it ended, or `handoff_class` | What you do |
|---|---|
| `landed` | Done. Coord landed it, notified, and read the land back. |
| Still live: any `LIVE_STATES` member | Wait and re-read the status. Do not merge in parallel. |
| Any other end state after admission (`landed_unattributed`, `land_rolled_back`, `proposal_cancelled`, `proposal_failed`, `expired`, …) | The door served the PR. Step 6 applies only under the recovery condition below. Coord may have opened a child request, and the parent's response does not carry the child's id. Ask again for the same head: `pr_busy` names the live request. If the code is also `pr_side`, both rows apply: fix the PR and ask again. |
| `pr_side` | Fix the PR, then ask again for the new head. |
| `rate_concurrency` | Re-ask only after `retry_after_secs`, or after `detail.until` for `breaker_open`. For `pr_busy`, read back the request it names. Where `refusal.body` says to use the ordinary train, do that. |
| `refusal.code` `shadow` before admission | The lever is not live, so it served nothing. Step 6 applies unchanged and in parallel. |
| `proposal_voided{shadow}`, after `admitted` | A shadow-mode evaluation never served the PR, whatever row it left. The clause says so since its 2026-10-25 amendment (finding `018b7341`, settling the gap filed as `9bce99e6`). Step 6 applies unchanged and in parallel. Ask the door again once the switch is `on` if you still want the expedited path. A re-ask that goes live puts the PR back under the "Still live" row, so do not run Step 6's merge while it is live. |
| `never`: `requester_unresolved`, `credential_lacks_possession` | Fix the request exactly as `refusal.body` tells you, for example by correcting the session header, and send it again. Do this only where the body says to. A resend with a corrected session id is a new request, not a retry: coord marks the code non-retryable only on the same transport and header. |
| `never`: `author_unresolved` | Wait for the branch to be bound, as `refusal.body` says, then ask again. |
| `never`: `author_unbounded` | Coord resolved the PR's author session only through an unknown input: the PR's first observation is not recorded yet, so the attribution is unbounded. Do not take Step 6's direct-merge path as the true author on that basis. Let coord's merge train land the PR, or ask again later once the first observation is recorded (`refusal.body` says the same). |
| `never`: any other code (`disabled` included), `trigger_side`, `scope` | Not served. Step 6 applies unchanged. |
| `coord_side`, `github_input` | The door served the PR. Coord retries the pre-admission codes itself, and opens a child request for `proposal_voided{coord_void}` and `proposal_failed{infra}`. Re-read the status, or the child's status, until it ends. |
| `worker_unavailable` | Re-ask after `retry_after_secs`. |
| `environment` | `prior_infra_cooling`: wait out `retry_after_secs`. Once the cooling is spent, or the code is `prior_infra_budget_exhausted`, the door did not serve the PR, and Step 6 applies unchanged. |
| `coord_defect_final` (`coord_retries_exhausted`) | See below. |

**When coord's retries are spent.** On `coord_retries_exhausted`, read
`refusal.detail.last_code` and find its class in coord's own table
(`refusal.rs` `handoff_class()`).

- **Recovery-eligible: `coord_side` or `worker_unavailable`.** For
  `worker_unavailable`, wait out its `retry_after_secs` and re-ask once first.
  The clause makes both recovery-eligible only after Step 6's own diagnosis.
  That is necessary but not sufficient. Step 6 must still diagnose the
  ordinary train for this PR on its own evidence, and confirm that no live
  proposal for it is in flight. A dead expedite worker says nothing about the
  ordinary train.
- **`github_input`.** Wait for `retry_after_secs`, then re-ask.
- **`environment`.** Not served. Step 6 applies unchanged.

Never ask again to get past a non-retryable refusal: a refusal is the answer.
Never re-run `main` to manufacture evidence.

**When the door gave no typed answer.** There are two different cases:

- **Neither a typed `refusal` nor a `request_id` came back.** Record it as `expedite-unreached (<what you observed>)`. This happens when no credential was proven
  for the owning tenant, when the call returned nothing typed, or when coord
  is down. Coord down is stated only as the `FLOOR-CLAIM: verdict=FLOOR` block
  that Step 6's diagnosis-class precondition names. In any of these, the door
  did not serve the PR, and Step 6 applies unchanged and in parallel.
- **A `request_id` came back, but its status cannot be read.** That is UNKNOWN,
  not "not served". The request may still be live. Merging in parallel risks a
  second land, so keep re-reading.

Before naming any cause, check `coord_recent_findings` for the repo, because a
peer may already have recorded the failure. In the audit comment, quote what
you observed, not a cause you guessed.

**Where the clause's own words leave a case open, it is a gap in the clause,
not in this page.** Read it the stricter way, and record the gap. The shadow
case above was one instance, until the operator settled it in the clause.

## Step 6 — Admin-merge (recovery path only)

> "Admin-merge" here is shorthand for **hand-merging outside coord**. It does
> NOT mean `gh pr merge --admin` — that flag is not the mechanism (see item 2
> of the procedure below).

> ### An agent completes this step through the sanctioned door (since 2026-10-16)
>
> Served policy `git-operations` `direct-merge-with-notification` (operator
> decision 2026-10-16, finding `53a7609b`) made the recovery merge
> take-and-notify. Item 2's merge is yours, and it runs through ONE command:
>
> ```bash
> bash <workspace-root>/qontinui-claude-config/scripts/agent-direct-merge.sh \
>   --repo <owner/name> --pr <n> --reason "<diagnosis class + the block_reason_code evidence>"
> ```
>
> It refuses (exit 3, nothing merged) unless the PR is OPEN, not a draft,
> `mergeStateStatus` CLEAN, and every check but coord's own merge gate is green
> at the head it pins. It merges with `sha=<that head>`, so GitHub refuses if the
> head moved, posts `coord_notify_sensitive_action` action `force_merge`, and
> reads the merge sha back on the base. **Exit 5 means the merge STANDS but the
> notification did not land: post it by hand at once** with the line it printed.
> Exit 4 is no merge by this call (GitHub refused it, or the PR was merged some
> other way); a ruleset refusal is final for an agent: hand that one PR to the
> operator with a gate or an escalation, as this step did before. Exit 6 is
> merged and notified but not read back on the base: re-read it. Exit 7 is
> UNKNOWN (the merge call failed and the PR could not be re-read): check the PR
> by hand before anything else.
>
> It reads coord's gate code from the merge-gate check's title and checks it
> against an allowlist. `main-red` proceeds only on the PR labelled
> `coord:red-main-fix`; `passed` (the train means to land it) and the codes
> the script admits as coord defects (`merge-state-unsettled`, or no gate
> check at all when coord is down) only with `--override-gate`, which is
> recorded in the notification; a dependency hold
> (`has-cross-repo-dependency`, `dependency-upstream-closed`: an ordering
> declared by a label or trailer, or derived from a migration stack, fixed at
> its source; 4d's `waits-on:` note), `escalate-path-matched` and every other
> code refuse, flag or no flag.
>
> **The raw spellings stay denied, so do not route around the door.**
> `gh pr merge` (settings deny, PR #328) and the `gh api` REST and GraphQL
> merge routes (`git-guard.sh`) are blocked because they skip the notification,
> and `--admin` is never the mechanism (item 2). The script calls the REST route
> itself, after its preflight.

Preconditions — ALL must hold:
- **Step 5a's door comes first wherever it served this PR.** "Served" is the
  clause's own definition. If the door served the PR, this step is reached
  only after `coord_retries_exhausted`, and only when its `last_code` is
  recovery-eligible: `coord_side`, or `worker_unavailable` after one re-ask
  (Step 5a). Even then, the bullets below must also hold for the ordinary
  train, including that no proposal for this PR is in flight. Every other
  outcome is "not served": for it this step is unchanged and runs in parallel.
  [policy: git-operations/expedited-land-request]
- Diagnosis class is **coord defect**, **coord down**, or `main-red` on the
  PR labelled `coord:red-main-fix`. That last case is the red-main fix held by
  its own red main, which served policy `git-operations`
  `direct-merge-with-notification` names, subject to Step 5a where the door
  served it. The diagnosis class is never any other legitimate hold, and never
  transient. **Coord down** is stated only as the
  `FLOOR-CLAIM: verdict=FLOOR` block from `bash <session-workdir>/.claude/skills/coord-revive/coord-revive.sh --floor-claim`, pasted verbatim.
- Step 5 levers tried and did not clear it (skip levers when coord is down).
- `/merge/queue` shows no in-flight proposal for this PR (do not race coord).
- CI is fully green on the CURRENT head, including the stale-green re-check
  from Step 3 — and **green means ≥ 1 non-skipped check that PASSED**, never a
  head with zero checks (Step 2). A never-fired head satisfies "no check is
  failing" vacuously; that is a `no-ci` diagnosis, not a green one.
  ⚠️ **This bars the never-fired class, NOT the `no-baseline` one** — see Step 2's
  *THREE causes* warning. A head with **no passing check** because every workflow
  is path-filtered off it — whether that shows as zero rows or as rows that all
  concluded `skipped`, which are the same question by two routes —
  can never satisfy a "≥ 1 check passed" precondition *at all*, so
  reading this bullet as covering both classes bars a benign docs-only PR from
  recovery permanently. A `no-baseline` head is coord's `required-checks-missing`
  question, not a green-ness one: it is **out of scope for this step** — do not
  hand-merge it on the strength of having no checks, and do not park it either.
  Note it never reaches this bullet in the first place on a correct reading: a
  `no-baseline` head is neither a **coord defect** nor **coord down**, so it fails
  this step's FIRST precondition already. Its home is 4d's **Legitimate hold**
  row, where coord's `required-checks-missing` already lives.
  ⚠️ **Work the loop before escalating it.** There is a cheap read that usually
  dissolves the decision outright: does the repo's branch ruleset actually
  *require* a context this PR's path filters exclude? If nothing is required,
  `required-checks-missing` cannot fire and there is no configuration decision to
  make. ⚠️ **It takes TWO calls — the LIST endpoint carries no `rules` field at
  all**, so querying required checks from the list silently finds none and fakes
  a "nothing is required" answer. Measured 2026-08-25: `.[0] | keys` on the list
  returns `_links, created_at, enforcement, id, name, node_id, source,
  source_type, target, updated_at` — no `rules`. Get the id, then read the
  ruleset:

  ```bash
  gh api repos/<owner>/<repo>/rulesets --jq '.[] | "\(.id) \(.name)"'
  gh api repos/<owner>/<repo>/rulesets/<id> \
    --jq '.rules[] | select(.type=="required_status_checks")
                   | .parameters.required_status_checks[].context'
  ```

  ⚠️ **Read EVERY ruleset whose target covers this branch, not just the first id.**
  Both repos measured here happen to have exactly one, so a single read looks
  sufficient and is not: on a repo with two rulesets targeting `main`, reading one
  under-reports the required contexts and fails **open** — the same direction as
  the list-endpoint trap above.

  ⚠️ **An empty result there is ambiguous — check `[.rules[].type]` before reading
  it as "nothing is required".** Empty means either the ruleset genuinely has no
  `required_status_checks` rule or your read did not land. Measured 2026-08-25:
  the agent-config repo returns `["deletion","non_fast_forward"]` (genuinely
  no required checks) while `qontinui-runner` returns `["non_fast_forward",
  "deletion","required_status_checks","pull_request"]` and lists 10 contexts —
  so the same empty output distinguishes the two only via the rule-type read.
  ⚠️ There is a **third** state the rule-type read alone still misreports: a
  `required_status_checks` rule that exists with an **empty contexts array** shows
  the type as present while requiring nothing. That one errs toward escalating
  rather than skipping, so it is the safe direction — but do not report it as
  "something is required" without looking at the contexts. A
  read you could not complete is **UNKNOWN, not "nothing is required"**, and since
  this read GATES the escalation, treating UNKNOWN as "nothing" converts the gate
  into an unconditional skip. Only a demonstrated conflict —
  a required context that no workflow on this path can ever report — is worth
  `/ask-operator`, and then send the discriminator output with it (zero checks
  *without* the 3-part never-fired signature). Escalation here is a closed-list
  judgement under served policy `escalation-bar` `escalation-closed-list`, not a
  default. That clause's anti-trigger list names, verbatim, *"high blast radius
  alone, **when a verification gate (tests + CI + coord merge train) exists**"* —
  quote the qualifier, because blast radius with NO verification gate is a
  different case the policy may well admit. That a question you have not yet
  worked is also not a trigger **follows from** the closed list rather than being
  listed in it; read the served clause yourself (`/policy get policy
  escalation-bar`) before leaning on either.

Then:
1. **Leave the audit trail** — comment on the PR: diagnosis class, the
   `block_reason_code` evidence (quote the latest `predicate_eval` payload),
   levers tried, and the disposition.

   **As an agent, register the gate or escalation BEFORE commenting** (the
   blockquote above says why the "first" in this item's old heading had to
   move): the comment's job now includes carrying a watchable ref, and you
   cannot quote one you have not obtained. If the gate registration itself
   fails, say so **in the comment** — *"gate registration failed: `<reason>`;
   this PR is UNWATCHED"* — rather than dropping the field. An absent ref reads
   as an oversight; a stated failure reads as a known gap someone can pick up.

   ⚠️ **Write the disposition you actually performed.** This step used to
   dictate the closing line *"admin-merged as coord-defect recovery; remediation
   plan follows"* whatever happened — and from #328 until 2026-10-16 an agent
   reaching here had **not** merged, so that line published false claims on
   public PRs. Close the comment with the disposition that actually happened,
   as applicable:

   - **agent, merged** — *"merged directly as coord-defect recovery through
     agent-direct-merge.sh (`<merge sha>`; operator notified, force_merge).
     Remediation plan follows."*
   - **agent, GitHub refused the merge (exit 4)** — *"diagnosed coord-defect
     recovery; GitHub refused the direct merge (`<the refusal>`), so this PR is
     handed to the operator. Gate/escalation: `<ref>`. Remediation plan
     follows."*
   - **agent, under `--no-merge`** — the same record **without** the hand-off
     request: state the diagnosis and the evidence, and do not ask the operator
     to merge. That suppression is what the flag now buys (see Arguments).
   - **operator**, having run item 2 — *"admin-merged as coord-defect recovery;
     remediation plan follows."*

   Never claim a merge you did not perform, and never claim one is coming when
   what you filed is a hand-off.
2. **Merge in dependency order** — parents before children
   (`coord:upstream-of` source first, `stacked-on` parents first). After each
   parent lands, rebase the child onto the new main and let its CI settle
   before merging it.
   **How to actually merge — use the rebase path, not `--admin`.** On
   2026-07-04 `gh pr merge --admin` was observed failing with "required status
   checks expected"; that observation is real, but the premise once recorded
   here to explain it — "the bypass lists contain only the coord GitHub App
   (`Integration:3825026`)" — is FALSE, and so is the conclusion built on it
   ("therefore only the App can ever bypass"). Measured 2026-07-29: the four
   `main-merge-gates` rulesets (runner, schemas, qontinui, ui-bridge) also carry
   `OrganizationAdmin` with `bypass_mode: always`; only the three
   `*-protect-main` rulesets (coord, web, claude-config) are App-only. Bypass
   lists differ **per repo** — re-read `bypass_actors` for the repo in hand
   rather than restating any table — see the `--admin` section of the coord
   merge-train reference in your deployment's knowledge base, where it ships one.
   Whether `--admin` actually succeeds anywhere is untested by design, so it is
   not a path to reach for. **Own the branch first** (`git-operations`
   `own-artifact-lifecycle`): if this session does not, **re-read served
   policy `git-operations` NOW** (`/policy get policy git-operations`) —
   the clause that decides what a non-owner may do,
   `abandoned-pr-branch-is-adoptable-by-route-around`, was authored on
   2026-09-08 and a session working from a five-day-old read proposed the
   exact anti-pattern it names (plan
   `2026-09-10-the-fixer-contract-authority-context-and-provenance-on-a-pr-you-did-not-author`,
   §2a). Then branch on what it says: a **live** owner gets
   `/handoff-stuck-pr <owner/repo#N>` (plan
   `2026-09-06-fleet-scale-stuck-pr-conflict-handoff-protocol`) and does the
   rebase itself or through its coord-dispatched successor; an **absent**
   owner (`/handoff-stuck-pr` exit 3, or exit 4 with no successor) is NOT
   handed off — the clause names that shape an escalation dressed as a
   hand-off (read its wording from the served document, not from here) — it
   is **adopted by route-around**, per "Adopting a foreign branch" below.
   **Exit 6 `AUTHOR_UNKNOWN` is neither — and nothing below applies to it,
   the working recovery included.** Some door did not answer with absence
   (every arm is in `/handoff-stuck-pr`'s exit table), so a live owner is not
   ruled out: it is **never** adoption ground, the branch is not yours to
   rebase, and `Adoption-Ownership-Evidence` may not rest on it
   (`adoption-disclosure-check.sh` refuses evidence citing exit 6 unless an answered verdict follows its last mention).
   Re-run the exact command its `NEXT:` line prints once coord answers
   (served policy `verification-and-evidence` `silent-empty-is-unknown`). The working
   recovery: run `landed-since.sh check` (Step 4a.5), then rebase the branch onto current `origin/main` (in a worktree,
   `--force-with-lease` push — a push to the PR's branch, so Step 3's
   carries-the-push check runs before and after it, re-testing the PRE-rebase
   head; a PR that landed under you while it read stuck needs no recovery, and
   the rebase would re-propose its landed commits), wait for the required
   checks to go green on the up-to-date head, then merge through
   `scripts/agent-direct-merge.sh --repo <o/r> --pr <n> --reason "<…>"`
   (it picks rebase when the repo allows it). Strict rulesets (qontinui-web) need
   the up-to-date head; non-strict ones (qontinui-coord) merge as soon as the
   required checks are green on the current head.
   **A peer's coord PROPOSAL is not its branch.** A proposal holding a merge
   slot past the repo's own `stall_window_secs` can be cancelled by any session,
   but only through the class A/B/C table and the per-target probe in
   `/merge-train-steward` (the `self_blocking` arm; where your deployment does not provide that command, do not cancel the proposal at all: report it as a held proposal and continue to Step 6) — `unblock: true` only, a
   Stop-mode cancel is class C, and a 409 from the door is a successful guard,
   never something to retry.
   **Adopting a foreign branch (route-around) — the only shape it may take.**
   Allocate the adoption's worktree with
   `--intake-exempt "shepherd — supersedes <owner/repo>#<N>"`: coord admits a
   successor to a backlogged repo only with its supersession declared, and the
   run then parks that predecessor in the turn the successor opens
   [policy: git-operations/park-the-predecessor-while-its-successor-is-in-flight].
   A run that will not park it declares no class. Any other worktree this command
   allocates repairs an open PR on its own branch: `--intake-exempt "fixer — repairs <owner/repo>#<N>"`.
   **First, read what the implementer left you.** A diff shows what changed,
   never what must NOT change. The implementing session's handoff record
   (`handoff-arm/1` — plan
   `2026-09-10-the-fixer-contract-authority-context-and-provenance-on-a-pr-you-did-not-author`
   Phase 1) is five `Coord-Handoff-*` trailers in the PR body, keyed to the
   head they describe; coord harvests them like `Coord-Reviewed-Head:` and
   serves them on the `coord_pr_status` card as `handoff` (`state:
   present|stale|absent` + `load_bearing[]`, `rejected[]`, `fragile[]`,
   `deploy_order[]`). Read it through the card when a coord door is live, or
   through the credential-free twin
   `bash <workspace-root>/qontinui-claude-config/scripts/handoff-arm-check.sh <owner/repo#N>`
   (exit 0 present, 1 stale — written for an earlier head, items still
   shown — 3 **absent**, 2 PR unreadable, which is UNKNOWN and never
   absent). **Absent is UNKNOWN, never "nothing load-bearing"**:
   the implementer recorded nothing, so proceed with MORE caution, not less,
   and say in your PR body which state you read. A `rejected[]` item is a
   settled fork — do not re-litigate it (coord#1815's rescue re-opened one
   `design-tradeoff-ranking#1` had already decided); a `deploy_order[]` item
   is a landing constraint your new PR inherits (`Coord-Downstream-Of:`).
   **Then reserve the adoption, before the first commit.** Several paths
   reach an orphaned PR (this one, `/handoff-stuck-pr` exit 3,
   `/merge-train-steward` Class 5, a `/resume-unfinished` continuation), and
   on 2026-10-22 three sessions adopted one piece of work within an hour
   (plan `2026-10-31-adopt-wip-has-no-reservation-so-concurrent-sessions-adopt-the-same-work`).
   Run `bash <workspace-root>/qontinui-claude-config/scripts/adopt-wip-reserve.sh --pr <owner/repo#N>`.
   Exit 0 (`RESERVED`): heartbeat the claim it names (the script's header
   maps the line onto `scripts/coord-claim-heartbeat.sh` `add` / `start`), and
   release it only once the same command with `--check` added prints
   `ADOPTED` naming YOUR new PR. `--check` takes no claim; `NOT_ADOPTED`
   means GitHub has not indexed your PR yet, so keep heartbeating and check
   again. Exit 1: `ADOPTED` names a PR that already adopted #N, so there is
   nothing to adopt — an open or merged PR whose `Adoption-Supersedes:` line
   covers #N or whose title declares `supersedes #N`, a CLOSED one whose own
   coord card shows it landed (a coord ff-land is CLOSED on GitHub), or a
   successor #N's card lists in `superseded_by`, `superseded_by_refused` or `superseded_by_pending` as open, merged or landed; `HELD` means another adopter holds it now, so do not start a second
   adoption; `RENEWED` means your own session already holds it, which is
   yours only when your own earlier call for that key printed UNKNOWN. Exit 2
   is UNKNOWN: do not adopt on it — including a CLOSED adopter whose coord card
   could not be read, which the reason line names (read `coord_pr_status` on it).
   **The `adopt-wip:` reservation says who adopts the work; it does not keep
   coord's fixers off the original PR.** So before your first commit, ALSO take
   the original PR's reserved claim, as in Step 3:
   `coord_adopt_pr {repo, pr_number: <N>, head_sha: <its current head>, action: "claim"}`.
   Inside a dedicated run (Step 2's dedicated exit), item 1's claim on that PR
   already covers this: skip this claim and its release, and item 1's
   `held_by` / UNKNOWN rule applies.
   Adopt only on `claimed`. `held_by` means another worker holds that head, so
   release your `adopt-wip:` reservation and do not adopt. Release the
   `coord_adopt_pr` claim (no `pushed_head`, since you never push to the
   original) once your new PR reads back, together with the `adopt-wip:` release
   above. The two locks answer different questions, and an adoption holds both.
   **Record the supersession once your new PR reads back.** Its title
   carries the declaration: `supersedes #N` for each original PR #N you
   adopted (same repo), as plain text, since coord skips a backticked or quoted
   token and reads the title only. Coord's title recorder writes it from the PR
   webhook while your PR is still open, so read it back off the original's
   `coord_pr_status` card: `superseded_by_status: recorded`, with your PR in
   `superseded_by` and `declared_in: title`. `coord_declare_supersession` is
   not the door here: coord refuses it until the successor has landed
   ("declare once it lands"). After your PR lands it repairs a title that
   carried no token, reading the body's `Adoption-Supersedes:` line as the
   reference, as step (a) of "Closing a duplicate this session superseded"
   below. It does not repair a refusal listed in `superseded_by_refused`: the
   door re-checks the author and repo ownership that the refusal's `arm` names
   and refuses again, so a refusal is fixed at its cause, not retried. A closed
   original with no recorded declaration reads `not_watched` in
   `coord_session_obligations`, which keeps its authoring session from
   passing `/finish-session` step 0.6 even after your PR lands. A recorded
   declaration whose same-repo successor landed reads `landed`. The
   `Adoption-Supersedes:` line in the PR body is disclosure, not a
   declaration: the title recorder never reads it, and the door reads it only
   as step (a)'s reference. (Plan
   `2026-11-21-session-obligations-honor-a-landed-supersession-successor`.)
   The clause's bound is the original branch: never rebase it, never
   force-push it, never push to it at all. Take its content onto a fresh
   branch off current `origin/main` (cherry-pick or re-apply in a worktree —
   once config-repo PR #901 lands, the trailer hook records you as
   `Rebased-By:` and never as the author; until then a replay stamps YOUR
   `Session-Id:` onto the author's commits, which is the corruption that PR
   closes, so check its state before trusting the trailers you produced),
   open a NEW PR from that branch, and leave the
   original PR to be superseded. Before it opens, run `/implement-plan`
   Step 4.3 (fold in open follow-ups on the files this diff touches) on the
   new branch — one `Resolves-Followup:` line per fold, each moved to `fixing`
   after the read-back; a follow-up `fixing` under the PR you supersede is
   carried to the new PR, not skipped (Step 4.3's superseding-PR exception). Open it in `/implement-plan` Step 4.5b's
   served door order and READ it back — `gh pr list --repo <owner/repo>
   --head <new-branch> --state all --json number,url,state,headRefOid` must
   return a row whose `headRefOid` is the head you pushed; the create call's
   exit status and output are never evidence a PR exists. Every adoption
   discloses, in the new PR's
   body, all four of these lines — they are what coord#2034 wrote in prose on
   2026-09-08 and what `scripts/adoption-disclosure-check.sh` checks:

   ```
   Adoption-Supersedes: <owner/repo#N> at <original head sha, 40 hex>
   Adoption-Ownership-Evidence: <what proved the owner absent — the /handoff-stuck-pr exit code and its DOOR/RESOLVER lines, or the PARKED probe, quoting its receipt's `no live holder for 'resource:…'`>
   Adoption-Original-Untouched: <the original branch's sha as it stands now, 40 hex — verified AFTER your work, never before>
   Adoption-Credit: <who authored the content — the Session-Id/Claude-Session trailers or `unknown`>
   ```

   Run `bash <workspace-root>/qontinui-claude-config/scripts/adoption-disclosure-check.sh --body-file <the body>`
   (the body file lives in a private `mktemp -d` dir, never as a fixed name in
   the scratchpad every subagent shares — `knowledge-base/qontinui-specific/common-pitfalls.md` §17)
   before `gh pr create`; it exits 1 naming the missing line. And **verify
   the `Untouched` sha against the ORIGINAL branch's provenance, not against
   your own** — coord#2034 certified a branch as untouched at a sha that was
   the previous adopter's rebase commit, a correct check on an already
   rewritten record (the plan's §2c). Trailerless commits you re-applied need
   a `Session-Id-Inherited: <sha> <origin|unknown>` line per commit in the
   same body — the inherited arm of the Session-Id trailer gate, where the
   target repo runs one (its
   `.github/workflows/require-session-id-trailer.yml` documents the grammar;
   read the target repo's own workflow rather than assuming); do not
   rebase-to-stamp them.

   **Closing a duplicate this session superseded: the order that never fails the gate** (plan `2026-11-21-a-session-that-closes-its-own-superseded-duplicates-cannot-be-finished` Phase 4; it adds no rule, the served `git-operations` clauses `an-adoption-must-re-anchor-the-gates-watching-what-it-supersedes`, `a-landed-adoption-closes-its-predecessor` and `a-predecessor's-gates-include-those-whose-predicate-names-it` already hold it). A `pr_merged` gate on a PR that closes with no land record goes `failed`, and `coord_withdraw_gate` refuses anything that is not `open`, so closing first leaves a gate nothing can clear. Do it in this order, only after the successor has LANDED:

   (a) `coord_declare_supersession` {predecessor_repo, predecessor_pr, successor_repo, successor_pr}. Coord verifies server-side that the successor landed AND that the successor's own title or body references the predecessor; a successor that does not cannot be declared, so reference the predecessor in the successor's body first. Its read-back (`live: true`) is the evidence.
   (b) On this session's own open `pr_merged` gate for the predecessor: `coord_cancel_continuation` if one is armed, then `coord_withdraw_gate`, and read the gate back (`withdrawn`). Coord's auto gate on every PR is withdrawable by another device in the tenant only through the supersession-discharge arm, which needs step 1's declaration first (cancel its armed continuation before withdrawing). A peer's gate is left to its registrant.
   (c) Before step (d), read the predecessor's card back (`coord_pr_status`) and wait until its `superseded_by` entry carries a content verdict, or coord retires it through patch-id evidence. Coord records that verdict only in a sweep that probes an OPEN predecessor (30 min rest, doubling to 24 h), so declaring and closing within minutes leaves the PR reading `unknown`, not `retired`. If you must close sooner, expect `unknown` until the next sweep.
   (d) Only then close the PR. `coord_declare_supersession` says it itself: it does NOT close the predecessor, "closing stays yours, after you move or retire the gates".

   A gate already `failed` is not repaired (it cannot be withdrawn or re-pointed): record its discharge as a finding naming the dead `gate_id`. On a coord carrying the Phase 2 change, a closed superseded PR and its failed gate read `retired` when a landed declared successor's content verdict shows the PR's work carried, or when coord has patch-id land evidence for it. On a coord carrying plan `2026-11-26-a-closed-duplicate-whose-successor-carries-its-intent-with-different-content-can-be-finished` Phase 2, they also read `retired` when a reviewed intent attestation (below) stands for it. Otherwise they keep reading `not_watched` or `unknown`.
   For an adoption this is the closing half: once the adopting PR has landed, run it for the original PR (the adopting PR's body already references the original through `Adoption-Supersedes:`, which satisfies step 1's reference requirement).

   **When the successor carries the duplicate's intent with DIFFERENT content: attest it, after an independent review** (plan `2026-11-26-a-closed-duplicate-whose-successor-carries-its-intent-with-different-content-can-be-finished` Phase 4). The rule is [policy: finished-criteria/a-closed-unmerged-pr-is-finished-when-its-work-is-on-the-default-branch], item 1's fourth form and item 4. It applies when the duplicate is closed unlanded and its successor LANDED, but no content verdict can read `noop`: its `superseded_by` content verdict was recorded and is not tree `noop`; the duplicate's head conflicts with the default branch under `git merge-tree`; the successor never references the duplicate, so `coord_declare_supersession` refuses; or `content` is null. No sweep fills a null `content` in for a closed or cross-repo duplicate, so measure it yourself: fetch both shas and run `git merge-tree --write-tree <successor merge_commit> <duplicate head_sha>`. Exit 1 with a tree oid on stdout's first line is a conflict. Exit 0 with a tree other than `<merge_commit>^{tree}` means the content differs, and one equal to it means the bytes match. Any other non-zero exit, or a cross-repo pair (no shared history), cannot be measured. Either way proceed, and tell the reviewer what you found. A declaration alone does not retire the failed gate here; the attestation does. Run it only once the successor's `coord_pr_status` reads `land_stamp` `terminal`; until then, register (vi)'s `time_elapsed` gate:

   (i) **Probe the door and prove the owner before spending a review.**

      - **Door:** it is served when `tools/list` on your door (or `coord-revive.sh tools` on the runner proxy) lists `coord_attest_intent_carried`, or when `POST https://coord.qontinui.io/coord/pr-intent-attestations` with the body `{}` gets any HTTP answer other than 404, whatever the credential. A 401, 403 or 422 means the route exists; `{}` writes nothing. A transport failure is no answer: probe up to 3 times, then run `/coord-revive`; still no answer ends the attempt (last bullet of (vi)). If neither door serves it, skip the review and go to (vi)'s not-served arm.
      - **Owner:** in ONE Bash call, set `CTC_TMP` to a private `mktemp -d` directory, source `scripts/lib/coord-tenant-credential.sh`, run `ctc_owner_tenant <predecessor owner/repo> <successor owner/repo>` (one tenant must own both), and print `CTC_TMP`, `CTC_STATE`, `CTC_TENANT` and `CTC_BEARER_SRC`. Later calls use that literal `CTC_TMP` path. On `CTC_STATE=proven` it stages that tenant's bearer at `$CTC_TMP/bearer.hdr`; pass it as `-H @"$CTC_TMP/bearer.hdr"`, never on argv. A `CTC_BEARER_SRC` ending in `mint` or `mint(cached)` is the bootstrap credential coord refuses here: none usable. `refuted` or `unknown` means no single owner is proven (last bullet of (vi)).
      - **Tenant:** when `CTC_TENANT` is the tenant your door acts in (`coord_query_identity` `tenant_id`), use the MCP tools below. Otherwise run (ii) to (v) under the staged bearer over the HTTP twins: `GET`/`POST https://coord.qontinui.io/coord/agent-findings`, `POST https://coord.qontinui.io/coord/pr-intent-attestations`, and `GET https://coord.qontinui.io/coord/overlord/watch-verdict?gate_id=<id>` (or `?repo=<owner/repo>&pr_number=<n>`). The card's `intent_attestation` is read in the caller's tenant and has no HTTP twin, so this arm never consults it.

   (ii) **Reuse a review, or get one. Never attest without one.** A review this procedure posts is a finding titled `intent-review: ...`, and the duplicate PR carries a comment naming it ((iii)). Read the comment first: `gh pr view <n> --repo <predecessor owner/repo> --comments`, then each finding it names by id (`coord_recent_findings {finding_id}`, which serves it past expiry; read any `superseded_by` by id and count it too). Then catch any the comments missed with `coord_recent_findings` over the resource keys `<predecessor owner/repo>#<n>` and `<successor owner/repo>#<n>` with `limit: 100`; a full page is UNKNOWN. Its HTTP twin is `curl -sS -G https://coord.qontinui.io/coord/agent-findings --data-urlencode 'resource_keys=<predecessor owner/repo>#<n>' --data-urlencode 'resource_keys=<successor owner/repo>#<n>' --data-urlencode limit=100 -H @"$CTC_TMP/bearer.hdr"` (encoded, or `#` starts a URL fragment). Count only unsuperseded findings with that title prefix whose body quotes both CURRENT full shas and carries an `independence` triple.

      - If ANY such review answers `not carried` or `cannot tell`, do not attest, whatever else is live, and do not commission another. If the card's `intent_attestation` reads `recorded`, or in the HTTP arm always, run Retraction. The PR stays owed ((vi) says in what state).
      - Otherwise a `carried` review is reused: go to (iv) with its `finding_id`.

   With no such review, spawn a fresh-context reviewer subagent and give it: the duplicate's diff at its CURRENT head (`gh pr diff <n> --repo <predecessor owner/repo>`, checked against the card's `head_sha`); the successor's whole landed change (`gh pr diff <n> --repo <successor owner/repo>`); the default branch; and the merge-tree result above. Do NOT give it this session's reasoning, its own "superseded duplicate" finding, or why the PR was closed [policy: verification-and-evidence/independence-is-context-not-credential]. Ask it one question: does the landed successor carry the duplicate's intent on the default branch? Post its answer as (iii) says, whatever it is; any other answer is handled as the first bullet above says. Only `carried` goes on to (iv).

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
      - **Not served**: `-32601` or "unknown tool" means the coord or runner build predates the door. A runner-proxy refusal (`error.data.code` `COORD_MCP_PROXY_METHOD_NOT_ALLOWED`) says nothing about coord: try the HTTP twin. A 404 there means coord predates the door too. Register through `/gate`, in the tenant (i) proved, a read-back gate whose continuation re-runs this block, which makes the unit WATCHED. While the PR that ships the door is open (`gh pr list --repo qontinui/qontinui-coord --search "<plan stem>" --state all`), that is `{"kind":"pr_merged","repo":"qontinui/qontinui-coord","pr_number":<n>}`. Once it has merged or closed, or when the search finds nothing or fails, it is `{"kind":"time_elapsed","duration_secs":21600}`. Either way the continuation is `{"action":"run_skill","skill":"babysit-prs","args":["<predecessor owner/repo>#<n>","<successor owner/repo>#<n>","--attest-intent=<failed gate_id, or none>"]}`, which `/babysit-prs` Step 1 routes straight to this block. Read the gate back by its `gate_id`. With no such gate the unit is DROPPED under `/unattended`'s rules.
      - When a refusal you could not fix, a credential you could not stage, a transport failure a re-issue did not settle, or a read-back that is not `retired` ends the attempt, post a finding that names the PR, its failed `gate_id`, the review `finding_id` and what coord answered, verbatim. Classify that, and a decisive `not carried` or `cannot tell` review, as `/unattended` Step 1a-bis does; the finding never makes it RECORDED.

   **Retraction.** When a review finds the intent NOT carried while an attestation is live, (iii) posts it superseding the `carried` review, so neither (ii) nor coord's resolver reads that review again. Then call `coord_retract_intent_attestation` {predecessor_repo, predecessor_pr, successor_repo, successor_pr, reason}, with `reason` citing the new finding's id. Its HTTP twin is `POST https://coord.qontinui.io/coord/pr-intent-attestations/retract`, with the same body and (i)'s bearer. Read `coord_watch_verdict` back: the gate (or PR) must leave `retired`, and the item is owed again. Treat any of these as an urgent UNKNOWN: a refused retract (`no_live_attestation` means none was recorded), an unserved one, a transport failure that a re-issue did not settle, or a PR or gate that still reads `retired` afterwards. Post a finding naming the pair and the disproving review's `finding_id`, and never report the item finished.

3. **Verify coord ingested the land** — within a few minutes the PR's
   `pr_state` should read `merged` (coord's phantom-open sweep and land-cause
   precedence handle the rest). If a dependent PR still carries a
   dependency label on the now-merged parent, coord's Phase-6 resolver strips
   it on next eval; only intervene if it doesn't.

## Step 7 — Remediation plan + /vet-imp

**Read the fleet policy before you write a line of this plan.** Plans authored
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

Skip only if `--no-remediate`. Every coord-defect diagnosis — whether or not
an admin-merge happened — produces a plan so the defect class dies:

1. Write `$QONTINUI_PLANS_DIR/YYYY-MM-DD-coord-<defect-slug>.md` containing
   (**if `$QONTINUI_PLANS_DIR` is unset** — sessions launched outside the qontinui
   runner do not get it injected — ask the user once where plans live, or DISCOVER
   one: from the workspace root, `ls -d plans */plans 2>/dev/null` and use the
   directory that actually exists. Never fall back to a directory you have not
   confirmed is there — a named fallback fails silently on every machine that does
   not have it — and never assume an absolute path from another machine):
   - **Symptom**: the PRs, timeline, what the operator saw.
   - **Evidence**: the `predicate_eval` / `unlandable_cycle` payloads, graph
     output, health samples — verbatim excerpts, not paraphrase.
   - **Root cause**: the specific coord code path (file:line where known).
   - **Fix design**: the code change, plus the detection gap (e.g. should
     `stuck_pr_watcher` / `coord.alerts` have caught this class? If yes, the
     plan includes the alert).
   - **Recovery taken**: labels removed, and — for each PR that reached the
     merge step — the merge sha and its `force_merge` notification, or, when
     GitHub refused the merge (exit 4), the **hand-off** filed (gate id or
     escalation ref), with links. Record a merge only when the script reported
     one (`MERGED … as <sha>`); writing a refused merge as performed puts a false
     recovery into the plan that the fix is then designed against.
2. Invoke `Skill: vet-imp` with that plan path.
3. If the session must end before the fix lands, register a coord gate via
   `/gate` (or `/blocked`) on the fix PR instead of leaving a silent stall.

## Rules

- **Scope of a session's duty (operator instruction 2026-10-08; served policy
  `finished-criteria`, read it via `/policy` rather than from this line).** A
  session that implements PRs is finished once those PRs are pushed and nothing
  it can act on right now remains — no check its own last push already turned
  red for a code error, no textual conflict coord reads as `author_acts`, and
  no missing gate [policy:
  session-finished-at-green-not-at-merged, tightened by operator decision
  2026-10-17: checks still running no longer hold it open]. Shepherding them to merge is coord's
  merge train, plus its `ci_rework` / `escalate_evidence` / `pr_blocked` /
  `stuck_pr_nudge` dispatch [policy:
  finishing-is-a-handoff-not-an-abandonment]. That splits this command into two
  uses, and they stop at different points:
  - **Closeout of the authoring session** — the session that authored the PRs
    runs this on its own PRs. Its goal is pushed with nothing owed, not green
    and not landed: fix a check its own push already turned red (Step 3),
    rebase once on an `author_acts` textual conflict, gate the rest, and stop at
    Step 2's closeout exit. Checks still running, a PR that went BEHIND or
    UNSTABLE only because `main` moved, or one queued behind
    a backed-up runner pool, is coord's to carry, not a reason to stay. Step 4's
    green-past-threshold clock does not keep this session alive.
  - **A dedicated shepherding session** — invoked as a gate's
    `run_skill babysit-prs` continuation, or launched to shepherd PRs it did not
    author. The served policy names this command as that separate activity, so
    landed is its goal, reached ACROSS invocations, never by keeping a wait
    alive [policy: planning-and-scope/dependency-wait-and-resume]. Each
    invocation takes Step 2's dedicated exit: it claims the PR, runs Steps
    3–7 on what is actionable now, registers and reads back only the gates
    not already met, releases the claim, and declares the session finished.
    Two adjustments:
    - Step 1's auto-detection finds only branches this session owns, so pass
      the PRs as explicit pr-refs (a gate continuation carries them in its
      args). Otherwise Step 1 finds none and exits. A DRAFT among PRs a gate's
      continuation names explicitly with an ownerless-stranded hint
      (`/dev-ops-steward`'s hand-off) is NOT a hold signal: its owner is gone,
      so adopt it by route-around like any other.
    - Step 3 fixes only a PR this session authored. A red on someone else's
      branch goes to `/handoff-stuck-pr` while its author is live. Once the
      author is gone, adopt it per Step 6 → "Adopting a foreign branch",
      under a FRESH read of `git-operations` [policy:
      abandoned-pr-branch-is-adoptable-by-route-around].

  "Red for a code reason" is decided by the failure's own signature, not by the
  colour [policy: a-red-check-is-not-automatically-a-code-error]: a job refused
  before it ran, or one starved or abandoned in a queue, is not a code error,
  and neither is a real failure that a control run on pristine `main` proves
  pre-existing.
- **Never bypass a legitimate hold.** `escalate-path-matched` and red CI are
  the system working. The command's value is telling these apart from
  defects, with evidence. For `escalate-path-matched`, "never bypass" is not
  "always escalate": act on the `pending_gate` coord names (4d's
  `escalate-path-matched` table) — most arms are agent work, and the override
  arms are an operator review decision, never something an agent routes
  around.
- **Evidence before action.** No admin-merge — and no hand-off asking the
  operator to perform one — without a quoted `block_reason_code` diagnosis on
  the PR. "It's been a while" is not a diagnosis. The bar does not drop just
  because the act moved to the operator; it rises, because they are acting on
  your evidence rather than their own.
- **Never report a merge you did not perform.** An agent's terminal state on a
  diagnosed defect is `merged-direct` (the script printed `MERGED … as <sha>`
  and exit 0, 5 or 6) or `handed-to-operator` (exit 4, GitHub refused). Exit 5 is
  a merge whose notification is still owed. Both the PR audit comment (Step 6
  item 1) and the exit report say which.
- **Bounded loops.** Max 3 CI-fix rounds per PR, 2 infra reruns per head (plus the one recovery re-run in Step 4's preamble),
  one remediation plan per defect class per run (dedupe: if `$QONTINUI_PLANS_DIR`
  already has a plan for this defect class, reference it instead of writing a
  twin; check before writing). **The directory is not the surface of record** — discovery
  resolves against the plan corpus (`CLAUDE.md` → "Plan corpus authority"), so also
  page `GET <web-origin>/api/v1/plan-library?kind=plan&limit=200` and match
  `slug`/title, or use `?kind=plan&work_unit_slug=<stem>` when you already have a
  stem; **never `?q=<stem>`**, which matches title and body but not the slug. Both
  checks fail open in the same direction: an unset `$QONTINUI_PLANS_DIR` (common —
  see above) skips one, and a zero-result corpus read is **UNKNOWN, not "no such
  plan"** — the corpus is a partial mirror of disk by construction. A twin
  written under an
  UNKNOWN is the expected failure here, so **say which check actually ran** in the
  exit report rather than recording the dedupe as passed.
- **Don't race coord.** An in-flight queue proposal always wins; wait.
- **Subagents are counted by coord, and fixers stay bounded.** Every subagent
  this command starts (a fresh-context reviewer, or a fixer) first takes a child
  slot: `coord_child_slot {action: "acquire"}`, and spawns on `granted`. Every
  acquire that spawns a `code-reviewer` subagent (a pre-PR, expedite,
  escalate-evidence or adoption independence review), and only those, names
  its registry agent:
  `coord_child_slot {action: "acquire", agent: "code-reviewer"}` (JSON body
  `{"action":"acquire","agent":"code-reviewer"}` over any other door). When
  that row is policy-required and enabled, a coord serving the Phase 1 change
  admits one such child per live
  parent under this session's own slot instead of grading it as a new launch,
  and the grant's `admitted_as` is coord Phase 1's expected contract:
  `parent_covered` | `device_graded` (the ordinary device arms admitted it);
  absent = UNKNOWN. Record `admitted_as` in the exit report. A fixer acquire never
  sends `agent`: a fixer is real new work and stays device-graded.
  **A coord that predates the field** answers a reviewer acquire with an
  unknown-argument or unknown-field refusal that names `agent` (its schema
  accepts only `action` and `n`). That is not a slot refusal: retry the SAME
  acquire ONCE WITHOUT `agent` (`coord_child_slot {action: "acquire"}`,
  device-graded), and record `admitted_as` as UNKNOWN for that run; only that
  retry's own answer is then read as a grant or a refusal. Once a run has
  fallen back, every later acquire in it, the backoff retries below included,
  stays bare (no `agent`).
  Any other answer (the tool missing, unknown, unreachable or silent) is
  settled by this rule, and nothing else:

  **Resolve `coord_child_slot` before relying on any answer that is not
  `granted` or `refused`.** "Not deployed" needs POSITIVE proof from coord
  itself, because a coord that serves the tool also produces every other
  symptom (a deferred tool not loaded yet, a dead native transport, a `-32601`
  from a stale runner-proxy allowlist):

  1. **Load it.** If the tool is not in your tool list, load it with
     `ToolSearch` (`select:` its name). A tool that loads is used: call it.
  2. **Probe coord's own door** when it does not load, or its call is
     rejected as an unknown tool or method. This is unauthenticated and goes
     around both the MCP client and the runner proxy. Run it afresh before
     EVERY uncounted spawn, in this cycle; never reuse an answer from the
     journal, an earlier cycle or an earlier report:

     ```bash
     # envelope-ok: reads only the HTTP status and a fixed-token match on coord's unknown-route 404; no envelope key is read
     out=$(curl -sS -m 10 -w '\n%{http_code}' -X POST https://coord.qontinui.io/coord/child-slots -H 'Content-Type: application/json' -d '{}') || true
     code=${out##*$'\n'}
     case "$out" in *'"error":"no_such_route"'*) err=no_such_route ;; *) err=other ;; esac
     echo "code=$code error=$err at=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
     ```

     - `code=404` AND `error=no_such_route` (coord's own typed answer for a
       path it does not register) — **child slots are not deployed**. Start
       the child uncounted, as before child slots existed, within every other
       rule here. There is no slot to heartbeat or release for it.
     - `code=404` with any other body (a proxy, a load balancer, a captive
       portal) — not coord's answer, so it proves nothing: a refusal.
     - any other HTTP code (`401`, `403`, `405`, `422`, ...) — the route
       exists, so admission IS deployed and the tool must work. Call it through
       `coord-revive.sh call coord_child_slot '{"action":"acquire"}'` (the
       coord-revive skill's resolver), or for a reviewer
       `coord-revive.sh call coord_child_slot '{"action":"acquire","agent":"code-reviewer"}'`.
       If that fails too, it is a refusal
       (except the unknown-`agent` refusal, which takes the one bare retry above).
     - `000`, an empty code, or a timeout — UNKNOWN, which is a refusal.
  3. **Transport down** — the call is unreachable, times out, or answers
     "Command failed with no output" — is a refusal for this cycle: start no
     child. A reviewer waits and retries (the bounded backoff below); it never
     reviews inline.

  Whenever a child runs uncounted, record the proof in the exit report: the
  probe's `code`, its `error` value and its UTC time, from THIS cycle's
  probe. Whenever a transport failure refused a child, record the door and
  the exact error.

  Run every child as a
  BACKGROUND Agent call: a foreground child blocks you, and a blocked parent
  cannot heartbeat. Wait for children with `Monitor` on a bounded until-loop
  with a timeout of a few minutes (well inside the slot's 600 s lapse), never a
  foreground sleep; on each wake heartbeat every slot you hold
  (`{action: "heartbeat", n}`) and check every child. Never end a turn only
  waiting on a child. Release each slot (`{action: "release", n}`) as soon as its
  child returns. An explicit `refused`, or an error from a coord that serves the
  tool (except the unknown-`agent` refusal, which takes the one bare retry above), is a REFUSAL:
  - a **fixer** is not spawned; do that work yourself, serially;
  - a **reviewer** whose review a gate requires (a pre-PR review, the
    independence review an expedite or an adoption needs) is never replaced by
    an inline self-review: inline review is legitimate only under a recorded
    `degrade` disposition (served `verification-and-evidence`
    `code-review-invocation-path`). Release the slot of every child that has
    already returned (a child still running stays counted), and retry the
    acquire (still naming `agent: "code-reviewer"`, unless this run fell back
    to the bare acquire) with a bounded backoff, 3
    tries over about 10 minutes. Still refused: open no PR and request no
    expedite for that change; push the change as it stands (including a
    rebased `-r` branch) before registering; once the branch below is pushed, release this
    session's `coord_adopt_pr` claim on the PR (no `pushed_head`: nothing was
    pushed to it) and, for an adoption, the `adopt-wip:` reservation, so the
    resume can re-take them; THEN register the review-retry gate below, and report
    the PR as `blocked-legitimate` with
    `pre-PR review owed; reviewer child slot refused (held_by=<key>)` and the
    gate's id. For a
    pre-PR review, record it through `review-arm-record.sh`: the registry read in `reads[]` as it
    came back, with `"blocked": "pre-PR review owed; reviewer child slot refused
    (held_by=<key>)"` added to that read row; NO `reviews[]` row, because no
    review ran; and no arm of your own invention. When the change is an
    adoption's NEW branch, push that branch so the work survives the worktree's
    reclaim; never push to an open PR's head on this stop, because that push
    would be the unreviewed change. A change bound for an open PR's head is
    pushed instead to a NEW branch (`<pr head branch>-review-owed-<short sha>`,
    the short sha of the change's own commit, no PR), so the resume has
    something to review and a second refusal does not collide; its push to the
    PR head waits for the review.
    On a refused push, still release the `coord_adopt_pr` claim and the
    `adopt-wip:` reservation, report the PR `blocked-legitimate` with no gate
    id, and post the status finding below with `retry_gate_id` absent, naming
    the refused push, the sha and why no gate was registered. Keep the commit
    durable: keep the worktree allocated (do not hand it back), record the
    commit on a local WIP ref
    (`git update-ref refs/wip/review-owed/<short sha> <full sha>`), and name
    both the worktree path and the ref in that finding.

    **The review-retry gate** replaces the in-session backoff as the recovery
    path (served `planning-and-scope` `dependency-wait-and-resume`). Once the
    branch is pushed, register through the `/gate` skill (the transport
    cascade, plus A2b's owning-tenant routing for the repo). When this
    command's own loop would pick the same PR's change up again, this rule
    decides it.

    The loop takes a change up only on one of these answers:
    1. `coord_withdraw_gate` the gate by its `gate_id`, with a `reason`. On
       verdict `withdrawn` coord holds the only right to resume (the withdraw
       cancels an unconsumed continuation, armed or dispatched): take it up.
    2. If the withdraw is refused because the gate already cleared,
       `coord_cancel_continuation` it (with a `reason`). This is best-effort:
       coord's consume stamp has no cancelled guard. Take the change up only
       when the answer is `{"cancelled": true}` (or with `"already": true`)
       AND a `coord_gate_inspect` read-back shows `continuation.cancelled_at`
       set with `continuation.consumed_at` null, and a second read-back about
       30 s later still shows both. (`coord_gate_inspect` nests these under
       `continuation`; a missing key is UNKNOWN: do not take the change up.)
       An UNKNOWN withdraw answer is settled by one read-back showing
       `verdict` `withdrawn`; an UNKNOWN cancel answer needs the same two
       read-backs about 30 s apart.
       `already_consumed` with `continuation.state` `work_unreported`,
       `work_abandoned` or `spawn_failed` (not `spawn_failed_redriving`, a
       separate state) means no session is working it: take it up too.
       Whenever the change is taken up after step 1 did not answer
       `withdrawn`, the resume's existing-PR guard is the backstop: if a PR
       from the pushed branch exists in any state, shepherd that PR or stop;
       never open a second.
    3. Every remaining answer leaves the change to the resume: do not take it
       up; say so in the report, and post a coord finding naming the branch, the PR, the
       attempt and the `gate_id`, so the change has a durable record whether
       or not the resume runs.

    The gate:

    - anchor: claim-anchored, `claim_kind: "review_retry"`, `resource_key`
      `<owner>/<repo>#<n>` when the change is for an open PR `#<n>` this run owns or claimed with `coord_adopt_pr`
      (the `PR:` arm), else `<owner>/<repo>@<branch>` for the pushed branch (an
      adoption included). Anchor choice follows `/gate` A2;
    - predicate: `time_elapsed {duration_secs: 1800}` (`since` defaults to
      now), `clearance_audience: "agent"`;
    - continuation: typed
      `{"action":"run_skill","skill":"babysit-prs","args":[<"owner/repo#n" when PR: names one, else nothing>],"target_device_id":"<this device>","repos":["<repo>"],"hint":"<brief>"}`
      (`args` a JSON array; the `Adopts:` and no-PR arms pass none, so after the
      hint opens the PR the run shepherds it as that session's own PR) with NO
      `pin`, so the device is the default Prefer and coord may place the resume
      on a device with headroom;
    - `hint`: the `/gate` A5 lines (references before bodies, a line with no
      value omitted) plus a `Do:` line, ≤2000 chars, worded to run BEFORE the
      skill's own loop. `PR:` names only an open PR this run owns or claimed with `coord_adopt_pr`;
      an adoption names the original PR on `Adopts:`, never on `PR:`, so the
      `PR:` arm cannot be taken for it. `Do:` is the common text followed by
      exactly ONE arm text, the one whose line the brief carries (filled with a 115-char agent branch name and
      a 40-hex sha, measured: `Adopts:` 1804, `PR:` 1884, neither 1595 chars):

      ```
      Plan: <plan stem, if the change has one; omit otherwise>
      Why: pre-PR review owed; the reviewer child slot was refused (held_by=<key>).
      PR: <owner/repo#n, the PR arm only; omit otherwise>
      Adopts: <owner/repo#N, the adoption arm only; omit otherwise>
      Resource-keys: <owner>/<repo>@<branch>[, <owner/repo#n or #N>]
      Do: <common text> <the one arm text>
      Tried: attempt <N> of 3; 3 reviewer acquires over ~10 min (held_by=<key>); change at <full sha> pushed to <branch>; no inline review, no PR opened, nothing pushed to a PR head.
      ```

      - common text: If the PR the change served has landed or closed, or a PR from the pushed branch (Resource-keys) already exists in any state (gh pr list --state all --head on it), shepherd that PR or stop; never open a second. Never end silently: held_by or HELD before attempt 3 releases what you took and re-registers this gate as attempt N+1; every other outcome that reaches no push and no PR (any stop, hand-off or UNKNOWN, in any arm) releases what you took and posts a coord finding naming that branch, the PR, the attempt number and the answer that stopped it.
      - `Adopts:` arm: Run /babysit-prs Step 6 for <owner/repo#N> from "Own the branch first": re-read git-operations, re-run /handoff-stuck-pr and re-prove the owner absent ("Then branch on what it says": a live owner is handed off, not adopted); then "Adopting a foreign branch" from its start, with that branch as the adoption's new branch. Those decide every /handoff-stuck-pr exit, adopt-wip-reserve answer and coord_adopt_pr answer. Review with the reviewer slot named agent code-reviewer before its PR opens. Then shepherd.
      - `PR:` arm: Treat <owner/repo#n> exactly as /babysit-prs Step 3 treats a red PR you are fixing: its full coord_adopt_pr answer ladder (proceed only on claimed; held_by, head_not_current, capped, not_visible and an UNKNOWN each as that step says) and its "Does that PR still carry the push?" check (coord-ff-lands.md) before and after the push; the change to push is on that branch. Re-read the PR's checks first: if the failure the change addressed is gone, push nothing. Review with the reviewer slot named agent code-reviewer (re-review a rebased diff) before the push. Never open a PR. Then shepherd.
      - neither (no PR, not an adoption): Compare the branch's merge-base with origin/<default>; if it moved, rebase onto a fresh branch <branch>-r<short sha> and push it before the review. Review with the reviewer slot named agent code-reviewer, then open the PR from that branch. Then shepherd.
    - attempt bound: a first stop is attempt 1. A run resumed from this
      gate's hint reads its `attempt N of 3` and, refused again, registers
      attempt N+1. A run that is itself attempt 3 registers NO further gate: it
      stops and posts a coord finding naming the PR or `<branch>` and every
      attempt's `held_by`.

    Read the gate back (served `coordination` `gate-read-back`) and record its
    `gate_id` in the exit report. Then post the status finding below. A registration that fails over
    every `/gate` transport is named in the report and that finding (door and
    exact error); the stop stands either way.

    **The status finding** (every reviewer-refused stop, gate or no gate):
    `coord_post_finding`, `kind: "status"`, `resource_keys` the branch and the
    PR, whose body's first line is a JSON object carrying `"retry_gate_id"`
    (absent when no gate was registered), the branch, the PR and the attempt.
    Read it back.

  Step 3 fixes in-session. A dedicated shepherding session that splits red PRs
  across fixer subagents follows the served `agent_playbook/merge-shepherd` §4
  rule: at most 3 fixers at once and only as many as coord granted; related PRs
  in ONE repo whose changed files do not overlap (`coord_conflict_check`); each
  PR claimed with `coord_adopt_pr` before its child starts and released with
  `pushed_head` after the push; at the first refused slot, claim none of the
  batch's remaining PRs. There are no nested subagents, no child started in the
  background and killed later, and no fan-out against one shared cause.
  Children pass no `effort`, so they inherit yours, and they never claim or take
  slots themselves: this session is the single claimant.
- **Report on exit**: per-PR final state (merged-by-coord / `expedited-landed (request <id>)` / `expedite-pending (request <id>)` / `expedite-refused (<code>[, request <id>])` / `expedite-unreached (<observed>)` / **handed-to-operator**
  / admin-merged [after request <id>] / fixed-and-gated / blocked-legitimate / operator-escalated
  / `handed-to-train (gate <id>)` for a closeout exit and `handed-to-train
  (gates <ids in full>)` for a dedicated exit (Step 2), each with its check
  state),
  defects found, plan path + vet-imp outcome. `handed-to-operator` is the state
  a diagnosed defect ends in when an agent ran this command, and it carries the
  gate id or escalation ref that makes the PR watched; `admin-merged` is
  reachable only on an operator-run pass. Distinguish it from
  `operator-escalated`, which is the closed-list `/ask-operator` question — a
  hand-off asks the operator to *act on a finished diagnosis*, not to answer
  one. **Neither state is reachable for an `escalate-path-matched` PR whose
  card lists only `agent:` hits.** That PR ends `fixed-and-gated` (this run
  submitted the evidence: 4d's `escalate-path-matched` note) or `blocked-legitimate`
  with the evidence refusal quoted. Never tell the operator to merge, approve or
  review it [policy: decision_record escalate-path-clearance-is-agent-work].
  On 2026-12-21 qontinui-stack#156, a green one-line change the operator had
  asked for, sat seven hours on agent-only hits and was then handed to the
  operator to merge by hand.
  **A qontinui-stack PR that changes `local/prod/` is not done at land** either:
  no CI deploy reaches the production host. When this run finds one with no
  open `pr_merged` gate carrying a `stack-prod-apply` continuation, it
  registers that gate (`/stack-prod-apply`'s "When it is owed" table picks
  `--service`) and reads it back, rather than telling the operator to run
  `install.sh`. qontinui-stack#156 and #157 (a credential-leak fix to the
  edge's log filter) were both left for a manual root step on 2026-12-21.
