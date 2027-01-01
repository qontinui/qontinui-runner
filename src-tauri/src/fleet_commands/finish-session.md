---
description: "Mark THIS session finished — the work axis, not liveness. Records `session_status=finished` on the session's coord row, so a rebuilt runner offers only UNFINISHED sessions for resume. Reversible with --undo (a transition back to `working`). Never closes the session; it ends only this session's own proven-stray wait loops, and refuses while live background work remains. Before the finish it writes the session's open items to its subproject's shared `next_steps_note` (best-effort; never blocks)."
argument-hint: "[--reason \"<why>\"] [--undo] [--session <claude-session-uuid>] [--force]"
allowed-tools: Read, Bash, ToolSearch, Grep, TaskStop
---

# /finish-session — declare this session's work complete

Marks a session **FINISHED** on the WORK axis. One durable consequence: the
runner stops offering it for resume, so after you rebuild the runner you get back
only the sessions that still have work left.

> **It ends only this session's own proven-stray wait loops** (step 0.7):
> background loops that can never exit on their own. Everything else about
> finishing is pure metadata. The session keeps running until it exits on its
> own, you can keep typing in it, and `--undo` lifts the mark (a transition back
> to `working` — coord has no "unset" status, so it reverses the CONSEQUENCES,
> not the history; see Part B step 2). Real background work is never stopped: a
> live task refuses the finish instead. If you want the session GONE, close it —
> that is a different axis and a different action.

**`finished` is not `closed`.** They are orthogonal, and conflating them is the
mistake this command exists to avoid:

| | `state` (liveness) | `finished` (work) |
|---|---|---|
| asks | was it running? | is there anything left to do? |
| set by | the PTY exiting, a crash, an explicit close | you, or `/unattended` |
| a live session that is done | `open` | **`finished`** |
| a session that crashed mid-task | `closed` | **not finished** |

**A session paused for an operator restart prepare is not finished.** The
runner's *Prepare for restart* asks each live Claude session to save and pause, and
then restores the paused ones after the rebuild. Do not mark a session finished
just to get it out of the prepare's way. Marking it finished means the bulk
**Restore all** skips it after the rebuild (it still has its own **Restore**),
and the prepare's verdict counts a finished row as done
rather than waiting for it. Mark it finished only when its work really is
done. The prepare's state is the `restart_prep` block of `/restart-readiness`.
The prepare arrives only once qontinui-runner#2796 lands. As of 2026-11-13 that
PR is open and no build from `main` serves that block, so a body with no
`restart_prep` field means the prepare has not landed on this build. That is
not a reading of any prepare's state.

---

## Part A — build the payload (transport-independent)

**0. Are you a SUBAGENT? If so, STOP — before you resolve anything.**

A Claude Code subagent — a context spawned by the `Agent` tool inside another
session — **inherits its parent's `$CLAUDE_CODE_SESSION_ID`**. It is one harness
session; a subagent is a context within it, not a session of its own. So step 1
resolves an id that is perfectly valid and **is not yours**, and every rung below
then faithfully finishes *the parent*.

**That is a work-loss path, not a bookkeeping slip.** `finished` trips coord's
universal prompting gate (`qontinui-coord` `sessions.rs`,
`prompting_allowed_decision` — *"the single chokepoint every coord-originated
outbound prompt path MUST consult"*), which returns false for
`WaitingHuman | Finished`. Finishing a live parent therefore **silences every
coord-originated prompt into it** — gate continuations, next-step dispatch,
directed messages — while the write returns success to you and nothing is
delivered to them.

So, from a subagent:

- **Do not run this command.** Report the closeout as **owed by the parent**, in
  those words, so the parent's own `/unattended` can act on it.
- If a `finished` has **already** been written from a subagent, `--undo` reverses
  it. Do that first, then report it.

> **This step is placed BEFORE step 1 deliberately.** The fallback order in step 1
> *prefers* the shared value, so a check placed after resolution is looking at an
> id that already looks legitimate. There is nothing later to catch it: measured
> 2026-09-04 from inside a real subagent, the two contexts are **not separable by
> any mechanical signal** — a subagent is a context in the same OS process, so it
> inherits the parent's environment byte-for-byte (`CLAUDE_PID`, the messaging
> socket and `CLAUDE_CODE_CHILD_SESSION=1` are all identical in both), and no
> `CLAUDE_AGENT_TYPE` / `CLAUDE_SUBAGENT` / `CLAUDE_CODE_TASK_ID` exists.
> **You are the only thing that knows** — your own system prompt says you are a
> subagent — which is why this arm is an instruction to you and not a test in a
> script. Step 0.5 below is the identity-free backstop for when it is not read.
> Plan `2026-09-04-closeout-commands-have-no-subagent-arm-and-finish-their-parent`.

**0.5. Refuse while this session still holds live claims — whoever you are.**

Step 0 depends on an agent reading it. This check does not depend on anyone:
unreleased claims under the id you are about to mark `finished` are direct
evidence that the session has work in flight.

```bash
# The fence resolves the SAME rungs step 1 does, INCLUDING the box-global file.
# Env-only, this lookup lands on `nosession.ledger` for exactly the sessions that
# reach rung 3 — so the backstop passed vacuously for the one id most likely to
# be foreign. The file is read here only to FIND a ledger; it is not usable as a
# finish subject until step 1a below proves it is yours.
SID="${CLAUDE_CODE_SESSION_ID:-${QONTINUI_AGENT_SESSION_ID:-}}"
[ -n "$SID" ] || SID="$(cat "$HOME/.qontinui/agent_session_id" 2>/dev/null || true)"
LEDGER="${HOME:-$USERPROFILE}/.qontinui/claim-ledger/${SID:-nosession}.ledger"
[ -f "$LEDGER" ] || echo "NO LEDGER at $LEDGER -- this check is UNKNOWN here, not clear"
# The SAME row rule scripts/session-closeable.sh applies (and so step 0.6):
# 5 non-empty tab-separated fields; stolen / lapsed / owner_gone rows are no
# longer held; malformed, max_runtime, ill-formed, past-ttl
# (last_ok_epoch + ttl_seconds < now) and non-integer ttl/last_ok rows are
# UNKNOWN.
[ -f "$LEDGER" ] && while IFS= read -r ROW || [ -n "$ROW" ]; do
  ROW="${ROW%$'\r'}"
  [[ "$ROW" =~ ^[[:space:]]*# ]] && continue
  [ -n "${ROW//[[:space:]]/}" ] || continue
  TABS="${ROW//[^$'\t']/}"
  case "$ROW" in $'\t'*|*$'\t'|*$'\t\t'*) TABS=bad ;; esac
  RES="${ROW##*$'\t'}"
  IFS=$'\t' read -r _ _ TTL LAST _ <<<"$ROW"
  EXPIRED=0; NONNUM=0
  case "$TTL" in *[!0-9]*|'') NONNUM=1 ;; esac
  case "$LAST" in *[!0-9]*|'') NONNUM=1 ;; esac
  [ "$NONNUM" = 0 ] && [ $((10#$LAST + 10#$TTL)) -lt "$(date -u +%s)" ] && EXPIRED=1
  if [ "${#TABS}" -ne 4 ] || [ "$RES" = malformed ] || [ "$RES" = max_runtime ]; then
    echo "UNKNOWN $ROW"
  elif [ "$NONNUM" = 1 ] && [ "$RES" != stolen ] && [ "$RES" != lapsed ] && [ "$RES" != owner_gone ]; then
    echo "UNKNOWN $ROW (ttl or last_ok_epoch is not an integer)"
  elif [ "$EXPIRED" = 1 ] && [ "$RES" != stolen ] && [ "$RES" != lapsed ] && [ "$RES" != owner_gone ]; then
    echo "UNKNOWN $ROW (past its ttl: the heartbeat reads it LAPSED/DEAD)"
  elif [ "$RES" != stolen ] && [ "$RES" != lapsed ] && [ "$RES" != owner_gone ]; then
    echo "HELD $ROW"
  fi
done < "$LEDGER"
```

`HELD` rows printed ⇒ **do not finish.** Name them, say the session still
holds live coord claims, and stop. `UNKNOWN` rows do not refuse (a claim the
ledger cannot settle is not proof of a held one; in step 0.6 only a run that
left no usable verdict blocks on an UNKNOWN): name them in the report and go on.
A `stolen`, `lapsed` or `owner_gone` row is a claim the session no longer
holds, and prints nothing. The legitimate closeouts (`/implement-plan` Step 6,
`/vet-imp` Step 5) release every row before they reach any finish, so a genuinely
complete session prints nothing here. `--force` overrides, and like
`coord-claim-heartbeat.sh stop --force` it is a deliberate act rather than a
default reached by falling through.
A `semantic_resource` row keyed `plan:<stem>` is released only by the closeout
that took it (`/implement-plan` Step 6 item 5, after item 4a retires the net and
before item 7 stops the loop; or `/vet-imp` Step 5),
through `scripts/plan-reserve-release.sh release --repo <owner/name>`, which withdraws that plan's
open `implement→ship safety net` first (at most about 90 s), under the tenant
proven to own the repo, and WITHHOLDS the release (exit 7 `RELEASE_WITHHELD`) when
it cannot. Never release it by hand to get past
this check: a `/claims/release` with the net still open clears it, and coord
dispatches a duplicate `/implement-plan` onto finished work.

`NO LEDGER` is not the same as nothing printed. The ledger is written by the
claim heartbeat, and a device that never ran it (a runner-bundled session with
no fleet checkout is the ordinary case) has no ledger at all, so this check
cannot see its claims. Do not read that line as "no claims": if this session
took a coord claim or a plan reserve by any route, release it before going on:
a plan reserve through `scripts/plan-reserve-release.sh release`, or, where that
script is absent, only after `coord_withdraw_gate` has retired that plan's open
`implement→ship safety net` and the row reads back `withdrawn`.
Say in your report that the claim check was UNKNOWN. It does not refuse on its own,
because refusing on an absent file would make every such device unable to
finish at all.

**0.6. Refuse on a DEFINITE not-closeable or on NO USABLE VERDICT; report any other UNKNOWN or a HELD one and finish anyway.**

Finished and closeable are **separate axes**. `finished` (this command) says
the work is done; `closeable` says closing the session would lose nothing, and
it is what lets a closer free the session's RAM. Closeable is a mechanical
predicate (plan
`2026-10-18-a-finished-session-is-safe-to-close-when-nothing-lives-only-in-it-and-coord-owns-whether-its-watchers-work`
D1), computed where the files are by `scripts/session-closeable.sh`: every
worktree the session holds is clean INCLUDING untracked files and pushed (no
commit missing from every remote, unless the head of a PR coord reads landed
covers them), and its own custody slot reads `wip_state`
`clean` or `nothing_to_stash` (any other slot word is only UNKNOWN: the slot is
written at the end of a turn, so the git probes decide); no live claim
sits in the step 0.5 ledger; and every owed item reads `landed` or `watched`.
A primary checkout reads UNKNOWN, not not-closeable: peers' WIP in a shared tree
is not this session's owed work.
In a linked tree whose custody directory also holds another session's slot, a
dirty path a peer could have written reads UNKNOWN for the same reason, and this
session never commits or discards such a path. "This session's slot" is one under
ANY id it is known by: the `SID` below, its environment's session ids and its
current id in Claude Code's session registry, which a `/clear` or `/resume`
moves while `$CLAUDE_CODE_SESSION_ID` stays the spawn id -- so the session's own
dirt after a `/clear` refuses here like any other.

"Every worktree the session holds" is read from the session's own records,
not only its custody slots (plan
`2026-11-20-triage-sessions-custody-reads-the-sessions-recorded-trees-not-its-cwd`
Phase 3): the trees holding its slot and their allocation siblings; every tree
its transcript -- main and subagent sidechains -- records as a cwd or as an
Edit / Write / MultiEdit / NotebookEdit target; and every coord worktree row
attributed to it. So a tree this session edited by absolute path from another
directory is judged too, and a dirty one refuses here, slot or not. A recorded
path in no repository names no tree; one under a gone allocation is judged by
the branch it left in its primary checkout; a primary checkout among the
recorded cwds reads `UNKNOWN shared_checkout`. With no tree found at all, a
transcript read whole that calls no write-capable tool proves the session
touched none (`NOTE no_tree_proven`, CLOSEABLE); anything else -- one `Bash`
call is enough -- keeps `UNKNOWN worktrees_unknown`, which refuses here. This
step cannot reach `no_tree_proven` for itself: the session's own transcript
holds the `Bash` calls of steps 0.5 and 0.6, so it is for a judge reading
another session's transcript (`/next-move`, the overlord finish guard).
`--no-worktrees` is checked the same way: a tree holding one of those slots,
or one the transcript names, is judged anyway. That includes
a primary checkout the session ran in, which the custody recorder slots for the
cwd every turn: it reads `UNKNOWN shared_checkout`, an ordinary UNKNOWN that
lets the finish proceed (it once read CLOSEABLE).

