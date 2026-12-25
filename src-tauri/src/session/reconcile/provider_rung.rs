//! The provider-registry rung of the session binder, and the re-bind of a
//! CONFIRMED record (plan
//! `2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions`,
//! Phase 4).
//!
//! Claude Code writes `<config>/sessions/<pid>.json` naming the session id the
//! process is running RIGHT NOW — it follows an in-pane `/clear` or `/resume`,
//! which neither the argv (rung 2) nor a start-anchored transcript correlation
//! (rung 3) can see. On 2026-10-20 rung 3 bound pane `314176b7` to `0c4e3025`
//! because that transcript's first event postdated every pane in the cwd;
//! the provider's registry named pid 46416 in pane `601a25ac` all along.
//!
//! A registry row is evidence only when it passes the ONE validity rule,
//! [`registry_row_validity`] (pid is a countable live claude AND `procStart`
//! is that pid's creation time). A stale/reused-pid row never binds; a row
//! with no `procStart` is UNKNOWN and the binder falls back to rung 3.
//!
//! Two pure decisions live here, composed by `reconcile.rs`:
//! - [`decide_provider_rung`] — the FIRST bind of an unconfirmed pane (called
//!   from `decide_bind_for_live_pty` between rungs 2 and 3);
//! - [`decide_registry_rebind`] — the re-bind of a CONFIRMED record whose
//!   pane's valid row names a different id. It runs in the UNGUARDED
//!   `refresh_titles_pass`, because the bind pass is skipped entirely once
//!   every live pane is confirmed.
//!
//! ## One owner for "this pane now runs another id"
//!
//! Main's identity repair ([`super::identity_repair`]) also answers a pane
//! whose valid row names an id its record is not keyed by — by RE-KEYING the
//! record, which moves everything it carries onto the new id. The two split
//! the situation by whether the record's id ever ran, and never overlap:
//!
//! - an UNCONFIRMED record (a spawn pin that never ran) is the repair's to
//!   re-key: the pane's work just has another id;
//! - a CONFIRMED record's id did run, so the new id is a SUCCESSOR (an in-pane
//!   `/clear` or `/resume`). The re-bind here owns it: it waits for the
//!   successor's transcript, then opens a FRESH record
//!   ([`SessionLifecycleStore::open_successor_if_unchanged`]) and closes the
//!   old one, so the old session's finish, handle, task run and gate binding
//!   stay its own instead of making the new one read finished. The repair's
//!   `plan_rekeys` skips confirmed records, and the store's re-key refuses
//!   one under its lock.
//!
//! The re-bind keeps the re-key's guards: exactly one open record on the pane,
//! a successor id that keys no open record on a live (or unknown) pane
//! elsewhere (the occupied guard), no OTHER live pane whose argv names either
//! id (the argv guard; an unreadable argv table re-binds nothing), and a
//! compare-and-set write.
//!
//! It also keeps the re-key's dead-pane arm: a successor id whose open record
//! sits on a terminal absent from the live set (after a runner
//! restart, a prior-boot record held open on its gone pane for the lazy boot
//! restore, while the operator `/resume`d the session in a live, confirmed
//! pane) is not an occupant to protect. The re-bind EVICTS that record in the
//! same write that opens the successor
//! ([`PlannedRebind::dead_occupant_terminal`]); the successor inherits only its
//! session-scoped fields. Without the arm neither owner re-bound that pane:
//! the repair skips the confirmed record, and the occupied guard refused the
//! successor. An unread live set (`None`) evicts nothing, and the store
//! evicts only a record the prior process left that is not a worker's
//! (`evictable_dead_occupant`).
//!
//! Both withhold a pane [`binder_exclusion`] names (2026-10-23 review fix 1):
//! one whose valid row names an id another live pane's valid row also names
//! (a fork — binding either pane would be a coin toss), and either side of an
//! account-migration hand-off ([`HandoffExclusions`], shared with the
//! duplicate-host detector). A valid row that DISAGREES with the launch argv
//! wins over it (fix 6, in `decide_bind_for_live_pty`).

use std::collections::{HashMap, HashSet};

use super::identity_repair::{is_gone_terminal, note_occupied, AnchorArgvIds};
use super::{
    bind_record, BindOrigin, LivePty, ProviderSessionIndex, ProviderSessionMeta, ReconcileAction,
    TranscriptCandidate,
};
use crate::process_capture::process_tree::ProcessSnapshot;
use crate::session::claude_session_registry::{registry_row_validity, RowValidity};
use crate::session::duplicate_hosts::HandoffExclusions;
use crate::session::session_lifecycle_store::{
    SessionLifecycleStore, SuccessorOutcome, TerminalSessionRecord, ORIGIN_AUTHORITATIVE,
};

/// A provider-registry row for a live claude pid that passed
/// [`registry_row_validity`] against the pass's snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidProviderRow {
    pub session_id: String,
    /// The account config dir the row was found under (empty when unknown).
    pub config_dir: String,
}

/// Pick the VALID row for `pid` among every registry file naming it (a reused
/// pid can have a stale file in one account and its own in another — the
/// 2026-10-21 pid-38920 case). `None` when no row is valid: no row, only
/// stale rows, or only UNKNOWN-validity rows (older CLI) — the binder then
/// falls back to rung 3, and a re-bind is not attempted.
pub fn valid_provider_row(
    pid: u32,
    metas: &[ProviderSessionMeta],
    snapshot: &ProcessSnapshot,
) -> Option<ValidProviderRow> {
    let mut valid = metas.iter().filter(|m| {
        registry_row_validity(
            pid,
            m.proc_start.as_deref(),
            m.pid_domain.as_deref(),
            snapshot,
        ) == RowValidity::Valid
    });
    let first = valid.next()?;
    // Two VALID rows naming different ids for one live process cannot both be
    // true; refuse to choose.
    if valid.any(|m| m.session_id != first.session_id) {
        return None;
    }
    Some(ValidProviderRow {
        session_id: first.session_id.clone(),
        config_dir: first.config_dir.clone().unwrap_or_default(),
    })
}

/// The valid provider row for each live PTY's claude anchor (`ai_pid`), keyed
/// by that pid. Only PTYs in `ptys` are read.
pub fn valid_rows_for_ptys<'a, N: ProviderSessionIndex>(
    ptys: impl IntoIterator<Item = &'a LivePty>,
    index: &N,
    snapshot: &ProcessSnapshot,
) -> HashMap<u32, ValidProviderRow> {
    ptys.into_iter()
        .filter_map(|p| p.ai_pid)
        .filter_map(|pid| {
            valid_provider_row(pid, &index.metas_for_pid(pid), snapshot).map(|r| (pid, r))
        })
        .collect()
}

/// Session ids that the VALID provider rows of TWO OR MORE live panes name — a
/// forked conversation (the 2026-10-21 `0c4e3025` shape). The binder binds
/// neither pane to such an id and re-binds neither (2026-10-23 review fix 1):
/// whichever it picked, the other pane would be the one running it too.
pub fn forked_session_ids<'a>(
    live: impl IntoIterator<Item = &'a LivePty>,
    rows: &HashMap<u32, ValidProviderRow>,
) -> HashSet<String> {
    let mut panes: HashMap<&str, HashSet<&str>> = HashMap::new();
    for pty in live {
        if let Some(row) = pty.ai_pid.and_then(|pid| rows.get(&pid)) {
            panes
                .entry(row.session_id.as_str())
                .or_default()
                .insert(pty.terminal_id.as_str());
        }
    }
    panes
        .into_iter()
        .filter(|(_, terminals)| terminals.len() >= 2)
        .map(|(sid, _)| sid.to_string())
        .collect()
}

/// Pure: why the binder must leave `terminal_id` alone this pass, if it must.
///
/// - its valid row names a FORKED id ([`forked_session_ids`]);
/// - the terminal is one side of a migration hand-off — superseded by the
///   store, or respawned by a migration whose hand-off is still held (the
///   whole liveness proof) or inside its tail window after that
///   ([`HandoffExclusions`]);
/// - its valid row names a session the migration just respawned elsewhere.
///
/// The migration retires the old pane itself; binding or re-binding either
/// side meanwhile would write a second open record for one conversation.
pub fn binder_exclusion(
    terminal_id: &str,
    row: Option<&ValidProviderRow>,
    forked: &HashSet<String>,
    exclusions: &HandoffExclusions,
) -> Option<&'static str> {
    if row.is_some_and(|r| forked.contains(&r.session_id)) {
        return Some("its provider row names a session another live pane also runs");
    }
    if exclusions.terminals.contains(terminal_id) {
        return Some("the pane is one side of an account-migration hand-off");
    }
    if row.is_some_and(|r| exclusions.sessions.contains(&r.session_id)) {
        return Some("its provider row names a session an account migration just respawned");
    }
    None
}

/// RUNG 2½ — the provider's live registry names the id the pane's claude is
/// running under. Same evidence grade as a typed `--session-id`: bind
/// `Authoritative`, confirmed iff a transcript for that id is among the cwd's
/// candidates. The config dir is the candidate's when confirmed, else the
/// registry row's own account.
pub fn decide_provider_rung(
    pty: &LivePty,
    row: &ValidProviderRow,
    candidates: &[TranscriptCandidate],
) -> ReconcileAction {
    let matching = candidates.iter().find(|c| c.session_id == row.session_id);
    ReconcileAction::Bind {
        terminal_id: pty.terminal_id.clone(),
        session_id: row.session_id.clone(),
        config_dir: matching
            .map(|c| c.config_dir.clone())
            .unwrap_or_else(|| row.config_dir.clone()),
        origin: BindOrigin::Authoritative,
        confirmed: matching.is_some(),
    }
}

/// A confirmed record the provider says is now running a different id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryRebind {
    pub terminal_id: String,
    pub from_session_id: String,
    pub to_session_id: String,
    pub config_dir: String,
}

