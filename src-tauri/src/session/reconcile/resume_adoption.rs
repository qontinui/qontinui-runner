//! Adopt the session id a pane's provider row says it runs NOW (plan
//! `2026-11-27-in-tab-resume-leaves-the-tab-record-on-its-startup-id`, Phase 1).
//!
//! ## Why this exists
//!
//! A tab's lifecycle record is keyed by the id the pane STARTED under. Typing
//! `/resume` inside the running `claude` swaps the conversation in the same
//! process, and the provider's `<config>/sessions/<pid>.json` follows to the
//! new id on the same pid. The store is told by exactly one door for a running
//! pane — the SessionStart hook's `POST /control/session-open` — and that door
//! is best-effort (a lost POST, a shim-bypassed pane) and unmeasured for an
//! in-tab `/resume`. Nothing else does: [`super::run_reconcile`] leaves a
//! confirmed terminal alone, and the transcript auto-bind feeds coord rows, not
//! this store. So the record keeps the startup id, the conversation lives under
//! another, and a restart restores a tab that cannot be resumed by id.
//!
//! The provider row, validated against the pane's own claude anchor pid
//! ([`ProviderRows`]), is the pid-exact answer to which session the pane runs.
//! Every tick already reads it (for the coord re-key and the config-dir
//! repair). This pass writes it onto the store: the SAME write the hook route
//! makes ([`crate::install_effects_producer::record_session_open`], shared so
//! the two cannot diverge), under a compare-and-set against the terminal's
//! ranked open row, so the adopted id is opened, confirmed and stamped as the
//! process now running there. The previous row is left open beside it — its id
//! still names a conversation a later `--resume` can reach — exactly as a hook
//! adoption leaves it.
//!
//! ## Guards (shaped like [`super::identity_repair`]'s)
//!
//! - **Decided from a pre-evidence snapshot, written by compare-and-set.** The
//!   caller takes [`PreEvidenceSnapshot`] BEFORE it reads the tick's provider
//!   rows; it records the id ranked first on each terminal. The write lands, in
//!   one store lock ([`SessionLifecycleStore::record_open_confirmed`]), only
//!   while that is still the terminal's ranked open row and the adopted id's
//!   own row is still open where (or closed as) the snapshot saw it. A hook or
//!   restore write in between wins, and the next tick decides again.
//! - **Own pane only.** A valid row on terminal T is adopted onto T and nowhere
//!   else, and only when T has an open row to be compared with: a pane the store
//!   knows nothing about is the bind pass's, not this pass's.
//! - **Overlap.** Valid rows on two or more terminals naming one session (an
//!   account migration's settle window) write nothing for it this tick.
//! - **Another pane's argv.** A session named by the claude anchor argv of any
//!   OTHER live pane is not adopted ([`AnchorArgvIds`]); an unreadable argv
//!   table writes nothing at all.
//! - **Another live terminal's row.** A session whose row is OPEN on another
//!   live terminal is not moved.
//! - **`Stale` and `Unknown` verdicts write nothing**, and so does an id the
//!   restore path would refuse ([`is_valid_session_id`]).
//! - **No-op on agreement.** A pane whose ranked open row already is the
//!   provider's id costs nothing.
//!
//! ## Order with the identity repair's re-key and the confirmed-record re-bind
//!
//! A pane whose valid row names an id its record is not keyed by has ONE
//! owner, split by what the snapshot held on the pane
//! (`provider_rung`'s "One owner" section):
//!
//! - exactly one open record, UNCONFIRMED (a spawn pin that never ran): the
//!   identity repair's re-key ([`super::identity_repair::repair_identities`],
//!   run FIRST from the same snapshot, rows and argv read) moves the record
//!   onto the row's id, so the coord message poller follows the live id. This
//!   pass then finds the snapshot's ranked id gone and its compare-and-set
//!   refuses, so the two never both write one pane. A refused re-key (the new
//!   id already keys a record, or another pane's argv names the OLD id) is left
//!   to this pass;
//! - exactly one open record, CONFIRMED (its id ran, so the new id is a
//!   successor of an in-pane `/clear` or `/resume`): the confirmed-record
//!   re-bind's (`provider_rung::decide_registry_rebind`), which waits for the
//!   successor's transcript, opens a fresh record and closes the old one. This
//!   pass skips it ([`PreEvidenceSnapshot::is_sole_confirmed_pane`]): opening
//!   the successor beside the old record would leave two open rows, which the
//!   re-bind's single-record guard then refuses forever. The one exception is
//!   a pane the re-bind withholds for good: another live pane's argv names the
//!   OLD id (a `claude --resume <old>` fork), which this pass's own argv guard
//!   does not test, so the adoption takes it;
//! - two or more open records (a SessionStart-hook adoption already opened the
//!   new id beside the startup row, or a later `/resume` moved on again): this
//!   pass's. Which record the pane runs is ambiguous to a re-key but the ranked
//!   row is not, so the adoption opens (or reopens) the new id beside the
//!   startup row, which stays open.
//!
//! Residual, stated: the record lags a conversation switch by up to one tick,
//! so a kill inside that window still restores the startup row.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::identity_repair::{AnchorArgvIds, PreEvidenceSnapshot};
use super::{LivePty, ProviderRows, SessionBoundPayload};
use crate::install_effects_producer::{record_session_open, SessionOpenRequest};
use crate::session::session_id::is_valid_session_id;
use crate::session::session_lifecycle_store::{
    AdoptionGuard, SessionLifecycleStore, DEFAULT_PROVIDER,
};

/// The `source` the adoption writes under, in the shared writer's log line.
const ADOPTION_SOURCE: &str = "provider-registry";

/// One adoption the pass wrote (for logging, the tab-stamp event and tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningIdAdoption {
    pub terminal_id: String,
    /// The id the provider's row names, now open and confirmed on the terminal.
    pub session_id: String,
    /// The id that ranked first on the terminal before this write.
    pub from: String,
    /// The provider the store now holds for the adopted record.
    pub provider: String,
    /// The account the store now holds for the adopted record (empty = unknown).
    pub config_dir: String,
    /// The record's evidence grade as written.
    pub origin: String,
    /// Whether the record is confirmed.
    pub confirmed: bool,
}