This step refuses a finish on a definite reason, because a definite reason
means the work is not actually done. It also refuses when the script ran and
left **no usable verdict** (plan
`2026-11-17-port-session-closeable-hardening-onto-landed-2804` Phase 1): a
timeout, a crash, a first line that is not the verdict its exit names, ANY
failed git probe of a tree (or a tree on this box that could not be entered, listed or resolved), no tree found or looked at, or a test seam honoured
outside a test. Such a run shows less than any UNKNOWN reason does: a judge
that dies cannot show that nothing of this session's is left. Only an ABSENT
checker proceeds, with a WARNING: a `CCFG` that is a config checkout without
the script means no checker exists on this box, a property of the deployment,
and refusing on it would block every finish there. A `CCFG` that is no config
checkout at all means the step did not run, and refuses.

**A runner that judges finish reports judges the trees there, not here.** The
block passes `--trees-by-report`, and the script asks the runner of this session
for its finish check. When the runner answers, the trees are left to Part B: the
runner looks at them when it takes the report, and refuses with what is open,
twice at most, while a refusal here would have no such end. The verdict line then
reads `worktrees=report`. When it does not answer (an older runner, a session it
does not host, no runner), the trees are judged here as described above.

Any other UNKNOWN closeability does not block the finish: blocking on it would
keep idle sessions alive, which is the opposite of what finishing is for. Nor
does a HELD one (exit 4, a close hold): holding a close is the product's job,
not this step's. No judge arm of the script emits HELD today (plan
`2026-11-03-obligations-read-handed-off-work-as-owed` Phase 4 supplies its
producer); a pushed PR whose first CI verdict is all that is pending, behind a
live `pr_merged` land watch, coord itself reads `watched` (qontinui-coord#4159).
A deliberately closed duplicate PR whose work is already on the default branch, and its `failed` `pr_merged` gate, read `retired` (which this step passes) on a coord carrying the plan `2026-11-21-a-session-that-closes-its-own-superseded-duplicates-cannot-be-finished` Phase 2 change; an old coord still answers `not_watched` for them, and then this step REFUSES (`NOT_CLOSEABLE owed_item`, exit 1): read which coord build answered before treating that as a defect in the guard. No closer reads this step's verdict. The runner's `finished_close` arm judges
custody again at close time with its own gate and closes nothing that gate
finds dirty or cannot read, while a missing custody slot or an unanswered
obligations read, two of this step's UNKNOWN reasons, does not hold a session
open there. `/close-finished-sessions` reads no closeability input at all.

```bash
# SID: the same id step 0.5 used. Each --worktree: a tree this session
# allocated or edited (omit them all and the script finds the trees holding
# this session's custody slot, those its transcript records and those coord's
# worktree ledger attributes to it; finding none is UNKNOWN worktrees_unknown,
# which REFUSES here -- this session's own Bash calls keep its transcript from
# proving no tree was touched -- so set
# NO_TREES=1 -- --no-worktrees -- only when the session touched no repository
# tree at all).
# A non-empty list goes with --scan, so the list ADDS to that custody-slot
# scan instead of replacing it: a list can miss the session's own tree.
# --owed-items: what this session still owes, as a JSON list of
# {"item": "<what>", "verdict": "<landed|watched|...>"}. When invoked from
# /unattended, that is its classification: LANDED -> landed, WATCHED ->
# watched, DROPPED -> dropped (definite: it refuses), RECORDED / IMPEDED /
# RECEIPTED-UNVERIFIED as recorded / impeded / receipted-unverified (UNKNOWN:
# finished from the session's side, but nothing watches them).
# The block resolves the session id itself -- the same rungs as step 0.5 --
# so it does not depend on a variable an earlier block left behind.
SID="${CLAUDE_CODE_SESSION_ID:-${QONTINUI_AGENT_SESSION_ID:-}}"
[ -n "$SID" ] || SID="$(cat "$HOME/.qontinui/agent_session_id" 2>/dev/null || true)"
CCFG=''          # the qontinui-claude-config checkout
OWED_ITEMS=''    # the owed-items JSON file; empty = none passed (see below)
TREES=()         # every tree this session allocated or edited
NO_TREES=''      # 1 = this session touched no repository tree (--no-worktrees)
CLOSEABLE_ARGS=()
[ "$NO_TREES" != 1 ] || CLOSEABLE_ARGS+=(--no-worktrees)
[ -z "$OWED_ITEMS" ] || CLOSEABLE_ARGS+=(--owed-items "$OWED_ITEMS")
for t in "${TREES[@]}"; do CLOSEABLE_ARGS+=(--worktree "$t"); done
[ ${#TREES[@]} -eq 0 ] || CLOSEABLE_ARGS+=(--scan)
{ : "${SID:?no session id: step 0.6 did NOT run}" "${CCFG:?fill CCFG with the qontinui-claude-config checkout: step 0.6 did NOT run}"
  # The checker must be there. A CCFG that is a config checkout without it
  # (an older tree) is "no checker on this box"; any other CCFG is a wrong
  # path, so the step did not run. A config checkout is told by a file only
  # that repo carries and that predates the checker (the probe below); a
  # scripts/README.md is no proof, since other repos carry one too.
  CHECKER_ABSENT=''; NO_VERDICT=''; CHECKER="$CCFG/scripts/session-closeable.sh"
  if [ -f "$CHECKER" ]; then
    # An older checker does not know the flag, and would end as a usage error.
    if grep -q -- --trees-by-report "$CHECKER"; then CLOSEABLE_ARGS+=(--trees-by-report); fi
    CLOSEABLE_OUT="$(bash "$CHECKER" "$SID" "${CLOSEABLE_ARGS[@]}")"; CLOSEABLE_RC=$?
  elif [ -f "$CCFG/scripts/install-guard-hooks.sh" ]; then
    CLOSEABLE_OUT=''; CLOSEABLE_RC=127; CHECKER_ABSENT=1
  else
    CLOSEABLE_OUT=''; CLOSEABLE_RC=127; NO_VERDICT="CCFG $CCFG is not a config checkout: step 0.6 did NOT run"
  fi
  printf '%s\n' "$CLOSEABLE_OUT"
  echo "session-closeable exit $CLOSEABLE_RC"
  # ONE decision from the exit code and the lines together. Refused: a
  # definite reason (exit 1 with a NOT_CLOSEABLE first line), a usage error,
  # and a judge that ran but left no usable verdict (124, an exit outside 0-4,
  # a first line that is not the verdict its exit names, ANY failed git probe
  # of a tree, no tree found or looked at, a test seam honoured). Only an
  # absent checker -- 127 under a real config checkout -- proceeds, with a
  # WARNING.
  DECISION=proceed
  case "$CLOSEABLE_RC" in
    0) case "$CLOSEABLE_OUT" in CLOSEABLE*) ;; *) NO_VERDICT="exit 0 without a CLOSEABLE line" ;; esac ;;
    1) case "$CLOSEABLE_OUT" in NOT_CLOSEABLE*) DECISION=refuse ;; *) NO_VERDICT="exit 1 without a NOT_CLOSEABLE line" ;; esac ;;
    2) DECISION=refuse ;;
    3) case "$CLOSEABLE_OUT" in UNKNOWN*) ;; *) NO_VERDICT="exit 3 without an UNKNOWN line" ;; esac ;;
    4) case "$CLOSEABLE_OUT" in HELD*) ;; *) NO_VERDICT="exit 4 without a HELD line" ;; esac ;;
    127) if [ -n "$CHECKER_ABSENT" ]; then
           echo "WARNING: $CCFG carries no checker script (no checker on this box): closeability is UNKNOWN"
         else NO_VERDICT="${NO_VERDICT:-exit 127}"; fi ;;
    *) NO_VERDICT="exit $CLOSEABLE_RC" ;;
  esac
  if printf '%s\n' "$CLOSEABLE_OUT" | grep -E '^UNKNOWN (probe_failed|worktrees_unknown|worktrees_unresolvable) ' >/dev/null; then
    NO_VERDICT="${NO_VERDICT:-a tree was not probed or none was found, or the workspace root to scan did not resolve}"
  fi
  if printf '%s\n' "$CLOSEABLE_OUT" | grep -E '^NOTE [A-Z_]+ is honoured' >/dev/null; then
    NO_VERDICT="${NO_VERDICT:-a test seam was honoured outside a test}"
  fi
  if [ -n "$NO_VERDICT" ]; then echo "NO USABLE VERDICT ($NO_VERDICT): do not finish"; DECISION=refuse; fi
  echo "DECISION: $DECISION"; }
```

The script also reads coord's own derivation, `coord_session_obligations`
(qontinui-coord#2913), over the nearest `.mcp.json` when that tool is served,
and judges it beside the `--owed-items` list. **An empty `OWED_ITEMS` passes no
`--owed-items` at all, which leaves the owed check to coord alone** -- and
while coord does not serve that tool, that check is UNKNOWN (so is the whole
verdict). **Act on the block's last line, `DECISION: refuse` or `DECISION:
proceed`.** It already combines the exit code with the lines, so the table
below only explains a decision; it never overrides one. No `DECISION` line at
all means the step did not run.

| DECISION | What it rests on | Action |
|---|---|---|
| `refuse` | exit 1, first line `NOT_CLOSEABLE ...`, and SID did NOT come from `$CLAUDE_CODE_SESSION_ID` (it came from `$QONTINUI_AGENT_SESSION_ID` or the box-global file, which step 1a treats as possibly a peer's) | hold the verdict until step 1a has run. **If step 1a confirms the id is yours, the reasons are yours: apply the next row (do not finish).** If step 1a does not confirm the id (a peer's id, or an unproven one), step 1a's own refusal governs: the session is not finished, and these reasons are reported as UNKNOWN because they may be a peer's, not as your own not-closeable. A held claim was already refused by step 0.5 either way |
| `refuse` | exit 1, first line `NOT_CLOSEABLE ...` | **do not finish.** A definite reason: a dirty or untracked tree, a commit on no remote, a live claim (a ledger row still held -- `stolen` / `lapsed` / `owner_gone` rows are not), or an owed item that is `not_watched`, `owed` or `dropped`. Quote every `NOT_CLOSEABLE <reason> <detail>` line, fix it (commit and push, release the claim, get the item landed or watched), then re-run this step. |
| `refuse` | exit 2 (usage) | the call was malformed (an empty `--owed-items` / `--worktree` value, a non-uuid id): fix it and re-run; do not proceed on a usage error |
| `refuse` | the block printed `NO USABLE VERDICT (<why>): do not finish`: the script left no verdict to act on -- exit 124 (a timeout), an exit outside 0-4 (127 included, unless the checker is absent: the `WARNING` row below), a first line that is not the verdict its exit names (`CLOSEABLE` for 0, `NOT_CLOSEABLE` for 1, `UNKNOWN` for 3, `HELD` for 4: a crash, or an exit 0 with nothing printed, as under `bash -t`, `bash -n` or a `SHELLOPTS` holding `onecmd` or `noexec`; re-run then from `env -u SHELLOPTS -u BASHOPTS bash ...`), ANY `UNKNOWN probe_failed` line (a git probe of a tree failed or warned -- rev-parse, status, unpushed, patch-landed, or either served-corpus `.claude/` listing -- or a tree on this box could not be entered, listed or resolved, so what it holds is unread), `UNKNOWN worktrees_unknown` (no tree found: fill `TREES`, or set `NO_TREES=1` when the session touched none), `UNKNOWN worktrees_unresolvable` (the workspace root to scan did not resolve, so a tree of this session's may be unseen), a `NOTE ... is honoured` line (a test seam took effect outside a test: unset `SESSION_CLOSEABLE_TEST_MODE`), or a `CCFG` that is not a config checkout | **do not finish.** Fix what it names and re-run this step (a timeout on a loaded box is retryable); `--force` is the deliberate override |
| `proceed` | exit 0, `CLOSEABLE ...` | proceed to step 1 |
| `proceed` | exit 3, first line `UNKNOWN ...`, and none of the lines above (`uncommitted_attributed_to_peer` and `custody_record_missing` are such UNKNOWNs) | **proceed with the finish** and put in the report: `closeable: UNKNOWN (<the UNKNOWN reason lines>) — finished`. When `HELD close_hold ...` lines follow the UNKNOWN ones (the default call above passes no `--owed-items`, so a hold exits 3 there), report `closeable: UNKNOWN (<the UNKNOWN reason lines>; HELD <the HELD lines>) — finished`, so the hold is not lost |
| `proceed` | exit 4, first line `HELD ...`, and none of the refusing lines above | **proceed with the finish** and report `closeable: HELD (<the HELD lines>) — finished; no closer enforces this hold yet`. A HELD verdict is a close hold, not a missing verdict: it is not `NO USABLE VERDICT` |
| `proceed` | `CCFG` is a config checkout (it has the file the block probes, which only the config repo carries and which predates the checker; a `scripts/README.md` alone is another repo and refuses) that carries no checker script, and the block printed `WARNING: ... no checker on this box` | proceed, and report `closeable: UNKNOWN (no checker on this box) — finished`. A deployment property, not a failed judge: refusing here would block every finish on a box whose checkout predates the script |
| none | no `DECISION` line: the shell printed `SID: no session id: step 0.6 did NOT run` or `CCFG: fill CCFG ...: step 0.6 did NOT run` | **the step did not run.** Never proceed past it: fill `CCFG` (or resolve the session id) and re-run this step |

**Before you act on `proceed`, sort the gates the check passed with a NOTE**, once
per gate: each `NOTE owed_state_overrides_verdict "gates" ... state=watched` line.
A gate there with no continuation, or only a `notify_only` or cancelled one, has
nothing to act when it clears. Sort it by `_gate-registration.md` "At session
close the default flips" (discharged, still owed, not this session's, only a land
watch). To arm one that is still owed, register the same predicate and anchor with
a `run_skill` continuation that does the work, and require `has_continuation` and
`will_dispatch` both true on read-back. After changing any gate, re-run this step
once and act on a refusal. If the work is still owed and no gate reads back armed
for it, do not finish: report the gate and what was tried. Otherwise go on; the
NOTE may stay. When the id did not come
from `$CLAUDE_CODE_SESSION_ID`, do this only after step 1a confirms it is yours,
because the gates may be a peer's.

Report the closeable axis in exactly those words and nothing else: no
paraphrase, and no sentence of your own about whether the session can be
closed. `/close-finished-sessions` reads any negated, conditional, hedged or
questioned use of `/unattended` Step 4.9's verdict phrase, anywhere in the final
message, as a veto of the whole message, and only that headline, when
`/unattended` ran, states it.

Report a refusal in these words: *"session NOT finished: not closeable"*,
followed by the `NOT_CLOSEABLE` lines, or by the `NO USABLE VERDICT` line and
the lines it rests on. `--force` overrides a refusal here as it
does step 0.5 — a deliberate act, never a fall-through — and the report must
then quote the verdict line it overrode. An `--undo` skips this step: moving a
row back to `working` closes nothing. A subagent never reaches this step (step
0 already stopped it).

**0.7. Stop this session's own stray wait loops; refuse while live background
work remains.** Skip it for `--undo`: unmarking stops nothing.

A background task this session started (a `run_in_background` Bash call, a
Monitor) outlives the finish. Most are real work, and a finish over them hides
work in flight, the same evidence step 0.5 reads in claims. Some are waits that
can never end. `until ! pgrep -f X` matches the loop's OWN command line, which
holds X, and a loop polling a task output file that nothing writes any more
sleeps forever. Those hold the finished session `BUSY` in
`/close-finished-sessions` until something ends them (2026-10-23: 15 such loops
on one box, 31-48 h old). This step lists the session's tasks with the same
classifier the closer uses. The helper is `close-finished-sessions.py` in the
`command-scripts` skill, found the way `/close-finished-sessions` Step 1 finds
it:

```bash
command_script() {  # print the path of helper $CS_REL, carried by the command-scripts skill
  local d="$PWD" c
  while :; do
    c="$d/.claude/skills/command-scripts/_scripts/$CS_REL"
    [ -f "$c" ] && { printf '%s\n' "$c"; return 0; }
    [ "$d" = / ] && break; d=$(dirname "$d")
  done
  c="$HOME/.claude/skills/command-scripts/_scripts/$CS_REL"
  [ -f "$c" ] && { printf '%s\n' "$c"; return 0; }
  echo "command-scripts: _scripts/$CS_REL not found in .claude/skills/command-scripts/ under $PWD, any parent of it, or $HOME -- the command-scripts skill is not provisioned here" >&2
  return 1
}
if CFS=$(CS_REL=close-finished-sessions.py command_script); then
  python3 "$CFS" --own-tasks; echo "own-tasks exit=$?"
else
  echo "own-tasks exit=3 (helper not provisioned)"
fi
```

It walks up from its own process to the nearest `claude`, lists that claude's
direct tool-shell children (its own ancestry left out), and maps each to its
harness task id through fd 1, the `<session>/tasks/<task_id>.output` file. A
foreground or background Bash shell has one. A shell whose fd 1 is a socket
has no task file to name, so its row shows `-` for the id. Each row is one of
two kinds:

- `STRAY <task_id> pid=<pid> <class>: <command>` is a proven-stray wait loop.
  Its condition can never change: a self-matching `pgrep -f` / `ps | grep` with
  no live target (class `a`), a file no process outside the loop's own tree
  holds open and unchanged past `--idle-min` — never less than 15 minutes,
  whatever a lower `--idle-min` says (`b-file`), or a `kill -0` pid that is gone or was reused
  (`b-pid`).
- `LIVE <task_id> pid=<pid> <reason>: <command>` is work in flight. That covers
  a bounded wait (class `c`), a loop whose target still runs (`waits on live
  pid N`), and anything the classifier cannot read.

Read the exit code BEFORE you stop anything:

- **1**: **do not finish, and stop NOTHING**, not even the `STRAY` rows. Name
  every `LIVE` row and say the session still has background work in flight, as
  step 0.5 does for claims. Wait for that work, or stop the tasks you started
  and no longer need, then run this step again. `--force` overrides the
  refusal as it does in step 0.5. It never widens what is stopped.
- **0**: no live task. Stop only the `STRAY` rows whose task id THIS context
  launched, meaning an id one of your own `run_in_background` results returned
  to you. Stop each with `TaskStop(task_id)`, loading the tool through
  `ToolSearch` if it is deferred. Never use `KillShell` / `shell_id`, which is
  the deprecated spelling. Then run the block once more: a `STRAY` row still
  listed is one `TaskStop` could not stop. Name every stray you did not stop in
  the finish output as `stray left running: pid N`: one you did not launch, one
  with a `-` id, and one `TaskStop` could not stop. The next
  `/close-finished-sessions` close ends any that outlive the pane, after
  proving each is still a stray.
- **3**: print `background tasks: UNKNOWN on this OS`, and proceed. The script
  also exits 3 when no `claude` runs above it, or when the walk above found no
  helper; quote its own reason then. The closer is the backstop: it ends a
  proven stray after the pane close.
- **Anything else** (exit 2 is a helper too old to know `--own-tasks`, which a
  checkout behind `main` serves; 127 is no `python3`), or **exit 1 with no
  `LIVE` row** (the helper crashed): nothing was established. Treat it as 3, and
  quote what it printed.

> **A subagent never reaches this step**, because step 0 stops it. If you are
> reading this from one anyway, know that a subagent runs inside its parent's
> `claude` process: one pid, one `tasks/` directory. So `--own-tasks` lists the
> PARENT's tasks and every sibling subagent's, not yours alone (measured
> 2026-10-24 from a subagent: every listed task was the parent's or a
> sibling's). Do not `TaskStop` a task you did not start. Report the list as
> owed by the parent. The same sharing means a parent sees a subagent's
> CURRENTLY RUNNING tool shell, and a live one refuses the parent's finish,
> which is correct. A background subagent between tool calls has no tool shell,
> so this step does not see it at all. And because a stray a subagent launched
> was not launched by the parent, the parent names it rather than stopping it.

**1. Resolve YOUR session id. This is the one step you must not skip.**

```bash
printf '%s\n' "${CLAUDE_CODE_SESSION_ID:-<unset>}"
```

Fall back, in order: `$CLAUDE_CODE_SESSION_ID` → `$QONTINUI_AGENT_SESSION_ID` →
`~/.qontinui/agent_session_id` → the explicit `--session <uuid>` argument.
**The order is unchanged — but every rung after the first is now subject to the
MANDATORY ownership check in step 1a below.** An id from rung 2, 3 or 4 is not a
finish subject until `coord_orient` confirms it is yours, and a rung that cannot
prove it REFUSES rather than falls through.

> ⚠️ **If you cannot resolve a session id, STOP and say so. Do not proceed.**
>
> `coord_report_status` used to resolve an OMITTED `claude_code_session_id` to
> *the most recently started active session on this DEVICE* — on a box running
> several concurrent sessions, a **peer's** row — and still return success. Coord
> now refuses that call (`harness_session_id_required`; the tool's description
> says there is no device-wide fallback), but an id from the wrong rung is still
> accepted when it names a row this device owns, so a mis-resolved finish still
> silently marks somebody else's session done and removes it from THEIR resume
> set.
>
> This fleet routinely runs a dozen sessions per box. Every rung below passes the
> id explicitly, and a rung that cannot must refuse rather than fall back.

**1a. Ownership-check any id that did NOT come from `$CLAUDE_CODE_SESSION_ID`.
MANDATORY. It REFUSES; it does not fall through.**

The ⚠️ box above is about an **omitted** id — one you never resolved. This is a
different hazard and needs its own check: an id you **did** resolve, that is
well-formed, live, and **somebody else's**. Rungs 2, 3 and 4 can each hand you
one, and rung 3 routinely does.

- **Rung 3 is a box-global scalar with no namespacing whatsoever.**
  `$HOME/.qontinui/agent_session_id` is written by a `SessionStart` stamp hook,
  where one is installed on this box; registered with matcher `*`, such a hook
  fires on **startup, resume, clear AND compact**. One file serves every session on the box and the
  last writer wins, so it holds whichever session on this box started, resumed,
  cleared or compacted **last** — not necessarily yours. Its siblings in the same directory
  (`~/.qontinui/session-names/`, `session-titles/`, `claim-ledger/`) are
  per-session *namespaces*; this one file is a single scalar.
- **It has been measured pointing at a LIVE peer twice** — once at a peer 31
  minutes older than the reader, and once rewritten by a peer's spawn
  **mid-closeout**.
- **Finishing a peer is a work-loss path, not a bookkeeping slip.** `finished`
  returns false from `prompting_allowed_decision` (the chokepoint described
  above step 0), so it **silences every coord-originated prompt into that peer
  while returning success to you**. Un-finishing that row is now a sanctioned
  repair (plan `2026-09-05-a-misdirected-finished-write-is-unrepairable`
  Phase 2: moving a row off `finished` is accepted only from the row's own
  device + tenant — `coord_report_status` refuses anyone else at session
  resolution (`session_not_owned_by_caller`, or `caller_owns_no_active_session`
  when the caller owns no active row) and must be given that row's bound
  `claude_code_session_id`; `PATCH /sessions/:id` refuses a request with no
  device identity (`unfinish_requires_device_identity`) or a foreign one
  (`session_not_owned_by_caller`)) — but nothing REPORTS a misdirected
  finish, so the repair only happens if someone notices. Prevention is still the
  only control that works unattended.
- **The same rung can hand you a value coord rejects outright.**
  A stamp hook that cannot find a real id may write a `synthetic-<uuid>`
  placeholder instead; that is not a UUID. The two failure shapes — silently a peer, or loudly
  invalid — are **not distinguishable at the file**.

**The check.** The resolved id must come back from `coord_orient` as *the
caller's own*: a `your_session` block whose `coord_session_id` is non-null, whose
`reason` is absent/null, and which is answering about **the id you sent**.

```bash
RESOLVED='<the id rung 2, 3 or 4 gave you>'
# Spell the door absolutely, substituting the session workdir: the directory
# the runner provisioned this session's `.claude/` into (on a fleet box that
# is the workspace root, whose `.claude` links into the config repo). A
# relative `.claude/skills/...` resolves only from a directory that carries
# that tree, which most agent worktrees do not. If THIS path is also absent
# (no `coord-revive` skill provisioned in this workdir), bash's own
# "No such file or directory" is a DIFFERENT signal than the table's exit
# codes below (which assume the script itself ran) — read it as the same
# "door did not carry the call" row, not as a JSON-RPC refusal.
. <session-workdir>/.claude/skills/coord-revive/_scripts/lib/envelope.sh
R=$(mktemp)
bash <session-workdir>/.claude/skills/coord-revive/coord-revive.sh \
  call coord_orient "{\"claude_code_session_id\":\"$RESOLVED\"}" > "$R"
echo "door exit: $?"
# The block the table below reads. Read the door exit FIRST: a non-zero door
# exit leaves "$R" empty, so the read's own exit then says nothing about
# `your_session`. "$R" is kept so `cat "$R"` shows what the door answered.
envelope_mcp_body coord_orient "$R" | envelope_require coord_orient your_session -
echo "read exit: $?"
```

That verb reads the nearest `.mcp.json` above `$PWD` and never mints a nonce, so
it works from any harness with no MCP client. Read the verdict from both exit codes
**and** the body, door exit first — none alone is enough:

| Signal | Meaning | Action |
|---|---|---|
| door exit 0, read exit 0, `coord_session_id` non-null, **no** `reason`, echoing the id you sent | the id is yours | **proceed**, then apply any verdict step 0.6 held: a held `NOT_CLOSEABLE` is now yours, so do not finish; and do the gate sort step 0.6 postponed |
| door exit 0, read exit 0, **any** `reason` (`session_not_owned_by_caller`, `caller_owns_no_active_session`, …) | coord answered and refused | **REFUSE** |
| door exit 0, read exit 0, but the id echoed is not the one you sent | you are reading somebody else's answer | **REFUSE** |
| door exit 0, read exit non-zero — `3` (no `your_session` block, an `isError` result, a body that is not JSON) or `127` (no usable JSON reader on this box: no `jq`, and the python arm finds no `envelope.py` beside `envelope.sh`) | the answer could not be read as a `your_session` block | **UNKNOWN — REFUSE** |
| door exit 3 — the tool answered with a JSON-RPC error | answered-and-refused | **REFUSE** |
| door exit 1 — the door did not carry the call (no provisioned nonce, 401, dead port, timeout) | the check is **UNKNOWN**, never passed | **REFUSE** |

**REFUSE means: this rung is dead. Do not fall through to the next rung and do
not proceed to Part B.** Report it in these words — *"session NOT finished: the
resolved id could not be proven to be mine"* — naming which rung produced the id,
and the `reason` string or exit code that refused it. That is a complete,
honest outcome; a finish written to an unproven id is not.

If the refusal is `session_not_owned_by_caller` or `caller_owns_no_active_session`
for **your own** `$CLAUDE_CODE_SESSION_ID` (rung 1, which this check does not
gate), you are in dossier
`finish-session-no-safe-rung-for-unregistered-session` — see step 1b below,
which repairs your own row (operator-launched) or ends at its terminal state
(runner-hosted). Reaching for rung 3 to escape it is the
exact act this check exists to stop. For `session_not_active` on your own id, see
step 1b below (the states it covers are defined in Part B Step 4).

> **`--force` does not lift this check.** That flag is the override for steps
> 0.5, 0.6 and 0.7. There is no override here: the whole point is that a session which
> cannot prove the id is its own has no way to make the write safe.

**1b. Bind your own row when coord cannot find it — then write.**

**When.** Rung 1 — your own `$CLAUDE_CODE_SESSION_ID`, which step 1a does not
gate — is refused `session_not_owned_by_caller` or
`caller_owns_no_active_session`: by `coord_orient`'s `your_session.reason`, or
by `coord_report_status` in Part B Steps 2-3; or `session_not_active`, which Part B Step 4
defines: an operator-launched session binds only when `state` is `stale` or
`closed`, and a runner-hosted one takes the no-create arm below. Either of the
first two usually means coord holds no
row *bound* to that id (`NotOwned` is also where coord lands when its ownership
probe could not run). It does **not** mean the id is foreign, and it is not a
terminal state yet: the door that fixes it is `coord_bind_self_session`.
This step applies to rung 1 only; an id from rungs 2-4 that step 1a refused
stays refused.

> **Coord's own refusal may argue against this step — and it is STILL SERVED.**
> The `session_not_owned_by_caller` hint, served from `qontinui-coord`
> `59fcdb564` and still word for word at `07a192bae` (its correction is
> qontinui-coord#2608, not landed when this was written), says *"Do NOT reach
> for `create_if_absent` here: you already own rows …"*. Seeing it live does
> not make it apply: this step governs whatever build is serving it. Its hazard (a second row) is real only for a
> runner-hosted session whose own row the runner created and never bound. So
> this step overrides that hint on the operator-launched arm below, and agrees
> with it on the runner-hosted one. Declining the create arm on an
> operator-launched session because the hint said so is the recorded failure
> (occurrence `64fdaffd`).

**Branch FIRST on whether the runner spawned you.** That is identity, and it is
the only discriminator that exists before the write. Read the variable by name,
never with an env dump (the session environment carries plaintext passwords):

```bash
# Non-EMPTY is the predicate, not "set": printenv exits 0 for an empty value.
[ -n "$(printenv QONTINUI_RUNNER_CONTEXT)" ] && echo runner-hosted || echo operator-launched
```

- **Empty — no runner context seen (normally operator-launched).** An
  operator-launched session has no runner-created row, so the create arm cannot
  fork it. Call
  `coord_bind_self_session{claude_code_session_id: <your id>, create_if_absent: true}`.
  An empty variable is not PROOF of that, though: a headless runner spawn may not
  export it, and an older runner build exports nothing (`/whereami` reads it as
  UNKNOWN there). So a non-zero `unbound_sibling_rows` here is **most likely
  peers'** unbound rows on this device+tenant — but name it in the report as a
  possible fork, never as zero.
- **Non-empty — runner-hosted. Take the runner rung, and do NOT create.** Run
  Part B Step 1 FIRST if you have not already — but only once steps 2-4 below
  are done: Step 1's call carries the direction (2) and the reason (3), and the
  subproject's note (4) is written before any finish request. An `--undo` sends
  `{"finished": false}`, never the finish snippet as written.
  That rung is path-addressed and reaches coord on the runner's own credential,
  without this ownership predicate, so it is the door this arm exists for. For a
  FINISH, a `coord.queued: true` there, read back `finishSynced: true`, means
  the runner says coord ACKed — confirm with the coord bullet of *Read back
  before you report* before reporting done (Step 1 says why, and when that ends).
  The `finishSynced` read-back applies to a finish only; after an `--undo` never
  re-POST (a POST without `finished` finishes the session again) — Step 1 says
  what to read instead. A `coord.queued: true` on the read-back is a write the
  runner has (re-)queued: wait and re-read as its table says.

  When Step 1's table still leaves the coord half owed (a `404`,
  `changed: "marker"` with `coord.queued: false`, a `"none"` / `"reason_only"`
  with `finishSynced: false` or absent and `coord.queued: false` (the carve-out
  below says how such an answer to a finish's own POST reports), no `coord` key,
  any answer
  the table calls UNKNOWN, no runner answering `/health`, a `finishSynced` still
  `false` after the prescribed wait, a `true` the coord read-back does not
  confirm, or an `--undo` coord still reads as `finished`), **do NOT create a
  row.** The runner created your row at spawn and binds it itself — the same rule `/unattended` Step 4.9's
  `worktree-handoff.sh` follows (*"A runner-hosted session lets the runner bind
  its own row"*). A create here can fork you: the new row takes every status and
  `finished` write while your worktrees, claims and branch stay on the runner's
  row. So the refusal is the terminal state on this arm: report the session's
  coord half **not** written — `runner-hosted, own row unbound`, or
  `runner-hosted, own row not active` when the refusal is `session_not_active`
  (after Step 4's one re-read of a `stale` row) — quoting both
  the reason string and Step 1's answer (`coord.reason`, or the status you got),
  and record it as an occurrence on dossier
  `finish-session-no-safe-rung-for-unregistered-session`. A runner-hosted row the
  runner left unbound is a runner defect to fix, not a row for the session to
  replace. Under `session_not_active` the row IS bound to your id and has only
  stopped; a create would still fork you, away from the row the runner may
  revive or replace.

  This holds for `caller_owns_no_active_session` too, deliberately, even though
  that string says the device + tenant own NO active row and coord's own hint
  for it names `create_if_absent`. On this arm "no row" means the runner's own
  registration has not reached coord (its outbox may still hold it, e.g. coord
  was unreachable at spawn, or the runner's credential resolves to a different
  binding than this session's on a multi-bound device). A row created now
  becomes a SECOND row the moment that registration drains, with the same fork
  shape as above. So report it — the runner registration is what is missing —
  rather than create. `worktree-handoff.sh` makes no coord row call at all on
  this arm, for the same reason: the runner binds its own row.

  Two Step 1 answers to a finish's own POST (never to an `--undo`) report
  differently. Both are `"none"` / `"reason_only"` answers the table sends on to
  Step 2. One has `finishSynced: true`. The other has `finishSynced: false` or
  absent with `coord.queued: false`, and that answer is not proof coord lacks
  the finish. If Step 2 is refused
  after either answer, still do not create a row: run the coord read-back, report what it says,
  and quote the refusal. If it does not read `finished`, the main arm's terminal
  state and occurrence apply.

  **Do NOT bind a row you picked out of `coord_orient`'s `session_activity`**,
  even though coord's own hint and tool description suggest it. Those rows carry
  no harness id, and while you are unbound, writes addressed by your harness id never reach your
  row — a `correlation_topic` or `work_unit_slug` you sent in a refused write
  landed nowhere, so a row showing it is a **peer's**. A wrong pick is accepted
  (ownership is device+tenant), passes the read-back below, and then writes
  `finished` onto that peer, and nothing reports it (plan
  `2026-09-05-a-misdirected-finished-write-is-unrepairable`). A fork is
  reported by `unbound_sibling_rows`; a misdirected finish is reported by
  nothing. The named-row arm
  (`coord_session_id`) is only for a row id you already hold from your own
  provenance, never one inferred from a listing — and nothing on this fleet
  exports one today; a rung 2-4 value is a harness id, never a `coord_session_id`.

**`unbound_sibling_rows` is post-hoc.** Coord computes it after the create, so it
detects a fork, it never prevents one — which is why the runner-context branch
above comes first. `null` means coord could not count: UNKNOWN, not zero.

**Why the finish write may create when Step 4.9's hand-off does not.**
`worktree-handoff.sh` answers `session_not_owned_by_caller` with
`coord_row_unbound` and creates nothing, because a transcript save is skippable
and the string only says this device owns SOME active row — usually a peer's.
The finish write is not skippable: no row, no `finished`. And for an
operator-launched session none of those rows can be its own (the runner never
made one), so the create can fork it only if the empty variable is wrong —
which is why `unbound_sibling_rows` is still read and named. When invoked
from `/unattended` (whose Step 4.9 output is what names the trees), after the
read-back below succeeds, **re-run `worktree-handoff.sh` with the same `--path`
and `--pr` for every tree Step 4.9 reported `transcript: not saved:
coord_row_unbound`**: `coord_orient` now
resolves the bound row, so the save is no longer declined at the row step. Read
the re-run's own `transcript:` line rather than assuming it saved (it can still
stop on the runner), and print it in place of Step 4.9's old one. A clean save
with `--pr` also clears the stale `Coord-Handoff-Transcript:` line from the PR
(`pr-trailer: stale trailer cleared`); without `--pr` it cannot.

**When `coord_bind_self_session` is not on your tool surface** (load it via
`ToolSearch` first if it is a deferred name), carry the same call over the
session's own nonce (substitute `<session-workdir>` as in the ownership check
above):

```bash
bash <session-workdir>/.claude/skills/coord-revive/coord-revive.sh \
  call coord_bind_self_session '{"claude_code_session_id":"<your id>","create_if_absent":true}'
# envelope-ok: the bind's answer is not the verdict; the coord_orient read-back below is
```

That verb uses the nearest `.mcp.json` at or above `$PWD`, which is not
necessarily the door the cascade reported LIVE (finding `16df6f41`). Run it from
the directory whose `.mcp.json` IS the live one — often the workspace root — and
read a `COORD_MCP_PROXY_UNAUTHORIZED` from one cwd as "wrong `.mcp.json`", not
as a dead door.

**Read back before you write.** `coord_orient` with the same
`claude_code_session_id` must return `your_session.coord_session_id` non-null
with no `reason`. Only then go on, through steps 2-4, to Part B's finish
write, and then the coord bullet of *Read back before you report*.

**What this step is not.**

- `create_if_absent` is for a session coord holds no ACTIVE row for. It matches
  active rows only, so a `stale` or `closed` row carrying your id stays where it
  is and you get a new row. `unbound_sibling_rows` does not count that row,
  because it counts only active rows with no harness id, so report the old row
  as a possible fork, by the `state` and `closed_at` that `your_session` gave you. It is **not** a
  repair for a WRONG binding: `already_bound_to_another_harness_session` and
  `harness_session_already_bound` are refusals to report, not to route around.
- `subject_already_registered: true` means coord found a row already carrying
  your harness id — which may be a **sibling** sharing it (a subagent inherits
  the parent's id; see step 0). Check `coord_orient`'s `your_session` before
  writing a terminal status to it.
- If the bind itself is refused, or no door carries it, that is the terminal
  state: report the session **not** finished, quoting the reason string or the
  door failure.

**2. Decide the direction.** `--undo` unmarks; otherwise finish.

**3. Compose the reason**: what was completed, e.g. `"3 PRs open, all green"`.
It is recorded on the runner row and shown in the Previous-sessions list.
Always send one. The API accepts a finish without it, but on a session the
runner already holds as finished a blank reason makes Step 1 a read: the mark
keeps its old time and nothing new goes to coord, at most a write it is still
owed, at that old time. A session prompted since that time
then does not read as finished to `/close-finished-sessions` or
`/nudge-stopped-sessions`.

**4. Leave the subproject's note. Best-effort: it never blocks the finish.**
Skip it for `--undo`, since a session going back to `working` hands nothing
over. Skip it too when `/unattended` invoked this command (its Step 5).
`/unattended` Step 4.9b has already run this step with a paragraph built from
its classification, whether or not its Step 5 then finishes the session, and a
second write here would replace that note with a thinner one.

coord groups the sessions, gates, work units and PRs that serve one piece of
work into a **subproject**, and the subproject's page says whether anything is
still moving it (plan
`2026-11-08-subprojects-group-sessions-gates-and-plans-and-say-why-one-stalled`).
The one part of that page a session authors is the subproject's
`next_steps_note`: what remains, and the single next action. Write it here,
before Part B's finish write, while the session is unambiguously alive. Always
spell it `next_steps_note`, never "next step" or "next steps":
`/close-finished-sessions` reads "next step" near the end of a final message
as work the session still owes, and either spelling in the policy footer as
taking back its nothing-owed line.

> **A subagent never reaches this step**, because step 0 stops it, and the
> reason is the same one. The agent door takes its caller from the verified
> `X-Coord-Caller-Session` header, and a subagent's header carries the
> inherited PARENT id, so its note would replace the parent's under the
> parent's name. A subagent writes nothing on the parent's behalf. It reports
> the note as owed by the parent, beside the closeout.

**Compose one short paragraph.** Name each open or owed item by its handle
(`owner/repo#N`, a `gate_id`, a work-unit slug) and what it waits on. End with
`Next action:` and the one action, naming who takes it (`none` when nothing is
owed). The note belongs to the subproject, not to this session, and the last
writer replaces it. So read the current note first and keep every item it
names that this session cannot show resolved. Do not paste the note into this
command's report, which names the subproject and the read-back verdict only.

**Read, re-read, write, read back.** When the tools are in this session's tool
set (load them via `ToolSearch` if they are deferred names):

1. call `coord_subproject_get` with no arguments (the id defaults to the
   caller's own subproject), and keep its `subproject.next_steps_note_at` and
   its `subproject.origin`. When `origin` is `scheduled`, stop here and write
   nothing: report `next_steps_note NOT written: subproject_is_a_scheduler_bucket`
   (the bucket arm, below). When `origin` is absent, or is not one of the six
   origin words (`operator_prompt`, `autonomous`, `scheduled`,
   `orphan_continuation`, `operator_created`, `backfill`), stop and write
   nothing as well: report `next_steps_note NOT written: origin_unknown`. An
   unreadable origin is never read as "not scheduled";
2. compose the paragraph;
3. call `coord_subproject_get` once more just before writing, and stop as in
   step 1 if its `origin` is `scheduled` or not an origin word: the update
   carries no `id`, so it lands on the subproject THIS read names. If
   `next_steps_note_at` moved, another closer wrote in between: merge its note
   into yours once;
4. call `coord_subproject_update` with `{"next_steps_note": "<the paragraph>",
   "if_note_at": "<the next_steps_note_at of the note your paragraph merged>"}`
   and no `id`: step 3's when you merged there, else step 1's (the two are
   equal when nothing moved). Send `""` as `if_note_at` when that read served
   `next_steps_note_at` as null;
5. call `coord_subproject_get` again and compare its
   `subproject.next_steps_note` with what you sent.

`if_note_at` is coord's precondition (plan
`2026-11-22-subproject-next-steps-note-refuses-scheduled-buckets-and-keeps-history`
Phase 4). When the stored note has moved since the read it echoes, coord writes
nothing and refuses `note_moved` (409). That closes the window between two
closers that the re-read in step 3 only narrows. On `note_moved`, run steps 3
and 4 ONCE more: re-read, merge the note you find into yours, and re-write with
the new `next_steps_note_at`. A second `note_moved` is reported, not retried.
A coord that predates the argument refuses it: over MCP with ``unknown argument
`if_note_at` ``, over the HTTP PATCH door with axum's JSON
rejection, ``unknown field `if_note_at` ``. Then send the same write once more WITHOUT `if_note_at` and
report the precondition as UNKNOWN (the table below), never as a failure.

Every accepted note write is ledgered with the note it replaced, so an
overwrite is recoverable: `coord_subproject_get` serves the newest writes as
`note_events[]` (each with `note`, `prior_note`, `prior_note_by` and
`prior_note_at`), and its `history` carries a `note_written` event for each of those newest 20.
`knowledge-base/qontinui-specific/subprojects.md` → "Recovering an
overwritten note" has the recipe.

**The bucket arm.** A `scheduled` subproject is a coord producer's standing
`scheduled:<label>` bucket (`auto_pr_merged_gate`'s held about 1531 sessions on
2026-11-22, as finding `6d031ecb-4090-4f64-b4e3-f64463b987c8` records it). Two `resolve.rs` rules put sessions there. Rule 3: a gate-continuation session spawned for a coord internal producer (a post-merge follow-up from `auto_pr_merged_gate`, say) joins that producer's `scheduled:<label>` bucket when neither the PR's author session nor the gate's work unit has a subproject membership to inherit. Rule 5: runner loops, roles and task runs join their task's standing `scheduled:<task>` subproject. The bucket is not one piece of work, so no member knows what its note
should say, and a write would overwrite a note that belongs to
nothing this session did (findings `f91fe800-ca40-41be-ba9d-14fd3429c8a0`,
`4676a062-9d2b-4004-80db-26c66fdadd6d`, `6d031ecb-4090-4f64-b4e3-f64463b987c8`). coord
now refuses the write itself with the same code, `subproject_is_a_scheduler_bucket`
(422), whatever the closer's command version (plan
`2026-11-22-subproject-next-steps-note-refuses-scheduled-buckets-and-keeps-history`
Phase 4). The pre-check stays: it saves the round-trip, and it holds against a
coord that predates the refusal. The
remainder this session would have written is still owed, and the bucket has no
owner who would read it. Put it where `/unattended` Step 2 puts owed work: the
plan's status block when the work belongs to a plan, or a gate with a
continuation when it waits on an event. Do not drop it because the note was
refused.

Otherwise carry the same calls over the session's own nonce, substituting
`<session-workdir>` as in step 1a. The verb uses the nearest `.mcp.json` at or
above `$PWD`, and step 1b's note on which directory to run it from applies here
too. The read, which also prints the `AT0=` and `ORIGIN=` lines the write
block takes:

```bash
. <session-workdir>/.claude/skills/coord-revive/_scripts/lib/envelope.sh; R=$(mktemp -d)
bash <session-workdir>/.claude/skills/coord-revive/coord-revive.sh call coord_subproject_get '{}' > "$R/g"
echo "read door exit: $?"
envelope_mcp_body coord_subproject_get "$R/g" > "$R/b"
envelope_require coord_subproject_get subproject "$R/b"
printf "AT0='%s'\n" "$(envelope_require coord_subproject_get subproject.next_steps_note_at "$R/b")"
printf "ORIGIN='%s'\n" "$(envelope_require coord_subproject_get subproject.origin "$R/b")"
rm -rf "$R"
```

`ORIGIN=` prints a JSON value, so a bucket reads `ORIGIN='"scheduled"'`, with the
quotes; the write block accepts the quoted and the bare spelling alike.

Then the re-read, the write and its read-back, as one block so the note you
compare is the note you sent. Paste the read's `AT0=` and `ORIGIN=` lines over
the placeholders, and keep `REMERGED=0` except on the one re-run a `NOTE MOVED`
line asks for. Nothing past the origin check runs unless `ORIGIN` is a
non-`scheduled` origin word, so a bucket or an unread origin sends no update.
The update carries no `id` and lands on whichever subproject the caller belongs
to at that moment, so the block checks `origin` again on its own re-read, the
read the write depends on, and refuses there too:

```bash
NOTE=$(cat <<'EOF'
<the paragraph>
EOF
)
AT0='<the value from the AT0= line the read printed>'
ORIGIN='<the value from the ORIGIN= line the read printed>'
REMERGED=0
case "$ORIGIN" in
  '"scheduled"'|scheduled) OV=bucket ;;
  '"operator_prompt"'|'"autonomous"'|'"orphan_continuation"'|'"operator_created"'|'"backfill"'|\
  operator_prompt|autonomous|orphan_continuation|operator_created|backfill) OV=ok ;;
  '<the value from the ORIGIN= line the read printed>') OV=placeholder ;;
  *) OV=unknown ;;
esac
if [ "$OV" = bucket ]; then
  echo "next_steps_note NOT written: subproject_is_a_scheduler_bucket"
elif [ "$OV" = unknown ]; then
  echo "next_steps_note NOT written: origin_unknown"
elif [ "$OV" = placeholder ]; then
  echo "PLACEHOLDER LEFT IN: paste the read's ORIGIN= line into ORIGIN, then run this block again (nothing was sent)"
else
# The update's arguments: the note, plus `if_note_at` = AT0, the
# next_steps_note_at of the read your note merged (a JSON value: a quoted
# instant, or null, sent as ""). Never the re-read's AT1: on the REMERGED=1
# run a third closer's write moves AT1, and sending it would pass coord's
# check and overwrite that write unmerged.
# The instant comes in MKARGS_AT (never a positional parameter: a command
# body's dollar-digits are harness argument slots). "-" sends no precondition.
mkargs() {
  for py in python3 python; do
    "$py" -c 'import json,sys
d = {"next_steps_note": sys.argv[1]}
if sys.argv[2] != "-":
    try:
        v = json.loads(sys.argv[2])
    except ValueError:
        v = sys.argv[2]
    d["if_note_at"] = v if isinstance(v, str) else ""
print(json.dumps(d))' "$NOTE" "$MKARGS_AT" 2>/dev/null && return 0
  done
  return 1
}
. <session-workdir>/.claude/skills/coord-revive/_scripts/lib/envelope.sh
REVIVE=<session-workdir>/.claude/skills/coord-revive/coord-revive.sh; R=$(mktemp -d)
bash "$REVIVE" call coord_subproject_get '{}' > "$R/p"; RX=$?; echo "re-read door exit: $RX"
AT1=$(envelope_mcp_body coord_subproject_get "$R/p" | envelope_require coord_subproject_get subproject.next_steps_note_at -)
O1=$(envelope_mcp_body coord_subproject_get "$R/p" | envelope_require coord_subproject_get subproject.origin -)
case "$O1" in
  '"scheduled"') OV1=bucket ;;
  '"operator_prompt"'|'"autonomous"'|'"orphan_continuation"'|'"operator_created"'|'"backfill"') OV1=ok ;;
  *) OV1=unknown ;;
esac
if [ "$RX" != 0 ] && grep -q METHOD_NOT_ALLOWED "$R/p" 2>/dev/null; then
  echo "next_steps_note NOT written: tool not served: METHOD_NOT_ALLOWED"
elif [ "$RX" = 3 ]; then
  echo "next_steps_note NOT written: re-read refused: door exit 3 (a JSON-RPC error, its code printed above)"
elif [ "$RX" != 0 ]; then
  echo "next_steps_note NOT written: transport: re-read door exit non-zero (the exact exit is the re-read line above)"
elif [ "$OV1" = bucket ]; then
  echo "next_steps_note NOT written: subproject_is_a_scheduler_bucket (on the re-read)"
elif [ "$OV1" != ok ]; then
  echo "next_steps_note NOT written: origin_unknown (on the re-read)"
elif echo "origin check: ok (read 1 and re-read)" && ! ARGS=$(MKARGS_AT="${AT0:--}" mkargs); then
  echo "next_steps_note NOT written: no python"
elif [ -z "$NOTE" ] || [ "$NOTE" = '<the paragraph>' ] || [ "$AT0" = '<the value from the AT0= line the read printed>' ]; then
  echo "PLACEHOLDER LEFT IN: paste the paragraph into NOTE and the read's AT0= line into AT0, then run this block again (nothing was sent)"
elif [ -n "$AT1" ] && [ "$AT1" != "$AT0" ] && [ "$REMERGED" = 0 ]; then
  echo "NOTE MOVED to $AT1: re-read it, merge it into yours, then run this block once more with AT0='$AT1' and REMERGED=1"
elif [ -n "$AT1" ] && [ "$AT1" != "$AT0" ]; then
  echo "next_steps_note NOT written: note_moved (on the one retry; nothing was sent)"
else
  [ -n "$AT0" ] || echo "if_note_at: not sent (read 1 served no next_steps_note_at)"
  bash "$REVIVE" call coord_subproject_update "$ARGS" > "$R/u"; WX=$?; echo "write door exit: $WX"
  # envelope-ok: the update's answer is not the verdict; the coord_subproject_get read-back below is
  envelope_mcp_body coord_subproject_update "$R/u" > /dev/null; EX=$?; echo "write envelope exit: $EX"
  if [ "$EX" != 0 ] && grep -qE 'unknown (argument|field) .?if_note_at' "$R/u"; then
    echo "if_note_at: UNKNOWN (this coord refuses the argument; sending once without it)"
    ARGS=$(MKARGS_AT=- mkargs)
    bash "$REVIVE" call coord_subproject_update "$ARGS" > "$R/u"; WX=$?; echo "write door exit (no precondition): $WX"
    # envelope-ok: as above, the read-back is the verdict
    envelope_mcp_body coord_subproject_update "$R/u" > /dev/null; EX=$?; echo "write envelope exit: $EX"
  fi
  if [ "$EX" != 0 ] && grep -q note_moved "$R/u"; then
    if [ "$REMERGED" = 0 ]; then
      echo "NOTE MOVED (coord refused note_moved): run the read block again, merge the note it shows into yours, paste its AT0= line into AT0, then run this block once more with REMERGED=1"
    else
      echo "next_steps_note NOT written: note_moved (on the one retry)"
    fi
  elif [ "$WX" = 0 ] && [ "$EX" = 0 ]; then
    bash "$REVIVE" call coord_subproject_get '{}' > "$R/g"; echo "read door exit: $?"
    envelope_mcp_body coord_subproject_get "$R/g" > "$R/b"
    envelope_require coord_subproject_get subproject.id "$R/b"
    envelope_require coord_subproject_get subproject.next_steps_note "$R/b" > "$R/n"; echo "read exit: $?"
    python3 -c 'import json,sys; print("READ-BACK", "MATCH" if json.loads(sys.stdin.buffer.read().decode("utf-8")) == sys.argv[1] else "DIFFERS")' "$NOTE" < "$R/n" 2>/dev/null \
      || python -c 'import json,sys; print("READ-BACK", "MATCH" if json.loads(sys.stdin.buffer.read().decode("utf-8")) == sys.argv[1] else "DIFFERS")' "$NOTE" < "$R/n"
  fi
fi
rm -rf "$R"
fi
```

**The runner's proxy may refuse these tools, and for now that is expected.**
The runner's coord-mcp proxy forwards only the tools on its allowlist
(`COORD_MCP_ALLOWED_TOOLS`), and a separate runner change in the same plan adds
the three subproject tools to it. Until that list names them, the proxy
refuses these calls with `COORD_MCP_PROXY_METHOD_NOT_ALLOWED`, a JSON-RPC
`-32601` that `coord-revive.sh call` prints as `METHOD_NOT_ALLOWED (cause=…)`
before it exits 1. Once it does, coord answers the calls itself, and until its
build serves these tools that answer is a tool error, `unknown tool: <name>`:
an `isError` result inside a successful envelope, so the door exits 0 and
`envelope_mcp_body`'s UNKNOWN line names it. Report either as the table says
and go on. It never blocks the finish.

Read the outcome, then put its line in the report. The write's ANSWER is what
names a refusal: the UNKNOWN line `envelope_mcp_body` prints for a tool that
answered `isError`, the JSON-RPC error `coord-revive.sh` prints on
`write door exit: 3`, or the typed line it prints with exit 1. Natively it is
the tool's error text. A report line carries a code or an exit only: never the
note's text, and never a question mark.

| What came back | Report line |
|---|---|
| `write door exit: 0`, `write envelope exit: 0` (no UNKNOWN line) and `READ-BACK MATCH`. Natively: the update answered without an error, and the read-back's `subproject.next_steps_note` equals what you sent | `next_steps_note written — subproject <subproject.id>, read back` |
| `METHOD_NOT_ALLOWED (cause=…)` from the runner's proxy (its `COORD_MCP_PROXY_METHOD_NOT_ALLOWED`, a JSON-RPC `-32601`), or an `unknown tool: <name>` tool error from coord. Natively the tool is then absent from the tool set, and the `call` fallback answers the same | `next_steps_note NOT written: tool not served: METHOD_NOT_ALLOWED`, with `unknown tool` in place of the code when coord itself answered it |
| `subproject.origin` read `scheduled` (the pre-check after read 1, or the `NOT written` line the write block prints), or the update's answer names `subproject_is_a_scheduler_bucket` (coord's own 422 refusal, which holds whatever the command version) | `next_steps_note NOT written: subproject_is_a_scheduler_bucket`. Nothing was sent; the remainder goes to the plan's status block or a gate with a continuation (the bucket arm, above) |
| `subproject.origin` absent, unreadable, or not one of the six origin words | `next_steps_note NOT written: origin_unknown` (the write block's re-read arm adds `(on the re-read)`; the bucket row's line may carry it too). Nothing was sent: an unread origin is never taken for "not scheduled" |
| on the one retry the first `NOTE MOVED` line asked for, the update's answer named `note_moved` (coord's 409: the stored note moved since the `if_note_at` you sent), or the re-read already showed the note moved again, so the block printed `note_moved (on the one retry)`, plus `; nothing was sent` when the re-read caught it | `next_steps_note NOT written: note_moved`. The retry was refused or withheld and nothing was written; a third closer is writing the same subproject, so leave the note to it and put your remainder in the plan's status block or a gate |
| the write was refused ``unknown argument `if_note_at` `` (MCP) or axum's ``unknown field `if_note_at` `` JSON rejection (HTTP PATCH), so the block printed `if_note_at: UNKNOWN` and sent once without it | the line the resend's outcome earns, from the rows here, followed by `(if_note_at UNKNOWN: this coord predates the precondition)`. Never a failure on its own |
| the re-read printed `re-read refused: door exit 3` (coord answered the re-read with a JSON-RPC error) | `next_steps_note NOT written: <coord's code>` (the JSON-RPC error code printed above), as the any-other-refusal row below |
| the block printed `if_note_at: not sent` (read 1 served no `next_steps_note_at`) | the line the write's outcome earns, from the rows here, followed by `(if_note_at not sent: read 1 served no next_steps_note_at)` |
| the answer names `schema_migration_pending` | `next_steps_note NOT written: schema_migration_pending`. coord's subproject tables are not migrated on the serving database yet |
| the answer names `caller_session_unproven` | `next_steps_note NOT written: caller_session_unproven`. The door carried no verified caller session, and no other agent door writes the note |
| the answer names any other refusal: this session has no subproject yet (coord may still hold its membership pending), or is not a member of the one named | `next_steps_note NOT written: <coord's code>` |
| `write door exit: 1` with no `METHOD_NOT_ALLOWED` in what the call printed, or `"Command failed with no output"` from the native tool | `next_steps_note NOT written: transport: door exit 1`, or `transport: no output` natively; a re-read the door did not carry prints its own line, `transport: re-read door exit non-zero (…)`. A no-output write is presumed LOST |
| the write answered cleanly, but `READ-BACK DIFFERS`, no `READ-BACK` line, or a non-zero read exit | `next_steps_note NOT written: unverified: DIFFERS`, or `unverified: no READ-BACK line`, or `unverified: read exit <n>` |
| anything no row above describes (a usage or local-fault exit, the no-python line) | `next_steps_note NOT written: <the exit or code>` |

