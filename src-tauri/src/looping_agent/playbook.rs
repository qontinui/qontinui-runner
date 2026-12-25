//! Bundled built-in playbooks + the spawn/relaunch/nudge prompt builders.
//!
//! Product decision (merge-shepherd-fixer-PLAN, Open item 2, resolved
//! 2026-07-08): the product home for playbooks is **qontinui-web-served
//! records** (the Phase-2 `looping_agents` authoring surface); the built-in
//! playbooks ship as **runner-bundled defaults** that seed the registry and
//! serve as the offline fallback — web wins when present. Phase 1's
//! hard-coded shepherd uses the bundled copy below (`include_str!`, the same
//! vendoring pattern as `fleet_commands.rs`).
//!
//! The prompt builders encode the Tier-0 loop contract: the spawned claude
//! runs **ONE cycle then stops and waits** — the supervisor owns the cadence
//! (idle-nudge), the relaunch policy, and death-respawn. State lives in the
//! journal, so a fresh relaunch just re-reads it (NO `--resume`, NO
//! summarization).

/// The bundled Tier-1 Merge Shepherd playbook (vendored from
/// `qontinui-dev-notes/playbooks/merge-shepherd-playbook.md`).
pub const MERGE_SHEPHERD_PLAYBOOK: &str = include_str!("merge-shepherd-playbook.md");

/// The bundled Overlord playbook: the OFFLINE FALLBACK for coord's
/// `agent_playbook/overlord` document, which is the truth (plan
/// `2026-10-01-overlord-session-supervisor-classifies-stops-and-absorbs-avoidable-escalations`
/// Phase 3).
pub const OVERLORD_PLAYBOOK: &str = include_str!("overlord-playbook.md");

/// Resolve a bundled playbook by `playbook_ref`. Every built-in agent needs its
/// own arm here: [`resolve_playbook`] hands an unknown ref the Merge Shepherd's
/// body, so an agent missing from this match would silently run as a shepherd.
pub fn playbook_for(playbook_ref: &str) -> Option<&'static str> {
    match playbook_ref {
        super::registry::MERGE_SHEPHERD_ID => Some(MERGE_SHEPHERD_PLAYBOOK),
        super::registry::OVERLORD_ID => Some(OVERLORD_PLAYBOOK),
        _ => None,
    }
}

/// Resolve the playbook body to spawn with: **coord wins, bundled is the
/// fallback** (session-autonomy-fabric Phase 8).
///
/// This is the inversion the plan calls for. Until now the bundled
/// `include_str!` copy WAS the source of truth, which meant changing a
/// shepherd's instructions required a runner release — a Windows CI train ride
/// of ~2h plus an auto-update rollout, for editing prose. Coord's
/// `agent_playbook` prompt document (Phase 2, edited in the web UI, versioned)
/// becomes the truth; the bundled copy stays as the seed and the OFFLINE
/// FALLBACK.
///
/// Fallback order:
/// 1. `coord_body`, when coord served a non-blank document.
/// 2. The bundled playbook for `playbook_ref`.
/// 3. The bundled merge-shepherd playbook (an unknown ref is a registry bug —
///    a shepherd with a stale playbook is strictly better than one with none).
///
/// A blank/whitespace-only coord body is treated as ABSENT rather than as an
/// empty playbook: spawning an agent with no instructions is worse than
/// spawning it with the bundled ones, and an empty document is far more likely
/// a mis-save than a deliberate instruction to do nothing.
pub fn resolve_playbook<'a>(coord_body: Option<&'a str>, playbook_ref: &str) -> &'a str {
    if let Some(body) = coord_body {
        if !body.trim().is_empty() {
            return body;
        }
    }
    playbook_for(playbook_ref).unwrap_or(MERGE_SHEPHERD_PLAYBOOK)
}

/// The one-cycle contract appended to every spawn/relaunch prompt.
const ONE_CYCLE_CONTRACT: &str = "Run ONE cycle now, then STOP and wait — do not loop, sleep, or \
     schedule anything yourself; the runner's supervisor will prompt you to \
     run your next cycle. Your context may be discarded between cycles at \
     any time, so persist everything that matters to your journal.";