/// Pure: the id-mismatch arm `decide_title_refresh` used to drop silently.
/// `Some` iff the record is CONFIRMED (an unconfirmed one is the bind pass's
/// to settle) and the pane's VALID provider row names a different id.
pub fn decide_registry_rebind(
    rec: &TerminalSessionRecord,
    row: Option<&ValidProviderRow>,
) -> Option<RegistryRebind> {
    let row = row?;
    if rec.confirmed_at.is_none() || row.session_id == rec.claude_session_id {
        return None;
    }
    Some(RegistryRebind {
        terminal_id: rec.terminal_id.clone(),
        from_session_id: rec.claude_session_id.clone(),
        to_session_id: row.session_id.clone(),
        config_dir: row.config_dir.clone(),
    })
}

/// (terminal, to-id) pairs whose deferred re-bind was already logged at info,
/// so a pane waiting for its new transcript is reported once, not every tick.
fn deferred_logged() -> &'static std::sync::Mutex<HashSet<(String, String)>> {
    static CELL: std::sync::OnceLock<std::sync::Mutex<HashSet<(String, String)>>> =
        std::sync::OnceLock::new();
    CELL.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

/// One re-bind [`plan_registry_rebinds`] decided on, still to be gated on
/// the new id's transcript existing.
#[derive(Debug, Clone)]
pub struct PlannedRebind {
    pub pty: LivePty,
    pub ai_pid: u32,
    pub zone_index: i32,
    pub rebind: RegistryRebind,
    /// The gone pane an open record already keyed by the successor id sits on,
    /// which the re-bind evicts; `None` when no open record is keyed by it.
    pub dead_occupant_terminal: Option<String>,
}

/// The decision half of [`rebind_confirmed_from_registry`]: every live PTY
/// with a confirmed record whose pane's valid row names a different id
/// ([`decide_registry_rebind`]) and that no [`binder_exclusion`] withholds,
/// where that record is the ONLY open record on the pane and no open record
/// on a live (or unknown) terminal is already keyed by the new id (the
/// identity repair's single-record and occupied guards, logged once per pair
/// like the repair's). An open record keyed by the new id on a terminal
/// `read_live_terminals` positively omits ([`is_gone_terminal`]) does not
/// refuse: the re-bind is planned to evict it
/// ([`PlannedRebind::dead_occupant_terminal`]). Reads no files and writes
/// nothing, so a caller on the async runtime can probe the transcripts and
/// the argv off it before [`apply_registry_rebinds`].
///
/// `read_live_terminals` returns the live terminal ids
/// (`TerminalManager::rebind_live_terminal_ids`: open, in-flight and
/// boot-sweep holder panes), or `None` when they are not known (then every
/// terminal counts as live and an occupied successor id is refused, exactly
/// as before the dead-pane arm). It is called AFTER the store is read — the
/// order `PreEvidenceSnapshot::with_live_terminals` keeps — so a pane that
/// was open, being built or held by the boot sweep when the store was read is
/// in the set. A record on a terminal none of those name (a Phase-2 worker's,
/// keyed by its task run) can still look gone here; the store's
/// `evictable_dead_occupant` refuses those, and any record this process
/// bound to a terminal or matched by id, under its lock.
///
/// Also forgets deferred-re-bind log entries for terminals that are no
/// longer live, so that set does not grow for the runner's lifetime.
pub fn plan_registry_rebinds<N>(
    store: &SessionLifecycleStore,
    live: &[LivePty],
    index: &N,
    snapshot: &ProcessSnapshot,
    exclusions: &HandoffExclusions,
    read_live_terminals: impl FnOnce() -> Option<HashSet<String>>,
) -> Vec<PlannedRebind>
where
    N: ProviderSessionIndex,
{
    prune_deferred_logged(live);
    let rows = valid_rows_for_ptys(live.iter(), index, snapshot);
    let forked = forked_session_ids(live.iter(), &rows);
    let open = store.open_records();
    let live_terminals = read_live_terminals();
    let mut open_on_terminal: HashMap<&str, usize> = HashMap::new();
    let mut terminal_of_open: HashMap<&str, &str> = HashMap::new();
    for r in &open {
        *open_on_terminal.entry(r.terminal_id.as_str()).or_default() += 1;
        terminal_of_open.insert(r.claude_session_id.as_str(), r.terminal_id.as_str());
    }
    let mut out = Vec::new();
    for pty in live {
        let Some(ai_pid) = pty.ai_pid else { continue };
        let Some(rec) = store.find_open_by_terminal(&pty.terminal_id) else {
            continue;
        };
        if rec.confirmed_at.is_none() {
            continue; // the bind pass owns unconfirmed records
        }
        let row = rows.get(&ai_pid);
        let Some(rb) = decide_registry_rebind(&rec, row) else {
            continue;
        };
        if let Some(why) = binder_exclusion(&pty.terminal_id, row, &forked, exclusions) {
            tracing::debug!(
                terminal_id = %rb.terminal_id,
                record_session = %rb.from_session_id,
                provider_session = %rb.to_session_id,
                why,
                "session binder: confirmed-record re-bind withheld"
            );
            continue;
        }
        if open_on_terminal
            .get(pty.terminal_id.as_str())
            .is_some_and(|n| *n > 1)
        {
            tracing::debug!(
                terminal_id = %rb.terminal_id,
                record_session = %rb.from_session_id,
                provider_session = %rb.to_session_id,
                "session binder: confirmed-record re-bind withheld — two open records on the pane, so which one it ran is unknown"
            );
            continue;
        }
        let dead_occupant_terminal = match terminal_of_open.get(rb.to_session_id.as_str()) {
            None => None,
            Some(other_terminal) if is_gone_terminal(live_terminals.as_ref(), other_terminal) => {
                Some((*other_terminal).to_string())
            }
            Some(other_terminal) => {
                note_occupied(&rb.from_session_id, &rb.to_session_id, other_terminal);
                continue; // the occupied guard
            }
        };
        out.push(PlannedRebind {
            pty: pty.clone(),
            ai_pid,
            zone_index: rec.zone_index,
            rebind: rb,
            dead_occupant_terminal,
        });
    }
    out
}

/// Drop deferred-log entries whose terminal is not in `live`.
fn prune_deferred_logged(live: &[LivePty]) {
    if let Ok(mut set) = deferred_logged().lock() {
        retain_live_terminals(&mut set, live);
    }
}

/// Pure: keep only the `(terminal, sid)` entries whose terminal is in `live`.
fn retain_live_terminals(set: &mut HashSet<(String, String)>, live: &[LivePty]) {
    set.retain(|(terminal, _)| live.iter().any(|p| &p.terminal_id == terminal));
}

/// The write half of [`rebind_confirmed_from_registry`]: each planned re-bind
/// paired with whether a transcript for the NEW id exists. With one, a FRESH
/// confirmed record for the new id is opened and the old one closed in the
/// same write ([`SessionLifecycleStore::open_successor_if_unchanged`]).
/// Without one yet (a `/clear` before the first prompt) it is deferred to a
/// later tick and logged once. Returns the `Bind` actions written, for the
/// `session-bound` event.
///
/// `argv` is the claude anchor argv of every live pane, read after the plan:
/// a re-bind is withheld while ANOTHER pane's argv names either id (an
/// account migration's new pane may run `--resume <id>` before its provider
/// row is written), and every re-bind is withheld when the argv read failed
/// ([`AnchorArgvIds::Unknown`]) — the identity repair's argv guard.
///
/// The plan was made before the caller's transcript probe, which awaits, so
/// each re-bind is RE-CHECKED against the store as of `now_ms` first
/// ([`rebind_still_applies`]): one whose record moved on, or whose pane or
/// session became part of a migration hand-off meanwhile, is skipped
/// (round-13 review S3). The record half of that re-check is repeated under
/// the store's lock by the write itself, so a record that moved between the
/// two is never overwritten; the hand-off half is still check-then-write, so a
/// hand-off can land in that gap (round-14 review S2): the window is
/// NARROWED, not closed. The successor-id half (the occupied guard and the
/// dead-pane eviction) is checked ONLY under the store's lock: the write
/// admits an open record under the successor id solely when it still sits on
/// the planned dead terminal, and answers `Occupied` (logged like the plan's
/// refusal) for one that moved or appeared meanwhile.
pub fn apply_registry_rebinds(
    store: &SessionLifecycleStore,
    planned: Vec<(PlannedRebind, bool)>,
    argv: &AnchorArgvIds,
    now_ms: i64,
) -> Vec<ReconcileAction> {
    let exclusions = if planned.is_empty() {
        HandoffExclusions::default()
    } else {
        HandoffExclusions::current(store, now_ms)
    };
    let mut out = Vec::new();
    for (p, transcript_exists) in planned {
        let PlannedRebind {
            pty,
            ai_pid,
            zone_index,
            rebind: rb,
            dead_occupant_terminal,
        } = p;
        if let Err(why) = rebind_still_applies(store, &rb, &exclusions) {
            tracing::debug!(
                terminal_id = %rb.terminal_id,
                record_session = %rb.from_session_id,
                provider_session = %rb.to_session_id,
                why,
                "session binder: planned re-bind dropped — the store changed while its transcript was probed"
            );
            continue;
        }
        if let Some(why) = argv_withholds(&rb, argv) {
            tracing::debug!(
                terminal_id = %rb.terminal_id,
                record_session = %rb.from_session_id,
                provider_session = %rb.to_session_id,
                why,
                "session binder: confirmed-record re-bind withheld"
            );
            continue;
        }
        if !transcript_exists {
            let first = deferred_logged()
                .lock()
                .map(|mut s| s.insert((rb.terminal_id.clone(), rb.to_session_id.clone())))
                .unwrap_or(false);
            if first {
                tracing::info!(
                    terminal_id = %rb.terminal_id,
                    record_session = %rb.from_session_id,
                    provider_session = %rb.to_session_id,
                    pid = ai_pid,
                    "session binder: the provider's live registry names a different session than the confirmed record — re-bind deferred until its transcript exists"
                );
            }
            continue;
        }
        // The user's "Hands off" goes to the new id before that id has a
        // record. An id with a record already is a `/resume` into a session of
        // its own, which keeps its own answer.
        if store.get(&rb.to_session_id).is_none()
            && !crate::session::session_org_store::carry_exemption_here(
                &rb.from_session_id,
                &rb.to_session_id,
            )
        {
            continue;
        }
        let successor = bind_record(
            &pty,
            &rb.to_session_id,
            &rb.config_dir,
            ORIGIN_AUTHORITATIVE,
            true,
            zone_index,
        );
        match store.open_successor_if_unchanged(
            &rb.from_session_id,
            successor,
            dead_occupant_terminal.as_deref(),
        ) {
            SuccessorOutcome::Opened(_) => {}
            SuccessorOutcome::Occupied => {
                let holder = store
                    .get(&rb.to_session_id)
                    .map(|r| r.terminal_id)
                    .unwrap_or_default();
                note_occupied(&rb.from_session_id, &rb.to_session_id, &holder);
                continue;
            }
            SuccessorOutcome::Stale => {
                tracing::debug!(
                    terminal_id = %rb.terminal_id,
                    record_session = %rb.from_session_id,
                    provider_session = %rb.to_session_id,
                    "session binder: re-bind skipped — the pane's record changed before the write"
                );
                continue;
            }
            SuccessorOutcome::Unavailable => continue,
        }
        // Launch-failure liveness is keyed by id and observes the PROCESS,
        // which a `/clear` does not change: the old id's observed stamp moves
        // to the new one, as the identity repair's re-key moves it.
        crate::terminal::launch_failure::registry()
            .carry_alive(&rb.from_session_id, &rb.to_session_id);
        tracing::info!(
            terminal_id = %rb.terminal_id,
            from_session = %rb.from_session_id,
            to_session = %rb.to_session_id,
            pid = ai_pid,
            evicted_from_dead_terminal = dead_occupant_terminal.as_deref().unwrap_or(""),
            "session binder: re-bound a confirmed record from the provider's live registry"
        );
        out.push(ReconcileAction::Bind {
            terminal_id: rb.terminal_id,
            session_id: rb.to_session_id,
            config_dir: rb.config_dir,
            origin: BindOrigin::Authoritative,
            confirmed: true,
        });
    }
    out
}