When the first read is already refused, or no door carries it, end the step
with that row's line and send no write: it would be refused for the same
reason.

**Then re-tag the subproject's topics** (same step, same skip rules). **First:
proceed only when the note's origin check passed on BOTH its reads (read 1 and
the re-read the write depends on) with a non-`scheduled` origin word: natively,
both checks passed; in the bash block, it printed `origin check: ok (read 1 and
re-read)`. Without that, send nothing here and report `topics re-tag: NOT
written: <the note's code>`, or `origin_unchecked` when the block printed no
origin verdict at all. The topics update carries no `id` either, so call
`coord_subproject_get` once more immediately before it, even when step 1 below
reuses an earlier read for the topics themselves, and stop the same way if that
read's `origin` is `scheduled` or not an origin word: a third origin check**. A bucket's topics belong to no single piece
of work, exactly as its note does. Topics
group subprojects (plan
`2026-11-16-subproject-topics-agents-and-coord-group-subprojects-into-topics-without-the-operator`,
D3), and the closing session is the one that knows what its work was about.
Over the same door as the note:

1. **Read** the current topics: the `topics` of the `coord_subproject_get` read
   above when the serving build carries that field, else `coord_topic_get
   {"slug": …}` `members` per candidate topic. Unread membership blocks
   removal only, not adding.