/// Render the agent's repo scope for the prompt.
fn repos_line(repos: &[String]) -> String {
    if repos.is_empty() {
        "all repos this tenant owns".to_string()
    } else {
        repos.join(", ")
    }
}

/// Which Shepherd slot this tab holds: `slot` of `count`, numbered from 0.
///
/// The playbook's repo-affinity rule (plan
/// `2026-11-18-merge-shepherd-subagents-and-cross-machine-anti-overlap` D3.4)
/// needs both numbers to partition the tenant's repos when coord serves no
/// assignment, and the supervisor is the only party that knows them: the slot
/// is the lease it won, the count is the resolved desired-state `slots`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotAssignment {
    pub slot: u32,
    pub count: u32,
}

/// The `shepherd_slot` config line. With no assignment (a build or a path that
/// spawned without a held lease) the line says so instead of being omitted, so
/// the agent reads "every repo is yours" from the playbook's own rule rather
/// than guessing a partition.
fn slot_line(assignment: Option<SlotAssignment>) -> String {
    match assignment {
        Some(SlotAssignment { slot, count }) if count > 0 && slot < count => {
            format!("{slot} of {count} (fixed when this tab was spawned)")
        }
        _ => "none (treat every repo as yours)".to_string(),
    }
}

/// Shared config block: journal path + repo scope + Shepherd slot.
fn config_block(
    journal_path: &str,
    repos: &[String],
    assignment: Option<SlotAssignment>,
) -> String {
    format!(
        "## Deployment config\n\
         - `journal_path`: {journal_path}\n\
         - `repos`: {}\n\
         - `shepherd_slot`: {}\n",
        repos_line(repos),
        slot_line(assignment)
    )
}

/// Initial prompt for a first-ever spawn: full playbook + config + the
/// one-cycle contract.
pub fn initial_prompt(
    playbook: &str,
    journal_path: &str,
    repos: &[String],
    assignment: Option<SlotAssignment>,
) -> String {
    format!(
        "{playbook}\n\n---\n\n{}\n{ONE_CYCLE_CONTRACT}\n\nJournal every action and outcome to \
         {journal_path} (create it if absent).",
        config_block(journal_path, repos, assignment)
    )
}

/// Prompt for a fresh relaunch (context-low / K-cycle recycle / death-
/// respawn): same playbook + config, plus the explicit "you are a fresh
/// relaunch — the journal is your memory" framing.
pub fn relaunch_prompt(
    playbook: &str,
    journal_path: &str,
    repos: &[String],
    assignment: Option<SlotAssignment>,
) -> String {
    format!(
        "{playbook}\n\n---\n\n{}\nYou are a FRESH RELAUNCH of a long-running looping agent — a \
         previous session of you already ran some cycles. Your conversation memory is gone by \
         design; your journal at {journal_path} is your memory. Read it first, then continue \
         from where it left off. {ONE_CYCLE_CONTRACT}",
        config_block(journal_path, repos, assignment)
    )
}