/// Pure: why the argv of the live panes withholds `rb`, if it does — another
/// pane's anchor argv names the record's id or the new one, or the argv read
/// failed. The re-bound pane's own argv is the ordinary case (a restored pane
/// runs `--resume <old id>`) and withholds nothing.
fn argv_withholds(rb: &RegistryRebind, argv: &AnchorArgvIds) -> Option<&'static str> {
    match argv {
        AnchorArgvIds::Unknown => Some("the anchors' command lines could not be read"),
        AnchorArgvIds::Known(ids) => ids
            .iter()
            .any(|(terminal, sid)| {
                terminal != &rb.terminal_id
                    && (sid == &rb.from_session_id || sid == &rb.to_session_id)
            })
            .then_some("another live pane's argv names one of the two sessions"),
    }
}

/// Whether a planned re-bind still holds against the store NOW: the pane's open
/// record is still the confirmed `rb.from_session_id` the plan saw, and
/// [`binder_exclusion`] (over freshly read `exclusions`) still names nothing.
/// The fork test is the plan's: it reads the process table, which this
/// re-check does not re-read. The successor id's own record (the occupied
/// guard, and the dead-pane eviction's "still on the dead terminal") is not
/// re-checked here: the store re-checks it under its lock in the write
/// ([`SessionLifecycleStore::open_successor_if_unchanged`]).
fn rebind_still_applies(
    store: &SessionLifecycleStore,
    rb: &RegistryRebind,
    exclusions: &HandoffExclusions,
) -> Result<(), &'static str> {
    let unchanged = store
        .find_open_by_terminal(&rb.terminal_id)
        .is_some_and(|r| r.claude_session_id == rb.from_session_id && r.confirmed_at.is_some());
    if !unchanged {
        return Err("the pane's record no longer names the session the plan re-binds from");
    }
    let row = ValidProviderRow {
        session_id: rb.to_session_id.clone(),
        config_dir: rb.config_dir.clone(),
    };
    match binder_exclusion(&rb.terminal_id, Some(&row), &HashSet::new(), exclusions) {
        Some(why) => Err(why),
        None => Ok(()),
    }
}