/// An adoption the snapshot and the valid rows alone call for, before the live,
/// argv and compare-and-set guards.
pub(super) struct PlannedAdoption<'a> {
    pub terminal_id: &'a str,
    pub session_id: &'a str,
    /// The id ranked first on the terminal in the snapshot.
    pub from: &'a str,
    /// The dir the pane's provider row was read from.
    pub config_dir: &'a Path,
}

/// Every terminal whose own valid row names a session other than the one
/// ranked first on it, with no other VALID row naming that session.
pub(super) fn plan_adoptions<'a>(
    snapshot: &'a PreEvidenceSnapshot,
    rows: &'a ProviderRows,
) -> Vec<PlannedAdoption<'a>> {
    let mut terminals_by_session: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (terminal_id, session_id, _) in rows.valid() {
        terminals_by_session
            .entry(session_id)
            .or_default()
            .insert(terminal_id);
    }
    let mut out = Vec::new();
    for (terminal_id, session_id, config_dir) in rows.valid() {
        if terminals_by_session
            .get(session_id)
            .is_some_and(|terminals| terminals.len() > 1)
        {
            continue; // the overlap guard
        }
        let Some(from) = snapshot.ranked_by_terminal.get(terminal_id) else {
            continue; // no open row on this pane: the bind pass's case
        };
        if from == session_id {
            continue; // no-op on agreement
        }
        if !is_valid_session_id(session_id) {
            continue; // an id the restore path refuses forever
        }
        out.push(PlannedAdoption {
            terminal_id,
            session_id,
            from,
            config_dir,
        });
    }
    out
}

/// Open, confirm and stamp, on each pane, the session its own provider row says
/// it runs, wherever the store's ranked open row on that pane disagrees at
/// `snapshot` time. Returns the adoptions that landed.
///
/// `live` is the tick's live panes: their page is the layout fact the writer
/// gives the adopted row, and a session open on another of them is not moved.
///
/// Fail-open: no valid rows, a pane with no open row, an id another live pane's
/// argv names, an UNKNOWN argv read, a session open on another live terminal, or
/// a store that changed after `snapshot` writes nothing.
pub fn adopt_running_ids(
    store: &SessionLifecycleStore,
    snapshot: &PreEvidenceSnapshot,
    rows: &ProviderRows,
    argv: &AnchorArgvIds,
    live: &[LivePty],
) -> Vec<RunningIdAdoption> {
    // Run ledger: a pane whose row AGREES needs no adoption, but its record's
    // run may have ended (a typed resume moved it here) with the hook that
    // starts the next one lost.
    for (terminal_id, session_id, _) in rows.valid() {
        if snapshot
            .ranked_by_terminal
            .get(terminal_id)
            .is_some_and(|ranked| ranked == session_id)
        {
            store.resume_ended_run(session_id, terminal_id);
        }
    }
    let planned = plan_adoptions(snapshot, rows);
    if planned.is_empty() {
        return Vec::new();
    }
    let argv_ids = match argv {
        AnchorArgvIds::Known(ids) => ids,
        AnchorArgvIds::Unknown => {
            tracing::debug!(
                candidates = planned.len(),
                "session reconcile: resume adoption skipped — the anchors' command lines could not be read"
            );
            return Vec::new();
        }
    };
    let live_pages: HashMap<&str, &str> = live
        .iter()
        .map(|p| (p.terminal_id.as_str(), p.page_id.as_str()))
        .collect();

    let mut out = Vec::new();
    for PlannedAdoption {
        terminal_id,
        session_id,
        from,
        config_dir,
    } in planned
    {
        let target_open_terminal = snapshot
            .by_session
            .get(session_id)
            .map(|(terminal, _)| terminal.as_str());
        // "Live" is the snapshot's terminal set, read AFTER the store (see
        // [`PreEvidenceSnapshot::with_live_terminals`]): a pane created between
        // the tick's `live` list and the store read is in it, so a session
        // just opened there is never moved. Unread = every terminal is live.
        if let Some(other) = target_open_terminal {
            if other != terminal_id && !snapshot.is_dead_terminal(other) {
                tracing::debug!(
                    terminal_id = %terminal_id,
                    claude_session = %session_id,
                    open_on = %other,
                    "session reconcile: resume adoption skipped — the session is open on another live terminal"
                );
                continue;
            }
        }
        // A sole confirmed record is the confirmed-record re-bind's (see the
        // module doc) — unless another live pane's argv names its OLD id (a
        // `claude --resume <old>` fork): the re-bind withholds that pane for
        // as long as the fork runs, so it stays this pass's.
        if snapshot.is_sole_confirmed_pane(terminal_id)
            && !argv_ids
                .iter()
                .any(|(t, sid)| t != terminal_id && sid == from)
        {
            continue;
        }
        if argv_ids
            .iter()
            .any(|(t, sid)| t != terminal_id && sid == session_id)
        {
            tracing::debug!(
                terminal_id = %terminal_id,
                claude_session = %session_id,
                "session reconcile: resume adoption skipped — another live pane's argv names this session"
            );
            continue; // the argv guard
        }
        let Some(config_dir) = config_dir.to_str() else {
            continue;
        };
        let req = SessionOpenRequest {
            terminal_id: terminal_id.to_string(),
            session_id: session_id.to_string(),
            source: Some(ADOPTION_SOURCE.to_string()),
            provider: None,
            config_dir: Some(config_dir.to_string()),
            cwd: None,
            resume_id: None,
            // Absent, not `null`: an adoption is not the SessionStart hook and
            // must not claim the hook reported no argv. As a non-startup first
            // report it closes the relaunch-flag slot (ClosedNotStartup).
            argv: None,
        };
        let guard = AdoptionGuard {
            ranked_open_id: Some(from.to_string()),
            target_open_terminal: target_open_terminal.map(str::to_string),
        };
        let page = live_pages
            .get(terminal_id)
            .copied()
            .filter(|p| !p.trim().is_empty());
        match record_session_open(store, &req, DEFAULT_PROVIDER, page, Some(&guard)) {
            Some(rec) => {
                tracing::info!(
                    terminal_id = %terminal_id,
                    claude_session = %session_id,
                    from = %from,
                    "session reconcile: adopted the session id the pane's provider row reports"
                );
                out.push(RunningIdAdoption {
                    terminal_id: terminal_id.to_string(),
                    session_id: session_id.to_string(),
                    from: from.to_string(),
                    provider: rec.provider.clone(),
                    config_dir: rec.config_dir.clone().unwrap_or_default(),
                    origin: rec.origin.clone().unwrap_or_default(),
                    confirmed: rec.confirmed_at.is_some(),
                });
            }
            None => {
                tracing::debug!(
                    terminal_id = %terminal_id,
                    claude_session = %session_id,
                    "session reconcile: resume adoption skipped — the store changed after this tick's pre-evidence snapshot, or the session's row on a gone pane is not evictable (bound by this process, or a worker's)"
                );
            }
        }
    }
    out
}