2. **Confirm or add** with one `coord_subproject_update {"topics": ["<slug>", …]}`.
   It ADDS (attach and confirm), never replaces. Take slugs from the
   `topic_suggestions` that `coord_declare_intent` returned this session (a
   `topic_suggestions_status` of `unavailable:…` is UNKNOWN, not "none"), else
   from `coord_topic_list`. Reuse a served slug; coin one only through
   `coord_topic_upsert` first.
3. **Remove** a topic that is wrong for this work, and only one you READ as a
   member, with `coord_topic_member {"action": "remove", "topic": "<slug>",
   "subproject": "<subproject.id>", "reason": "<why>"}`.
4. **Note** your contribution. The update carries no note, so per kept topic
   send `coord_topic_member {"action": "confirm", …, "reason": "re-tag at
   close", "note": "<one line: what this session did for it>"}`. Then read
   back with `coord_topic_get {"slug": …}`: this subproject in `members` with
   `state: confirmed` per kept topic, and absent per removed one.

Report one line, `topics re-tag: <n> confirmed/added, <m> removed — read back`,
when every call answered and every read-back held. Otherwise:
`topics re-tag: UNKNOWN (<code>)` for a tool the serving build does not carry
(`METHOD_NOT_ALLOWED`, `unknown tool`, absent natively) or a
`schema_migration_pending`, never "no topics": an unread vocabulary is not an
empty one; else `topics re-tag: NOT written: <code>`, the code being a refusal
code, `transport: <exit or no output>` (presumed LOST) or `unverified`. On a
partial result, put the counts that held first and the code of the first
failure after them. When the note's first read was already refused, send
nothing and report that read's code here, in whichever of the two forms fits.