/// The cadence nudge submitted into the live idle tab.
pub fn nudge_prompt(journal_path: &str) -> String {
    format!(
        "Run your next cycle now. Re-derive state from ground truth (your journal at \
         {journal_path} + live sources) — do not trust conversation memory. When the cycle is \
         done, journal it, then stop and wait for the next nudge."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_shepherd_playbook_is_the_real_one() {
        assert!(MERGE_SHEPHERD_PLAYBOOK.contains("# Merge Shepherd"));
        // Core contract lines the loop depends on.
        assert!(MERGE_SHEPHERD_PLAYBOOK.contains("stateless per iteration"));
        assert!(MERGE_SHEPHERD_PLAYBOOK.contains("No admin merges, ever"));
        // The PR claim that keeps the Shepherd and coord's own fixers off the
        // same PR (mirrors the served playbook's v6 section).
        assert!(MERGE_SHEPHERD_PLAYBOOK.contains("coord_adopt_pr"));
        assert!(MERGE_SHEPHERD_PLAYBOOK.contains("One claim per change"));
        assert!(MERGE_SHEPHERD_PLAYBOOK.contains("dispatch no Fixer"));
        assert!(playbook_for("merge-shepherd") == Some(MERGE_SHEPHERD_PLAYBOOK));
        assert!(playbook_for("no-such-playbook").is_none());
    }

    /// Plan `2026-11-18-merge-shepherd-subagents-and-cross-machine-anti-overlap`
    /// Phase 4 (D4, D3.1, D3.2, D3.4): the bundled copy is the proposed v8 of
    /// `agent_playbook/merge-shepherd`, served byte for byte after this lands.
    /// Each rule below is one the fleet's anti-overlap depends on, so dropping
    /// any of them from either copy is a behaviour change, not an edit.
    #[test]
    fn bundled_shepherd_playbook_carries_the_bounded_fixer_rules() {
        let pb = MERGE_SHEPHERD_PLAYBOOK;
        // D4 width: up to 3 Fixers, never more than coord grants, no floor.
        assert!(pb.contains("at most 3 Fixers at once, and only as many as coord grants"));
        assert!(pb.contains("There is no floor of one Fixer"));
        assert!(
            !pb.contains("one Fixer at a time"),
            "the v7 serial rule is replaced"
        );
        // D2: a child slot precedes every Fixer, after the PR claim.
        assert!(pb.contains("coord_child_slot"));
        assert!(pb.contains("claim, then child slot"));
        assert!(pb.contains("`granted`"));
        assert!(pb.contains("`heartbeat`"));
        assert!(pb.contains("A Fixer that a deployed admission did not grant must not run"));
        // Undeployed admission needs POSITIVE proof from coord's own door:
        // only an exact 404 from the unauthenticated probe starts a child
        // uncounted; any other code means deployed; 000 and a dead transport
        // are refusals; the proof is journaled.
        assert!(pb.contains("#### Resolving `coord_child_slot`"));
        assert!(pb.contains("https://coord.qontinui.io/coord/child-slots"));
        assert!(pb.contains("`code=404` AND `error=no_such_route`"));
        assert!(pb.contains("**child slots are not deployed**"));
        assert!(pb.contains("*'\"error\":\"no_such_route\"'*) err=no_such_route"));
        assert!(pb.contains("`code=404` with any other body"));
        assert!(pb.contains("Run it afresh before\n   EVERY uncounted spawn"));
        assert!(pb.contains("never reuse an answer from the\n   journal"));
        assert!(pb.contains("exists, so admission IS deployed"));
        assert!(pb.contains("`000`, an empty code, or a timeout — UNKNOWN, which is a refusal"));
        assert!(pb.contains("-d '{}') || true"));
        assert!(pb.contains("# envelope-ok: reads only the HTTP status"));
        assert!(pb.contains("**Transport down**"));
        assert!(pb.contains("`ToolSearch`"));
        assert!(pb.contains("record the proof in the journal"));
        // The wait door is Monitor on a bounded until-loop.
        assert!(pb.contains("the `Monitor` tool on a bounded until-loop"));
        // D3.5: the parent is the single claimant.
        assert!(pb.contains("You are the single claimant"));
        // D4 grouping: one repo, file-disjoint.
        assert!(pb.contains("**in one repo**"));
        assert!(pb.contains("Two PRs whose changed files overlap never run at the same time"));
        assert!(pb.contains("coord_conflict_check"));
        // D4 forbidden shapes and systemic faults.
        assert!(pb.contains("no nested subagents"));
        assert!(pb.contains("Never fan out against a systemic fault"));
        // D3.1: release with the FULL pushed sha.
        assert!(pb.contains("`pushed_head`"));
        assert!(pb.contains("FULL 40-character sha you pushed"));
        // D3.4: repo affinity, coord's assignment first, a literal fallback.
        assert!(pb.contains("`assigned_repos`"));
        assert!(pb.contains("`i mod count == n`"));
        assert!(pb.contains("shepherd_slot"));
        // D3.2: the red-main alert lease.
        assert!(pb.contains("red_main:<owner/repo>"));
        assert!(pb.contains("coord_alert_claim"));
        assert!(pb.contains("coord_alert_release"));
        // D4 batching stops at the first refused slot; D-b background children
        // heartbeated on a timer; a coord without `pushed_head` still releases.
        assert!(pb.contains("claim none of its remaining PRs"));
        assert!(pb.contains("**background** subagent"));
        assert!(pb.contains("Never end your turn only waiting for a Fixer"));
        assert!(pb.contains("release again without `pushed_head`"));
        assert!(pb.contains("take the slot under the alert lease alone"));
    }

    /// Phase 3 of plan
    /// `2026-10-01-overlord-session-supervisor-classifies-stops-and-absorbs-avoidable-escalations`:
    /// without its own arm the overlord's ref would fall through
    /// [`resolve_playbook`] to the Merge Shepherd's body (V8), and an agent that
    /// acts on other sessions would run the merge train instead.
    #[test]
    fn the_overlord_has_its_own_bundled_playbook_not_the_shepherds() {
        let pb = playbook_for("overlord").expect("the overlord has a bundled arm");
        assert_ne!(pb, MERGE_SHEPHERD_PLAYBOOK);
        assert!(!pb.contains("# Merge Shepherd"));
        assert_eq!(pb, OVERLORD_PLAYBOOK);
        // Offline, the overlord resolves to its own body, not the shepherd's.
        assert_eq!(resolve_playbook(None, "overlord"), OVERLORD_PLAYBOOK);
        assert_eq!(
            resolve_playbook(Some("  \n"), "overlord"),
            OVERLORD_PLAYBOOK
        );
        // Coord's document still wins over the bundled copy.
        assert_eq!(
            resolve_playbook(Some("# Overlord v2"), "overlord"),
            "# Overlord v2"
        );
    }

    /// Step 9 of the overlord playbook, its journal line, up to the next
    /// `## ` section. `split_once` rather than slicing at `find`'s offsets:
    /// `clippy::string_slice` is denied in test code too.
    fn journal_step(pb: &str) -> &str {
        let (_, step9) = pb.split_once("9. **Journal the cycle**").expect("step 9");
        step9.split_once("\n## ").map_or(step9, |(head, _)| head)
    }

    /// Phase 4's contract: verbs only through the brief, the touch key read
    /// before the classifier runs, receipts verified by read, and one
    /// absorbed touch per stop that a later class-E row proves resolved.
    #[test]
    fn the_bundled_overlord_playbook_carries_the_phase_4_contract() {
        let pb = OVERLORD_PLAYBOOK;
        assert!(pb.contains("## Verbs, receipts and the absorbed touch (Phase 4)"));
        assert!(pb.contains("`plan_phase: \"overlord <brief_version>\"`"));
        // The brief retired the gate-register nudge; its verb table decides.
        assert!(!pb.contains("gate-register nudge"));
        assert!(pb.contains("The brief's verb table decides which verbs exist"));
        // The items are wired into the cycle's steps.
        assert!(pb.contains("item 1 in step 6, before each subagent"));
        assert!(pb.contains("read its touch key (Phase 4, item 1)"));
        assert!(pb.contains("Then run Phase 4's items"));
        assert!(pb.contains("Item 5 also takes a finished or closed"));
        // A nudged session that finished itself is classified once more.
        assert!(pb.contains("row now reads `finished` or closed"));
        assert!(pb.contains("fleet read drops a closed row: `coord_session_census`"));
        assert!(pb.contains("It is a candidate once"));
        // Items 2 and 3 act only on this cycle's rows.
        assert!(pb.contains("act only on the row each step-6 run recorded this cycle"));
        assert!(pb.contains("never on a chain whose newest row already records an"));
        // Item 1: the live pane's key, read before the classifier. One wait
        // is one touch, so a repaint does not change it, and the runner names
        // only a touch it still holds open.
        assert!(pb.contains("/operator-touches/idle-at-prompt"));
        assert!(pb.contains("`currentEpisodeTouchKey`"));
        assert!(pb.contains("the entry whose `alive` is true"));
        assert!(pb.contains("Read it before that session's subagent starts"));
        assert!(pb.contains("One wait is one touch: a repaint during the stop restarts"));
        assert!(pb.contains("its current wait's"));
        assert!(pb.contains("the runner names only a touch it still"));
        assert!(!pb.contains("its current episode's"));
        assert!(!pb.contains("a restart forgets them"));
        // Items 2 and 3: receipts by read; ids at the top level or in evidence.
        assert!(pb.contains("`coord_sent_messages`"));
        assert!(pb.contains("else `evidence.message_id`"));
        assert!(pb.contains("may not list here"));
        assert!(pb.contains("a verb other than `escalate`"));
        assert!(pb.contains("An `escalate` row is item 3's"));
        assert!(pb.contains("`coord_get_answer`"));
        assert!(pb.contains("else `evidence.question_id`"));
        assert!(pb.contains("Never record a message"));
        // Items 4 and 5: resolution is a class-E row, never a key comparison.
        assert!(pb.contains("`question:<that question id>`"));
        assert!(pb.contains("only when this cycle's row for that session is class E"));
        assert!(pb.contains("is not resolution, whatever its `blocker_key`"));
        assert!(pb.contains("`coord_operator_touch_classify`"));
        assert!(pb.contains("the reason this playbook maps its"));
        assert!(!pb.contains("the touch reason the brief gives"));
        assert!(pb.contains("An open chain is a class-A chain your"));
        assert!(
            pb.contains("finished or closed session that step 3 added for it and step 5 skipped")
        );
        assert!(pb.contains("For a session that is not finished or closed, an A or B"));
        assert!(pb.contains("next bullet decides a finished or closed session"));
        assert!(pb.contains("journal `dropped` with `finished_not_e`"));
        assert!(pb.contains("journal `dropped` with `involvement_unread`"));
        assert!(
            pb.contains("The operator took part when the chain's own row or a newer one relays")
        );
        assert!(pb.contains("(`evidence.answer_relay_of` set while"));
        assert!(pb.contains("a policy-first relay sets both"));
        assert!(pb.contains("`evidence.pending_question_ids`, or a non-null"));
        assert!(pb.contains("journal `dropped` with `operator_involved`"));
        // Typing into the pane closes the stop's touch `answered` only before
        // the chain's message arrives: the delivery, an automated input,
        // closes it `self_resolved`, so typing after it cannot close that
        // touch (an input closes only what is still open on the terminal,
        // such as a touch opened since). Neither close is one coord's touch
        // read lets the overlord find.
        assert!(pb.contains("of involvement do not show in what you can read."));
        assert!(pb.contains("types into the pane before the chain's message reaches it closes the"));
        assert!(
            pb.contains("stop's touch `answered`, but coord's touch read names neither a touch's")
        );
        assert!(pb.contains("key nor its session, so you cannot find that close."));
        assert!(
            pb.contains("types after that cannot close the stop's touch: the message's delivery")
        );
        assert!(pb.contains("already closed it `self_resolved`."));
        // Typing after the delivery can still close a touch opened since.
        assert!(!pb.contains("closes nothing"));
        assert!(!pb.contains("after item 1 read the key closes"));
        assert!(!pb.contains("leaves no row"));
        assert!(pb.contains("so it reads as a policy-first relay."));
        assert!(pb.contains("So an absorbed touch does not prove"));
        assert!(!pb.contains("upper bound"));
        assert!(pb.contains("`evidence.pending_question_ids`"));
        assert!(pb.contains("not reach it absorbs nothing this cycle"));
        assert!(pb.contains("the write is presumed lost"));
        assert!(pb.contains("write forfeits that chain"));
        assert!(pb.contains("retried on its own in step 7 of the next three cycles that reach"));
        assert!(pb.contains("`did_work` also the `outcome_observed_at` and `touch_key` it carried"));
        assert!(pb.contains("A failed read counts as a lost retry"));
        assert!(pb.contains("never classify the touch again"));
        assert!(pb.contains("journal `dropped` with `write_lost`"));
        assert!(pb.contains("with the written row under `intervention`"));
        assert!(pb.contains("`false_escalation` → `question_policy_already_answers`"));
        assert!(pb.contains("`premature_done` → `handback_incomplete`"));
        assert!(pb.contains("`touch_not_found`"));
        assert!(pb.contains("one absorbed touch"));
        assert!(pb.contains("Never absorb a B, E or U stop"));
        assert!(pb.contains("`supersedes_not_latest`"));
        // Every word Phase 4 journals is on step 9's journal line.
        let step9 = journal_step(pb);
        for word in [
            "touch_key_unknown",
            "queued",
            "receipt_unread",
            "question_withdrawn",
            "question_unread",
            "unresolved",
            "dropped",
            "absorbed",
            "classify_refused",
            "touch_unmapped",
            "did_work",
            "write_lost",
        ] {
            assert!(
                step9.contains(&format!("`{word}`")),
                "step 9's journal line does not carry `{word}`"
            );
        }
    }

    /// The contract lines Phase 3 writes down, each one a behaviour the
    /// overlord's acceptance measures: the arming, the scope, the
    /// stopped-session definition, the entry probe across every ledger door,
    /// the unbindable-session verdict left to the brief, the cost bound over
    /// every candidate, the independent classifier and the bounds.
    #[test]
    fn the_bundled_overlord_playbook_carries_the_phase_3_contract() {
        let pb = OVERLORD_PLAYBOOK;
        assert!(pb.starts_with("# Overlord"));
        assert!(pb.contains("`agent_playbook/overlord`"));
        // Arming: coord's rule or an operator's local enable, never itself.
        assert!(pb.contains("by an operator's explicit local enable of this agent"));
        assert!(pb.contains("`QONTINUI_LOOPING_AGENT_ALLOW_SECONDARY=1`"));
        // Scope (c): one device, never itself or a looping agent; a foreign
        // session is journalled, never filed as a gap.
        assert!(pb.contains("you classify only this device's sessions"));
        assert!(pb.contains("skip it and journal it `out_of_scope`"));
        assert!(pb.contains("**Never yourself, and never a looping agent.**"));
        // The three stopped arms.
        assert!(pb.contains("older than the 30-minute"));
        assert!(pb.contains("it holds a pending operator question"));
        assert!(pb.contains("its process has exited while its coord row is not `finished`"));
        // Entry probe (implementation note 4).
        assert!(pb.contains("**Entry probe.** Call `coord_overlord_interventions`"));
        assert!(pb.contains("this cycle classifies NOTHING"));
        // ...but only after every ledger door failed (finding 6e558994).
        assert!(pb.contains("`select:mcp__coord-mcp__coord_overlord_interventions`"));
        assert!(pb.contains("`POST https://coord.qontinui.io/mcp`"));
        assert!(pb.contains("`GET https://coord.qontinui.io/coord/overlord/interventions?limit=1`"));
        assert!(
            pb.contains("Only when EVERY door fails, or one answers `schema_migration_pending`")
        );
        // The unbindable verdict (note 1) is the brief's: its three doors, a
        // reader error is UNKNOWN, an off-runner session is never U.
        assert!(pb.contains("**Binding is the brief's, not yours.**"));
        assert!(pb.contains("`/coord/sessions/fleet`"));
        assert!(pb.contains("`include_closed=true`"));
        assert!(pb.contains("`coord_resolve_session`"));
        assert!(pb.contains("`coord_orient`"));
        assert!(pb.contains("it never makes\n   an off-runner session U"));
        assert!(pb.contains("`session absent from /coord/sessions/fleet`"));
        assert!(pb.contains("`stop_class: U` row with\n   `verb: leave`"));
        // Cost bound: the digest pair over EVERY candidate, no reclassification
        // when unchanged, and the six-per-cycle cap counts U runs too.
        assert!(pb.contains("For EVERY candidate, before any row is written"));
        assert!(pb.contains("class it returns, U included"));
        assert!(pb.contains("`transcript_digest`"));
        assert!(pb.contains("`transcript_lines`"));
        assert!(pb.contains("do NOT reclassify it"));
        // A run that recorded no row is journalled, and the journal (not
        // only the ledger) decides `unchanged`; a tab with no transcript
        // and no row yet is still classified once.
        assert!(pb.contains("with the newest journal entry for that session that records a run"));
        assert!(pb.contains("`not_stopped`"));
        assert!(pb.contains("`record_lost`"));
        assert!(pb.contains("with no row yet, send it to step 6"));
        // A `not_stopped` skip expires on the playbook's own horizon (served
        // policy defines no window to read), a demotion holds only while the
        // pair is unchanged, and a run that recorded no row returns the
        // brief's own report line, with what it did when it lost its record.
        assert!(pb.contains("younger than 4 hours, this playbook's own re-check"));
        assert!(pb.contains("pair is a new stop and keeps its place"));
        assert!(pb.contains("demoted candidates last"));
        assert!(pb.contains("the `NOT STOPPED` line alone"));
        // A run the brief recorded on the finding bridge is `bridged`, read
        // back where the brief wrote it, and never re-run on the same pair;
        // the not-stopped re-run fires on a stop the entry did not record,
        // which needs the entry's time and the stops that held.
        assert!(pb.contains("`finding-bridge` with the finding id"));
        assert!(pb.contains("a `bridged` entry with the same pair skips it"));
        assert!(pb.contains("overlord-shadow:<uuid>"));
        assert!(pb.contains("stop 2 or 3 holds that the entry did not record"));
        assert!(pb.contains("recorded no ledger row: journal it with the time (UTC)"));
        assert!(pb.contains("held when it ran (step 3's stops 1, 2 and 3)"));
        assert!(pb.contains("(the last four with the time, the stops that held"));
        assert!(pb.contains("or the `RECORD LOST` line with the"));
        assert!(pb.contains("and the full record the brief"));
        assert!(pb.contains("marked unrecorded: a journal copy is"));
        // Live rows under the normative brief, by an independent classifier,
        // carrying the per-session digest on `evidence`.
        assert!(pb.contains("`/next-move <uuid>`"));
        assert!(pb.contains("LIVE intervention row (`mode: live`)"));
        assert!(pb.contains("`overlord_digest`"));
        assert!(pb.contains(
            "the classification is\n   independent only if the classifier never saw yours"
        ));
        assert!(pb.contains("`overlord-info-gaps`"));
        // The subagent files its own gaps; the overlord files only its own,
        // read back by key first.
        assert!(pb.contains("files its own unreadable inputs; never file them again"));
        assert!(pb.contains("`coord_recent_findings`"));
        // Every word a step journals is on the cycle's journal line.
        assert!(pb.contains("plus each `row_lost` with the"));
        assert!(pb.contains("each `gap_unposted` with its"));
        // An in-scope gap title, never the out-of-scope one.
        assert!(pb.contains("`transcript not found under any account config dir`"));
        assert!(!pb.contains("transcript not on the classifying device"));
        // Bounds.
        assert!(pb.contains("Never act on a U"));
        assert!(pb.contains("Never spawn a session and never close one"));
        // Phase 6: the close goes only through the runner's one closer, asked
        // once, at least the quiet time after the finish; spawn stays draft-only.
        assert!(pb.contains("## The close request (Phase 6)"));
        assert!(pb.contains("the one act on a session you take yourself: it is not a verb"));
        assert!(pb.contains("The one act on a session you take yourself is"));
        assert!(!pb.contains("one call you make yourself"));
        assert!(pb.contains("executed `finish+close` entries that"));
        assert!(pb.contains("have no `close_judged` yet"));
        assert!(pb.contains("the first later cycle that starts at least 10 minutes"));
        assert!(pb.contains("quiet time in `closesAt`: an earlier request hurries nothing"));
        assert!(!pb.contains("in a LATER cycle than the one whose"));
        assert!(pb.contains("the `terminalId` of the entry whose `alive` is true"));
        assert!(pb.contains("/terminals/<terminal_id>/graceful-exit"));
        assert!(pb.contains("It judges the tab by the closer's own rule"));
        assert!(pb.contains("`curl -sS --max-time 240 -X POST"));
        assert!(pb.contains("in a Bash call whose timeout is"));
        assert!(pb.contains("A request that runs out of that time is `no answer`, not"));
        assert!(!pb.contains("so allow it 4 minutes"));
        assert!(pb.contains("`not_a_candidate` means the pane holds no session that"));
        // Words of a closer that is gone, or of answers its door does not give.
        assert!(!pb.contains("close guard"));
        assert!(!pb.contains("`no_census`"));
        assert!(pb.contains("begins `No route for` (this runner predates the door)"));
        assert!(pb.contains("a 409 (another pass was under way"));
        assert!(pb.contains("a 500 (the close failed)"));
        assert!(pb.contains("and Phase 6's close request"));
        assert!(!pb.contains("has just marked a session finished"));
        assert!(pb.contains("`spawn` stays draft-only"));
        let step9 = journal_step(pb);
        assert!(
            step9.contains("`close_judged`"),
            "step 9 does not carry `close_judged`"
        );
        assert!(pb.contains("Never write an operator label"));
        assert!(pb.contains("You never arm, disarm or\nre-count yourself"));
    }

    #[test]
    fn initial_prompt_carries_playbook_config_and_contract() {
        let p = initial_prompt(
            "PLAYBOOK BODY",
            "C:/x/journal.jsonl",
            &["qontinui/qontinui-runner".to_string()],
            Some(SlotAssignment { slot: 1, count: 2 }),
        );
        assert!(p.starts_with("PLAYBOOK BODY"));
        assert!(p.contains("C:/x/journal.jsonl"));
        assert!(p.contains("qontinui/qontinui-runner"));
        assert!(p.contains("Run ONE cycle now"));
        assert!(p.contains("supervisor will prompt you"));
        assert!(p.contains("create it if absent"));
        assert!(p.contains("- `shepherd_slot`: 1 of 2 (fixed when this tab was spawned)\n"));
    }

    #[test]
    fn a_spawn_without_a_slot_says_every_repo_is_yours() {
        for assignment in [None, Some(SlotAssignment { slot: 2, count: 2 })] {
            let p = relaunch_prompt("PB", "C:/j.jsonl", &[], assignment);
            assert!(
                p.contains("- `shepherd_slot`: none (treat every repo as yours)\n"),
                "{assignment:?} must not render a partition"
            );
        }
    }

    #[test]
    fn empty_repos_means_all_tenant_repos() {
        let p = initial_prompt("PB", "C:/j.jsonl", &[], None);
        assert!(p.contains("all repos this tenant owns"));
    }

    // -- Phase 8: coord-served playbook, bundled fallback -------------------

    #[test]
    fn a_coord_served_playbook_wins_over_the_bundled_copy() {
        // The inversion: coord is the source of truth so editing a shepherd's
        // instructions is a web edit, not a runner release.
        let body = "# Merge Shepherd (edited in the web UI)\nDo the new thing.";
        assert_eq!(resolve_playbook(Some(body), "merge-shepherd"), body);
    }

    #[test]
    fn an_unreachable_coord_falls_back_to_the_bundled_playbook() {
        // `None` = coord unreachable / 404 / auth failure. The shepherd still
        // spawns with real instructions — offline tolerance is the whole point
        // of keeping the bundled copy.
        assert_eq!(
            resolve_playbook(None, "merge-shepherd"),
            MERGE_SHEPHERD_PLAYBOOK
        );
    }

    #[test]
    fn a_blank_coord_body_is_treated_as_absent_not_as_an_empty_playbook() {
        // A mis-saved empty document must not spawn an instruction-less agent.
        for blank in ["", "   ", "\n\n\t "] {
            assert_eq!(
                resolve_playbook(Some(blank), "merge-shepherd"),
                MERGE_SHEPHERD_PLAYBOOK,
                "a blank coord body ({blank:?}) must fall back to the bundled playbook"
            );
        }
    }

    #[test]
    fn an_unknown_playbook_ref_still_yields_a_usable_playbook() {
        // A registry bug must degrade to a stale playbook, never to none.
        assert_eq!(
            resolve_playbook(None, "no-such-playbook"),
            MERGE_SHEPHERD_PLAYBOOK
        );
    }

    #[test]
    fn the_resolved_playbook_flows_into_the_spawn_prompt() {
        // End of the seam: whatever resolve_playbook picks is what the agent
        // actually reads.
        let coord_body = "COORD PLAYBOOK BODY";
        let pb = resolve_playbook(Some(coord_body), "merge-shepherd");
        let prompt = initial_prompt(pb, "C:/j.jsonl", &[], None);
        assert!(prompt.starts_with("COORD PLAYBOOK BODY"));
        assert!(prompt.contains("Run ONE cycle now"));
    }

    #[test]
    fn relaunch_prompt_frames_journal_as_memory() {
        let p = relaunch_prompt("PB", "C:/j.jsonl", &[], None);
        assert!(p.starts_with("PB"));
        assert!(p.contains("FRESH RELAUNCH"));
        assert!(p.contains("your journal at C:/j.jsonl is your memory"));
        assert!(p.contains("Read it first"));
        assert!(p.contains("Run ONE cycle now"));
    }

    #[test]
    fn nudge_prompt_is_one_cycle_and_journal_grounded() {
        let p = nudge_prompt("C:/j.jsonl");
        assert!(p.contains("Run your next cycle now"));
        assert!(p.contains("C:/j.jsonl"));
        assert!(p.contains("stop and wait"));
    }
}