/// The `session-bound` tab-stamp payloads for the adoptions that landed. Pure;
/// the caller emits.
///
/// `provider_reported` is `true`: the id comes from the provider's own file for
/// the pane's process, not from the runner's inference, and only that value
/// licenses correcting a tab that already holds an id (the tab holds the
/// startup id the runner predicted).
pub fn adoption_bound_payloads(adoptions: &[RunningIdAdoption]) -> Vec<SessionBoundPayload> {
    adoptions
        .iter()
        .map(|a| SessionBoundPayload {
            terminal_id: a.terminal_id.clone(),
            session_id: a.session_id.clone(),
            provider: a.provider.clone(),
            config_dir: a.config_dir.clone(),
            origin: a.origin.clone(),
            confirmed: a.confirmed,
            provider_reported: true,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::bind_record;
    use super::*;
    use crate::install_effects_producer::record_session_open_into;
    use crate::session::claude_activity::ProviderRowValidity;
    use crate::session::session_lifecycle_store::{ORIGIN_AUTHORITATIVE, UNZONED_ZONE_INDEX};
    use std::path::PathBuf;
    use tempfile::tempdir;

    const ROOT_A: &str = "/home/u/.claude";
    const ROOT_B: &str = "/home/u/.claude-paktis";

    fn live_pty(terminal_id: &str) -> LivePty {
        LivePty {
            terminal_id: terminal_id.to_string(),
            pid: Some(1),
            working_dir: "/repo".to_string(),
            page_id: "page-2".to_string(),
            title: "T".to_string(),
            ai_pid: Some(1),
            ai_start_unix: Some(1_000),
        }
    }

    fn live(terminals: &[&str]) -> Vec<LivePty> {
        terminals.iter().map(|t| live_pty(t)).collect()
    }

    /// An open, CONFIRMED record for `sid` on `terminal_id`, stamped as the
    /// hook-reported process (what a pane's startup row is after its hook).
    fn open_pane_row(store: &SessionLifecycleStore, sid: &str, terminal_id: &str) {
        store.record_open(bind_record(
            &live_pty(terminal_id),
            sid,
            ROOT_A,
            ORIGIN_AUTHORITATIVE,
            true,
            3,
        ));
        store.note_session_start_hook(sid);
    }

    fn valid(terminal_id: &str, sid: &str, dir: &str) -> (String, ProviderRowValidity) {
        (
            terminal_id.to_string(),
            ProviderRowValidity::Valid {
                session_id: sid.to_string(),
                config_dir: PathBuf::from(dir),
            },
        )
    }

    fn store() -> (tempfile::TempDir, SessionLifecycleStore) {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        (dir, store)
    }

    /// One tick: snapshot BEFORE the rows, then the pass.
    fn tick(
        store: &SessionLifecycleStore,
        rows: &ProviderRows,
        argv: &AnchorArgvIds,
        terminals: &[&str],
    ) -> Vec<RunningIdAdoption> {
        // As the tick does: the live set the guard reads is attached AFTER
        // the store read. The pass IN ISOLATION: most tests pin its guards on
        // a single confirmed record, a pane the tick leaves to the
        // confirmed-record re-bind
        // (`a_sole_confirmed_pane_is_left_to_the_rebind`).
        let snapshot = PreEvidenceSnapshot::take(store)
            .with_live_terminals(terminals.iter().map(|t| t.to_string()))
            .with_adoption_in_isolation();
        adopt_running_ids(store, &snapshot, rows, argv, &live(terminals))
    }

    fn ranked(store: &SessionLifecycleStore, terminal_id: &str) -> String {
        store
            .latest_open_on_terminal(terminal_id, "")
            .map(|r| r.claude_session_id)
            .unwrap_or_default()
    }

    /// A row whose run ended (a typed resume moved it, or a terminal-only
    /// restore) and whose SessionStart hook never arrived: the pane's own row
    /// starts the next run, once; a row naming another pane starts nothing.
    /// Mutation check: without `resume_ended_run` the run stays ended.
    #[test]
    fn a_running_session_whose_hook_was_lost_still_gets_its_next_run() {
        let (_d, store) = store();
        open_pane_row(&store, "resume-x", "term-1");
        store.end_run_for_test("resume-x");
        let run = || store.get("resume-x").unwrap().run;
        let first = run().seq;

        assert!(!store.resume_ended_run("resume-x", "term-2"));
        assert!(run().ended);

        let rows = ProviderRows::from_pairs([valid("term-1", "resume-x", ROOT_A)]);
        for _ in 0..2 {
            let adopted = tick(&store, &rows, &AnchorArgvIds::none(), &["term-1"]);
            assert!(adopted.is_empty());
            assert_eq!((run().seq, run().ended), (first + 1, false));
        }
    }

    /// The pass in isolation. In the tick a single confirmed record is the
    /// confirmed-record re-bind's (`a_sole_confirmed_pane_is_left_to_the_rebind`),
    /// which closes P once X's transcript exists; this pins the adoption's own
    /// write on the simplest pane.
    /// The shape: the pane's startup row P is confirmed and stamped,
    /// and its own provider row now names X (an in-tab `/resume`) which has no
    /// record. X is opened, confirmed and stamped on the pane's terminal with
    /// the pane's layout, ranks first, and P stays open beside it.
    #[test]
    fn a_pane_resumed_onto_an_unrecorded_id_adopts_it_and_ranks_it_first() {
        let (_d, store) = store();
        open_pane_row(&store, "resume-p", "term-1");
        let rows = ProviderRows::from_pairs([valid("term-1", "resume-x", ROOT_B)]);

        let adopted = tick(&store, &rows, &AnchorArgvIds::none(), &["term-1"]);

        assert_eq!(
            adopted,
            vec![RunningIdAdoption {
                terminal_id: "term-1".to_string(),
                session_id: "resume-x".to_string(),
                from: "resume-p".to_string(),
                provider: DEFAULT_PROVIDER.to_string(),
                config_dir: ROOT_B.to_string(),
                origin: ORIGIN_AUTHORITATIVE.to_string(),
                confirmed: true,
            }]
        );
        let x = store.get("resume-x").unwrap();
        assert_eq!(x.state, "open");
        assert_eq!(x.terminal_id, "term-1");
        assert_eq!(x.origin.as_deref(), Some(ORIGIN_AUTHORITATIVE));
        assert!(x.confirmed_at.is_some());
        assert!(x.last_session_start_at.is_some(), "stamped");
        assert_eq!(x.config_dir.as_deref(), Some(ROOT_B));
        assert_eq!(x.page_id, "page-2", "the pane's page");
        assert_eq!(x.zone_index, 3, "the pane's zone");
        assert_eq!(store.get("resume-p").unwrap().state, "open");
        assert_eq!(
            ranked(&store, "term-1"),
            "resume-x",
            "the adopted id outranks the pane's startup row"
        );
        let mut open: Vec<String> = store
            .open_records()
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        open.sort();
        assert_eq!(open, vec!["resume-p".to_string(), "resume-x".to_string()]);
    }

    /// The production order on a single-record pane whose record is an
    /// UNCONFIRMED spawn pin: the identity repair's re-key runs first from the
    /// same snapshot and moves the record to the live id; this pass's
    /// compare-and-set then refuses, so nothing is opened beside it and the
    /// pin's id is gone rather than left open.
    #[test]
    fn on_a_single_record_pane_the_rekey_lands_and_the_adoption_writes_nothing() {
        let (_d, store) = store();
        store.record_open(bind_record(
            &live_pty("term-1"),
            "order-p",
            ROOT_A,
            ORIGIN_AUTHORITATIVE,
            false,
            3,
        ));
        let rows = ProviderRows::from_pairs([valid("term-1", "order-x", ROOT_B)]);
        let snapshot = PreEvidenceSnapshot::take(&store);
        let argv = AnchorArgvIds::none();

        let repairs =
            super::super::identity_repair::repair_identities(&store, &snapshot, &rows, &argv);
        let adopted = adopt_running_ids(&store, &snapshot, &rows, &argv, &live(&["term-1"]));

        assert_eq!(repairs.len(), 1);
        assert_eq!(repairs[0].rekeyed_from.as_deref(), Some("order-p"));
        assert!(adopted.is_empty(), "the re-key already moved the pane");
        assert!(store.get("order-p").is_none());
        let open: Vec<String> = store
            .open_records()
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        assert_eq!(open, vec!["order-x".to_string()]);
    }

    /// A single CONFIRMED record whose pane's row names another id (an in-pane
    /// `/clear` or `/resume`) is the confirmed-record re-bind's
    /// (`provider_rung::decide_registry_rebind`, which waits for the
    /// successor's transcript and then closes the old record). Neither the
    /// re-key nor this pass writes it: opening the successor beside the old
    /// record would leave two open rows, which the re-bind's single-record
    /// guard then refuses forever.
    ///
    /// Mutation check: dropping the `is_sole_confirmed_pane` skip in
    /// `plan_adoptions` opens `sole-x` beside `sole-p`.
    #[test]
    fn a_sole_confirmed_pane_is_left_to_the_rebind() {
        let (_d, store) = store();
        open_pane_row(&store, "sole-p", "term-1");
        let rows = ProviderRows::from_pairs([valid("term-1", "sole-x", ROOT_B)]);
        let snapshot =
            PreEvidenceSnapshot::take(&store).with_live_terminals(["term-1".to_string()]);
        let argv = AnchorArgvIds::none();

        let repairs =
            super::super::identity_repair::repair_identities(&store, &snapshot, &rows, &argv);
        let adopted = adopt_running_ids(&store, &snapshot, &rows, &argv, &live(&["term-1"]));

        assert!(
            repairs.iter().all(|r| r.rekeyed_from.is_none()),
            "{repairs:?}"
        );
        assert!(adopted.is_empty(), "{adopted:?}");
        assert!(store.get("sole-x").is_none());
        assert_eq!(ranked(&store, "term-1"), "sole-p");
    }

    /// A sole confirmed pane the re-bind withholds for good: another live
    /// pane runs `claude --resume sole-p` (a fork), and the re-bind's argv
    /// guard refuses while that argv names the OLD id. The adoption's own argv
    /// guard tests only the NEW id, so it takes the pane: X is opened beside P
    /// and ranks first.
    ///
    /// Mutation check: making the sole-confirmed skip unconditional leaves the
    /// pane on `sole-p` while the fork runs.
    #[test]
    fn a_sole_confirmed_pane_forked_by_another_panes_argv_is_adopted() {
        let (_d, store) = store();
        open_pane_row(&store, "fork-p", "term-1");
        let rows = ProviderRows::from_pairs([valid("term-1", "fork-x", ROOT_B)]);
        let snapshot = PreEvidenceSnapshot::take(&store)
            .with_live_terminals(["term-1".to_string(), "term-2".to_string()]);
        let argv = AnchorArgvIds::from_pairs([("term-2", "fork-p")]);

        let adopted = adopt_running_ids(
            &store,
            &snapshot,
            &rows,
            &argv,
            &live(&["term-1", "term-2"]),
        );

        assert_eq!(adopted.len(), 1, "{adopted:?}");
        assert_eq!(adopted[0].session_id, "fork-x");
        assert_eq!(ranked(&store, "term-1"), "fork-x");
        assert_eq!(store.get("fork-p").unwrap().state, "open");
    }

    /// Two open records on one pane (the startup row and a hook-opened one): the
    /// re-key declines (which one the pane
    /// runs is ambiguous to it), and the adoption opens the live id ranked first.
    #[test]
    fn on_a_two_record_pane_the_rekey_declines_and_the_adoption_lands() {
        let (_d, store) = store();
        open_pane_row(&store, "two-p", "term-1");
        // The second row arrives the way production opens one beside the
        // startup row: through the hook writer. A second confirmed
        // `record_open` would supersede the first instead.
        record_session_open_into(&store, &hook_req("term-1", "two-q", ROOT_A), "claude", None);
        assert_eq!(store.open_records().len(), 2, "the premise: two open rows");
        let rows = ProviderRows::from_pairs([valid("term-1", "two-x", ROOT_B)]);
        let snapshot = PreEvidenceSnapshot::take(&store);
        let argv = AnchorArgvIds::none();

        let repairs =
            super::super::identity_repair::repair_identities(&store, &snapshot, &rows, &argv);
        let adopted = adopt_running_ids(&store, &snapshot, &rows, &argv, &live(&["term-1"]));

        assert!(repairs.is_empty());
        assert_eq!(adopted.len(), 1);
        assert_eq!(adopted[0].session_id, "two-x");
        assert_eq!(ranked(&store, "term-1"), "two-x");
    }

    /// X already has a CLOSED record (an earlier run). The adoption reopens it
    /// on this terminal: the provider says it runs there now.
    #[test]
    fn a_closed_record_for_the_adopted_id_is_reopened_on_the_pane() {
        let (_d, store) = store();
        store.record_open(bind_record(
            &live_pty("term-old"),
            "resume-closed-x",
            ROOT_A,
            ORIGIN_AUTHORITATIVE,
            true,
            UNZONED_ZONE_INDEX,
        ));
        store.record_close("resume-closed-x", "exited");
        assert_eq!(store.get("resume-closed-x").unwrap().state, "closed");
        open_pane_row(&store, "resume-p", "term-1");
        let rows = ProviderRows::from_pairs([valid("term-1", "resume-closed-x", ROOT_A)]);

        let adopted = tick(&store, &rows, &AnchorArgvIds::none(), &["term-1"]);

        assert_eq!(adopted.len(), 1, "{adopted:?}");
        let x = store.get("resume-closed-x").unwrap();
        assert_eq!(x.state, "open");
        assert_eq!(x.close_reason, None);
        assert_eq!(x.terminal_id, "term-1");
        assert_eq!(x.page_id, "page-2", "the pane's layout, not the old row's");
        assert_eq!(ranked(&store, "term-1"), "resume-closed-x");
    }

    /// The adopted id's own record names the project folder its transcript
    /// lives under; the pane's startup row may sit elsewhere. The adoption
    /// moves the layout to the pane and leaves the working dir alone.
    #[test]
    fn an_adopted_record_keeps_its_own_working_dir() {
        let (_d, store) = store();
        let mut x = bind_record(
            &live_pty("term-old"),
            "resume-wd-x",
            ROOT_A,
            ORIGIN_AUTHORITATIVE,
            true,
            UNZONED_ZONE_INDEX,
        );
        x.working_dir = Some("/other-worktree".to_string());
        store.record_open(x);
        store.record_close("resume-wd-x", "exited");
        open_pane_row(&store, "resume-p", "term-1");
        let rows = ProviderRows::from_pairs([valid("term-1", "resume-wd-x", ROOT_A)]);

        let adopted = tick(&store, &rows, &AnchorArgvIds::none(), &["term-1"]);

        assert_eq!(adopted.len(), 1, "{adopted:?}");
        let x = store.get("resume-wd-x").unwrap();
        assert_eq!(x.working_dir.as_deref(), Some("/other-worktree"));
        assert_eq!(x.page_id, "page-2", "layout still follows the pane");
    }

    /// X's WORK axis reads `finished`. The adoption reopens its lifecycle row
    /// (the provider runs it) but never clears the finished mark: reviving a
    /// finished session is the coord seam's call, behind its revival guard
    /// (`AiCoordRegistrar::reoffer_finish_to` /
    /// `a_finish_that_precedes_the_ownership_of_the_pane_row_is_not_re_offered`),
    /// which compares the mark with when the pane's row began to be owned.
    #[test]
    fn a_finished_mark_on_the_adopted_id_survives_the_adoption() {
        let (_d, store) = store();
        open_pane_row(&store, "resume-p", "term-1");
        store.record_open(bind_record(
            &live_pty("term-old"),
            "resume-finished-x",
            ROOT_A,
            ORIGIN_AUTHORITATIVE,
            true,
            UNZONED_ZONE_INDEX,
        ));
        store
            .set_finished("resume-finished-x", true, Some("done".to_string()))
            .unwrap();
        store.record_close("resume-finished-x", "exited");
        let stamp = store.get("resume-finished-x").unwrap().finished_at;
        assert!(stamp.is_some());
        let rows = ProviderRows::from_pairs([valid("term-1", "resume-finished-x", ROOT_A)]);

        let adopted = tick(&store, &rows, &AnchorArgvIds::none(), &["term-1"]);

        assert_eq!(adopted.len(), 1, "{adopted:?}");
        let x = store.get("resume-finished-x").unwrap();
        assert_eq!(x.state, "open");
        assert_eq!(x.finished_at, stamp, "the finish mark is untouched");
        assert_eq!(x.finish_reason.as_deref(), Some("done"));
    }

    /// Restore composes the adoption's stamp with the transcript term
    /// (`open_authority_key` ranks confirmed, then `last_session_start_at`,
    /// then transcript, then `last_seen_at`). The adoption stamps `resume-x`
    /// AFTER the pane's startup row `resume-p` was stamped, so even with
    /// `resume-p` touched later (the newer `last_seen_at`) and NO transcript
    /// on disk yet, restore picks the adopted row: a freshly resumed session
    /// never loses its pane to the startup row before it has written a
    /// transcript. Once the transcript exists, restore still picks it.
    /// (Transcript-over-a-newer-blank-sibling, with the stamps tied, is pinned
    /// at store level by
    /// `restore_returns_the_row_that_holds_the_transcript_over_a_newer_blank_sibling`.)
    /// The probe is the real on-disk stat over a temp config dir.
    ///
    /// Mutation: drop the `last_session_start_at` term from
    /// `open_authority_key` -> the first restore assertion reddens (the
    /// touched `resume-p` wins on `last_seen_at`).
    #[test]
    fn restore_prefers_the_adopted_row_over_a_later_touched_startup_row() {
        let (d, store) = store();
        let cfg = d.path().join("claude-cfg");
        store.attach_transcript_probe(std::sync::Arc::new(
            crate::session::reconcile::DiskTranscriptIndex::with_config_dirs(vec![cfg.clone()]),
        ));
        open_pane_row(&store, "resume-p", "term-1");
        // Millisecond stamps: keep the adoption's stamp strictly after P's.
        std::thread::sleep(std::time::Duration::from_millis(5));
        let rows = ProviderRows::from_pairs([valid("term-1", "resume-x", ROOT_B)]);
        tick(&store, &rows, &AnchorArgvIds::none(), &["term-1"]);
        assert_eq!(ranked(&store, "term-1"), "resume-x");

        // The liveness poll touches the pane's startup row after the adoption.
        // `touch` is the poll's own write: a confirmed `record_open` here would
        // retire X as a superseded sibling, which is not what a touch does.
        std::thread::sleep(std::time::Duration::from_millis(5));
        store.touch("resume-p");

        let restored = |store: &SessionLifecycleStore| -> Vec<String> {
            store
                .restorable_records(None, true)
                .into_iter()
                .map(|r| r.claude_session_id)
                .collect()
        };
        let p = store.get("resume-p").unwrap();
        let x = store.get("resume-x").unwrap();
        assert!(p.last_seen_at > x.last_seen_at, "the touch made P newer");
        assert!(
            x.last_session_start_at > p.last_session_start_at,
            "the adoption stamped X after P"
        );
        assert_eq!(
            restored(&store),
            vec!["resume-x".to_string()],
            "no transcript yet: the adoption's newer stamp outranks P's newer last_seen_at"
        );

        let t = crate::terminal::transcript::session_transcript_path(&cfg, "/repo", "resume-x");
        std::fs::create_dir_all(t.parent().unwrap()).unwrap();
        std::fs::write(&t, r#"{"type":"user"}"#).unwrap();
        assert_eq!(
            restored(&store),
            vec!["resume-x".to_string()],
            "with its transcript on disk the adopted row still wins"
        );
        assert_eq!(ranked(&store, "term-1"), "resume-x");
    }

    /// Plan 2026-11-27-in-tab-resume-leaves-the-tab-record-on-its-startup-id,
    /// Phase 3: the whole sequence across a runner restart. The pane starts on
    /// P, an in-tab `/resume` moves its provider row to X, one tick adopts X,
    /// the store compacts (so the snapshot holds both rows and their stamps),
    /// the liveness poll touches P again (a WAL delta over that snapshot), and
    /// the runner stops. A NEW store opened over the same file (snapshot read
    /// plus WAL replay) must restore X; the boot repair must then close P as a
    /// superseded reuse, leave X open, and restore must still name X.
    ///
    /// The startup id sorts ABOVE the resumed id, so the id tiebreak in the
    /// dedupe and the repair works against the expected answer.
    ///
    /// Mutation: skip the adoption tick -> the reloaded store holds only P and
    /// the reload's `get(X)` panics; drop the `last_session_start_at`
    /// term from `open_authority_key` -> the touched P wins and it reddens.
    #[test]
    fn an_adopted_resume_survives_a_restart_and_restores_the_resumed_id() {
        const P: &str = "restart-z-startup";
        const X: &str = "restart-x";
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.json");
        {
            let store = SessionLifecycleStore::open(&path).unwrap();
            open_pane_row(&store, P, "term-1");
            // Millisecond stamps: keep the adoption's stamp strictly after P's.
            std::thread::sleep(std::time::Duration::from_millis(5));
            let rows = ProviderRows::from_pairs([valid("term-1", X, ROOT_B)]);
            let adopted = tick(&store, &rows, &AnchorArgvIds::none(), &["term-1"]);
            assert_eq!(adopted.len(), 1, "{adopted:?}");
            store.compact();
            assert!(path.exists(), "the compaction wrote a snapshot");
            std::thread::sleep(std::time::Duration::from_millis(5));
            store.touch(P);
        }

        let reloaded = SessionLifecycleStore::open(&path).unwrap();
        let restored = |s: &SessionLifecycleStore| -> Vec<String> {
            s.restorable_records(None, true)
                .into_iter()
                .map(|r| r.claude_session_id)
                .collect()
        };
        let p = reloaded.get(P).unwrap();
        let x = reloaded.get(X).unwrap();
        assert!(
            p.last_seen_at > x.last_seen_at,
            "the replayed touch made P newer"
        );
        assert!(x.last_session_start_at > p.last_session_start_at);
        assert_eq!(
            restored(&reloaded),
            vec![X.to_string()],
            "the restart restores the resumed id, not the pane's startup id"
        );
        assert_eq!(x.terminal_id, "term-1");
        assert_eq!(x.page_id, "page-2", "the pane's layout survived the reload");

        assert_eq!(reloaded.repair_terminal_id_collisions(), 1);
        assert_eq!(reloaded.get(X).unwrap().state, "open");
        let p = reloaded.get(P).unwrap();
        assert_eq!(p.state, "closed");
        assert_eq!(
            p.close_reason.as_deref(),
            Some(crate::session::session_lifecycle_store::CLOSE_REASON_SUPERSEDED_TERMINAL_REUSE)
        );
        assert_eq!(restored(&reloaded), vec![X.to_string()]);
    }

    /// Own pane only: a valid row on term-2 is adopted onto term-2 (whose own
    /// ranked row it disagrees with) and says nothing about term-1.
    #[test]
    fn a_valid_row_on_another_terminal_moves_nothing_on_this_one() {
        let (_d, store) = store();
        open_pane_row(&store, "own-p1", "term-1");
        open_pane_row(&store, "own-p2", "term-2");
        let rows = ProviderRows::from_pairs([valid("term-2", "own-x", ROOT_B)]);

        let adopted = tick(&store, &rows, &AnchorArgvIds::none(), &["term-1", "term-2"]);

        assert_eq!(adopted.len(), 1, "{adopted:?}");
        assert_eq!(adopted[0].terminal_id, "term-2");
        assert_eq!(store.get("own-x").unwrap().terminal_id, "term-2");
        assert_eq!(ranked(&store, "term-1"), "own-p1");
        assert_eq!(ranked(&store, "term-2"), "own-x");
    }

    /// A pane the store holds no open row for is not this pass's: nothing is
    /// invented for it.
    #[test]
    fn a_pane_with_no_open_row_is_left_to_the_bind_pass() {
        let (_d, store) = store();
        let rows = ProviderRows::from_pairs([valid("term-1", "norow-x", ROOT_B)]);

        assert!(tick(&store, &rows, &AnchorArgvIds::none(), &["term-1"]).is_empty());
        assert!(store.get("norow-x").is_none());
    }

    /// Overlap: an account migration's settle window has two terminals' valid
    /// rows naming one session. Nothing is written for it, though the first
    /// pane's ranked row disagrees.
    #[test]
    fn two_terminals_naming_one_session_adopt_nothing() {
        let (_d, store) = store();
        open_pane_row(&store, "overlap-p1", "term-1");
        open_pane_row(&store, "overlap-p2", "term-2");
        let rows = ProviderRows::from_pairs([
            valid("term-1", "overlap-x", ROOT_B),
            valid("term-2", "overlap-x", ROOT_A),
        ]);

        assert!(tick(&store, &rows, &AnchorArgvIds::none(), &["term-1", "term-2"]).is_empty());
        assert!(store.get("overlap-x").is_none());
        assert_eq!(ranked(&store, "term-1"), "overlap-p1");
        assert_eq!(ranked(&store, "term-2"), "overlap-p2");
    }

    /// The argv guard: another live pane's claude anchor was started with
    /// `--resume <sid>` though its provider row is not valid yet. Nothing is
    /// adopted for that session. The record's OWN pane naming its startup id in
    /// its argv is the ordinary case and blocks nothing.
    #[test]
    fn another_panes_argv_naming_the_session_blocks_the_adoption_and_its_own_does_not() {
        let (_d, store) = store();
        open_pane_row(&store, "argv-p", "term-1");
        let rows = ProviderRows::from_pairs([
            valid("term-1", "argv-x", ROOT_B),
            ("term-2".to_string(), ProviderRowValidity::Unknown),
        ]);

        let other = AnchorArgvIds::from_pairs([("term-1", "argv-p"), ("term-2", "argv-x")]);
        assert!(tick(&store, &rows, &other, &["term-1", "term-2"]).is_empty());
        assert!(store.get("argv-x").is_none());
        assert_eq!(ranked(&store, "term-1"), "argv-p");

        let own_only = AnchorArgvIds::from_pairs([("term-1", "argv-p")]);
        let adopted = tick(&store, &rows, &own_only, &["term-1", "term-2"]);
        assert_eq!(adopted.len(), 1, "{adopted:?}");
        assert_eq!(ranked(&store, "term-1"), "argv-x");
    }

    /// An argv read that failed is UNKNOWN, not "no other pane": nothing is
    /// written, even where the rows alone call for an adoption.
    #[test]
    fn an_unknown_argv_read_adopts_nothing() {
        let (_d, store) = store();
        open_pane_row(&store, "unk-p", "term-1");
        let rows = ProviderRows::from_pairs([valid("term-1", "unk-x", ROOT_B)]);

        assert!(tick(&store, &rows, &AnchorArgvIds::Unknown, &["term-1"]).is_empty());
        assert!(store.get("unk-x").is_none());
    }

    /// `Stale` (an earlier holder of the pid) and `Unknown` (no usable row)
    /// verdicts say nothing about what the pane runs.
    #[test]
    fn stale_and_unknown_verdicts_adopt_nothing() {
        let (_d, store) = store();
        open_pane_row(&store, "verdict-p1", "term-1");
        open_pane_row(&store, "verdict-p2", "term-2");
        let rows = ProviderRows::from_pairs([
            ("term-1".to_string(), ProviderRowValidity::Stale),
            ("term-2".to_string(), ProviderRowValidity::Unknown),
        ]);

        assert!(tick(&store, &rows, &AnchorArgvIds::none(), &["term-1", "term-2"]).is_empty());
        assert_eq!(ranked(&store, "term-1"), "verdict-p1");
        assert_eq!(ranked(&store, "term-2"), "verdict-p2");
    }

    /// A session open on ANOTHER LIVE terminal is not moved (the account
    /// migration's settle window, before either pane's row is valid twice). The
    /// same session open on a terminal that is no longer live moves.
    #[test]
    fn a_session_open_on_another_live_terminal_is_not_moved() {
        let (_d, store) = store();
        open_pane_row(&store, "live-p", "term-1");
        open_pane_row(&store, "live-x", "term-2");
        let rows = ProviderRows::from_pairs([valid("term-1", "live-x", ROOT_B)]);

        assert!(tick(&store, &rows, &AnchorArgvIds::none(), &["term-1", "term-2"]).is_empty());
        assert_eq!(store.get("live-x").unwrap().terminal_id, "term-2");
        assert_eq!(ranked(&store, "term-1"), "live-p");

        // term-2 is absent from the live set, but THIS process bound live-x
        // there: a live set can miss a pane, so the record is not evicted
        // (`evictable_dead_occupant`, as every other move off a gone pane).
        let adopted = tick(&store, &rows, &AnchorArgvIds::none(), &["term-1"]);
        assert!(adopted.is_empty(), "{adopted:?}");
        assert_eq!(store.get("live-x").unwrap().terminal_id, "term-2");

        // A worker's record is never moved either.
        let mut worker = store.get("live-x").unwrap();
        worker.task_run_id = Some("run-1".to_string());
        store.restore_record_exact(worker);
        store.forget_bound_for_test("live-x");
        assert!(tick(&store, &rows, &AnchorArgvIds::none(), &["term-1"]).is_empty());
        let mut not_worker = store.get("live-x").unwrap();
        not_worker.task_run_id = None;
        store.restore_record_exact(not_worker);

        // A prior-boot leftover on the gone term-2: the row has nowhere else
        // to be, so it moves.
        store.forget_bound_for_test("live-x");
        let adopted = tick(&store, &rows, &AnchorArgvIds::none(), &["term-1"]);
        assert_eq!(adopted.len(), 1, "{adopted:?}");
        assert_eq!(store.get("live-x").unwrap().terminal_id, "term-1");
    }

    /// A snapshot whose live set was never read counts every terminal as live,
    /// so a session open on another terminal is not moved, even where the
    /// tick's own `live` list no longer names that terminal.
    #[test]
    fn an_unread_live_set_never_moves_a_session_open_elsewhere() {
        let (_d, store) = store();
        open_pane_row(&store, "unread-p", "term-1");
        open_pane_row(&store, "unread-x", "term-2");
        let rows = ProviderRows::from_pairs([valid("term-1", "unread-x", ROOT_B)]);

        let snapshot = PreEvidenceSnapshot::take(&store).with_adoption_in_isolation();
        let adopted = adopt_running_ids(
            &store,
            &snapshot,
            &rows,
            &AnchorArgvIds::none(),
            &live(&["term-1"]),
        );
        assert!(adopted.is_empty(), "{adopted:?}");
        assert_eq!(store.get("unread-x").unwrap().terminal_id, "term-2");
    }

    /// An id the restore path refuses (the id is interpolated into a shell
    /// command on restore) is never written, whatever the file said.
    #[test]
    fn an_id_the_restore_path_refuses_is_not_adopted() {
        let (_d, store) = store();
        open_pane_row(&store, "charset-p", "term-1");
        let rows = ProviderRows::from_pairs([valid("term-1", "x; rm -rf ~", ROOT_B)]);

        assert!(tick(&store, &rows, &AnchorArgvIds::none(), &["term-1"]).is_empty());
        assert_eq!(ranked(&store, "term-1"), "charset-p");
        assert_eq!(store.open_records().len(), 1);
    }

    fn hook_req(terminal_id: &str, sid: &str, dir: &str) -> SessionOpenRequest {
        SessionOpenRequest {
            terminal_id: terminal_id.to_string(),
            session_id: sid.to_string(),
            source: Some("resume".to_string()),
            provider: None,
            config_dir: Some(dir.to_string()),
            cwd: None,
            resume_id: None,
            argv: None,
        }
    }

    /// Compare-and-set: the pass decided from the snapshot, and the hook wrote
    /// a session onto the terminal before the pass wrote. The hook's row stays
    /// ranked first with its own values and the pass writes nothing; the next
    /// tick, deciding from fresh evidence, is then a no-op when the provider row
    /// agrees with the hook.
    #[test]
    fn a_hook_write_after_the_snapshot_wins_over_the_pass() {
        let (_d, store) = store();
        open_pane_row(&store, "race-p", "term-1");
        let snapshot = PreEvidenceSnapshot::take(&store).with_adoption_in_isolation();

        // Between the snapshot and the write, the hook reports ANOTHER id.
        record_session_open_into(
            &store,
            &hook_req("term-1", "race-hook", ROOT_A),
            "claude",
            None,
        );
        let rows = ProviderRows::from_pairs([valid("term-1", "race-x", ROOT_B)]);
        let adopted = adopt_running_ids(
            &store,
            &snapshot,
            &rows,
            &AnchorArgvIds::none(),
            &live(&["term-1"]),
        );

        assert!(adopted.is_empty(), "{adopted:?}");
        assert!(store.get("race-x").is_none());
        assert_eq!(ranked(&store, "term-1"), "race-hook");
        assert_eq!(
            store.get("race-hook").unwrap().config_dir.as_deref(),
            Some(ROOT_A),
            "the hook's value is kept"
        );

        // The hook reporting the SAME id the row names, with its own account:
        // the hook's account is kept, and the next tick has nothing to do.
        let (_d2, store2) = self::store();
        open_pane_row(&store2, "race-p", "term-1");
        let snapshot = PreEvidenceSnapshot::take(&store2).with_adoption_in_isolation();
        record_session_open_into(
            &store2,
            &hook_req("term-1", "race-x", ROOT_A),
            "claude",
            None,
        );
        let adopted = adopt_running_ids(
            &store2,
            &snapshot,
            &rows,
            &AnchorArgvIds::none(),
            &live(&["term-1"]),
        );
        assert!(adopted.is_empty(), "{adopted:?}");
        assert_eq!(
            store2.get("race-x").unwrap().config_dir.as_deref(),
            Some(ROOT_A)
        );
        assert!(tick(&store2, &rows, &AnchorArgvIds::none(), &["term-1"]).is_empty());
    }

    /// A second tick over the same evidence writes nothing: no re-stamp, no new
    /// row, no emitted payload.
    #[test]
    fn a_second_tick_over_the_same_evidence_is_a_no_op() {
        let (_d, store) = store();
        open_pane_row(&store, "twice-p", "term-1");
        let rows = ProviderRows::from_pairs([valid("term-1", "twice-x", ROOT_B)]);

        assert_eq!(
            tick(&store, &rows, &AnchorArgvIds::none(), &["term-1"]).len(),
            1
        );
        let first = store.get("twice-x").unwrap();

        assert!(tick(&store, &rows, &AnchorArgvIds::none(), &["term-1"]).is_empty());
        let second = store.get("twice-x").unwrap();
        assert_eq!(first.last_session_start_at, second.last_session_start_at);
        assert_eq!(first.last_seen_at, second.last_seen_at);
        assert_eq!(store.open_records().len(), 2);
    }

    /// The adoption's tab-stamp payload is provider-reported: the one value that
    /// lets the frontend replace the startup id a tab already holds.
    #[test]
    fn an_adoption_becomes_a_provider_reported_session_bound_payload() {
        let payloads = adoption_bound_payloads(&[RunningIdAdoption {
            terminal_id: "term-1".to_string(),
            session_id: "pay-x".to_string(),
            from: "pay-p".to_string(),
            provider: "codex".to_string(),
            config_dir: ROOT_B.to_string(),
            origin: ORIGIN_AUTHORITATIVE.to_string(),
            confirmed: true,
        }]);
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0].terminal_id, "term-1");
        assert_eq!(payloads[0].session_id, "pay-x");
        assert_eq!(payloads[0].config_dir, ROOT_B);
        assert_eq!(payloads[0].provider, "codex");
        assert!(payloads[0].confirmed);
        assert!(payloads[0].provider_reported);
        let wire = serde_json::to_value(&payloads[0]).unwrap();
        assert_eq!(wire["providerReported"], serde_json::json!(true));
        assert_eq!(wire["sessionId"], serde_json::json!("pay-x"));
    }
}