**None of these outcomes holds the finish**, the re-tag's included. Go on to
Part B whatever this step answered. The note is visibility, not correctness, which is the same
bookkeeping rule `/unattended` Step 5 applies to its own finish write. Do not
raise a credential escalation for it, and do not revive a door for this step
alone. When this closeout has already revived a door for another write,
re-issue over it once.

---

## Part B — the transport cascade (try in order; stop at the first that works)

**Each step is validated by a cheap probe before you trust it.** Always report
which step carried the write.

**Part A still runs first, all of it.** Steps 0 (subagent stop), 0.5 (live-claims
fence), 0.6 (closeable), 0.7 (background tasks) and 1 / 1a (resolve the id; ownership-check any id
that did not come from `$CLAUDE_CODE_SESSION_ID`) apply unchanged BEFORE Step 1
below. Step 1 is
path-addressed: it finishes exactly the id in its URL, whoever that id belongs
to. That makes it immune to a peer-landing unscoped spelling. It does not make a
wrong id safe, so a wrong id is still a wrong finish.

### Two answers that end the cascade

A runner that judges finish reports can answer one instead of recording it. The
text starts with one of these words, and then has one line for each open thing:
what it is, and what to do.

- `refused:finish_work_open`: something of this session's own is still open, for
  example files that exist only on this computer, a command that still runs, or
  its own pull request with a failed check.