/// Apply [`decide_registry_rebind`] to every live PTY with a confirmed record:
/// [`plan_registry_rebinds`], then [`apply_registry_rebinds`] gated on
/// `transcript_exists(config_dir, working_dir, sid)` for the NEW id and on
/// `argv`. The synchronous composition, for callers already off the async
/// runtime (and the tests); `refresh_titles_pass` probes on the blocking pool
/// and reads the argv itself instead.
///
/// `live_terminals` is the live terminal ids, `None` when
/// unknown ([`plan_registry_rebinds`]' `read_live_terminals`). A caller passing
/// `Some` must have read it after any record it could hold was opened; the
/// async pass instead hands the plan a reader it calls after its store read.
///
/// A pane [`binder_exclusion`] names (forked id, migration hand-off) is never
/// re-bound.
#[allow(clippy::too_many_arguments)]
pub fn rebind_confirmed_from_registry<N, F>(
    store: &SessionLifecycleStore,
    live: &[LivePty],
    index: &N,
    snapshot: &ProcessSnapshot,
    exclusions: &HandoffExclusions,
    live_terminals: Option<&HashSet<String>>,
    argv: &AnchorArgvIds,
    transcript_exists: F,
) -> Vec<ReconcileAction>
where
    N: ProviderSessionIndex,
    F: Fn(&str, &str, &str) -> bool,
{
    let planned = plan_registry_rebinds(store, live, index, snapshot, exclusions, || {
        live_terminals.cloned()
    })
    .into_iter()
    .map(|p| {
        let found = transcript_exists(
            &p.rebind.config_dir,
            &p.pty.working_dir,
            &p.rebind.to_session_id,
        );
        (p, found)
    })
    .collect();
    apply_registry_rebinds(store, planned, argv, chrono::Utc::now().timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::super::run_reconcile_with_provider;
    use super::super::tests::*;
    use super::*;
    use tempfile::tempdir;

    /// FILETIME the fixtures' claudes were created at (CIM, µs-truncated).
    const FT: u64 = 134_369_000_000_000_000;

    fn snap(claudes: &[u32]) -> ProcessSnapshot {
        let mut s = ProcessSnapshot::default();
        s.stale = false; // a filled fixture is a fresh read (`Default` is UNKNOWN)
        s.names.insert(1, "System".into());
        for pid in claudes {
            s.names.insert(*pid, "claude.exe".into());
            s.creation_filetimes.insert(*pid, FT);
            s.creation_times.insert(*pid, 1_000);
        }
        s
    }

    fn meta_row(sid: &str, cfg: &str, proc_start: Option<u64>) -> ProviderSessionMeta {
        ProviderSessionMeta {
            session_id: sid.into(),
            name: None,
            proc_start: proc_start.map(|t| t.to_string()),
            pid_domain: Some("win32:spaceship".into()),
            config_dir: Some(cfg.into()),
        }
    }

    struct Rows(HashMap<u32, Vec<ProviderSessionMeta>>);
    impl ProviderSessionIndex for Rows {
        fn meta_for_pid(&self, pid: u32) -> Option<ProviderSessionMeta> {
            self.0.get(&pid).and_then(|v| v.first().cloned())
        }
        fn metas_for_pid(&self, pid: u32) -> Vec<ProviderSessionMeta> {
            self.0.get(&pid).cloned().unwrap_or_default()
        }
    }

    fn confirmed(id: &str, terminal: &str) -> TerminalSessionRecord {
        TerminalSessionRecord {
            confirmed_at: Some(1),
            ..title_rec(id, terminal, Some("t"))
        }
    }

    /// THE incident (2026-10-20): panes P1 and P2 in one cwd, both claudes
    /// started BEFORE the transcript's first event, and the provider registry
    /// names P2's pid. The pass must bind P2 — not P1, whichever is visited
    /// first.
    ///
    /// Mutation check: deleting the claimed-id seed from the provider rows in
    /// `run_reconcile_with_provider` makes P1 (visited first) bind `0c4e3025`
    /// via rung 3 — the `p1` assertion fails. Deleting the rung call in
    /// `decide_bind_for_live_pty` fails the `p2` assertion.
    #[test]
    fn incident_two_panes_one_cwd_binds_the_pane_the_registry_names() {
        for p2_first in [false, true] {
            let dir = tempdir().unwrap();
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            let p1 = pty_anchored("314176b7", 51000, 900, "D:/qontinui-root");
            let p2 = pty_anchored("601a25ac", 46416, 800, "D:/qontinui-root");
            let live = if p2_first { vec![p2, p1] } else { vec![p1, p2] };
            let snapshot = snap(&[51000, 46416]);
            let mut by_wd = HashMap::new();
            by_wd.insert(
                "D:/qontinui-root".to_string(),
                vec![cand("0c4e3025", "C:/claude/.claude-tiohorst", Some(1_000))],
            );
            let index = FakeIndex {
                by_wd,
                existing_ids: ["0c4e3025".to_string()].into_iter().collect(),
            };
            let rows = valid_rows_for_ptys(
                live.iter(),
                &Rows(
                    [(
                        46416,
                        vec![meta_row(
                            "0c4e3025",
                            "C:/claude/.claude-tiohorst",
                            Some(FT + 8),
                        )],
                    )]
                    .into_iter()
                    .collect(),
                ),
                &snapshot,
            );

            let actions = run_reconcile_with_provider(
                &store,
                &live,
                &snapshot,
                &index,
                &no_cmdlines(),
                &rows,
                &none(),
            );

            assert!(
                actions.contains(&ReconcileAction::Bind {
                    terminal_id: "601a25ac".into(),
                    session_id: "0c4e3025".into(),
                    config_dir: "C:/claude/.claude-tiohorst".into(),
                    origin: BindOrigin::Authoritative,
                    confirmed: true,
                }),
                "p2 binds from the registry (p2_first={p2_first}): {actions:?}"
            );
            assert!(
                !actions.iter().any(|a| matches!(a,
                    ReconcileAction::Bind { terminal_id, .. } if terminal_id == "314176b7")),
                "p1 must not be bound to the session P2 runs (p2_first={p2_first}): {actions:?}"
            );
            assert_eq!(
                store.get("0c4e3025").unwrap().terminal_id,
                "601a25ac",
                "the record lives on the pane the provider names"
            );
        }
    }

    /// A stale or reused-pid row never binds: the rung requires validity, and
    /// rung 3 then runs exactly as before.
    ///
    /// Mutation check: replacing the `== RowValidity::Valid` filter in
    /// `valid_provider_row` with `true` makes the reused-pid row bind
    /// `f2a062c0`/`b4c069ec` authoritatively and fails both assertions.
    #[test]
    fn a_stale_or_reused_pid_row_never_binds() {
        let snapshot = snap(&[38920]);
        // Reused pid: procStart 0.8 days off.
        assert_eq!(
            valid_provider_row(
                38920,
                &[meta_row("b4c069ec", "t", Some(FT - 700_000_000_000))],
                &snapshot
            ),
            None
        );
        // Dead pid.
        assert_eq!(
            valid_provider_row(4, &[meta_row("x", "t", Some(FT))], &snapshot),
            None
        );
        // No procStart (older CLI) — UNKNOWN, not evidence.
        assert_eq!(
            valid_provider_row(38920, &[meta_row("x", "t", None)], &snapshot),
            None
        );
        // Two files for one pid, one stale one valid: the valid one wins
        // whatever order the config dirs are walked in.
        let both = [
            meta_row("b4c069ec", ".claude-tiohorst", Some(FT - 700_000_000_000)),
            meta_row("f2a062c0", ".claude-paktis", Some(FT + 6)),
        ];
        assert_eq!(
            valid_provider_row(38920, &both, &snapshot),
            Some(ValidProviderRow {
                session_id: "f2a062c0".into(),
                config_dir: ".claude-paktis".into()
            })
        );
    }

    /// No registry row ⇒ the rung does not fire and rung 3 binds as before.
    #[test]
    fn no_row_falls_back_to_rung_three() {
        let pty = pty_anchored("t", 5, 1_000, "C:/repo");
        let cands = [cand("only", "C:/cfg", Some(1_500))];
        assert_eq!(
            super::super::decide_bind_for_live_pty(
                &pty,
                None,
                1_000,
                None,
                &cands,
                &no_claims(),
                None,
                None
            ),
            ReconcileAction::Bind {
                terminal_id: "t".into(),
                session_id: "only".into(),
                config_dir: "C:/cfg".into(),
                origin: BindOrigin::Observed,
                confirmed: true,
            }
        );
        // With a row: authoritative, from the registry; provisional without
        // a transcript, carrying the row's account.
        let row = ValidProviderRow {
            session_id: "reg".into(),
            config_dir: "C:/acct".into(),
        };
        assert_eq!(
            super::super::decide_bind_for_live_pty(
                &pty,
                None,
                1_000,
                None,
                &cands,
                &no_claims(),
                None,
                Some(&row)
            ),
            ReconcileAction::Bind {
                terminal_id: "t".into(),
                session_id: "reg".into(),
                config_dir: "C:/acct".into(),
                origin: BindOrigin::Authoritative,
                confirmed: false,
            }
        );
    }

    /// A fully-confirmed fleet with one in-pane `/clear`: one tick of the
    /// re-bind re-points the terminal at the new id, confirmed, and retires
    /// the stale record. A matching row, a missing transcript and an
    /// unconfirmed record do nothing.
    ///
    /// Mutation check: making `decide_registry_rebind` return `None` on a
    /// mismatch fails the first assertion; dropping the `transcript_exists`
    /// gate fails the deferred one.
    #[test]
    fn clear_in_a_confirmed_pane_rebinds_within_one_tick() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(confirmed("before-clear", "term-1"));
        store.record_open(confirmed("steady", "term-2"));
        let live = vec![
            pty_anchored("term-1", 100, 1_000, "C:/repo"),
            pty_anchored("term-2", 200, 1_000, "C:/repo"),
        ];
        let snapshot = snap(&[100, 200]);
        let index = Rows(
            [
                (100, vec![meta_row("after-clear", "C:/cfg", Some(FT))]),
                (200, vec![meta_row("steady", "C:/cfg", Some(FT))]),
            ]
            .into_iter()
            .collect(),
        );

        let actions = rebind_confirmed_from_registry(
            &store,
            &live,
            &index,
            &snapshot,
            &none(),
            None,
            &no_argv(),
            |_, _, _| true,
        );
        assert_eq!(
            actions,
            vec![ReconcileAction::Bind {
                terminal_id: "term-1".into(),
                session_id: "after-clear".into(),
                config_dir: "C:/cfg".into(),
                origin: BindOrigin::Authoritative,
                confirmed: true,
            }]
        );
        assert_eq!(
            store
                .find_open_by_terminal("term-1")
                .unwrap()
                .claude_session_id,
            "after-clear"
        );
        assert_eq!(store.get("before-clear").unwrap().state, "closed");
        assert_eq!(store.get("steady").unwrap().state, "open");

        // Converged: a second tick writes nothing.
        assert!(rebind_confirmed_from_registry(
            &store,
            &live,
            &index,
            &snapshot,
            &none(),
            None,
            &no_argv(),
            |_, _, _| true
        )
        .is_empty());

        // Deferred: no transcript for the new id yet.
        let dir2 = tempdir().unwrap();
        let store2 = SessionLifecycleStore::open(dir2.path().join("s.json")).unwrap();
        store2.record_open(confirmed("before-clear", "term-1"));
        assert!(rebind_confirmed_from_registry(
            &store2,
            &live,
            &index,
            &snapshot,
            &none(),
            None,
            &no_argv(),
            |_, _, _| false
        )
        .is_empty());
        assert_eq!(
            store2
                .find_open_by_terminal("term-1")
                .unwrap()
                .claude_session_id,
            "before-clear"
        );
    }

    #[test]
    fn decide_registry_rebind_arms() {
        let row = ValidProviderRow {
            session_id: "b".into(),
            config_dir: "c".into(),
        };
        let rec = confirmed("a", "t");
        assert_eq!(
            decide_registry_rebind(&rec, Some(&row)),
            Some(RegistryRebind {
                terminal_id: "t".into(),
                from_session_id: "a".into(),
                to_session_id: "b".into(),
                config_dir: "c".into(),
            })
        );
        assert_eq!(decide_registry_rebind(&rec, None), None, "no valid row");
        assert_eq!(
            decide_registry_rebind(&confirmed("b", "t"), Some(&row)),
            None,
            "same id"
        );
        let unconfirmed = TerminalSessionRecord {
            confirmed_at: None,
            ..confirmed("a", "t")
        };
        assert_eq!(
            decide_registry_rebind(&unconfirmed, Some(&row)),
            None,
            "bind pass owns it"
        );
    }

    // ── 2026-10-23 review fixes ─────────────────────────────────────────────

    fn none() -> HandoffExclusions {
        HandoffExclusions::default()
    }

    /// No live pane's argv names any session.
    fn no_argv() -> AnchorArgvIds {
        AnchorArgvIds::none()
    }

    fn binds(actions: &[ReconcileAction]) -> Vec<&str> {
        actions
            .iter()
            .filter_map(|a| match a {
                ReconcileAction::Bind { terminal_id, .. } => Some(terminal_id.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Fix 1: two live panes whose VALID rows name ONE id (a forked
    /// conversation) — the bind pass binds neither, at any rung.
    ///
    /// Mutation check: deleting the `forked` arm of `binder_exclusion` binds
    /// whichever pane is visited first.
    #[test]
    fn a_forked_id_binds_neither_pane() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let live = vec![
            pty_anchored("p1", 51000, 900, "C:/repo"),
            pty_anchored("p2", 46416, 800, "C:/repo"),
        ];
        let snapshot = snap(&[51000, 46416]);
        let mut by_wd = HashMap::new();
        by_wd.insert(
            "C:/repo".to_string(),
            vec![cand("0c4e3025", "C:/cfg", Some(1_000))],
        );
        let index = FakeIndex {
            by_wd,
            existing_ids: HashSet::new(),
        };
        let rows = valid_rows_for_ptys(
            live.iter(),
            &Rows(
                [
                    (51000, vec![meta_row("0c4e3025", "C:/a", Some(FT))]),
                    (46416, vec![meta_row("0c4e3025", "C:/b", Some(FT))]),
                ]
                .into_iter()
                .collect(),
            ),
            &snapshot,
        );
        assert_eq!(
            forked_session_ids(live.iter(), &rows),
            ["0c4e3025".to_string()].into_iter().collect()
        );
        let actions = run_reconcile_with_provider(
            &store,
            &live,
            &snapshot,
            &index,
            &no_cmdlines(),
            &rows,
            &none(),
        );
        assert!(binds(&actions).is_empty(), "{actions:?}");
        assert!(store.get("0c4e3025").is_none());
    }

    /// Fix 1: a pane on either side of a migration hand-off — superseded /
    /// respawned terminal, or a row naming the respawned session — is left
    /// alone at every rung, even with a unique rung-3 candidate.
    ///
    /// Mutation checks: deleting the `exclusions.terminals` arm binds the
    /// superseded pane via rung 3; deleting the `exclusions.sessions` arm
    /// binds the respawned session via rung 2½.
    #[test]
    fn a_migration_handoff_pane_is_left_alone_at_every_rung() {
        let snapshot = snap(&[100, 200]);
        let mut by_wd = HashMap::new();
        by_wd.insert(
            "C:/repo".to_string(),
            vec![cand("only", "C:/cfg", Some(1_500))],
        );
        let index = FakeIndex {
            by_wd,
            existing_ids: HashSet::new(),
        };
        // Superseded terminal, no provider row: rung 3 would bind "only".
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let old = vec![pty_anchored("old-pane", 100, 1_000, "C:/repo")];
        let by_terminal = HandoffExclusions {
            terminals: ["old-pane".to_string()].into_iter().collect(),
            sessions: HashSet::new(),
        };
        let actions = run_reconcile_with_provider(
            &store,
            &old,
            &snapshot,
            &index,
            &no_cmdlines(),
            &HashMap::new(),
            &by_terminal,
        );
        assert!(binds(&actions).is_empty(), "{actions:?}");
        // Sanity: without the exclusion the same pane binds.
        assert_eq!(
            binds(&run_reconcile_with_provider(
                &store,
                &old,
                &snapshot,
                &index,
                &no_cmdlines(),
                &HashMap::new(),
                &none(),
            )),
            vec!["old-pane"]
        );

        // A row naming the session a migration just respawned elsewhere.
        let dir2 = tempdir().unwrap();
        let store2 = SessionLifecycleStore::open(dir2.path().join("s.json")).unwrap();
        let other = vec![pty_anchored("other-pane", 200, 1_000, "C:/repo")];
        let rows: HashMap<u32, ValidProviderRow> = [(
            200,
            ValidProviderRow {
                session_id: "respawned".into(),
                config_dir: "C:/cfg".into(),
            },
        )]
        .into_iter()
        .collect();
        let by_session = HandoffExclusions {
            terminals: HashSet::new(),
            sessions: ["respawned".to_string()].into_iter().collect(),
        };
        let actions = run_reconcile_with_provider(
            &store2,
            &other,
            &snapshot,
            &index,
            &no_cmdlines(),
            &rows,
            &by_session,
        );
        assert!(binds(&actions).is_empty(), "{actions:?}");
    }

    /// Fix 1: the confirmed-record re-bind withholds the same panes — a
    /// re-bind to a forked id, and a re-bind of a superseded terminal.
    ///
    /// Mutation check: deleting the `binder_exclusion` call in
    /// `rebind_confirmed_from_registry` re-binds both.
    #[test]
    fn the_confirmed_rebind_withholds_forked_and_handoff_panes() {
        let snapshot = snap(&[100, 200, 300]);
        let live = vec![
            pty_anchored("term-1", 100, 1_000, "C:/repo"),
            pty_anchored("term-2", 200, 1_000, "C:/repo"),
            pty_anchored("term-3", 300, 1_000, "C:/repo"),
        ];
        let index = Rows(
            [
                // term-1 and term-2 both run "forked" now.
                (100, vec![meta_row("forked", "C:/cfg", Some(FT))]),
                (200, vec![meta_row("forked", "C:/cfg", Some(FT))]),
                // term-3 was /clear-ed — but it is being migrated away.
                (300, vec![meta_row("after-clear", "C:/cfg", Some(FT))]),
            ]
            .into_iter()
            .collect(),
        );
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(confirmed("a", "term-1"));
        store.record_open(confirmed("b", "term-2"));
        store.record_open(confirmed("c", "term-3"));
        let ex = HandoffExclusions {
            terminals: ["term-3".to_string()].into_iter().collect(),
            sessions: HashSet::new(),
        };
        let actions = rebind_confirmed_from_registry(
            &store,
            &live,
            &index,
            &snapshot,
            &ex,
            None,
            &no_argv(),
            |_, _, _| true,
        );
        assert!(actions.is_empty(), "{actions:?}");
        assert_eq!(
            store
                .find_open_by_terminal("term-3")
                .unwrap()
                .claude_session_id,
            "c"
        );
        // Sanity: without the hand-off, term-3 re-binds (the forked pair still
        // does not).
        let actions = rebind_confirmed_from_registry(
            &store,
            &live,
            &index,
            &snapshot,
            &none(),
            None,
            &no_argv(),
            |_, _, _| true,
        );
        assert_eq!(binds(&actions), vec!["term-3"]);
    }

    /// A2 (one owner): the confirmed-record re-bind and the identity repair,
    /// composed in ONE tick on ONE store in `main.rs`'s order (pre-evidence
    /// snapshot, the re-bind, then `repair_identities` from that snapshot),
    /// after an in-pane `/clear` out of a FINISHED session S into N:
    /// - no transcript for N yet: nothing is written — S stays open and
    ///   finished on its pane and no record for N exists (the repair used to
    ///   re-key S to N here, so N read finished, carrying S's handle and task
    ///   run);
    /// - N's transcript exists: N is opened FRESH (not finished, no handle, no
    ///   task run) and S is closed, keeping its own finish and handle.
    /// The next tick, from a fresh snapshot, writes nothing in either case.
    ///
    /// Mutation checks: dropping the resume adoption's sole-confirmed skip opens
    /// N beside S in the first arm; letting the repair re-key a confirmed record (deleting
    /// both the `snapshot.confirmed` skip in `plan_rekeys` and the
    /// `confirmed_at.is_none()` admit in `rekey_identity_over_if_unchanged`)
    /// re-keys S to N in the first arm; writing the re-bind with `rekey_session`
    /// instead of `open_successor_if_unchanged` deletes S and hands N its
    /// finish in the second.
    #[test]
    fn a_clear_out_of_a_finished_session_composes_with_the_identity_repair() {
        use super::super::identity_repair::{repair_identities, PreEvidenceSnapshot};
        use super::super::ProviderRows;
        use crate::session::claude_activity::ProviderRowValidity;

        let live = vec![pty_anchored("term-1", 100, 1_000, "C:/repo")];
        let snapshot = snap(&[100]);
        let index = Rows(
            [(100, vec![meta_row("n-after-clear", "C:/cfg", Some(FT))])]
                .into_iter()
                .collect(),
        );
        let rows = ProviderRows::from_pairs([(
            "term-1".to_string(),
            ProviderRowValidity::Valid {
                session_id: "n-after-clear".into(),
                config_dir: "C:/cfg".into(),
            },
        )]);
        let finished_s = TerminalSessionRecord {
            config_dir: Some("C:/cfg".into()),
            finished_at: Some(5),
            handle: Some("handle-s".into()),
            task_run_id: Some("run-s".into()),
            ..confirmed("s-finished", "term-1")
        };

        for transcript in [false, true] {
            let dir = tempdir().unwrap();
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            store.record_open(finished_s.clone());

            let pre = PreEvidenceSnapshot::take(&store);
            let rebinds = rebind_confirmed_from_registry(
                &store,
                &live,
                &index,
                &snapshot,
                &none(),
                None,
                &no_argv(),
                |_, _, _| transcript,
            );
            let repairs = repair_identities(&store, &pre, &rows, &AnchorArgvIds::none());
            assert!(repairs.is_empty(), "transcript={transcript}: {repairs:?}");
            // main.rs runs the resume adoption next, from the same snapshot:
            // a sole confirmed record is the re-bind's, so it opens nothing —
            // in particular not N before its transcript exists.
            let adopted = super::super::resume_adoption::adopt_running_ids(
                &store,
                &pre,
                &rows,
                &AnchorArgvIds::none(),
                &live,
            );
            assert!(adopted.is_empty(), "transcript={transcript}: {adopted:?}");

            let s = store.get("s-finished").expect("S's record is kept");
            assert_eq!(s.finished_at, Some(5), "transcript={transcript}");
            assert_eq!(
                s.handle.as_deref(),
                Some("handle-s"),
                "transcript={transcript}"
            );
            if transcript {
                assert_eq!(binds(&rebinds), vec!["term-1"]);
                assert_eq!(s.state, "closed");
                let n = store.get("n-after-clear").unwrap();
                assert_eq!(
                    (n.state.as_str(), n.terminal_id.as_str()),
                    ("open", "term-1")
                );
                assert!(n.confirmed_at.is_some());
                assert_eq!(n.finished_at, None, "N is a new conversation, not finished");
                assert_eq!(n.handle, None);
                assert_eq!(n.task_run_id, None);
            } else {
                assert!(rebinds.is_empty(), "{rebinds:?}");
                assert_eq!(s.state, "open");
                assert!(
                    store.get("n-after-clear").is_none(),
                    "no record for N until its transcript exists"
                );
            }

            // The next tick: nothing more.
            assert!(repair_identities(
                &store,
                &PreEvidenceSnapshot::take(&store),
                &rows,
                &AnchorArgvIds::none()
            )
            .is_empty());
            assert!(store
                .get("n-after-clear")
                .is_none_or(|n| n.finished_at.is_none() && n.handle.is_none()));
        }
    }

    /// A2: the re-bind keeps the identity repair's guards — another live
    /// pane's argv naming either id, an unreadable argv table, a new id that
    /// already keys an open record on another pane, and two open records on
    /// the pane each re-bind nothing; the record stays on its old id.
    ///
    /// Mutation checks: deleting `argv_withholds` from
    /// `apply_registry_rebinds` re-binds the first two; deleting the occupied
    /// check in `plan_registry_rebinds` AND `open_successor_if_unchanged` pulls
    /// `taken` onto term-1; deleting the single-record check in both re-binds
    /// the two-record pane.
    #[test]
    fn the_confirmed_rebind_keeps_the_rekeys_guards() {
        let live = vec![
            pty_anchored("term-1", 100, 1_000, "C:/repo"),
            pty_anchored("term-2", 200, 1_000, "C:/repo"),
        ];
        let snapshot = snap(&[100, 200]);
        let index = |to: &str| {
            Rows(
                [(100, vec![meta_row(to, "C:/cfg", Some(FT))])]
                    .into_iter()
                    .collect(),
            )
        };
        let fresh = || {
            let dir = tempdir().unwrap();
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            store.record_open(confirmed("s", "term-1"));
            (dir, store)
        };
        let run = |store: &SessionLifecycleStore, to: &str, argv: &AnchorArgvIds| {
            rebind_confirmed_from_registry(
                store,
                &live,
                &index(to),
                &snapshot,
                &none(),
                None,
                argv,
                |_, _, _| true,
            )
        };

        for other in ["s", "n"] {
            let (_d, store) = fresh();
            let argv = AnchorArgvIds::from_pairs([("term-2", other)]);
            assert!(run(&store, "n", &argv).is_empty(), "{other}");
            assert_eq!(
                store
                    .find_open_by_terminal("term-1")
                    .unwrap()
                    .claude_session_id,
                "s"
            );
            // The pane's OWN argv naming its old id is the ordinary case.
            let own = AnchorArgvIds::from_pairs([("term-1", "s")]);
            assert_eq!(binds(&run(&store, "n", &own)), vec!["term-1"], "{other}");
        }

        let (_d, store) = fresh();
        assert!(run(&store, "n", &AnchorArgvIds::Unknown).is_empty());
        assert_eq!(
            store
                .find_open_by_terminal("term-1")
                .unwrap()
                .claude_session_id,
            "s"
        );

        // Occupied: the new id keys an open record on term-2.
        let (_d, store) = fresh();
        store.record_open(confirmed("taken", "term-2"));
        assert!(run(&store, "taken", &no_argv()).is_empty());
        assert_eq!(store.get("taken").unwrap().terminal_id, "term-2");
        assert_eq!(store.get("s").unwrap().state, "open");

        // Two open records on the pane. `record_open` supersedes a sibling on
        // the same terminal, so the second is put back by its exact write.
        let (_d, store) = fresh();
        store.restore_record_exact(confirmed("s-twin", "term-1"));
        assert_eq!(
            store
                .open_records()
                .iter()
                .filter(|r| r.terminal_id == "term-1")
                .count(),
            2
        );
        assert!(run(&store, "n", &no_argv()).is_empty());
        assert!(store.get("n").is_none());
    }

    /// A2: the successor write is a compare-and-set — the store refuses it
    /// when the predecessor is no longer the pane's one open confirmed record,
    /// or the successor id keys an open record elsewhere; a CLOSED record
    /// under the successor id is re-opened (a `/resume` of it).
    #[test]
    fn open_successor_if_unchanged_checks_under_the_lock() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let pty = pty_anchored("term-1", 100, 1_000, "C:/repo");
        let succ = |sid: &str| bind_record(&pty, sid, "C:/cfg", ORIGIN_AUTHORITATIVE, true, 0);

        // No predecessor on the pane.
        assert!(matches!(
            store.open_successor_if_unchanged("p", succ("n"), None),
            SuccessorOutcome::Stale
        ));
        // An UNCONFIRMED predecessor is the re-key's, not a successor's.
        store.record_open(TerminalSessionRecord {
            confirmed_at: None,
            ..confirmed("p", "term-1")
        });
        assert!(matches!(
            store.open_successor_if_unchanged("p", succ("n"), None),
            SuccessorOutcome::Stale
        ));
        store.confirm_session("p");
        // Occupied by an open record on another pane.
        store.record_open(confirmed("busy", "term-9"));
        assert!(matches!(
            store.open_successor_if_unchanged("p", succ("busy"), None),
            SuccessorOutcome::Occupied
        ));
        assert_eq!(store.get("busy").unwrap().terminal_id, "term-9");
        // A closed record under the id is re-opened here.
        store.record_close("busy", "exited");
        assert!(matches!(
            store.open_successor_if_unchanged("p", succ("busy"), None),
            SuccessorOutcome::Opened(_)
        ));
        assert_eq!(store.get("busy").unwrap().terminal_id, "term-1");
        assert_eq!(store.get("p").unwrap().state, "closed");
    }

    /// A1 (the dead-pane arm): after a runner restart, session S's prior-boot
    /// record is still open on its gone pane `term-gone` (held from the orphan
    /// close for the lazy boot restore), while the operator `/resume`d S in
    /// the live pane `term-live`, whose record P is CONFIRMED, and no
    /// SessionStart hook landed. The identity repair skips P (confirmed), so
    /// the re-bind is the only owner: with the live set in hand it opens S on
    /// the live pane, evicting the gone pane's record (S keeps its
    /// session-scoped name, handle and finish — the one eviction carry — and
    /// not the gone pane's restore stamp), and closes P keeping P's own
    /// handle.
    ///
    /// Mutation checks: deleting the `is_gone_terminal` arm in
    /// `plan_registry_rebinds` (always `note_occupied`) re-binds nothing;
    /// passing `None` for `evict_dead` in `apply_registry_rebinds` gets
    /// `Occupied` from the store and re-binds nothing; dropping the
    /// `m.remove` eviction (merging over the occupant through `open_locked`)
    /// keeps the gone pane's `restore_pending_at` on S.
    #[test]
    fn a_rebind_onto_an_id_whose_record_sits_on_a_dead_terminal_evicts_it() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(TerminalSessionRecord {
            handle: Some("handle-p".into()),
            ..confirmed("p-conf", "term-live")
        });
        store.record_open(TerminalSessionRecord {
            config_dir: Some("C:/old-cfg".into()),
            session_name: Some("resumed work".into()),
            handle: Some("handle-s".into()),
            restore_pending_at: Some(9),
            finished_at: Some(3),
            ..confirmed("s-resumed", "term-gone")
        });
        // Loaded from disk at boot: never bound by this process.
        store.forget_bound_for_test("s-resumed");
        let s_opened_at = store.get("s-resumed").unwrap().opened_at;
        let live = vec![pty_anchored("term-live", 100, 1_000, "C:/repo")];
        let snapshot = snap(&[100]);
        let index = Rows(
            [(100, vec![meta_row("s-resumed", "C:/cfg", Some(FT))])]
                .into_iter()
                .collect(),
        );
        let live_set: HashSet<String> = ["term-live".to_string()].into_iter().collect();
        let run = |store: &SessionLifecycleStore| {
            rebind_confirmed_from_registry(
                store,
                &live,
                &index,
                &snapshot,
                &none(),
                Some(&live_set),
                &no_argv(),
                |_, _, _| true,
            )
        };

        assert_eq!(
            run(&store),
            vec![ReconcileAction::Bind {
                terminal_id: "term-live".into(),
                session_id: "s-resumed".into(),
                config_dir: "C:/cfg".into(),
                origin: BindOrigin::Authoritative,
                confirmed: true,
            }]
        );
        let s = store.get("s-resumed").unwrap();
        assert_eq!(
            (s.state.as_str(), s.terminal_id.as_str()),
            ("open", "term-live")
        );
        assert!(s.confirmed_at.is_some());
        assert_eq!(
            s.config_dir.as_deref(),
            Some("C:/cfg"),
            "the pane's account"
        );
        assert_eq!(s.session_name.as_deref(), Some("resumed work"));
        assert_eq!(s.handle.as_deref(), Some("handle-s"));
        assert_eq!(s.opened_at, s_opened_at, "the session's first-open time");
        assert_eq!(
            s.restore_pending_at, None,
            "the restore-pending stamp described the gone pane's restore, not this pane's run"
        );
        assert_eq!(
            s.finished_at,
            Some(3),
            "the finish is the session's: kept, as every re-open path keeps it"
        );
        let p = store.get("p-conf").unwrap();
        assert_eq!(p.state, "closed");
        assert_eq!(
            p.close_reason.as_deref(),
            Some(crate::session::session_lifecycle_store::CLOSE_REASON_SUPERSEDED_TERMINAL_REUSE)
        );
        assert_eq!(
            p.handle.as_deref(),
            Some("handle-p"),
            "P keeps its own handle"
        );
        assert!(
            store
                .open_records()
                .iter()
                .all(|r| r.terminal_id != "term-gone"),
            "nothing is left open on the gone pane"
        );

        // Converged: the next tick writes nothing.
        assert!(run(&store).is_empty());
    }

    /// A1: the dead-pane arm evicts only on a terminal the live set
    /// POSITIVELY omits. The occupant's pane still live, or the live set
    /// unknown (`None`), refuses exactly as before: S stays on its pane and P
    /// stays open.
    ///
    /// Mutation check: making `is_gone_terminal` ignore `live` being `None`
    /// (`live.is_none_or(..)`) re-binds the unknown arm.
    #[test]
    fn a_rebind_onto_an_id_on_a_live_or_unknown_terminal_is_still_refused() {
        let live = vec![pty_anchored("term-live", 100, 1_000, "C:/repo")];
        let snapshot = snap(&[100]);
        let index = Rows(
            [(100, vec![meta_row("s-occ", "C:/cfg", Some(FT))])]
                .into_iter()
                .collect(),
        );
        let both: HashSet<String> = ["term-live".to_string(), "term-other".to_string()]
            .into_iter()
            .collect();
        for live_set in [Some(&both), None] {
            let dir = tempdir().unwrap();
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            store.record_open(confirmed("p-occ", "term-live"));
            store.record_open(confirmed("s-occ", "term-other"));
            // A prior-boot leftover, so only the live set can refuse it.
            store.forget_bound_for_test("s-occ");
            let actions = rebind_confirmed_from_registry(
                &store,
                &live,
                &index,
                &snapshot,
                &none(),
                live_set,
                &no_argv(),
                |_, _, _| true,
            );
            assert!(actions.is_empty(), "{live_set:?}: {actions:?}");
            assert_eq!(store.get("s-occ").unwrap().terminal_id, "term-other");
            assert_eq!(store.get("s-occ").unwrap().state, "open");
            assert_eq!(store.get("p-occ").unwrap().state, "open");
        }
    }

    /// Review r2 A1: a record absent from the live set is evicted only under
    /// the store's own rule. A Phase-2 worker's record (keyed to its task
    /// run, which no live set lists — made a prior-boot leftover here, so
    /// only its worker term refuses it) and a record THIS process bound (a
    /// pane between its identity seam and the manager's insert, or any live
    /// set that missed a pane) are refused: S stays where it is and P stays
    /// open.
    ///
    /// Mutation checks: deleting the `task_run_id` term of
    /// `evictable_dead_occupant` moves the worker record onto `term-live`;
    /// deleting its `bound_by_this_process` term evicts the this-boot one.
    #[test]
    fn a_rebind_never_evicts_a_worker_record_or_one_this_process_saw() {
        let live = vec![pty_anchored("term-live", 100, 1_000, "C:/repo")];
        let snapshot = snap(&[100]);
        let index = Rows(
            [(100, vec![meta_row("s-kept", "C:/cfg", Some(FT))])]
                .into_iter()
                .collect(),
        );
        let live_set: HashSet<String> = ["term-live".to_string()].into_iter().collect();
        for case in ["worker", "this-boot"] {
            let dir = tempdir().unwrap();
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            store.record_open(confirmed("p-kept", "term-live"));
            let occupant_terminal = match case {
                "worker" => {
                    // A worker record sits on its task run id, no PTY.
                    store.record_open(TerminalSessionRecord {
                        task_run_id: Some("run-7".into()),
                        ..confirmed("s-kept", "run-7")
                    });
                    store.forget_bound_for_test("s-kept");
                    "run-7"
                }
                _ => {
                    // Opened by this process: a pane still being built,
                    // missing from the manager's list.
                    store.record_open(confirmed("s-kept", "term-building"));
                    "term-building"
                }
            };
            let actions = rebind_confirmed_from_registry(
                &store,
                &live,
                &index,
                &snapshot,
                &none(),
                Some(&live_set),
                &no_argv(),
                |_, _, _| true,
            );
            assert!(actions.is_empty(), "{case}: {actions:?}");
            let s = store.get("s-kept").unwrap();
            assert_eq!(
                (s.state.as_str(), s.terminal_id.as_str()),
                ("open", occupant_terminal),
                "{case}"
            );
            assert_eq!(store.get("p-kept").unwrap().state, "open", "{case}");
            assert_eq!(
                store
                    .find_open_by_terminal("term-live")
                    .unwrap()
                    .task_run_id,
                None,
                "{case}: a PTY pane never gains a worker's task run"
            );
        }
    }

    /// Review r2 A6 / r3 A4: the plan reads the store BEFORE the live set. A
    /// record for the successor id opened between the two reads (here, by
    /// the reader itself) is not in the plan's store read, so the plan
    /// carries no eviction, and the write finds the record under its lock and
    /// refuses it as occupied. Nothing is evicted, in two variants:
    ///
    /// - `reported-live`: the reader also reports the new pane live;
    /// - `prior-boot`: the record is a leftover this process never bound, and
    ///   the reader reports only `term-live` — so nothing but the read ORDER
    ///   keeps it: the store's bound-by-this-process term cannot help.
    ///
    /// Mutation check: reading the live set before `store.open_records()` in
    /// `plan_registry_rebinds` makes the plan see `s-race` already open. In
    /// `reported-live` it sits on a live terminal, the occupied guard plans
    /// nothing, and `planned.len() == 1` fails; in `prior-boot` it sits on a
    /// terminal the set omits, so the plan schedules its eviction and the
    /// first assertion to fail is `planned[0].dead_occupant_terminal ==
    /// None` (were it skipped, the store would admit the eviction and
    /// `actions.is_empty()` would fail).
    #[test]
    fn a_record_opened_between_the_store_read_and_the_live_read_is_not_evicted() {
        for variant in ["reported-live", "prior-boot"] {
            let dir = tempdir().unwrap();
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            store.record_open(confirmed("p-race", "term-live"));
            let live = vec![pty_anchored("term-live", 100, 1_000, "C:/repo")];
            let snapshot = snap(&[100]);
            let index = Rows(
                [(100, vec![meta_row("s-race", "C:/cfg", Some(FT))])]
                    .into_iter()
                    .collect(),
            );
            let planned = plan_registry_rebinds(&store, &live, &index, &snapshot, &none(), || {
                store.record_open(confirmed("s-race", "term-new"));
                let mut ids: HashSet<String> = ["term-live".to_string()].into_iter().collect();
                if variant == "prior-boot" {
                    store.forget_bound_for_test("s-race");
                } else {
                    ids.insert("term-new".to_string());
                }
                Some(ids)
            });
            assert_eq!(planned.len(), 1, "{variant}: the plan saw no occupant");
            assert_eq!(planned[0].dead_occupant_terminal, None, "{variant}");
            let actions = apply_registry_rebinds(
                &store,
                planned.into_iter().map(|p| (p, true)).collect(),
                &no_argv(),
                chrono::Utc::now().timestamp_millis(),
            );
            assert!(actions.is_empty(), "{variant}: {actions:?}");
            assert_eq!(
                store.get("s-race").unwrap().terminal_id,
                "term-new",
                "{variant}"
            );
            assert_eq!(store.get("p-race").unwrap().state, "open", "{variant}");
        }
    }

    /// Review r3 A1 (provider-rung owner): S is being restored by THIS boot —
    /// `mark_restore_pending(boot = true)` stamped its record, still on the
    /// prior-boot dead pane — while the live confirmed pane runs it. The
    /// re-bind evicts the record (the stamp does not bind it), and the
    /// eviction carries this boot's restore stamps: the restore census still
    /// lists S on the live pane, and the verified resume's
    /// `clear_restore_pending` still promotes its tier to `resumed`.
    ///
    /// Mutation check: dropping the this-boot restore carry from
    /// `inherit_session_fields` leaves S out of `observe_restored`, so the
    /// census assertion fails first (the fresh successor carries no restore
    /// stamps, so its tier would read `None`, not `resumed`).
    #[test]
    fn a_rebind_over_a_session_this_boot_is_restoring_keeps_its_restore_stamps() {
        use crate::session::restore_census::observe_restored;
        use crate::session::session_lifecycle_store::RESTORE_TIER_RESUMED;
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let boot = chrono::Utc::now().timestamp_millis() - 60_000;
        store.set_boot_ms_for_test(boot);
        store.record_open(confirmed("p-restoring", "term-live"));
        store.record_open(confirmed("s-restoring", "term-gone"));
        store.forget_bound_for_test("s-restoring");
        store.mark_restore_pending("s-restoring", true);
        assert!(!store.bound_by_this_process("s-restoring"));

        let live = vec![pty_anchored("term-live", 100, 1_000, "C:/repo")];
        let index = Rows(
            [(100, vec![meta_row("s-restoring", "C:/cfg", Some(FT))])]
                .into_iter()
                .collect(),
        );
        let live_set: HashSet<String> = ["term-live".to_string()].into_iter().collect();
        let actions = rebind_confirmed_from_registry(
            &store,
            &live,
            &index,
            &snap(&[100]),
            &none(),
            Some(&live_set),
            &no_argv(),
            |_, _, _| true,
        );
        assert_eq!(binds(&actions), vec!["term-live"]);

        let observed = observe_restored(&store, boot);
        assert!(
            observed
                .iter()
                .any(|o| o.claude_session_id == "s-restoring" && o.terminal_id == "term-live"),
            "the restore census still lists S, on the live pane: {observed:?}"
        );
        store.clear_restore_pending("s-restoring");
        assert_eq!(
            store.get("s-restoring").unwrap().restore_tier.as_deref(),
            Some(RESTORE_TIER_RESUMED)
        );
    }

    /// Review r3 A2: in one tick, the liveness poll's KeepAlive runs BEFORE
    /// the binder. A restored tab named after S's record shares its
    /// `(page_id, title, working_dir)`, so the poll matches S to that tab by
    /// the FALLBACK and touches it; that must not shield S's record on its
    /// dead pane from the re-bind that converges it. A match on the record's
    /// own terminal id (`Direct`) does shield it.
    ///
    /// Mutation check: making `note_poll_keep_alive` mark a `Fallback` match
    /// bound refuses the first arm's eviction.
    #[test]
    fn a_triple_fallback_keep_alive_does_not_shield_a_dead_panes_record() {
        use crate::session::session_lifecycle_store::PollTerminalMatch;
        for matched in [PollTerminalMatch::Fallback, PollTerminalMatch::Direct] {
            let dir = tempdir().unwrap();
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            store.record_open(confirmed("p-tab", "term-live"));
            store.record_open(confirmed("s-tab", "term-gone"));
            store.forget_bound_for_test("s-tab");
            let live_set: HashSet<String> = ["term-live".to_string()].into_iter().collect();

            // The poll: S's own terminal is not live; the triple matched.
            let rec = store.get("s-tab").unwrap();
            let classified = PollTerminalMatch::for_record(&rec, |t| live_set.contains(t), true);
            assert_eq!(classified, PollTerminalMatch::Fallback);
            store.note_poll_keep_alive("s-tab", matched);

            // Then the binder, same tick.
            let live = vec![pty_anchored("term-live", 100, 1_000, "C:/repo")];
            let index = Rows(
                [(100, vec![meta_row("s-tab", "C:/cfg", Some(FT))])]
                    .into_iter()
                    .collect(),
            );
            let actions = rebind_confirmed_from_registry(
                &store,
                &live,
                &index,
                &snap(&[100]),
                &none(),
                Some(&live_set),
                &no_argv(),
                |_, _, _| true,
            );
            let s = store.get("s-tab").unwrap();
            match matched {
                PollTerminalMatch::Fallback => {
                    assert_eq!(binds(&actions), vec!["term-live"]);
                    assert_eq!(s.terminal_id, "term-live");
                    assert_eq!(store.get("p-tab").unwrap().state, "closed");
                }
                _ => {
                    assert!(actions.is_empty(), "{actions:?}");
                    assert_eq!(s.terminal_id, "term-gone");
                }
            }
        }
    }

    /// A7: rung 2½ withholds a bind when the row's session is open on ANOTHER
    /// live, anchored pane that is not proven to run a different id, and rung
    /// 2 reads an owner's own valid row before its argv — so the two rungs no
    /// longer move one record back and forth. Pane t1 was launched `--resume
    /// p-launched` and its valid row names `s`; pane t2 was launched `--resume
    /// s` and has no valid row.
    ///
    /// Mutation checks: deleting the rung-2½ owner guard in
    /// `run_reconcile_with_provider` moves `s` onto t1 in the first arm;
    /// reverting the owner test to argv-only binds `s` onto t2 in the second.
    #[test]
    fn rungs_two_and_two_and_a_half_do_not_ping_pong_one_record() {
        let live = vec![
            pty_anchored("t1", 100, 1_000, "C:/repo"),
            pty_anchored("t2", 200, 1_000, "C:/repo"),
        ];
        let snapshot = snap(&[100, 200]);
        let mut by_wd = HashMap::new();
        by_wd.insert(
            "C:/repo".to_string(),
            vec![cand("s", "C:/cfg", Some(1_500))],
        );
        let index = FakeIndex {
            by_wd,
            existing_ids: ["s".to_string()].into_iter().collect(),
        };
        let cmdlines: HashMap<u32, String> =
            [(100, "p-launched".to_string()), (200, "s".to_string())]
                .into_iter()
                .collect();
        let row = |sid: &str| ValidProviderRow {
            session_id: sid.into(),
            config_dir: "C:/cfg".into(),
        };
        let run = |store: &SessionLifecycleStore, rows: &HashMap<u32, ValidProviderRow>| {
            run_reconcile_with_provider(store, &live, &snapshot, &index, &cmdlines, rows, &none())
        };
        let t1_row: HashMap<u32, ValidProviderRow> = [(100, row("s"))].into_iter().collect();

        // The record sits on t2, which may still run it: t1 does not take it,
        // pass after pass.
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(confirmed("s", "t2"));
        for pass in 0..2 {
            let actions = run(&store, &t1_row);
            assert!(binds(&actions).is_empty(), "pass {pass}: {actions:?}");
            assert_eq!(store.get("s").unwrap().terminal_id, "t2", "pass {pass}");
        }

        // The record sits on t1, whose valid row names it: t2's stale argv
        // does not take it back.
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(confirmed("s", "t1"));
        for pass in 0..2 {
            let actions = run(&store, &t1_row);
            assert!(binds(&actions).is_empty(), "pass {pass}: {actions:?}");
            assert_eq!(store.get("s").unwrap().terminal_id, "t1", "pass {pass}");
        }

        // Control: t2's own valid row PROVES it runs another id, so t1 takes
        // the record from it.
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(confirmed("s", "t2"));
        let both: HashMap<u32, ValidProviderRow> =
            [(100, row("s")), (200, row("other"))].into_iter().collect();
        let actions = run(&store, &both);
        assert!(binds(&actions).contains(&"t1"), "{actions:?}");
        assert_eq!(store.get("s").unwrap().terminal_id, "t1");
    }

    /// Fix 6: a VALID registry row that disagrees with the launch argv wins —
    /// the argv is the id the process STARTED with, the registry the one it
    /// runs after an in-pane `/clear`. When they agree, rung 2 binds as before.
    ///
    /// Mutation check: deleting the disagreement arm binds the stale
    /// `launched` id.
    #[test]
    fn a_valid_row_beats_a_disagreeing_stale_launch_id() {
        let pty = pty_anchored("t", 5, 1_000, "C:/repo");
        let cands = [cand("reg", "C:/cfg", Some(1_500))];
        let row = ValidProviderRow {
            session_id: "reg".into(),
            config_dir: "C:/acct".into(),
        };
        assert_eq!(
            super::super::decide_bind_for_live_pty(
                &pty,
                None,
                1_000,
                Some("launched"),
                &cands,
                &no_claims(),
                None,
                Some(&row)
            ),
            ReconcileAction::Bind {
                terminal_id: "t".into(),
                session_id: "reg".into(),
                config_dir: "C:/cfg".into(),
                origin: BindOrigin::Authoritative,
                confirmed: true,
            }
        );
        // Agreement: rung 2 (no row account fallback — the candidate's or
        // empty), exactly as before.
        let only_launch = [cand("other", "C:/cfg", Some(1_500))];
        assert_eq!(
            super::super::decide_bind_for_live_pty(
                &pty,
                None,
                1_000,
                Some("reg"),
                &only_launch,
                &no_claims(),
                None,
                Some(&row)
            ),
            ReconcileAction::Bind {
                terminal_id: "t".into(),
                session_id: "reg".into(),
                config_dir: String::new(),
                origin: BindOrigin::Authoritative,
                confirmed: false,
            }
        );
    }

    /// Round-20 A3: `claude` started in a SUBDIRECTORY of the pane's cwd
    /// (`cd sub && claude`) writes its transcript under the subdirectory's
    /// project dir. The production probe (`rebind_transcript_exists`) finds
    /// it by session id across the account's project dirs, so the re-bind
    /// happens instead of deferring forever.
    ///
    /// Mutation check: probing only the PTY cwd's project dir
    /// (`session_transcript_path` in `rebind_transcript_exists`) defers the
    /// re-bind and fails the `Bind` assertion.
    #[test]
    fn a_rebind_finds_the_transcript_of_a_claude_started_in_a_subdirectory() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let account = tempdir().unwrap();
        let cfg = account.path().to_str().unwrap().to_string();
        store.record_open(confirmed("before-clear", "term-sub"));
        let live = vec![pty_anchored("term-sub", 100, 1_000, "C:/repo")];
        let snapshot = snap(&[100]);
        let index = Rows(
            [(100, vec![meta_row("after-clear", &cfg, Some(FT))])]
                .into_iter()
                .collect(),
        );
        let probe = super::super::rebind_transcript_exists;

        // No transcript anywhere yet: deferred.
        assert!(rebind_confirmed_from_registry(
            &store,
            &live,
            &index,
            &snapshot,
            &none(),
            None,
            &no_argv(),
            probe
        )
        .is_empty());

        // The transcript exists only under the subdirectory's project dir.
        let transcript = crate::terminal::transcript::session_transcript_path(
            account.path(),
            "C:/repo/sub",
            "after-clear",
        );
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "{}\n").unwrap();
        assert!(
            !crate::terminal::transcript::session_transcript_path(
                account.path(),
                "C:/repo",
                "after-clear"
            )
            .exists(),
            "not under the PTY cwd's project dir"
        );

        assert_eq!(
            rebind_confirmed_from_registry(
                &store,
                &live,
                &index,
                &snapshot,
                &none(),
                None,
                &no_argv(),
                probe
            ),
            vec![ReconcileAction::Bind {
                terminal_id: "term-sub".into(),
                session_id: "after-clear".into(),
                config_dir: cfg.clone(),
                origin: BindOrigin::Authoritative,
                confirmed: true,
            }]
        );
        assert_eq!(
            store
                .find_open_by_terminal("term-sub")
                .unwrap()
                .claude_session_id,
            "after-clear"
        );
    }

    /// Round-13 S3: a planned re-bind is re-checked when applied — after the
    /// await — and skipped when the pane became one side of a hand-off, or
    /// its record moved on, in the meantime. Unchanged, it is applied.
    ///
    /// Mutation check: dropping the `rebind_still_applies` gate in
    /// `apply_registry_rebinds` writes both stale re-binds and fails the
    /// first two assertions.
    #[test]
    fn a_planned_rebind_the_store_moved_past_is_skipped() {
        let plan = |term: &str| PlannedRebind {
            pty: pty_anchored(term, 100, 1_000, "C:/repo"),
            ai_pid: 100,
            zone_index: 0,
            rebind: RegistryRebind {
                terminal_id: term.to_string(),
                from_session_id: "sid-old".to_string(),
                to_session_id: format!("sid-new-{term}"),
                config_dir: "C:/claude/.claude-r13s3".to_string(),
            },
            dead_occupant_terminal: None,
        };
        let now = chrono::Utc::now().timestamp_millis();
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        // Superseded (a migration hand-off) during the probe.
        store.record_open(confirmed("sid-old", "r13s3-handoff"));
        store.mark_terminal_superseded("r13s3-handoff", "r13s3-handoff-new");
        assert!(
            apply_registry_rebinds(&store, vec![(plan("r13s3-handoff"), true)], &no_argv(), now)
                .is_empty(),
            "a hand-off pane is not re-bound"
        );

        // The record was re-bound to another id during the probe.
        store.record_open(confirmed("sid-other", "r13s3-moved"));
        assert!(
            apply_registry_rebinds(&store, vec![(plan("r13s3-moved"), true)], &no_argv(), now)
                .is_empty(),
            "a record that moved on is not overwritten"
        );
        assert_eq!(
            store
                .find_open_by_terminal("r13s3-moved")
                .unwrap()
                .claude_session_id,
            "sid-other"
        );

        // Control: nothing changed — applied.
        store.record_open(confirmed("sid-old", "r13s3-same"));
        assert_eq!(
            apply_registry_rebinds(&store, vec![(plan("r13s3-same"), true)], &no_argv(), now).len(),
            1
        );
        assert_eq!(
            store
                .find_open_by_terminal("r13s3-same")
                .unwrap()
                .claude_session_id,
            "sid-new-r13s3-same"
        );
    }

    /// Round-12 S4: the deferred-re-bind log forgets terminals that are no
    /// longer live, instead of growing for the runner's lifetime. Exercised on
    /// a local set: the process-global log is pruned by every parallel test
    /// that runs a re-bind pass, so asserting on it races.
    ///
    /// Mutation check: making `retain_live_terminals` a no-op keeps the
    /// closed terminal's entry and fails the first assertion.
    #[test]
    fn the_deferred_rebind_log_forgets_closed_terminals() {
        let key = |t: &str| (t.to_string(), "to-sid".to_string());
        let mut set: HashSet<(String, String)> = [key("closed"), key("live")].into();
        retain_live_terminals(&mut set, &[pty_anchored("live", 1, 1, "C:/repo")]);
        assert!(!set.contains(&key("closed")));
        assert!(set.contains(&key("live")));
    }

    /// Fix 8: the title / re-bind pass reads the tick's shared raw registry,
    /// never the disk — a registry built in memory renames the tab.
    ///
    /// Mutation check: making `refresh_titles_pass` build its index from a
    /// fresh disk read instead of `registry` leaves the title unchanged.
    #[tokio::test]
    async fn the_title_pass_reads_the_ticks_shared_registry() {
        use crate::session::claude_session_registry::{RawRegistry, RawRegistryFile};
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(confirmed("sid-1", "term-1"));
        let live = vec![pty_anchored("term-1", 100, 1_000, "C:/repo")];
        let raw = RawRegistry {
            files: vec![RawRegistryFile {
                config_dir: std::path::PathBuf::from("C:/no-such-account"),
                file_pid: Some(100),
                content: Ok(format!(
                    r#"{{"pid":100,"sessionId":"sid-1","name":"renamed","procStart":"{FT}","pidDomain":"win32:spaceship","kind":"interactive"}}"#
                )),
            }],
            dir_errors: vec![],
            complete: true,
        };
        let look = crate::terminal::graceful_exit::PaneLook::image_only(&snap(&[100]));
        let out = super::super::refresh_titles_pass(&store, &live, &look, &raw, || None).await;
        assert_eq!(out.titles.len(), 1, "{:?}", out.titles);
        assert_eq!(
            store
                .find_open_by_terminal("term-1")
                .unwrap()
                .title
                .as_deref(),
            Some("renamed")
        );
    }
}
