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
        // is one touch, so a repaint does not change it, and a runner names
        // only a touch it still holds open.
        assert!(pb.contains("/operator-touches/idle-at-prompt"));
        assert!(pb.contains("`currentEpisodeTouchKey`"));
        assert!(pb.contains("Read it before that session's subagent starts"));
        assert!(pb.contains("One wait is one touch: a repaint during the stop restarts"));
        assert!(pb.contains("its current wait's"));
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

    /// Item 1 walks to the hosting runner (lane item #06 part b). Only the
    /// runner that hosts a session names its touch, so this runner's route
    /// is read first; only when it does not list the session alive are the
    /// other runners on this device, from the list step 3 took this cycle,
    /// read in turn.
    #[test]
    fn the_overlord_playbook_item_1_walks_to_the_hosting_runner() {
        let pb = OVERLORD_PLAYBOOK;
        let (_, item1) = pb
            .split_once("1. **Read the stop's touch key before the classifier runs.**")
            .expect("item 1");
        let (item1, _) = item1.split_once("\n2. **").expect("item 2 follows item 1");
        let own_read = "`GET http://127.0.0.1:$QONTINUI_RUNNER_API_PORT/operator-touches/idle-at-prompt?claude_session_id=<uuid>`";
        let peer_read = "`GET http://127.0.0.1:<that entry's port>/operator-touches/idle-at-prompt?claude_session_id=<uuid>`";
        assert!(item1
            .contains("runner that hosts a session names its touch. Read this runner's first,"));
        assert!(item1.contains("with `curl -sS --max-time 20`:"));
        assert!(
            item1.contains("When that read fails or lists no entry whose `alive` is true, ask the")
        );
        // The peers come from the list step 3 took this cycle; each read is
        // bounded, and `reachable` only orders the reads.
        assert!(item1
            .contains("other runners on this device, from the list step 3 took this cycle: read"));
        assert!(item1.contains(peer_read));
        assert!(
            item1.contains("from each entry in turn, each read with `curl -sS --max-time 20`, its")
        );
        assert!(
            item1.contains("`reachable: true` entries first and then the rest (step 3 says why it")
        );
        assert!(item1
            .contains("lists both), skipping only a port step 3 journaled `runner_absent`, where"));
        // Item 1 names this runner's read before the peer reads, which follow
        // only a failed read or one with no live entry.
        let own_at = item1.find(own_read).expect("this runner's read");
        let peer_at = item1.find(peer_read).expect("the peer read");
        assert!(
            own_at < peer_at,
            "item 1 names the peer reads before this runner's read"
        );
        assert!(item1
            .contains("runner that lists an entry whose `alive` is true hosts the session: stop"));
        assert!(item1.contains("there, and keep that entry's"));
        // Whose null key is UNKNOWN: the hosting runner's. With no live entry
        // on any runner the key is UNKNOWN whatever the listing and the reads
        // returned, because `/instances` cannot prove it listed every runner.
        assert!(item1
            .contains("its current wait's. The hosting runner's null key or `armed: false` is"));
        assert!(item1
            .contains("UNKNOWN, never \"no touch\": a runner names only a touch it still holds"));
        assert!(
            item1.contains("open. So is no live entry on any runner, whatever the listing and the")
        );
        assert!(item1
            .contains("reads returned: a runner that is unreachable, missing from `/instances`"));
        assert!(
            item1.contains("or older than the route names none, and a read that runs out of time")
        );
        assert!(item1.contains("names none either. Journal `touch_key_unknown` and carry no key."));
        assert!(!pb.contains("THIS runner hosts, read"));
        assert!(!pb.contains("not listed here"));
    }

    /// The user's "Hands off": the two words the close verdict writes, the store
    /// read for a session with no tab, and that who started it does not matter.
    #[test]
    fn the_overlord_playbook_leaves_an_exempt_session_alone() {
        use qontinui_runner_lib::wind_down::{IneligibleReason, UnknownReason};
        let (_, scope) = OVERLORD_PLAYBOOK
            .split_once("## Scope (decision (c))")
            .expect("scope");
        let (scope, _) = scope.split_once("\n## ").expect("a section follows Scope");
        let screen =
            include_str!("../fleet_skills/command-scripts/_scripts/close-finished-sessions.py");
        let (_, no_veto) = screen.split_once("WIND_DOWN_NO_VETO = {").expect("set");
        let (no_veto, _) = no_veto.split_once('}').expect("set end");
        for word in [
            IneligibleReason::OverlordExempt.as_str(),
            UnknownReason::OverlordExemptionUnreadable.as_str(),
        ] {
            assert!(scope.contains(&format!("`{word}`")), "{word}");
            // The bundled screen reads a word outside this set as BUSY.
            assert!(!no_veto.contains(&format!("\"{word}\"")), "{word}");
        }
        assert!(scope.contains("GET /terminal/session-org"));
        assert!(scope.contains("whoever started it"));
        assert!(scope.contains("Never set or clear an exemption yourself."));
        assert!(OVERLORD_PLAYBOOK.contains("`exempt` / `exemption_unread`"));
    }

    /// "This device" is the host (lane item #06 part b): every runner on it,
    /// whatever coord device identity each carries. So step 3 keeps this
    /// device identity's fleet rows (a census-only one only when this
    /// runner's own screen lists its session), takes the cycle's list of
    /// runners and screens every runner's tabs, not only this runner's: a
    /// refused port with no listening socket is journaled absent, and a
    /// session a peer runner hosts counts only when the tenant holds a coord
    /// row for it, its tenant UNKNOWN otherwise. The looping-agent exclusion
    /// matches the path in a tab's transcript `cwd`, in either separator;
    /// step 8 names the title of every input it could not read and files
    /// those about no one session at most once a day and once a cycle,
    /// and step 9 journals the three new words.
    #[test]
    fn the_overlord_playbook_screens_every_runner_on_this_device() {
        let pb = OVERLORD_PLAYBOOK;
        let (_, scope) = pb.split_once("## Scope (decision (c))").expect("scope");
        let (scope, _) = scope.split_once("\n## ").expect("a section follows Scope");
        assert!(scope.contains(
            "no `overlord-info-gaps` occurrence. This device is this host: every runner"
        ));
        assert!(scope.contains("on it, whatever coord device identity each carries."));
        assert!(scope.contains(
            "Merge Shepherd, a steward loop, any tab whose working directory, the `cwd`"
        ));
        assert!(
            scope.contains("of the newest user record in its transcript, lies under a runner's")
        );
        assert!(scope.contains("`looping-agents` directory) idles between cycles by design; the"));
        assert!(scope.contains(
            "runner's supervisor owns its cadence. Every runner homes its looping agents"
        ));
        assert!(scope
            .contains("under its own `QONTINUI_HOME` (`~/.qontinui` by default), so match the"));
        assert!(scope.contains(
            "consecutive path components `runner`, `looping-agents`, `<agent id>`, with"
        ));
        assert!(
            scope.contains("either separator: `runner\\looping-agents\\<agent id>` on Windows.")
        );
        assert!(!pb.contains("runner's `looping-agents` home) idles"));
        let (_, step3) = pb.split_once("3. **Enumerate.**").expect("step 3");
        let (step3, _) = step3.split_once("\n4. **").expect("step 4 follows step 3");
        // The fleet rows kept are this device identity's: a hostname cannot
        // place another identity's rows on this host, so a runner with its
        // own identity is reached through its screen.
        assert!(step3.contains(
            "the credential), and keep the rows on this device: `isCallerDevice: true`."
        ));
        assert!(
            step3.contains("The rows a runner on this host registers under its own coord device")
        );
        assert!(step3
            .contains("identity read `isCallerDevice: false`, and their `deviceHostname` cannot"));
        assert!(step3
            .contains("place them here (two hosts can share a name), so you reach those sessions"));
        assert!(
            step3.contains("through that runner's screen. A kept row with `censusOnly: true` is a")
        );
        // A census-only row names no tenant (its device is the census
        // poster's), so it counts only when this runner's own screen lists
        // its session.
        assert!(step3
            .contains("session no coord row of your tenant names, and it names no tenant: its"));
        assert!(step3
            .contains("`isCallerDevice` compares your device identity with the one that posted"));
        assert!(step3
            .contains("the census, which is the device's primary runner, not whatever hosts the"));
        assert!(
            step3.contains("session. Unless this runner's own screen lists that session, classify")
        );
        assert!(
            step3.contains("nothing for it and journal `tenant_unread`. List this device's other")
        );
        // The runners are listed once per cycle, here, whatever `reachable`
        // reads: it is a one-second probe a loaded but live runner can miss.
        assert!(step3.contains("runners once per cycle, here, with"));
        assert!(step3
            .contains("`GET http://127.0.0.1:$QONTINUI_RUNNER_API_PORT/instances`, which probes"));
        assert!(step3.contains(
            "`data` with `is_self: false`, whatever its `reachable`, because that is the"
        ));
        assert!(step3
            .contains("listing runner's one-second probe, which a loaded runner can miss. Phase"));
        // Every read of another runner is bounded above the 10120 ms
        // `/health` tail a loaded box has shown, and the listing, which
        // probes each instance it lists in turn, at 60 s.
        assert!(step3.contains("runners once per cycle, here, with `curl -sS --max-time 60` on"));
        assert!(step3
            .contains("each instance it lists in turn, for up to a second each, so it is slower"));
        assert!(!OVERLORD_PLAYBOOK.contains("--max-time 10`"));
        assert!(!OVERLORD_PLAYBOOK.contains("--max-time 10 "));
        // Every `--max-time <n>` in the playbook clears that tail.
        let bounds: Vec<u64> = OVERLORD_PLAYBOOK
            .split("--max-time ")
            .skip(1)
            .map(|rest| {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().expect("a --max-time with no number")
            })
            .collect();
        assert!(bounds.len() >= 6, "curl bounds went missing: {bounds:?}");
        assert!(
            bounds.iter().all(|&n| n >= 20),
            "a curl bound under 20 s: {bounds:?}"
        );
        // No curl command spells a bound another way: neither
        // `--max-time=<n>` nor a short `-m`, alone (`-m 5`, `-m5`) or in a
        // cluster (`-sSm 5`). A command runs to the end of its code span.
        for rest in OVERLORD_PLAYBOOK.split("curl ").skip(1) {
            let command = rest.split('`').next().unwrap_or_default();
            for option in command.split_whitespace() {
                let spelled = if option.starts_with("--") {
                    option.starts_with("--max-time=")
                } else {
                    option.starts_with('-') && option.contains('m')
                };
                assert!(!spelled, "a curl bound spelled {option}: {command}");
            }
        }
        // Item 1 and Phase 6 reuse the list, and a walk batched into one Bash
        // call keeps that call alive past the sum of its bounds.
        assert!(step3
            .contains("4's item 1 and Phase 6's close request reuse this list. Give each read of"));
        assert!(step3
            .contains("another runner its own Bash call, or give a call that batches several a"));
        assert!(step3
            .contains("timeout above the sum of their bounds (a Bash call's default is 120 s)."));
        assert!(
            step3.contains("Probe each entry listed `reachable: false` before you screen it: run")
        );
        assert!(!step3.contains("4's item 1 reuses this list."));
        // A refused port is absent only when no socket listens on it: on
        // Windows a runner whose accept queue is full refuses too, and on
        // Linux it times out. Either is a runner that cannot be read.
        assert!(step3
            .contains("`curl -sS --max-time 20 http://127.0.0.1:<port>/health`, and screen it"));
        assert!(step3
            .contains("when that answers. When that curl exits 7 (connection refused), read the"));
        assert!(!step3.contains("Before you screen an entry listed `reachable: false`, run"));
        // The screen comes after the probe that decides which runners it covers.
        let probe_at = step3
            .find("Probe each entry listed `reachable: false`")
            .expect("the probe");
        let screen_at = step3
            .find("when the table names one. Then add this device's runner tabs from the")
            .expect("the screen");
        assert!(
            probe_at < screen_at,
            "step 3 names the screen before the probe that gates it"
        );
        assert!(step3.contains("`--json --idle-min 30` for this runner, and with"));
        assert!(
            step3.contains("`--json --idle-min 30 --port <port>` for each listed runner left to")
        );
        assert!(step3
            .contains("socket table before you call the port empty, because on Windows a runner"));
        assert!(step3
            .contains("whose accept queue is full refuses too. On Windows `netstat -ano -p TCP`"));
        assert!(step3
            .contains("lists a listening socket as a row whose local address ends in `:<port>`"));
        assert!(step3
            .contains("and whose foreign address is `0.0.0.0:0` (match those, never the state"));
        assert!(step3.contains("word, which Windows localizes), and on Linux"));
        assert!(
            step3.contains("`ss -ltnpH 'sport = :<port>'` prints one. With no listening socket,")
        );
        assert!(
            step3.contains("nothing serves that port: journal `runner_absent` with the port and")
        );
        assert!(step3
            .contains("screen nothing there. A listening socket, a table you cannot read, or any"));
        assert!(step3
            .contains("other curl failure (on Linux a runner whose accept queue is full times"));
        assert!(
            step3.contains("out, exit 28) means a runner you cannot read: screen nothing there")
        );
        assert!(step3
            .contains("either, and record its tab list as unread (step 8), with the holder's pid"));
        // The screen helper's sentence sits between the probe paragraph
        // (whose end `screen_at` pins above) and the screen's rows.
        assert!(step3.contains(
            "   screen. A run's own reads of the runner, coord, git and GitHub grow with"
        ));
        assert!(step3.contains(
            "the tabs it screens, so no sum of bounds caps it: give each run its own\n   Bash call with the Bash tool's 600000 ms ceiling, and read a run that"
        ));
        assert!(step3.contains(
            "ends without its JSON as that runner's tab list unread (step 8). The screen's\n   `STOPPED` rows are stop 1,"
        ));
        assert!(!step3.contains("when the table names one. The screen's"));
        // A runner with its own coord device identity can act in another
        // tenant, so a session a peer runner hosts counts only when this
        // tenant holds a coord row for it: a fleet row that is not
        // census-only, or the census by id, whose `has_coord_row` reads the
        // tenant's own rows, a closed one included (a peer's stop 3). Every
        // other reading leaves its tenant UNKNOWN, never another tenant's:
        // a census-only row's device is the census poster's, and neither
        // `content_withheld` value proves the tenant.
        assert!(step3
            .contains("runner with its own coord device identity can act in another tenant, so"));
        assert!(
            step3.contains("a session a runner other than this one hosts counts only when your")
        );
        assert!(step3.contains("tenant holds a coord row for it: the fleet read lists it (as its"));
        assert!(step3.contains("`claudeCodeSessionId`) with `censusOnly: false`, or"));
        assert!(
            step3.contains("`coord_session_census` `{\"session_id\": \"<uuid>\"}` serves it with")
        );
        assert!(step3.contains("`has_coord_row: true`. That field reads your tenant's own"));
        assert!(step3
            .contains("`coord.sessions` rows, a closed one included, so a peer runner's exited"));
        assert!(step3
            .contains("tab can be stop 3. Otherwise the session's tenant is UNKNOWN: classify"));
        assert!(step3
            .contains("nothing for it and journal `tenant_unread`, even when its runner acts in"));
        assert!(step3
            .contains("your tenant, because nothing you read says so. A census-only fleet row"));
        assert!(step3
            .contains("names no tenant (above), and nor does the census's `content_withheld`:"));
        assert!(
            step3.contains("`true` means another tenant alone claims the session, or that coord's")
        );
        assert!(
            step3.contains("claim read failed, which withholds every row, and `false` means only")
        );
        assert!(step3
            .contains("that no other tenant alone claims it, so an unclaimed session may still"));
        assert!(
            step3.contains("be another tenant's, one its runner has not registered. A census that")
        );
        assert!(step3
            .contains("serves no row for the session names no tenant either, and a census call"));
        assert!(
            step3.contains("that fails or reads `coord_sessions_readable: false` is also an input")
        );
        assert!(
            step3.contains("you could not read (step 8). A runner the listing misses, or whose")
        );
        // The transcript path takes a kept row only when it is not
        // census-only.
        assert!(
            step3.contains("screen fails, is not screened. Add the session of each kept row with")
        );
        assert!(
            step3.contains("`censusOnly: false` that no runner tab you screened hosts but whose")
        );
        assert!(step3
            .contains("transcript is here, judged by stop 1: that is the only way a session of"));
        assert!(step3.contains("such a runner reaches you. Find a transcript the"));
        assert!(!step3.contains("`--json --idle-min 30`):"));
        // Step 8 names the title of every input it could not read: the
        // brief's table has none for the tenant-wide fleet read, the
        // listing, a tab list, a touch list, a census read or a step-7
        // read-back. The four about no one session are filed at most once a
        // day and once a cycle, record-only.
        // Step 9 journals the three new words: `tenant_unread` among the
        // per-session outcomes, `gap_posted` and `runner_absent` per cycle.
        let (_, step8) = pb
            .split_once("8. **Record every input YOU could not read.**")
            .expect("step 8");
        let (step8, _) = step8.split_once("\n9. **").expect("step 9 follows step 8");
        assert!(step8.contains(
            "could not read yourself becomes ONE `overlord-info-gaps` occurrence, under"
        ));
        assert!(step8.contains(
            "- the step-3 fleet read: `fleet enumeration unreadable (/coord/sessions/fleet)`"
        ));
        assert!(step8.contains("(the brief's own fleet title is for one session's read);"));
        assert!(step8.contains(
            "- the `/instances` listing: `runner instance listing unreadable (/instances)`;"
        ));
        assert!(step8
            .contains("- a runner's tab list: `runner tab list unreadable`, with that runner's"));
        assert!(step8.contains("port in the body, and the holder's pid when step 3 read one;"));
        assert!(step8
            .contains("- an idle-at-prompt read of Phase 4's item 1 or Phase 6 that returned no"));
        assert!(
            step8.contains("2xx with its list: `runner touch list unreadable`, with that runner's")
        );
        assert!(step8
            .contains("port in the body and not the session it asked for, because it is about"));
        assert!(step8.contains(
            "- a step-3 census read: `session census unreadable (coord_session_census)`;"
        ));
        assert!(step8
            .contains("- a step-5 transcript search or ledger read: the brief's canonical title"));
        assert!(step8
            .contains("- a step-7 read-back: `overlord row not read back`, with the intervention"));
        assert!(step8.contains("A port step 3 journaled `runner_absent` files nothing. For an"));
        assert!(
            step8.contains("so post nothing and journal it as `gap_unposted`. The fleet read, the")
        );
        assert!(step8
            .contains("`/instances` listing and a runner's tab and touch lists are about no one"));
        assert!(
            step8.contains("session, and each can stay unreadable for many cycles: post one only")
        );
        assert!(step8.contains("when your journal holds no `gap_posted` for its title (and, for a"));
        assert!(step8
            .contains("runner's list, its port) from the last 24 hours and you have not posted"));
        assert!(step8.contains(
            "it this cycle, and journal `gap_posted` with the title (and the port)\n   when you post. Post it with the resource key"
        ));
        assert!(step8
            .contains("`overlord-gap:overlord-info-gaps` alone and no `target_session:` line,"));
        assert!(step8
            .contains("because it names no session; the brief's plan bar counts distinct target"));
        assert!(step8
            .contains("sessions, so these titles are record-only for it. An out-of-scope session"));
        assert!(step8
            .contains("Nor is a `tenant_unread` session, unless its census read failed or read"));
        assert!(step8.contains("`coord_sessions_readable: false`."));
        assert!(!pb.contains("(the fleet read, the runner's tab list,"));
        let (_, step9) = pb.split_once("9. **Journal the cycle**").expect("step 9");
        let (step9, _) = step9.split_once("\n## ").expect("a section follows step 9");
        assert!(
            step9.contains("`out_of_scope` / `exempt` / `exemption_unread` / `tenant_unread` /")
        );
        assert!(step9.contains("`tenant_unread` / `bridged` / `not_stopped` / `failed` /"));
        assert!(step9.contains("and session, each `gap_posted` with its title (and port), each"));
        assert!(step9.contains("`runner_absent` with its port, and each Phase 4 entry"));
    }

    /// Item 5 cites the chain's root (lane item #06 part a), so coord's
    /// intervention arm can admit a touch recorded under another coord device
    /// identity for that session. Under a chain that does not authorize,
    /// coord answers every key not recorded under the caller's coord device
    /// identity with `intervention_not_authorizing`, so that answer moves on
    /// to the next key too, as `touch_not_found` does.
    #[test]
    fn the_overlord_playbook_item_5_cites_the_chain_root() {
        let pb = OVERLORD_PLAYBOOK;
        let (_, item5) = pb
            .split_once("5. **Absorb a resolved stop, once.**")
            .expect("item 5");
        let (item5, _) = item5
            .split_once("\nEach write on a chain")
            .expect("the write rules follow item 5");
        assert!(item5.contains(
            "`{\"idempotency_key\": \"<touch key>\", \"intervention_id\": \"<the chain's intervention id>\", \"reason_code\": \"<that reason>\", \"policy_authorized\": \"no\"}`"
        ));
        assert!(!pb.contains(
            "`{\"idempotency_key\": \"<touch key>\", \"reason_code\": \"<that reason>\""
        ));
        assert!(
            item5.contains("`touch_not_found` or `intervention_not_authorizing` (nothing emits")
        );
        assert!(
            item5.contains("answers every key not recorded under your coord device identity with")
        );
        assert!(item5.contains("`intervention_not_authorizing`, a key it cannot find included). A"));
        assert!(item5
            .contains("chain authorizes when your own coord device identity recorded its root"));
        assert!(item5.contains("and one of its rows is class `A`."));
        assert!(
            item5.contains("The chain's intervention id is the one step 6's run returned for its")
        );
        assert!(item5.contains("the first id item 2 journals with `queued`"));
        assert!(
            item5.contains("also admits a touch recorded under another coord device identity for")
        );
        assert!(
            item5.contains("that chain's session (a runner started with its own `QONTINUI_HOME`")
        );
        assert!(
            item5.contains("carries its own; by default every runner on this device shares one);")
        );
        assert!(
            item5.contains("one recorded under your own coord device identity classifies with or")
        );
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
        // once, at least a grace after the finish; spawn stays draft-only.
        assert!(pb.contains("## The close request (Phase 6)"));
        assert!(pb.contains("the one act on a session you take yourself: it is"));
        assert!(pb.contains("The one act on a session you take yourself is"));
        assert!(!pb.contains("one call you make yourself"));
        assert!(pb.contains("executed `finish+close` entries that"));
        assert!(pb.contains("have no `close_judged` yet"));
        assert!(pb.contains("the first later cycle that starts at least 10 minutes"));
        assert!(pb.contains(
            "that finished it, or, after a `close_unread`, in the next cycle. The grace"
        ));
        assert!(pb.contains(
            "counts from the finish, so an earlier request answers `not_a_candidate`\n  and hurries nothing."
        ));
        assert!(!pb.contains("in a LATER cycle than the one whose"));
        // The close goes to the runner that hosts the pane, found by item 1's
        // walk: its order, its skip and its bound. No live entry on any runner
        // is `no_terminal` only when every read answered; an unread runner
        // keeps the candidate, for at most three cycles.
        assert!(pb
            .contains("Take the terminal id from the runner that hosts the pane. Find it the way"));
        assert!(pb.contains("Phase 4's item 1 does, over the list step 3 took this cycle: read"));
        assert!(pb.contains(
            "first, then the same route on the other runners in item 1's order,\n  skipping a port step 3 journaled `runner_absent`, each read with\n  `curl -sS --max-time 20`. The first runner that lists an entry whose"
        ));
        assert!(
            pb.contains("`alive` is true hosts the pane, and that entry's `terminalId` is the id.")
        );
        assert!(
            pb.contains("With no such entry on any runner, request nothing. A read answered only")
        );
        assert!(pb
            .contains("when it returned a 2xx with its list: any other status (a 404 whose error"));
        assert!(
            pb.contains("begins `No route for`, from a runner older than the route, included), a")
        );
        assert!(pb
            .contains("timeout or a failed connection did not. When the listing and every one of"));
        assert!(pb.contains(
            "those reads answered, no runner you can read hosts the pane: journal\n  `close_judged` with `no_terminal`. A runner the listing misses may still"
        ));
        assert!(
            pb.contains("host it, and its own arm closes the pane on the terms a request would.")
        );
        assert!(pb.contains(
            "Otherwise the pane may sit on a runner you could not read (UNKNOWN): journal\n  `close_unread` with the ports you could not read (`listing` when the"
        ));
        assert!(
            pb.contains("listing failed), keep the candidate, and look again next cycle. Sending")
        );
        assert!(
            pb.contains("no request is not a retry of one. A third `close_unread` for the same")
        );
        assert!(pb.contains("session ends it: journal `close_judged` with `unread` instead."));
        assert!(pb.contains(
            "`POST http://127.0.0.1:<the hosting runner's port>/terminals/<terminal_id>/graceful-exit`"
        ));
        assert!(pb.contains("(`$QONTINUI_RUNNER_API_PORT` when this runner hosts the pane)."));
        assert!(!pb.contains("the pane is gone or another runner hosts it"));
        assert!(!pb.contains("$QONTINUI_RUNNER_API_PORT/terminals/<terminal_id>/graceful-exit"));
        assert!(pb.contains("/terminals/<terminal_id>/graceful-exit"));
        assert!(pb.contains("It closes only a pane the arm would close anyway"));
        assert!(pb.contains("`curl -sS --max-time 240 -X POST"));
        assert!(pb.contains("in a Bash call whose timeout is"));
        assert!(pb.contains("A request that runs out of that time is `no answer`, not"));
        assert!(!pb.contains("so allow it 4 minutes"));
        assert!(pb.contains("`not_a_candidate` means the census found no finished"));
        assert!(!pb.contains("most often means the grace has not elapsed"));
        assert!(pb.contains("begins `No route for` (that runner predates the door)"));
        assert!(pb.contains("(another wind-down pass, the tick or a"));
        assert!(pb.contains("a 500 (the close pass task failed)"));
        assert!(pb.contains("and Phase 6's close request"));
        assert!(!pb.contains("has just marked a session finished"));
        assert!(pb.contains("`spawn` stays draft-only"));
        let step9 = journal_step(pb);
        assert!(
            step9.contains("`close_judged`"),
            "step 9 does not carry `close_judged`"
        );
        assert!(step9.contains("each `close_unread` with its session and the ports it"));
        // Every `close_judged` names its session: a `no_terminal` or an
        // `unread` judgement has no terminal id, and the candidate test
        // matches a judgement to its session.
        assert!(step9.contains(
            "could not read, and each `close_judged` with its session, the terminal\n   id when one was found, and its result."
        ));
        assert!(!step9.contains("each `close_judged` with its terminal id and result"));
        assert!(pb.contains(
            "- Every `close_judged` names its session, which retires its candidate, and\n  the terminal id when one was found. After a request, journal\n  `close_judged` with the `result` (`closed`, `not_closed`,"
        ));
        assert!(!pb.contains("- Journal `close_judged` with the terminal id and the `result`"));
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