- `recorded:waiting_human`: this session asked the operator something, and no
  gate carries the answer. Coord now shows the session as waiting for the
  operator, not as finished.

Step 1 brings the text as `409`, in `error`. Steps 2 and 3 bring it as a tool
result with `isError`. It is the runner's answer, not a dead door: **do not try
the next step.** Do what each line says, then run the same step again. The runner
refuses at most twice for the same thing.

If you cannot do it now, end the turn, and say in your last message what is left:
*"session NOT finished: the runner answered `<word>`"*, followed by its lines. A
refused report is not lost: when the turn ends without another one, the runner
takes it then, and keeps what is still open on record. One is not kept: a report
made while an agent of this session is still at work. That answer ends with
"Report finished again when that is done." A session recorded as
waiting stays open until its question is answered. An older runner sends neither
answer.

### Step 1 — Runner-local, path-addressed: `POST /sessions/<id>/finish` (probe: `/health` 200)

This is the one rung whose target is the URL path. It names no work unit and
cannot resolve to a peer by inference. It is also the only rung that corrects
the runner's resume set directly rather than through a coord round trip. On a
runner build carrying plan
`2026-09-20-the-one-finish-door-that-names-its-target-in-the-path-is-disowned-by-both-closeout-commands`
Phase 1, it also queues the `finished` write to coord through the runner's
outbox, on the RUNNER's device credential. It does not touch this session's MCP
transport or coord's ownership predicate, so it works in the case Part A step 1b
exists for without a bind.

**Probe — both halves.** Identity: `$QONTINUI_RUNNER_CONTEXT` is non-empty
(`/whereami`; read it by name, never with an env dump). Liveness: the runner
answers `/health`. The port is `9876` for the primary runner only. A session a
secondary or temp runner spawned is served on that runner's port, which its
provisioned `.mcp.json` coord-mcp url usually names. Treat that as a hint, not
proof: the nearest `.mcp.json` above `$PWD` can belong to another runner or be
stale, so a `404` on a non-9876 port means "not tracked there", not "not
runner-hosted". An empty variable is not proof you
are unhosted (a headless spawn or an older build may not export it). The call is
harmless for an id this runner does not track, which gets a `404`, so a live
`/health` is enough to try it.

**The call.** One block, so no variable leaks in from an earlier shell. Put the
Part A id in `SID`, the probe's port in `PORT`, and the reason from Part A step 3
in the body.

```bash
SID='<the Part A id>'; PORT=9876   # or the 127.0.0.1 port your .mcp.json coord-mcp url names
REASON='<why — e.g. unattended: 7 units, all landed>'   # no single quote inside; JSON-escaped below
BODY="$(python3 -c 'import json,sys; print(json.dumps({"reason": sys.argv[1]}))' "$REASON" 2>/dev/null \
  || python -c 'import json,sys; print(json.dumps({"reason": sys.argv[1]}))' "$REASON" 2>/dev/null)"
[ -n "$BODY" ] || { echo "could not build the JSON body (no python): stop, do not send"; exit 1; }
: "${SID:?no session id: stop, do not send}"
printf '%s' "$SID" | grep -Eq '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$' \
  || { echo "SID is not a session uuid (unsubstituted placeholder?): stop"; exit 1; }
[ -n "$(printenv QONTINUI_RUNNER_CONTEXT)" ] || echo "note: no runner context seen (UNKNOWN, not proof of unhosted)"
[ "$(curl -s -m 15 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$PORT/health")" = 200 ] \
  || { echo "runner not answering on $PORT: skip to Step 2"; exit 0; }
# The runner may look for ten seconds at what is open before it answers.
curl -s -m 30 -w '\nHTTP %{http_code}\n' -X POST \
  -H 'Content-Type: application/json' \
  -d "$BODY" \
  "http://127.0.0.1:$PORT/sessions/$SID/finish"
# --undo: the same call with -d '{"finished": false}'
```

A runner that does not answer `/health` means skip to Step 2. That is not a
failure of this rung. Say "runner not answering" in the report.

**A re-finish that carries a reason depends on the runner build.** On a
restamping build — the runner build carrying plan
`2026-10-23-coord-records-a-session-finished-but-not-when-so-a-revival-cannot-be-told-from-a-re-finish`
Phase 3 — it is a new declaration: the mark is RESTAMPED (`finishedAt` moves
strictly later), `finishSynced` goes `false`, and the finish is re-sent to coord
carrying the new time. It answers `changed: "marker"`, so the `marker` rows
below apply. An older build keeps the old `finishedAt`: it answers
`changed: "reason_only"` when the reason differs from the stored one, and
`changed: "none"` when it is the same, and either way it re-queues the marker
only while coord has not ACKed it. A re-finish with no reason, or a blank one,
changes nothing on either build: that is the read-back below.

**Read the verdict from the BODY, never from the status line alone. Branch on
`changed` FIRST.** On a no-op or an older build's reason-only rewrite,
`coord.queued` answers "was the finished marker (re-)queued just now": `true`
means an owed write was
queued again (the mark was not yet synced), `false` with `not_requeued` means
nothing was owed. Either way `session.finishSynced` is what says whether coord
has ACKed it.

| Answer | Meaning | Action |
|---|---|---|
| `404` | this runner holds no lifecycle record for that id. The session is not runner-hosted, is an SDK session spawned through `POST /sessions/spawn`, or belongs to a different runner instance. **On a build without the plan's Phase 1** a `404` also means "already in the requested state, and no reason was sent", and the body text says so | fall through to Step 2 |
| `409`, `error` starts with `refused:finish_work_open` or `recorded:waiting_human` | the runner read the report and answered it | **stop the cascade** and do what the answer says: "Two answers that end the cascade", above |
| `200`, `changed: "marker"`, `coord.queued: true` | resume set corrected AND the coord write is queued to `coord.coordSessionId`. On a restamping build this is also the answer to a reasoned re-finish: the mark was restamped and is re-sent | **queued** — not done until the read-back below and the coord read-back confirm. Report this rung and the `coordSessionId`, then (for a finish only — never after an `--undo`) do the read-back below |
| `200`, `changed: "marker"`, `coord.queued: false` | the runner's resume set IS corrected, and coord is NOT told (`coord.reason`: `no_coord_session`, `outbox_write_failed` or `no_forwarder`) | say so in those words, quoting `coord.reason`, and **continue to Step 2** for the coord half. If Step 2 is then refused, Part A step 1b's runner-hosted arm applies — no create; terminal state `runner-hosted, own row unbound`, or `runner-hosted, own row not active` when the refusal is `session_not_active` (after Step 4's one re-read of a `stale` row) |
| `200`, `changed: "none"` or `"reason_only"`, `finishSynced: true` | already finished, and the runner says coord has ACKed that mark — which may be an earlier one, and is not yet proof coord's row moved (see below the table). A `reason_only` (an older build's answer to a reasoned re-finish; it kept the old stamp) rewrote the reason **locally** only — the runner's finished row carries no reason text, so no reason from this rung ever reaches coord | As the answer to a finish's own POST (an older build's answer to a reasoned re-finish, or any build's answer to a blank reason): the runner sent coord nothing this time, so coord's finish time has not moved. **Continue to Step 2**, whose write restamps it on a coord build that restamps a finished-to-finished report (plan `2026-10-23-coord-records-a-session-finished-but-not-when-so-a-revival-cannot-be-told-from-a-re-finish` Phase 2); on an older coord the time stays at the first finish (the work-status read's `statuses[<id>].since` does not move). As a read-back: the runner says coord ACKed — confirm with the coord bullet of *Read back before you report* before reporting done; on `session_status` null or not `finished`, run Step 2's write (or Step 3's, over the proxy) and re-read. If Step 2 is then refused, Part A step 1b's runner-hosted arm applies — no create. As a read-back its terminal state is `runner-hosted, own row unbound`, or `runner-hosted, own row not active` when the refusal is `session_not_active` (after Step 4's one re-read of a `stale` row); as the answer to the finish's own POST, report as step 1b directs for this answer. Do not report a new reason as having reached coord |
| `200`, `changed: "none"` or `"reason_only"`, `finishSynced: false` or absent, `coord.queued: true` | the mark is finished but not yet ACKed, and the runner has just re-queued the owed write — this is the normal answer to the read-back below, taken before the outbox drained | wait ~15 s (the runner's outbox drains every 1–5 s; longer while coord is backing off), re-read once with the same no-reason POST. `true` then: the `finishSynced: true` row above, as a read-back. Still `false`: continue to Step 2 |
| `200`, `changed: "none"` or `"reason_only"`, `finishSynced: false` or absent, `coord.queued: false` | the runner holds no ACK from coord for the current state and nothing was re-queued (`coord.reason` names why; after an `--undo` this is the normal no-op answer). That is not proof coord lacks it: an earlier run's Step 2 or 3, or another finisher's direct write, may have landed it, and only the coord bullet of *Read back before you report* decides | quote `coord.reason`, say the runner holds no ACK from coord, and continue to Step 2. As the answer to a finish's own POST, if Step 2 is then refused, report as step 1b directs for this answer |
| any other status (`500` = the runner's lifecycle store lock is poisoned, so whether it knows the id is itself unknown; `503` = lifecycle store unavailable), `HTTP 000`, or an empty or non-JSON body | the runner died or could not act between the probe and the call. Nothing is established | **UNKNOWN** — say so, and continue to Step 2 |
| `200` with **no `coord` key at all** | the running runner build predates Phase 1. Its mark may or may not ever reach coord | treat `queued` as **UNKNOWN** and continue to Step 2. To confirm: `gitSha` from `GET /health`, then `git -C qontinui-runner merge-base --is-ancestor <the plan's Phase 1 commit> <gitSha>` after a fetch. Exit 128 means the sha is absent from your clone, which is UNKNOWN too |

**Read `nets` as well.** A runner build carrying plan
`2026-11-23-an-operator-finish-from-the-runner-ui-still-fires-the-finished-sessions-implement-ship-net`
retires this session's implement→ship nets before it writes a finish mark, and
reports that in the body's `nets` object. It changes no row above and never
withholds the finish. Read it from the answer to the finish's own POST, because
the read-back below answers `nets.skipped`.

- Whatever the verdict, quote any `nets.inert` entry whose `why` is not
  `verdict=withdrawn: already retired`: it is a net this door did not retire.
- `verdict` `RETIRED` or `NONE`: nothing else to add.
- `verdict` `NET_UNRETIRED` or `UNKNOWN`: put the verdict, every
  `nets.unretired` entry and `nets.note` in the report. A net may still be
  armed, and coord would then dispatch a duplicate `/implement-plan`.
- `verdict` null with `nets.skipped`: the door did not try on this call (the
  mark was already set and the reason blank). Report `skipped (<nets.skipped>)`.
- A `200` with no `nets` object: the build predates the plan, so the door
  retired nothing. On any other answer, or none, what it retired is UNKNOWN.
- After `--undo` the object carries `nets.rearm` instead. A net that an earlier
  finish retired is not restored, so say so in the report; `/implement-plan`
  Step 0.5 arms it again if the session goes back to implementing that plan.

**An absent `finishSynced` is not `true`.** A build carrying Phase 1 always
returns the key in this response; only an older build (or an on-disk record)
omits it, and a record with no `finishSynced` key reads as not synced.

**A `finishSynced: true` is not yet proof coord recorded the finish.** The
runner stamps it on any 2xx from coord's `PATCH /sessions/:id`, and coord can
answer 2xx while its progress write did not land, leaving the row's
`session_status` null — dossier `finish-synced-true-while-coord-unfinished`
(head finding `6ffb1e1f-363f-4d9d-8944-a0d944baa94b`), plan
`2026-11-05-finish-synced-is-stamped-on-a-2xx-that-did-not-move-session-status`.
So a `true` sends you on to the coord bullet of *Read back before you report*,
never straight to the report. The interim ends per box, by runner build: a
runner whose finish read-back carries `coord.observed.sessionStatus` (that
plan's Phase 5). There `coord.observed.sessionStatus: "finished"` is done by
itself, and `coord.observed: null` is UNKNOWN for the coord half. On any other
`coord.observed.sessionStatus`, or `coord.observed: null`: run the coord
read-back, and Step 2's write on a null or non-`finished` status, as in the
interim. No `coord.observed` key at all is an older build, and the interim
applies.

**Run this once.** A second finish POST that carries a reason restamps the mark
on a restamping build (`changed: "marker"`: the finish time moves to now and
coord is sent the write again). On an older build it keeps the old stamp and
answers `reason_only` for a different reason, or `none` for the same one.
Either way it is a new declaration, not a read. If another
caller (e.g. `/rewind-session`) already sent it, read that answer rather than
sending again.

**Read back once.** `coord.queued: true` means the write is queued, not that it
landed. A `PermanentFailure` at coord drops the outbox row and leaves
`finishSynced` false for good. So, **for a finish only**, re-issue the same POST
with `-d '{}'`, which carries no reason. Never send it after an `--undo`: an
absent `finished` means `true`, so it would finish the session again. It answers `changed: "none"` and the current
`session.finishSynced`. `true` means the runner says coord ACKed — confirm with
the coord bullet of *Read back before you report* before reporting done, and on
`session_status` null or not `finished` run Step 2's write (or Step 3's, over
the proxy) and re-read (see the note under the table). If Step 2 is then
refused, Part A step 1b's runner-hosted arm applies — no create; terminal state
`runner-hosted, own row unbound` (or `runner-hosted, own row not active` on
`session_not_active`, after Step 4's one re-read of a `stale` row). `false` with
`coord.queued: true` is the expected first answer (the runner re-queued the owed
write): apply the table's wait-and-re-read row. `false` after that one re-read
means not yet, or never: continue to Step 2 for the coord half rather than
reporting coord told. Do not send a reason on the read-back. On a restamping
build that restamps the mark and clears `finishSynced` again, so the read-back
could never observe coord's ACK. On an older build it is the reason rewrite
above (`reason_only`, or `none` when the reason matches). **For `--undo` there is no
runner read-back.** Confirm coord's half with
the coord bullet of *Read back before you report* (`session_status` no longer `finished`), and
run Step 2's `working` transition when it still reads `finished`.

### Step 2 — Native MCP tool `coord_report_status` (probe: tool present)

If `coord_report_status` is in this session's tool set, call it with
`session_status: "finished"` **and `claude_code_session_id` set to the id from
Part A**. (Load it via `ToolSearch` if it is a deferred tool name.) Tenant and
device derive server-side.

**A finish is progress-only.** Omit `work_unit_id`, `correlation_topic` and
`status_text`, because a finish is not an intent and names no work unit. That
holds on a coord build carrying the progress-only shape (plan
`2026-09-20-the-one-finish-door-that-names-its-target-in-the-path-is-disowned-by-both-closeout-commands`
Phase 2). If the call is refused `missing required argument`, re-issue it with
all three, naming what this session was actually working on, never a
placeholder. An invented work unit pollutes the peer-visible work ledger.

- **Probe:** the tool exists. **unknown / method-not-found** = masked → fall to
  Step 3, do not stop.
- **`isError` with `refused:finish_work_open` or `recorded:waiting_human`** is one
  of the two answers above, not a refused call: do what it says, and do not go on
  to Step 3.
- **`--undo` runs here too, as a transition to `working`.** Coord's
  `SessionStatus` is `Working | Blocked | Stalled | WaitingHuman | Finished`
  (`qontinui-coord` `crates/coord/src/sessions.rs`) — there is **no "unset"
  value**, so no call can erase a status. `session_status: "working"` is
  therefore what an undo means: it takes the session off the terminal work axis
  and, because `Finished` is one of the two statuses that GATE coord-originated
  prompting, it is what restores gate continuations, next-step dispatch and
  directed messages to a session that was wrongly finished.

  Say that plainly when you report an undo: **it is a transition, not an
  erasure.** Coord keeps the status history, and the status the session held
  before it was finished is not recoverable by this command — if it was
  `blocked` or `waiting_human`, re-declare that explicitly afterwards.

  > This is what makes step 0's subagent recovery real. A `finished` written
  > from a subagent silences every coord-originated prompt into the PARENT; the
  > `working` transition is the call that lifts that. Step 1's
  > `{"finished": false}` lifts the runner's local mark as well, and queues coord's
  > half only when its body says `coord.queued: true`.

### Step 3 — Auto-discovered loopback proxy, same tool (probe: `tools/list` → HTTP 200)

A runner-provisioned `.mcp.json` points coord-mcp at a loopback proxy. **Two
header shapes are live** — `Authorization: Bearer <nonce>` and the legacy
`X-Coord-Mcp-Proxy-Key: <nonce>` — and both coexist on disk indefinitely, so read
either. A nonce written as `${QONTINUI_COORD_MCP_NONCE_<K>:-<nonce>}` is an env reference
(plan `2026-09-22-one-coord-mcp-nonce-per-terminal-so-the-terminal-leg-engages`):
expand it from your own environment before use - the variable when set and
non-empty, else the default - with `mcp_expand_env_ref_for_url <var> <door url> <value>` from
`<session-workdir>/.claude/skills/coord-revive/_scripts/lib/mcp-env-ref.sh`, handed the SAME url you
send to (it reads the environment only for `127.0.0.1:$QONTINUI_RUNNER_API_PORT`; every other door
gets the file's own default - never the plain `mcp_expand_env_ref`, which reads it for any
destination), and never send the literal text as a bearer. Only the
allowlisted `QONTINUI_COORD_MCP_(NONCE|CREDENTIAL)[_<K>]` names are ever read from
the environment - any other name reads as unset - so a sibling `.mcp.json` from a
cloned repo cannot pull a `${GH_TOKEN}` into a header it sends elsewhere.

The workspace-root `.mcp.json` is routinely stale while a **sibling repo's** is
live, so **probe every candidate and use the first whose `tools/list` returns
HTTP 200**. Resolve the workspace root with `git rev-parse --git-common-dir`,
never `--show-toplevel` — the latter names the worktree inside a linked worktree.

Then JSON-RPC `tools/call` `coord_report_status` with the same arguments as Step 2.
The two answers above end the cascade here too: do not probe the next candidate.

**Three rungs is the whole cascade.** Steps 2 and 3 carry the SAME tool to the
SAME server over different transports, and share one ownership predicate. Step 1
is the only rung independent of both: a different door, path-addressed, on the
runner's credential. That matters for how you read a failure — see Step 4 below.

The history, because the previous version of this file said the opposite. On
2026-09-05 the runner route did not exist on any build, and this file deleted
the rung
(plan `2026-09-03-a-finished-session-cannot-record-that-it-finished`). It landed
on 2026-09-10 as `qontinui-runner` `44870ff25` (#1271, a coord fast-forward land
that GitHub shows as `CLOSED`, not merged). The file kept denying it for three
weeks. Up to that runner's Phase 1 it wrote the local mark and told coord only
for AI-plane sessions, with no word in the response about which. The plan above
makes it coord-reaching and self-describing on a runner build carrying its
Phase 1, and put it back here first. On an older build the table's
"no `coord` key" row applies.

### Step 4 — Honest failure, and it has two shapes (never a silent no-op)

The two answers above are not a failure and do not belong here. For anything
else, name **every** rung you probed and distinguish "not attempted" from
"unavailable". A Step 1 that answered `changed: "marker"` with `coord.queued: false` is
neither: say
*"resume set corrected locally; coord NOT told"* beside the coord-half failure
below. On a finish, for `coord.queued: true` with `finishSynced` still `false`
after Step 1's re-read, say
*"resume set corrected locally; coord write queued, not acknowledged"*. That is a
half-finish, and it is reported as one, never as finished and
never as nothing. Do not report the session finished. If a `.coord-mcp-status`
breadcrumb is present, quote it **with its age** — a stamp older than 30 minutes
is UNKNOWN, not a fault and not health.

Then say **which** of these two you hit. They look alike in a report and have
different remedies:

- **A transport floor** — no coord door answered. The MCP tool is masked and every
  loopback proxy candidate failed its `tools/list` probe, or a call came back
  `"Command failed with no output"` (a dead cached transport: the write is
  presumed **LOST**). Remedy: **`bash <session-workdir>/.claude/skills/coord-revive/coord-revive.sh --floor-claim`** from
  the real cwd (substitute `<session-workdir>` as in Step 1a's ownership check;
  left unsubstituted it also prints `No such file or directory`) — paste its
  `FLOOR-CLAIM:` block verbatim into the report,
  re-issue over the door it reports LIVE, verify by read. The floor is
  reportable ONLY as that block reading `verdict=FLOOR`; a `verdict=UNKNOWN`
  (exit 5: sampled under this box's own load, or an unreadable load) is
  reported as UNKNOWN with its reason, never as a floor.
- **An authorization verdict** — a door ANSWERED, and refused. Since
  `qontinui-coord#2052` the refusal is one of two strings, and since `40177a1a9`
  one of three, and they mean different things:

  - **`caller_owns_no_active_session`** — absence. Your device + tenant own no
    active `coord.sessions` row at all; coord was never told this session
    exists.
  - **`session_not_owned_by_caller`** — you own rows, and this id resolved to
    none of them. Often the row is simply **unbound**: its
    `claude_code_session_id` is still NULL, which makes it invisible to the
    resolver. (Before `#2052` this string also covered absence and was glossed
    as "no active session row owned by this device"; on a build predating
    `#2052` it still carries no diagnostic weight.)
  - **`session_not_active`** — coord found a row for this id on your own device +
    tenant, and it is not `active`. The refusal and `coord_orient`
    `your_session.state` both name the state. `stale` means no heartbeat past the
    staleness threshold. `closed` means no heartbeat past the autoclose threshold,
    or an explicit close. `expected` is a dispatched continuation no runner has
    consumed yet: re-report once it is `active`, and never bind a second row for
    it, which would orphan the dispatched one. `pending_resolution` also lands
    here, and coord says that row will not become `active` again. This is not an
    identity problem, and `coord_report_status` does not reactivate the row, though
    a later heartbeat from its own device can revive a `stale` or reaper-`closed`
    one. A live runner-hosted session can land here when no heartbeat reaches
    coord. One measured way: a runner build predating `3d7903c98` diverts a
    quarantined session's heartbeats to the sidecar (finding `e85fd8ca`, build
    `7764c4cd0`; `/health` `sessionOutbox.quarantinedSessions` counts the runner's
    quarantined sessions and does not say whether yours is one). A later build
    still sends the heartbeats unless the session's `started` or `closed` row was
    sidecarred. One resumed session read `closed` here (finding `97f641b5`).

  The first two refusals are served policy `coordination`
  `report-status-must-name-its-own-session` working correctly — they are what
  stops an unscoped write landing on a peer's row. **Never** "fix" any of the
  three by dropping the id.

  Re-running Steps 2-3 right away cannot help: Step 3 carries the same tool to the
  same server, so per `coordination`
  `briefing-mandated-door-that-answers-disabled` it "can only produce the same
  sentence more slowly". The one exception is the single re-read of a `stale` row
  below. **For a runner-hosted session, Step 1 is the door that
  does not use this predicate.** If you have not run it, run it now. A
  `coord.queued: true` there, read back `finishSynced: true` and confirmed by the
  coord bullet of *Read back before you report* (`session_status: "finished"`)
  (or, on a build carrying `coord.observed`, `coord.observed.sessionStatus:
  "finished"` — see Step 1's note under the table), settles the coord half
  with no bind. **Otherwise the remedy is Part A step 1b, by host.** A
  runner-hosted session does NOT create a row: its terminal state is
  `runner-hosted, own row unbound`, reported with the refusal's reason and Step
  1's answer quoted (step 1b's runner-hosted arm, which names the one Step 1
  answer that reports differently). On `session_not_active` the
  runner-hosted rule is the same: do not create a row. If `state` is `stale`,
  wait about 75 s, re-read `coord_orient` once, and re-issue Step 2 if
  `coord_session_id` is now non-null. Otherwise the terminal state is
  `runner-hosted, own row not active`, quoting `state`, the refusal and Step 1's
  answer. A `closed` row gets no re-read: it has already been silent past the
  autoclose threshold (default 1800 s), so a 75 s wait is unlikely to see a
  revive. Coord's refusal text says a `closed` row never returns to `active`,
  though a heartbeat can still revive a reaper-closed one. Step 1 may keep answering `coord.queued: true` with
  `finishSynced: false`, which is not delivery. Any new row is the runner's to
  create and bind; do not wait for one. Coord's refusal for `stale` and `closed`
  tells a runner-hosted session to *"wait for that bind and re-report"*; this
  step overrides that, because no bound exists on when (or whether) the runner
  binds a new row, and a finish that waits on it has no end. Report the terminal
  state instead. An operator-launched session
  binds its own row with `coord_bind_self_session{create_if_absent: true}`,
  reads it back, and re-issues the write; only when that bind is itself
  refused, or no door carries it, record a finding naming the session id, the
  device and the bind's refusal, and report the session **not** finished. On
  `session_not_active`, an operator-launched session binds only when `state` is
  `stale` or `closed`. On any other state, report it and do not create a row.

---

## Read back before you report

A returned success is necessary, not sufficient. Confirm by read:

- **coord — the authoritative read-back.** `GET
  /coord/sessions/work-status?claude_code_session_ids=<id>` (a
  device-authed read). Check `statuses[<id>].session_status == "finished"` **and
  that `coord_session_id` is the row you meant** — the harness id is not unique,
  so the door reports which row answered. On a finish, a resolved status other
  than `finished` means coord is not finished, whatever moved it: a revival, or
  an armed status hook reporting this session's own tool calls. Issue Step 2
  once (unless this finish has already issued Step 2's or Step 3's write), read back once more, and report what that read says. Do not retry again.

  **Its MCP twin, for a session whose only door is MCP:** `coord_orient
  {claude_code_session_id: <your own harness id>, session_only: true}`. It
  returns only `{your_session, caller_self, cursor}` and picks the row in the
  same order as `work-status`. Check `your_session.session_status ==
  "finished"`, and read `your_session.last_progress_at` and
  `state_started_at` for *when* coord recorded it. `reason:
  session_not_active` still comes WITH the row's `session_status` (and its
  `state`): a session that finished and then went `stale` or `closed` reads
  `finished` there, which settles it; `state` only says whether it is still
  heartbeating. `session_not_owned_by_caller` and
  `caller_owns_no_active_session` come with no row. They are the answer to act
  on (Part B Step 4). A null `session_status` is UNKNOWN, not "not finished";
  `read_back: "unknown"` beside it says the row could not be loaded. The
  write itself answers too: Step 2's `coord_report_status` reply carries
  `session_outcome {result, reason, session_status, last_progress_at,
  state_started_at, read_back}`, read back after the write. Its
  `session_status: "finished"` is enough by itself. `result: restamped`
  (reason `finish_restamped`) is a finish over a row that was already
  finished, which moves `state_started_at`. It is not a failure. The write
  takes `claude_code_session_id` and `session_status`, not `session_id` /
  `status`. Load its schema first when it is not in your prompt.

- **Not the work axis: `coord_resolve_session`'s `liveness` (and its legacy
  top-level `status`).** `live` / `stale` / `closed` say whether the session is
  heartbeating. A finished session that is still running reads `live`. On that
  card the finish is `work.session_status`. Served policy `finished-criteria`
  `a-finish-is-read-back-from-the-work-axis` names the work-axis doors above as
  the ones a finish is read from.

- **runner — the local half, when Step 1 carried a FINISH.** The `-d '{}'`
  re-POST that Step 1's read-back describes. Never after an `--undo`, where it
  would re-finish the session. Its `session.finishSynced` says whether the
  runner counted coord's answer as an ACK — not that coord's row moved; the
  coord bullet above decides that. Its `changed: "none"` says the local mark
  holds. `finishSynced` is the runner-local mark's ACK flag, and it becomes
  `true` only when the runner's own outbox delivered the finish. **`false` is
  not evidence coord is unfinished** (a finish written straight over MCP never
  passes through that outbox), and `true` is not proof coord is finished. Only
  the coord read-back settles it.

> **`GET http://127.0.0.1:9876/sessions/history` is not a read-back of coord.**
> On a runner build carrying `44870ff25` its rows carry `finished`, `finishedAt`
> and `finishReason`, so it shows the LOCAL mark. It carries no `finishSynced`,
> so it cannot say whether coord was told. On an older build those keys are
> absent from every row. An absent key is UNKNOWN, not `false`. Reading it as
> "not finished" is the `silent-empty-is-unknown` misreading with a 200 attached.

Three answers that are NOT "not finished", and must never be reported as such:
`unknown` (coord resolved no session), `invalid` (the id was not a UUID), and
`sessionBridgeColumnPresent: false` (the join could not be expressed on that
database). Each is UNKNOWN — say so.

A **"Command failed with no output"** from an MCP call is a dead cached
transport, not a masked tool: the write is presumed **LOST**. Run
**`/coord-revive`**, re-issue over the door it reports LIVE, and verify by read.

---

## Report

One line, then the evidence:

> **Session finished** — `<id>` · carried by <rung> · read back <where>.

State: the session id you actually wrote to, the step that carried it (Step 1
runner-local, Step 2 native tool, or Step 3 loopback proxy), and the reason
recorded. For Step 1, also give `coord.queued`, `coordSessionId` and the
read-back `finishSynced`, and the coord read-back's `session_status` and
`coord_session_id` (or `coord.observed.sessionStatus`), and the `nets` outcome
as *Read `nets` as well* asks. When Step 1 corrected the resume set but coord's half
came from Step 2 or 3, name both. **Coord is the store other sessions read**,
and its read-back is what verifies the coord half.

Then add Part A step 4's line, exactly as that step's table gives it:
`next_steps_note written — subproject <id>, read back`, or
`next_steps_note NOT written: <code>`, where the code is a refusal code or an
exit and never the note's text. Then its `topics re-tag:` line. A run that
skipped that step (`--undo`, or `/unattended` invoked this command) carries
neither line.

When the runner answered `refused:finish_work_open` or `recorded:waiting_human`,
the line is the one Part B gives for it, with what you did about each open thing.
If no rung landed, say so and say which of Part B Step 4's shapes you hit — a
transport floor, an authorization verdict, or the runner-hosted `own row unbound`
or `own row not active` terminal state. Each is a complete, honest
outcome; none is a session you may report finished.

Never report a session finished on the strength of a request you issued but did
not read back.
