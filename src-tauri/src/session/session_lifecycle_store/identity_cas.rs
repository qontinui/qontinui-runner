//! Compare-and-set for the identity overlay (plan
//! `2026-11-16-boot-reconcile-reverts-a-migrated-sessions-config-dir-so-the-next-migration-carries-a-stale-transcript`,
//! D2, review round 1).
//!
//! [`SessionLifecycleStore::update_identity`] writes whatever it is handed. A
//! caller that DECIDED the write from a read taken earlier needs more: the
//! write must land only on the record it decided about. The config-dir repair
//! decides from a snapshot taken before the tick's provider evidence, and in
//! between the migration's `record_open`, a reconcile bind's re-terminal, the
//! SessionStart hook or the zone backstop may rewrite the record. Writing then
//! would stamp evidence about one pane onto a record that has since moved to
//! another, which is the defect the repair exists to remove.
//!
//! The expectation is checked and the overlay applied under the store's own
//! lock, so no write can land between the check and the apply.
//!
//! What it detects is narrower than "any write in between". The key is the
//! record's `(state, terminal_id, config_dir)`, not a version: a write that
//! changed none of the three (another field, or an A -> B -> A rewrite of one
//! of them) passes the check. It catches a record that MOVED (another
//! terminal, another dir, closed), which is the case the repair needs.

use super::*;

/// What [`SessionLifecycleStore::update_identity_if_unchanged`] did.
#[derive(Debug, Clone)]
pub enum IdentityCas {
    /// The overlay was applied; carries the record as written.
    Written(Box<TerminalSessionRecord>),
    /// The record still matched, but the overlay changed nothing.
    NoChange,
    /// The record is no longer open, or no longer carries the expected
    /// terminal or config dir: nothing was written. The caller re-reads its
    /// evidence next tick.
    Stale,
    /// No record for the session.
    Missing,
    /// The store's lock was poisoned: nothing was written.
    Unavailable,
}

/// What a re-key ([`SessionLifecycleStore::rekey_session`],
/// [`SessionLifecycleStore::rekey_identity_if_unchanged`]) did.
#[derive(Debug, Clone)]
pub enum RekeyOutcome {
    /// Re-keyed; carries the record as written under its new id.
    Rekeyed(Box<TerminalSessionRecord>),
    /// The new id already keys a record: refused rather than clobber it.
    Occupied,
    /// The record no longer matched the caller's expectation: nothing written.
    Stale,
    /// No record under the old id (or the two ids are equal).
    Missing,
    /// The store's lock was poisoned: nothing was written.
    Unavailable,
}

/// What [`SessionLifecycleStore::open_successor_if_unchanged`] did.
#[derive(Debug, Clone)]
pub enum SuccessorOutcome {
    /// The successor was opened and, in the same persisted write, the
    /// predecessor closed (`superseded-terminal-reuse`); carries the successor
    /// as written.
    Opened(Box<TerminalSessionRecord>),
    /// The successor's id already keys an OPEN record that may not be evicted
    /// — on any terminal but the call's `evict_dead` one, or there but failing
    /// [`evictable_dead_occupant`]: refused rather than pull that record onto
    /// this pane.
    Occupied,
    /// The predecessor is no longer the ONE open, confirmed record on the
    /// successor's terminal (or the call was malformed: an unconfirmed
    /// successor, a blank terminal, equal ids): nothing was written.
    Stale,
    /// The store's lock was poisoned: nothing was written.
    Unavailable,
}

impl SessionLifecycleStore {
    /// [`Self::update_identity`], applied ONLY when the record is still open on
    /// `expected_terminal_id` with exactly `expected_config_dir`.
    ///
    /// Same sticky merge and write-only-on-change as `update_identity`. A blank
    /// overlay is [`IdentityCas::NoChange`] without reading the record.
    pub fn update_identity_if_unchanged(
        &self,
        claude_session_id: &str,
        expected_terminal_id: &str,
        expected_config_dir: Option<&str>,
        update: &SessionIdentityUpdate,
    ) -> IdentityCas {
        let update = update.clone().normalized();
        if update.is_empty() {
            return IdentityCas::NoChange;
        }
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on update_identity_if_unchanged");
                return IdentityCas::Unavailable;
            }
        };
        let Some(rec) = m.get_mut(claude_session_id) else {
            return IdentityCas::Missing;
        };
        if rec.state != "open"
            || rec.terminal_id != expected_terminal_id
            || rec.config_dir.as_deref() != expected_config_dir
        {
            return IdentityCas::Stale;
        }
        if !update.apply(rec) {
            return IdentityCas::NoChange;
        }
        let changed = rec.clone();
        debug!(
            claude_session_id,
            config_dir = changed.config_dir.as_deref().unwrap_or("?"),
            account = changed.account_label.as_deref().unwrap_or("?"),
            "session_lifecycle_store: session identity refreshed (compare-and-set)"
        );
        self.persist(
            m,
            &[LifecycleDelta::Upsert {
                rec: Box::new(changed.clone()),
            }],
        );
        IdentityCas::Written(Box::new(changed))
    }

    /// Re-key the record of `old_id` to `new_id` — the id the pane's own
    /// provider row proves its claude runs — ONLY while the record is still
    /// open on `expected_terminal_id` with exactly `expected_config_dir` (the
    /// same expectation as [`Self::update_identity_if_unchanged`]) and still
    /// UNCONFIRMED.
    ///
    /// Unconfirmed only, because a re-key MOVES the record: everything it
    /// carries (`finished_at`, `handle`, `task_run_id`, the gate binding, the
    /// restore stamps) becomes the new id's, and `old_id` stops existing. That
    /// is right for a spawn pin that never ran (an account shortcut typed into
    /// the pane started claude under another id): the pane's work simply has
    /// another id. A CONFIRMED record's id did run, so the pane's new id is a
    /// SUCCESSOR conversation (an in-pane `/clear` or `/resume`), owned by
    /// [`Self::open_successor_if_unchanged`], which opens a fresh record and
    /// closes the old one instead. Checked here under the lock too, so a record
    /// confirmed after the caller's snapshot is never moved.
    ///
    /// In the same persisted write it stamps the evidence grade the provider
    /// row is (`origin = observed`, `confirmed_at = confirmed_at_ms`) and
    /// applies `update` (the row's config dir and the account derived from it),
    /// so the id and the account the pane runs under change together, never
    /// two ticks apart. Refuses ([`RekeyOutcome::Occupied`]) when `new_id`
    /// already keys a record.
    pub fn rekey_identity_if_unchanged(
        &self,
        old_id: &str,
        new_id: &str,
        expected_terminal_id: &str,
        expected_config_dir: Option<&str>,
        update: &SessionIdentityUpdate,
        confirmed_at_ms: i64,
    ) -> RekeyOutcome {
        self.rekey_identity_over_if_unchanged(
            old_id,
            new_id,
            expected_terminal_id,
            expected_config_dir,
            None,
            update,
            confirmed_at_ms,
        )
    }

    /// [`Self::rekey_identity_if_unchanged`], except that a record already
    /// keyed by `new_id` is evicted when [`evictable_dead_occupant`] admits
    /// it: still open on `dead_terminal_id` — a pane the caller found absent
    /// from its live set (`TerminalManager::rebind_live_terminal_ids`) — with
    /// no `task_run_id`, and never bound to a terminal or matched by id by
    /// THIS process (a prior-boot leftover). The re-keyed record replaces it
    /// in the same write and inherits its session-scoped fields, and this
    /// boot's restore stamps ([`inherit_session_fields`]). Any other occupant
    /// (another terminal — it moved since the caller looked — a worker
    /// record, or one this process bound or matched by id) still refuses
    /// ([`RekeyOutcome::Occupied`]); a closed one is not an occupant here
    /// either way and refuses too.
    ///
    /// The case: after a runner restart the session's pre-restart record still
    /// sits open on its old, gone pane, while the live pane — spawned with a
    /// fresh pin, then resumed into the session — runs it. Refusing there left
    /// the live pane unbound for good.
    #[allow(clippy::too_many_arguments)]
    pub fn rekey_identity_over_dead_pane_if_unchanged(
        &self,
        old_id: &str,
        new_id: &str,
        expected_terminal_id: &str,
        expected_config_dir: Option<&str>,
        dead_terminal_id: &str,
        update: &SessionIdentityUpdate,
        confirmed_at_ms: i64,
    ) -> RekeyOutcome {
        self.rekey_identity_over_if_unchanged(
            old_id,
            new_id,
            expected_terminal_id,
            expected_config_dir,
            Some(dead_terminal_id),
            update,
            confirmed_at_ms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn rekey_identity_over_if_unchanged(
        &self,
        old_id: &str,
        new_id: &str,
        expected_terminal_id: &str,
        expected_config_dir: Option<&str>,
        dead_terminal_id: Option<&str>,
        update: &SessionIdentityUpdate,
        confirmed_at_ms: i64,
    ) -> RekeyOutcome {
        let update = update.clone().normalized();
        self.rekey_where(
            old_id,
            new_id,
            |rec| {
                rec.state == "open"
                    && rec.confirmed_at.is_none()
                    && rec.terminal_id == expected_terminal_id
                    && rec.config_dir.as_deref() == expected_config_dir
            },
            |occupant| {
                evictable_dead_occupant(
                    occupant,
                    dead_terminal_id,
                    self.bound_by_this_process(&occupant.claude_session_id),
                )
            },
            |rec| {
                update.apply(rec);
                rec.origin = Some(ORIGIN_OBSERVED.to_string());
                rec.confirmed_at = Some(confirmed_at_ms);
                rec.run.prove(confirmed_at_ms);
            },
        )
    }

    /// Open `successor` — a fresh record for the session a CONFIRMED record's
    /// pane now runs ([`TerminalSessionRecord::bound_to_pane`]: every
    /// session-scoped field unset) — ONLY while `predecessor_id` is still the
    /// ONE open, confirmed record on the successor's terminal, and no OPEN
    /// record is keyed by the successor's id. The check and the open happen
    /// under one lock, so no write can land between them.
    ///
    /// The open is exactly [`Self::record_open`]'s. `successor` must carry
    /// `confirmed_at`: that is what makes the open close the predecessor as
    /// `superseded-terminal-reuse` in the same persisted write. The
    /// predecessor is CLOSED, not re-keyed: its id ran, so its record — its
    /// finish, its coord handle, its gate binding — stays its own, and the
    /// successor starts with none of them (the reason
    /// [`Self::rekey_identity_if_unchanged`] refuses a confirmed record).
    ///
    /// The guards are the re-key's, adapted: the single-record guard (two open
    /// records on one pane leave which one it ran ambiguous), the occupied
    /// guard (a successor id that keys an open record elsewhere is that pane's,
    /// and opening it here would pull the record across panes; a CLOSED record
    /// under the id is re-opened, as a `/resume` of it), and the compare-and-set
    /// on the predecessor.
    ///
    /// ## The dead-pane arm (`evict_dead`)
    ///
    /// `evict_dead` names a terminal the caller found ABSENT from its live set
    /// (`TerminalManager::rebind_live_terminal_ids`). An open record keyed by
    /// the successor's id that [`evictable_dead_occupant`] admits — open on
    /// exactly that non-blank terminal, no `task_run_id`, never bound to a
    /// terminal or matched by id by THIS process — is no longer an occupant to
    /// protect: it is the session's own earlier record, left by the prior
    /// process on a pane that is gone. After a runner restart such a record is
    /// held open on its dead pane for the lazy boot restore, and an operator
    /// `/resume` of that session in a live, confirmed pane (or the restore's
    /// own tab resuming it without a SessionStart hook) is exactly this call.
    /// The worker and bound-by-this-process checks are made HERE, under the
    /// lock, so they also re-check the caller's read: a record this process
    /// opened, re-keyed, re-terminaled or found alive on its own terminal id
    /// since is not evicted. What does NOT protect a record is a poll
    /// KeepAlive through the `(page_id, title, working_dir)` fallback, or the
    /// boot restore's `mark_restore_pending` stamp — neither binds it.
    ///
    /// It is EVICTED in the same write, the way
    /// [`Self::rekey_identity_over_dead_pane_if_unchanged`] evicts one: removed
    /// from the map, and the successor opened in its place as a new record
    /// that first takes the occupant's SESSION-scoped fields through the one
    /// eviction carry, [`inherit_session_fields`] — name, handle, tenant, gate
    /// binding, adoption provenance, spawn-time device default, the earlier
    /// `opened_at`, its finish group (so a finished session resumed here reads
    /// exactly as it would had its record been closed first and re-opened by
    /// the closed-occupant arm below or by the SessionStart hook; neither
    /// clears a finish), and — only when they are THIS boot's — its restore
    /// stamps (`restored_from_boot_at`, `restore_tier`, `restore_pending_at`),
    /// since then the pane bound here is the run this process is restoring and
    /// the census and the verified-resume promotion must still find them. What
    /// is NOT carried is the gone pane's own: terminal, page, zone, title,
    /// account, grade, its wind-down stamps, and a PRIOR boot's restore stamps.
    /// That is why the record is not merged through [`Self::open_locked`]'s
    /// sticky path, which keeps all of those. The predecessor is closed `superseded-terminal-reuse` exactly as
    /// on the ordinary arm. Any other open occupant, or `evict_dead` blank or
    /// `None`, still refuses ([`SuccessorOutcome::Occupied`]).
    pub fn open_successor_if_unchanged(
        &self,
        predecessor_id: &str,
        successor: TerminalSessionRecord,
        evict_dead: Option<&str>,
    ) -> SuccessorOutcome {
        let terminal_id = successor.terminal_id.clone();
        if terminal_id.trim().is_empty()
            || successor.confirmed_at.is_none()
            || successor.claude_session_id == predecessor_id
        {
            return SuccessorOutcome::Stale;
        }
        let now = Utc::now().timestamp_millis();
        let (merged, superseded, runs) = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on open_successor_if_unchanged");
                    return SuccessorOutcome::Unavailable;
                }
            };
            let mut on_terminal = m
                .values()
                .filter(|r| r.state == "open" && r.terminal_id == terminal_id);
            let unchanged = match (on_terminal.next(), on_terminal.next()) {
                (Some(only), None) => {
                    only.claude_session_id == predecessor_id && only.confirmed_at.is_some()
                }
                _ => false,
            };
            if !unchanged {
                return SuccessorOutcome::Stale;
            }
            let successor_id = successor.claude_session_id.clone();
            let boot_ms = self.boot_ms.load(Ordering::Relaxed);
            let mut evicted = match m.get(&successor_id) {
                Some(occupant) if occupant.state == "open" => {
                    let bound = self.bound_by_this_process(&successor_id);
                    if !evictable_dead_occupant(occupant, evict_dead, bound) {
                        return SuccessorOutcome::Occupied;
                    }
                    m.remove(&successor_id)
                }
                _ => None,
            };
            // Run ledger: the evicted record's run ended with its pane.
            let evicted_run = evicted
                .as_mut()
                .and_then(|o| end_evicted_run(o, process_boot_ms(), &self.run_counter));
            let mut successor = successor;
            if let Some(occupant) = &evicted {
                inherit_session_fields(&mut successor, occupant, boot_ms);
            }
            // An evicted record's successor carries that SESSION's facts
            // (`inherit_session_fields` above); it is new to the map only
            // because its own record was just removed, so it must not take
            // the live pane's (review r9 A3).
            let inherit = if evicted.is_some() {
                PaneInherit::Never
            } else {
                PaneInherit::FromPane
            };
            let bound = self.bound_by_this_process(&successor_id);
            self.continue_held_run(&mut m, &successor);
            let (mut merged, superseded, mut runs) =
                Self::open_locked(&mut m, successor, now, inherit, bound, &self.run_counter);
            runs.ends.extend(evicted_run);
            if let Some(occupant) = &evicted {
                // `open_locked` stamps a brand-new record's `opened_at` with
                // `now`; the session first opened when its evicted record did.
                if let Some(entry) = m.get_mut(&successor_id) {
                    entry.opened_at = entry.opened_at.min(occupant.opened_at);
                    merged = entry.clone();
                }
                info!(
                    terminal_id = %terminal_id,
                    session = %successor_id,
                    evicted_from_dead_terminal = %occupant.terminal_id,
                    "session_lifecycle_store: successor opened over its own record on a gone pane — that record was evicted"
                );
            }
            self.note_bound(&successor_id, &terminal_id);
            self.persist(m, &open_deltas(&merged, &superseded));
            (merged, superseded, runs)
        };
        let written = merged.clone();
        self.finish_open(merged, superseded, runs);
        SuccessorOutcome::Opened(Box::new(written))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const DIR_A: &str = "/home/u/.claude-gmail";
    const DIR_B: &str = "/home/u/.claude-paktis";

    fn open_store() -> (tempfile::TempDir, SessionLifecycleStore) {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        (dir, store)
    }

    /// An open record for `sid` on `terminal_id` under `config_dir`.
    fn rec(sid: &str, terminal_id: &str, config_dir: Option<&str>) -> TerminalSessionRecord {
        TerminalSessionRecord {
            resume_flags: None,
            claude_session_id: sid.to_string(),
            config_dir: config_dir.map(str::to_string),
            working_dir: Some("/repo".to_string()),
            page_id: "default".to_string(),
            zone_index: UNZONED_ZONE_INDEX,
            title: None,
            terminal_id: terminal_id.to_string(),
            opened_at: 0,
            last_seen_at: 0,
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
            provider: DEFAULT_PROVIDER.to_string(),
            origin: Some(ORIGIN_AUTHORITATIVE.to_string()),
            restore_pending_at: None,
            awaiting_account_since: None,
            confirmed_at: Some(1),
            handle: None,
            account_label: None,
            account_wrapper: None,
            session_name: None,
            name_source: None,
            tenant_id: None,
            task_run_id: None,
            bypass_permissions: None,
            restored_from_boot_at: None,
            restore_tier: None,
            finished_at: None,
            wind_down_outcome: None,
            wind_down_at: None,
            wind_down_arm: None,
            finish_reason: None,
            finish_synced: false,
            finish_coord_session_id: None,
            finish_coord_readdressed: false,
            spawn_device_default: None,
            adopted_from: None,
            last_session_start_at: None,
            gate_id: None,
            gate_consuming_device_id: None,
            gate_bound_boot_ms: None,
            pane_native_terminal: None,
            spawn: None,
            run: Default::default(),
            gate_dispatched_at: None,
            lane: crate::session::session_lifecycle_store::SessionLane::Pty,
        }
    }

    fn dir_update(dir: &str) -> SessionIdentityUpdate {
        SessionIdentityUpdate {
            config_dir: Some(dir.to_string()),
            ..Default::default()
        }
    }

    /// The write lands only while the record still matches the expectation.
    /// A moved terminal, a changed dir or a closed record is `Stale`, and
    /// nothing is written.
    #[test]
    fn a_compare_and_set_identity_write_lands_only_on_the_expected_record() {
        let (_d, store) = open_store();
        store.record_open(rec("cas-1", "term-1", Some(DIR_A)));

        // Moved to another terminal since the caller's read.
        assert!(matches!(
            store.update_identity_if_unchanged("cas-1", "term-0", Some(DIR_A), &dir_update(DIR_B)),
            IdentityCas::Stale
        ));
        // Config dir changed since the caller's read.
        assert!(matches!(
            store.update_identity_if_unchanged("cas-1", "term-1", None, &dir_update(DIR_B)),
            IdentityCas::Stale
        ));
        assert_eq!(
            store.get("cas-1").unwrap().config_dir.as_deref(),
            Some(DIR_A),
            "a stale expectation writes nothing"
        );

        // Still matching: written.
        let written =
            store.update_identity_if_unchanged("cas-1", "term-1", Some(DIR_A), &dir_update(DIR_B));
        assert!(matches!(written, IdentityCas::Written(_)), "{written:?}");
        assert_eq!(
            store.get("cas-1").unwrap().config_dir.as_deref(),
            Some(DIR_B)
        );
        // The same overlay again changes nothing.
        assert!(matches!(
            store.update_identity_if_unchanged("cas-1", "term-1", Some(DIR_B), &dir_update(DIR_B)),
            IdentityCas::NoChange
        ));

        // A closed record is never written.
        store.record_close("cas-1", "exited");
        assert!(matches!(
            store.update_identity_if_unchanged("cas-1", "term-1", Some(DIR_B), &dir_update(DIR_A)),
            IdentityCas::Stale
        ));
        assert!(matches!(
            store.update_identity_if_unchanged("cas-ghost", "term-1", None, &dir_update(DIR_A)),
            IdentityCas::Missing
        ));
    }

    /// A blank or whitespace `config_dir` is "not reported": it never clears a
    /// stored dir, and an overlay carrying only that is empty. A real dir is
    /// not.
    #[test]
    fn a_blank_config_dir_in_an_identity_update_is_not_reported() {
        let (_d, store) = open_store();
        store.record_open(rec("cas-blank", "term-1", Some(DIR_A)));

        for blank in ["", "   "] {
            assert!(!store.update_identity("cas-blank", &dir_update(blank)));
            assert!(dir_update(blank).normalized().is_empty(), "{blank:?}");
        }
        assert_eq!(
            store.get("cas-blank").unwrap().config_dir.as_deref(),
            Some(DIR_A)
        );
        assert!(!dir_update(DIR_B).normalized().is_empty());
    }
    /// The compare-and-set re-key: a stale expectation, or a new id that
    /// already keys a record, writes nothing; a matching record moves to the
    /// new id with the provider row's grade and dir in the same write.
    #[test]
    fn a_compare_and_set_rekey_moves_the_record_with_its_identity_in_one_write() {
        let (_d, store) = open_store();
        let mut pinned = rec("rk-old", "term-1", Some(DIR_A));
        pinned.origin = Some(ORIGIN_AUTHORITATIVE.to_string());
        pinned.confirmed_at = None;
        store.record_open(pinned);
        store.record_open(rec("rk-taken", "term-2", Some(DIR_A)));

        assert!(matches!(
            store.rekey_identity_if_unchanged(
                "rk-old",
                "rk-new",
                "term-0",
                Some(DIR_A),
                &dir_update(DIR_B),
                5
            ),
            RekeyOutcome::Stale
        ));
        assert!(matches!(
            store.rekey_identity_if_unchanged(
                "rk-old",
                "rk-taken",
                "term-1",
                Some(DIR_A),
                &dir_update(DIR_B),
                5
            ),
            RekeyOutcome::Occupied
        ));
        assert!(
            store.get("rk-old").is_some(),
            "a refused re-key writes nothing"
        );

        let out = store.rekey_identity_if_unchanged(
            "rk-old",
            "rk-new",
            "term-1",
            Some(DIR_A),
            &dir_update(DIR_B),
            5,
        );
        assert!(matches!(out, RekeyOutcome::Rekeyed(_)), "{out:?}");
        assert!(store.get("rk-old").is_none());
        let moved = store.get("rk-new").unwrap();
        assert_eq!(moved.claude_session_id, "rk-new");
        assert_eq!(moved.terminal_id, "term-1");
        assert_eq!(moved.config_dir.as_deref(), Some(DIR_B));
        assert_eq!(moved.origin.as_deref(), Some(ORIGIN_OBSERVED));
        assert_eq!(moved.confirmed_at, Some(5));
    }

    /// Re-keying over a record left on a dead pane: an occupant on another
    /// terminal than the one named dead still refuses; the one on the dead
    /// pane is replaced in the same write, and its session-scoped fields
    /// (name, gate) carry over while the pane's own fields stay.
    #[test]
    fn a_rekey_over_a_dead_panes_record_evicts_it_and_keeps_its_session_fields() {
        let (_d, store) = open_store();
        let mut pinned = rec("rk-pin", "term-live", Some(DIR_A));
        pinned.confirmed_at = None;
        pinned.title = Some("pane title".to_string());
        store.record_open(pinned);
        let mut stale = rec("rk-sess", "term-dead", Some(DIR_A));
        stale.session_name = Some("the session".to_string());
        stale.gate_id = Some("0f6b6b2e-8a52-4a4f-9a51-6a3c4c0d7a11".to_string());
        store.record_open(stale);
        // A prior-boot leftover: loaded from disk, never bound by this process.
        store.forget_bound_for_test("rk-sess");

        assert!(matches!(
            store.rekey_identity_over_dead_pane_if_unchanged(
                "rk-pin",
                "rk-sess",
                "term-live",
                Some(DIR_A),
                "term-other",
                &dir_update(DIR_B),
                7
            ),
            RekeyOutcome::Occupied
        ));
        assert_eq!(store.get("rk-sess").unwrap().terminal_id, "term-dead");
        assert!(store.get("rk-pin").is_some());

        let out = store.rekey_identity_over_dead_pane_if_unchanged(
            "rk-pin",
            "rk-sess",
            "term-live",
            Some(DIR_A),
            "term-dead",
            &dir_update(DIR_B),
            7,
        );
        assert!(matches!(out, RekeyOutcome::Rekeyed(_)), "{out:?}");
        assert!(store.get("rk-pin").is_none());
        let moved = store.get("rk-sess").unwrap();
        assert_eq!(moved.terminal_id, "term-live");
        assert_eq!(moved.config_dir.as_deref(), Some(DIR_B));
        assert_eq!(moved.title.as_deref(), Some("pane title"));
        assert_eq!(moved.session_name.as_deref(), Some("the session"));
        assert_eq!(
            moved.gate_id.as_deref(),
            Some("0f6b6b2e-8a52-4a4f-9a51-6a3c4c0d7a11")
        );
        assert_eq!(moved.confirmed_at, Some(7));
        assert_eq!(
            store
                .open_records()
                .iter()
                .filter(|r| r.claude_session_id == "rk-sess")
                .count(),
            1
        );
    }

    /// The successor write's dead-pane arm: an open record under the
    /// successor id refuses (`Occupied`) unless it sits on exactly the
    /// non-blank terminal named dead. That one is evicted in the same write:
    /// the successor takes the live pane with only the occupant's
    /// session-scoped fields (its finish included), and the predecessor is closed.
    ///
    /// Mutation check: comparing `occupant.terminal_id` with anything but
    /// `dead` (e.g. dropping the comparison) admits the `term-other` call.
    #[test]
    fn open_successor_over_a_dead_panes_record_evicts_only_that_terminal() {
        let (_d, store) = open_store();
        store.record_open(rec("os-pred", "term-live", Some(DIR_A)));
        let mut stale = rec("os-sess", "term-dead", Some(DIR_A));
        stale.session_name = Some("the session".to_string());
        stale.gate_id = Some("0f6b6b2e-8a52-4a4f-9a51-6a3c4c0d7a11".to_string());
        stale.restore_pending_at = Some(5);
        stale.finished_at = Some(4);
        store.record_open(stale);
        store.forget_bound_for_test("os-sess");
        let occupant_opened_at = store.get("os-sess").unwrap().opened_at;
        let successor = || {
            let mut s = rec("os-sess", "term-live", Some(DIR_B));
            s.confirmed_at = Some(2);
            s.title = Some("pane title".to_string());
            s
        };

        for evict_dead in [None, Some(""), Some("  "), Some("term-other")] {
            assert!(
                matches!(
                    store.open_successor_if_unchanged("os-pred", successor(), evict_dead),
                    SuccessorOutcome::Occupied
                ),
                "{evict_dead:?}"
            );
            assert_eq!(store.get("os-sess").unwrap().terminal_id, "term-dead");
            assert_eq!(store.get("os-pred").unwrap().state, "open");
        }

        let out = store.open_successor_if_unchanged("os-pred", successor(), Some("term-dead"));
        assert!(matches!(out, SuccessorOutcome::Opened(_)), "{out:?}");
        let moved = store.get("os-sess").unwrap();
        assert_eq!(
            (moved.state.as_str(), moved.terminal_id.as_str()),
            ("open", "term-live")
        );
        assert_eq!(moved.config_dir.as_deref(), Some(DIR_B));
        assert_eq!(moved.title.as_deref(), Some("pane title"));
        assert_eq!(moved.session_name.as_deref(), Some("the session"));
        assert_eq!(
            moved.gate_id.as_deref(),
            Some("0f6b6b2e-8a52-4a4f-9a51-6a3c4c0d7a11")
        );
        assert_eq!(moved.opened_at, occupant_opened_at);
        assert_eq!(
            moved.restore_pending_at, None,
            "the gone pane's restore stamp is not this run's"
        );
        assert_eq!(
            moved.finished_at,
            Some(4),
            "the finish is the session's, carried as a re-open keeps it"
        );
        let pred = store.get("os-pred").unwrap();
        assert_eq!(pred.state, "closed");
        assert_eq!(
            pred.close_reason.as_deref(),
            Some(CLOSE_REASON_SUPERSEDED_TERMINAL_REUSE)
        );
        assert_eq!(
            store
                .open_records()
                .iter()
                .filter(|r| r.claude_session_id == "os-sess")
                .count(),
            1
        );
    }

    /// Review r2 A1/A6, r3 A2: the eviction rule is the store's, under its
    /// lock, and the same for both evicting paths. A held occupant (terminal
    /// `""`, with `evict_dead` `""`), a worker occupant (carrying
    /// `task_run_id`, on its task run id) and an occupant THIS process bound
    /// (opened through `record_open`, or matched by id by the poll) each
    /// refuse, on the successor write and on the re-key. The held and worker
    /// occupants are made prior-boot leftovers first, so only their own term
    /// refuses them.
    ///
    /// Mutation checks: dropping the blank-terminal term of
    /// `evictable_dead_occupant` admits the held case; dropping its
    /// `task_run_id` term admits the worker; dropping its
    /// `bound_by_this_process` term admits the this-boot and matched cases.
    #[test]
    fn an_eviction_refuses_a_held_a_worker_or_a_this_boot_occupant() {
        for (case, occupant_terminal, dead) in [
            ("held", "", ""),
            ("worker", "run-9", "run-9"),
            ("this-boot", "term-gone", "term-gone"),
            ("matched-by-id", "term-gone", "term-gone"),
        ] {
            let (_d, store) = open_store();
            store.record_open(rec("ev-pred", "term-live", Some(DIR_A)));
            let mut pin = rec("ev-pin", "term-pin", Some(DIR_A));
            pin.confirmed_at = None;
            store.record_open(pin);
            let mut occ = rec("ev-sess", occupant_terminal, Some(DIR_A));
            if case == "worker" {
                occ.task_run_id = Some("run-9".to_string());
            }
            if case == "held" {
                // Detached for an account choice: written exactly, since an
                // open with a blank terminal keeps whatever terminal it had.
                store.restore_record_exact(occ);
            } else {
                store.record_open(occ);
            }
            match case {
                "held" | "worker" => store.forget_bound_for_test("ev-sess"),
                "matched-by-id" => {
                    // A prior-boot leftover the poll then found alive on its
                    // own terminal id.
                    store.forget_bound_for_test("ev-sess");
                    store.note_poll_keep_alive("ev-sess", PollTerminalMatch::Direct);
                }
                _ => {} // opened through `record_open`: bound by this process
            }
            assert_eq!(store.get("ev-sess").unwrap().terminal_id, occupant_terminal);

            let mut succ = rec("ev-sess", "term-live", Some(DIR_B));
            succ.confirmed_at = Some(2);
            assert!(
                matches!(
                    store.open_successor_if_unchanged("ev-pred", succ, Some(dead)),
                    SuccessorOutcome::Occupied
                ),
                "{case}"
            );
            assert!(
                matches!(
                    store.rekey_identity_over_dead_pane_if_unchanged(
                        "ev-pin",
                        "ev-sess",
                        "term-pin",
                        Some(DIR_A),
                        dead,
                        &dir_update(DIR_B),
                        3
                    ),
                    RekeyOutcome::Occupied
                ),
                "{case}"
            );
            let occ = store.get("ev-sess").unwrap();
            assert_eq!(
                (occ.state.as_str(), occ.terminal_id.as_str()),
                ("open", occupant_terminal),
                "{case}"
            );
            assert_eq!(store.get("ev-pred").unwrap().state, "open", "{case}");
            assert!(store.get("ev-pin").is_some(), "{case}");
        }
    }

    /// Review r2 A2: ONE rule for a resumed finished session, whichever path
    /// binds it. S, finished, is resumed in a confirmed pane once by EVICTING
    /// its open record on a gone pane, and once through the closed-occupant
    /// arm (its record closed first, then re-opened by the same successor
    /// write). Both leave the same finish, finish bookkeeping, adoption
    /// provenance, name, handle and spawn-time device default on S's record —
    /// and the re-key's eviction carries them the same way.
    ///
    /// Mutation checks: removing the finish group from
    /// `inherit_session_fields` leaves `finished_at: None` on the eviction
    /// arm and the re-key; removing its `spawn_device_default` carry leaves
    /// S with no default on the eviction arm (open_locked's W-B inherit is
    /// off there) or the seam pin's default on the re-key; either fails
    /// the comparison.
    #[test]
    fn a_resumed_finished_session_reads_the_same_by_eviction_or_by_reopen() {
        let coord_sid = uuid::Uuid::from_u128(7);
        let finished_s = |terminal: &str| {
            let mut s = rec("fin-s", terminal, Some(DIR_A));
            s.finished_at = Some(40);
            s.finish_reason = Some("operator".to_string());
            s.finish_synced = true;
            s.finish_coord_session_id = Some(coord_sid);
            s.finish_coord_readdressed = true;
            s.adopted_from = Some("adopt-src".to_string());
            s.session_name = Some("the work".to_string());
            s.handle = Some("handle-s".to_string());
            s.spawn_device_default = Some(SpawnDeviceDefault {
                tenant_id: Some("tenant-of-s".to_string()),
                unresolvable: false,
            });
            s
        };
        let successor = || {
            let mut s = rec("fin-s", "term-live", Some(DIR_B));
            s.confirmed_at = Some(2);
            s
        };
        type Finish = (
            Option<i64>,
            Option<String>,
            bool,
            Option<uuid::Uuid>,
            bool,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<SpawnDeviceDefault>,
        );
        let finish = |r: &TerminalSessionRecord| -> Finish {
            (
                r.finished_at,
                r.finish_reason.clone(),
                r.finish_synced,
                r.finish_coord_session_id,
                r.finish_coord_readdressed,
                r.adopted_from.clone(),
                r.session_name.clone(),
                r.handle.clone(),
                r.spawn_device_default.clone(),
            )
        };

        // By eviction: S still open on its gone pane.
        let (_d1, evicting) = open_store();
        let mut pred = rec("fin-p", "term-live", Some(DIR_A));
        // The predecessor pane's own spawn default: W-B must not hand it to S.
        pred.spawn_device_default = Some(SpawnDeviceDefault {
            tenant_id: Some("tenant-of-the-pane".to_string()),
            unresolvable: false,
        });
        evicting.record_open(pred);
        evicting.record_open(finished_s("term-gone"));
        evicting.forget_bound_for_test("fin-s");
        assert!(matches!(
            evicting.open_successor_if_unchanged("fin-p", successor(), Some("term-gone")),
            SuccessorOutcome::Opened(_)
        ));
        let by_eviction = evicting.get("fin-s").unwrap();

        // By the closed-occupant arm: S's record closed first.
        let (_d2, reopening) = open_store();
        reopening.record_open(rec("fin-p", "term-live", Some(DIR_A)));
        reopening.record_open(finished_s("term-gone"));
        reopening.record_close("fin-s", "exited");
        assert!(matches!(
            reopening.open_successor_if_unchanged("fin-p", successor(), None),
            SuccessorOutcome::Opened(_)
        ));
        let by_reopen = reopening.get("fin-s").unwrap();

        // By the re-key's eviction.
        let (_d3, rekeying) = open_store();
        let mut pin = rec("fin-pin", "term-live", Some(DIR_A));
        pin.confirmed_at = None;
        pin.spawn_device_default = Some(SpawnDeviceDefault {
            tenant_id: Some("tenant-of-the-seam".to_string()),
            unresolvable: false,
        });
        rekeying.record_open(pin);
        rekeying.record_open(finished_s("term-gone"));
        rekeying.forget_bound_for_test("fin-s");
        assert!(matches!(
            rekeying.rekey_identity_over_dead_pane_if_unchanged(
                "fin-pin",
                "fin-s",
                "term-live",
                Some(DIR_A),
                "term-gone",
                &dir_update(DIR_B),
                3
            ),
            RekeyOutcome::Rekeyed(_)
        ));
        let by_rekey = rekeying.get("fin-s").unwrap();

        assert_eq!(by_eviction.finished_at, Some(40));
        assert_eq!(
            by_eviction
                .spawn_device_default
                .as_ref()
                .and_then(|d| d.tenant_id.as_deref()),
            Some("tenant-of-s"),
            "the session's own spawn default, not the pane's"
        );
        assert_eq!(finish(&by_eviction), finish(&by_reopen));
        assert_eq!(finish(&by_rekey), finish(&by_reopen));
        for r in [&by_eviction, &by_reopen, &by_rekey] {
            assert_eq!(
                (r.state.as_str(), r.terminal_id.as_str()),
                ("open", "term-live")
            );
            assert_eq!(r.task_run_id, None);
        }

        // Review r9 A3: S recorded NO spawn default and NO tenant, on a live
        // pane whose own row carries both. The eviction arm's successor is new
        // to the map only because S's record was just removed, so it must not
        // take the pane's (open_locked's W-B inherit); the closed-occupant arm
        // re-opens an existing record, which never inherits; the re-key's
        // eviction (review r10 A3) copies the occupant's own facts — None
        // included — over the re-keyed seam pin's. All three leave None.
        //
        // Mutation checks: passing `PaneInherit::FromPane` on the eviction arm
        // hands S the pane's default and tenant — the eviction arm fails;
        // dropping rekey_where's occupant copy (of any of the fields below)
        // keeps the pin's — the re-key arm fails.
        let bare_s = |terminal: &str| rec("bare-s", terminal, Some(DIR_A));
        let pane_pred = || {
            let mut p = rec("bare-p", "term-live", Some(DIR_A));
            p.spawn_device_default = Some(SpawnDeviceDefault {
                tenant_id: Some("tenant-of-the-pane".to_string()),
                unresolvable: false,
            });
            p.tenant_id = Some("chosen-by-the-pane".to_string());
            p
        };
        let bare_successor = || {
            let mut s = rec("bare-s", "term-live", Some(DIR_B));
            s.confirmed_at = Some(2);
            s
        };
        let (_d4, evicting) = open_store();
        evicting.record_open(pane_pred());
        evicting.record_open(bare_s("term-gone"));
        evicting.forget_bound_for_test("bare-s");
        assert!(matches!(
            evicting.open_successor_if_unchanged("bare-p", bare_successor(), Some("term-gone")),
            SuccessorOutcome::Opened(_)
        ));
        let (_d5, reopening) = open_store();
        reopening.record_open(pane_pred());
        reopening.record_open(bare_s("term-gone"));
        reopening.record_close("bare-s", "exited");
        assert!(matches!(
            reopening.open_successor_if_unchanged("bare-p", bare_successor(), None),
            SuccessorOutcome::Opened(_)
        ));
        let (_d6, rekeying) = open_store();
        let mut bare_pin = rec("bare-pin", "term-live", Some(DIR_A));
        bare_pin.confirmed_at = None;
        bare_pin.spawn_device_default = Some(SpawnDeviceDefault {
            tenant_id: Some("tenant-of-the-seam".to_string()),
            unresolvable: false,
        });
        bare_pin.tenant_id = Some("chosen-by-the-seam".to_string());
        // Every other field the re-key's eviction copies from the occupant
        // (review r11 A7), so the pin's must not survive it either.
        bare_pin.handle = Some("handle-of-the-seam".to_string());
        bare_pin.gate_id = Some("gate-of-the-seam".to_string());
        bare_pin.gate_consuming_device_id = Some("device-of-the-seam".to_string());
        bare_pin.gate_bound_boot_ms = Some(7);
        bare_pin.gate_dispatched_at = Some("episode-of-the-seam".to_string());
        bare_pin.session_name = Some("name-of-the-seam".to_string());
        bare_pin.name_source = Some("seam".to_string());
        bare_pin.adopted_from = Some("adopted-by-the-seam".to_string());
        rekeying.record_open(bare_pin);
        rekeying.record_open(bare_s("term-gone"));
        rekeying.forget_bound_for_test("bare-s");
        assert!(matches!(
            rekeying.rekey_identity_over_dead_pane_if_unchanged(
                "bare-pin",
                "bare-s",
                "term-live",
                Some(DIR_A),
                "term-gone",
                &dir_update(DIR_B),
                3
            ),
            RekeyOutcome::Rekeyed(_)
        ));
        for (arm, store) in [
            ("eviction", &evicting),
            ("reopen", &reopening),
            ("re-key", &rekeying),
        ] {
            let s = store.get("bare-s").unwrap();
            assert_eq!(
                (s.state.as_str(), s.terminal_id.as_str()),
                ("open", "term-live"),
                "{arm}"
            );
            assert_eq!(s.spawn_device_default, None, "{arm}: no pane default");
            assert_eq!(s.tenant_id, None, "{arm}: no pane tenant");
            assert_eq!(s.handle, None, "{arm}: no pane handle");
            assert_eq!(
                (
                    s.gate_id.as_deref(),
                    s.gate_consuming_device_id.as_deref(),
                    s.gate_bound_boot_ms,
                    s.gate_dispatched_at.as_deref()
                ),
                (None, None, None, None),
                "{arm}: no pane gate"
            );
            assert_eq!(
                (s.session_name.as_deref(), s.name_source.as_deref()),
                (None, None),
                "{arm}: no pane name"
            );
            assert_eq!(s.adopted_from, None, "{arm}: no pane predecessor");
        }
    }

    /// Review r11 A2: the re-key's two arms and the pane's donor mark. A
    /// NON-evicting re-key is the pane's seam pin renamed to the id its
    /// `claude` runs: the mark moves with it, and a new id on the pane
    /// inherits the pin's (B, A). An EVICTING re-key lands the session's own
    /// record (which recorded neither) — unmarked, so it donates nothing and
    /// a new id on the pane inherits nothing.
    ///
    /// Mutation checks: dropping the mark on a non-evicting re-key leaves
    /// the first new id with no tenant; on the evicting arm, keeping the
    /// pin's mark fails the `pane_native_terminal == None` assertion and
    /// keeping the pin's facts fails the `(None, None)` assertion.
    #[test]
    fn a_rekeyed_pin_stays_the_panes_donor_and_an_evicted_session_does_not() {
        let sdd = |t: &str| SpawnDeviceDefault {
            tenant_id: Some(t.to_string()),
            unresolvable: false,
        };
        let pin = |sid: &str| {
            let mut p = rec(sid, "term-live", Some(DIR_A));
            p.confirmed_at = None;
            p.tenant_id = Some("tenant-b".to_string());
            p.spawn_device_default = Some(sdd("tenant-a"));
            p
        };
        let new_id = |sid: &str| {
            let mut n = rec(sid, "term-live", Some(DIR_B));
            n.confirmed_at = None;
            n
        };

        // Non-evicting: P -> X on the live pane.
        let (_d1, store) = open_store();
        store.record_open(pin("nr-pin"));
        assert!(matches!(
            store.rekey_identity_if_unchanged(
                "nr-pin",
                "nr-x",
                "term-live",
                Some(DIR_A),
                &dir_update(DIR_B),
                3
            ),
            RekeyOutcome::Rekeyed(_)
        ));
        assert_eq!(
            store.get("nr-x").unwrap().pane_native_terminal.as_deref(),
            Some("term-live")
        );
        store.record_open(new_id("nr-new"));
        let n = store.get("nr-new").unwrap();
        assert_eq!(
            n.tenant_id.as_deref(),
            Some("tenant-b"),
            "the renamed pin donates"
        );
        assert_eq!(n.spawn_device_default, Some(sdd("tenant-a")));

        // Evicting: P -> X over X's own record on a gone pane.
        let (_d2, store) = open_store();
        store.record_open(pin("ev-pin"));
        store.record_open(rec("ev-x", "term-gone", Some(DIR_A)));
        store.forget_bound_for_test("ev-x");
        assert!(matches!(
            store.rekey_identity_over_dead_pane_if_unchanged(
                "ev-pin",
                "ev-x",
                "term-live",
                Some(DIR_A),
                "term-gone",
                &dir_update(DIR_B),
                3
            ),
            RekeyOutcome::Rekeyed(_)
        ));
        let x = store.get("ev-x").unwrap();
        assert_eq!(x.terminal_id, "term-live");
        assert_eq!(
            x.pane_native_terminal, None,
            "the session's record is no donor"
        );
        assert_eq!(
            (x.tenant_id.clone(), x.spawn_device_default.clone()),
            (None, None)
        );
        store.record_open(new_id("ev-new"));
        let n = store.get("ev-new").unwrap();
        assert_eq!(
            (n.tenant_id, n.spawn_device_default),
            (None, None),
            "no donor on the pane: nothing inherited"
        );
    }

    /// Review r4 A2: restore stamps follow the boot they belong to. An
    /// occupant restored by THIS boot (`restored_from_boot_at == boot_ms`)
    /// hands its `restored_from_boot_at`, `restore_tier` and
    /// `restore_pending_at` to the record written over it; one restored by a
    /// PRIOR boot (`boot_ms - 1`) hands none.
    ///
    /// Mutation check: weakening the `>= boot_ms` test in
    /// `inherit_session_fields` to `is_some()` carries the prior boot's stamps
    /// and fails the first arm.
    #[test]
    fn the_restore_stamp_carry_takes_only_this_boots_stamps() {
        let boot_ms = 1_000_000;
        let occupant = |restored_at: i64| {
            let mut o = rec("rs-sess", "term-gone", Some(DIR_A));
            o.restored_from_boot_at = Some(restored_at);
            o.restore_tier = Some(RESTORE_TIER_FAILED.to_string());
            o.restore_pending_at = Some(restored_at);
            o
        };

        let mut prior = rec("rs-sess", "term-live", Some(DIR_B));
        inherit_session_fields(&mut prior, &occupant(boot_ms - 1), boot_ms);
        assert_eq!(
            (
                prior.restored_from_boot_at,
                prior.restore_tier.as_deref(),
                prior.restore_pending_at
            ),
            (None, None, None),
            "a prior boot's restore is over"
        );

        let mut this_boot = rec("rs-sess", "term-live", Some(DIR_B));
        inherit_session_fields(&mut this_boot, &occupant(boot_ms), boot_ms);
        assert_eq!(
            (
                this_boot.restored_from_boot_at,
                this_boot.restore_tier.as_deref(),
                this_boot.restore_pending_at
            ),
            (Some(boot_ms), Some(RESTORE_TIER_FAILED), Some(boot_ms)),
            "this boot's restore is the run now bound"
        );
    }

    /// The gate's dispatch episode (`gate_dispatched_at`, main #3592) travels
    /// WITH the gate through the eviction carry: an occupant's gate brings its
    /// own episode, `None` included, and never pairs with the record's.
    ///
    /// Mutation check: dropping the episode line from `inherit_session_fields`
    /// leaves the first arm with no episode and the second with the record's.
    #[test]
    fn the_eviction_carry_moves_the_gate_episode_with_the_gate() {
        let boot_ms = 1_000_000;
        let occupant = |episode: Option<&str>| {
            let mut o = rec("gate-sess", "term-gone", Some(DIR_A));
            o.gate_id = Some("gate-g".to_string());
            o.gate_dispatched_at = episode.map(str::to_string);
            o
        };

        let mut carried = rec("gate-sess", "term-live", Some(DIR_B));
        inherit_session_fields(&mut carried, &occupant(Some("episode-e")), boot_ms);
        assert_eq!(
            (
                carried.gate_id.as_deref(),
                carried.gate_dispatched_at.as_deref()
            ),
            (Some("gate-g"), Some("episode-e")),
            "the occupant's gate keeps its episode"
        );

        let mut pinned = rec("gate-sess", "term-live", Some(DIR_B));
        pinned.gate_dispatched_at = Some("episode-of-the-pin".to_string());
        inherit_session_fields(&mut pinned, &occupant(None), boot_ms);
        assert_eq!(
            (
                pinned.gate_id.as_deref(),
                pinned.gate_dispatched_at.as_deref()
            ),
            (Some("gate-g"), None),
            "an occupant gate with no episode never pairs with the record's"
        );
    }

    /// Review r4 A4: every write that binds a session to a terminal marks it
    /// bound by this process — `rebind_terminal`, a re-key (under its NEW
    /// id), and the successor open — so a dead-pane eviction never takes it.
    ///
    /// Mutation check: deleting the `note_bound` call from any of the three
    /// leaves its arm unbound and fails that arm's assertion.
    #[test]
    fn every_bind_write_marks_the_session_bound_by_this_process() {
        // rebind_terminal
        let (_d, store) = open_store();
        store.record_open(rec("bd-rebind", "term-a", Some(DIR_A)));
        store.forget_bound_for_test("bd-rebind");
        store.rebind_terminal("bd-rebind", "term-b", 0);
        assert!(store.bound_by_this_process("bd-rebind"), "rebind_terminal");

        // a re-key, under its new id
        let (_d, store) = open_store();
        store.record_open(rec("bd-old", "term-a", Some(DIR_A)));
        store.forget_bound_for_test("bd-old");
        assert!(matches!(
            store.rekey_session("bd-old", "bd-new"),
            RekeyOutcome::Rekeyed(_)
        ));
        assert!(store.bound_by_this_process("bd-new"), "re-key's new id");

        // the successor open
        let (_d, store) = open_store();
        store.record_open(rec("bd-pred", "term-live", Some(DIR_A)));
        store.record_open(rec("bd-succ", "term-gone", Some(DIR_A)));
        store.record_close("bd-succ", "exited");
        store.forget_bound_for_test("bd-succ");
        let mut succ = rec("bd-succ", "term-live", Some(DIR_B));
        succ.confirmed_at = Some(2);
        assert!(matches!(
            store.open_successor_if_unchanged("bd-pred", succ, None),
            SuccessorOutcome::Opened(_)
        ));
        assert!(store.bound_by_this_process("bd-succ"), "successor open");
    }

    /// Review r4 A5: `record_open` marks a bind by the INCOMING write's
    /// terminal, not the merged record's. A re-record reporting no terminal
    /// over a prior-boot row (whose terminal is sticky) binds nothing, so
    /// that row stays evictable; a write naming a terminal binds.
    ///
    /// Mutation check: marking by the merged record's terminal binds the
    /// blank re-record and fails the `!bound_by_this_process` assertion
    /// ("a blank incoming terminal is not a bind").
    #[test]
    fn record_open_binds_only_when_the_write_names_a_terminal() {
        let (_d, store) = open_store();
        store.record_open(rec("bo-sess", "term-gone", Some(DIR_A)));
        store.forget_bound_for_test("bo-sess");
        store.record_open(rec("bo-sess", "", Some(DIR_A)));
        assert_eq!(store.get("bo-sess").unwrap().terminal_id, "term-gone");
        assert!(
            !store.bound_by_this_process("bo-sess"),
            "a blank incoming terminal is not a bind"
        );
        store.record_open(rec("bo-sess", "term-new", Some(DIR_A)));
        assert!(store.bound_by_this_process("bo-sess"));
    }

    /// Review r4 A6: `prune` keeps the bound-by-this-process set to ids that
    /// still have a record, so it does not grow for the process's life.
    ///
    /// Mutation check: deleting the `retain` in `prune` keeps `pr-gone`.
    #[test]
    fn prune_drops_bound_marks_of_records_that_are_gone() {
        let (_d, store) = open_store();
        store.record_open(rec("pr-kept", "term-1", Some(DIR_A)));
        store.record_open(rec("pr-gone", "term-2", Some(DIR_A)));
        store.remove_session("pr-gone");
        assert!(store.bound_by_this_process("pr-gone"));
        store.prune(
            Utc::now().timestamp_millis(),
            &["term-1".to_string()].into_iter().collect(),
        );
        assert!(store.bound_by_this_process("pr-kept"));
        assert!(!store.bound_by_this_process("pr-gone"));
    }

    /// Re-key the fresh pin `rk-pin` on `term-live` over the session's record
    /// `rk-sess` left open on `term-dead`, and return the record as moved.
    fn rekey_over_dead_pane(store: &SessionLifecycleStore) -> TerminalSessionRecord {
        let out = store.rekey_identity_over_dead_pane_if_unchanged(
            "rk-pin",
            "rk-sess",
            "term-live",
            Some(DIR_A),
            "term-dead",
            &dir_update(DIR_B),
            7,
        );
        assert!(matches!(out, RekeyOutcome::Rekeyed(_)), "{out:?}");
        store.get("rk-sess").unwrap()
    }

    /// Review A1 on #3707: the relaunch flags were derived from the session's
    /// first launch, which only the record on the dead pane saw, and the
    /// re-key carries them. Left at the fresh pin's `None`, the live pane's
    /// next hook report (not a `startup`) would close the slot with a refusal,
    /// and as the first write wins, every later relaunch would drop the flags.
    #[test]
    fn a_rekey_over_a_dead_panes_record_keeps_its_relaunch_flags() {
        use crate::session::resume_argv::ResumeFlags;
        let (_d, store) = open_store();
        let mut pinned = rec("rk-pin", "term-live", Some(DIR_A));
        pinned.confirmed_at = None;
        store.record_open(pinned);
        store.record_open(rec("rk-sess", "term-dead", Some(DIR_A)));
        // A prior-boot leftover: this process did not bind it.
        store.forget_bound_for_test("rk-sess");
        let flags = ResumeFlags::Replay {
            flags: vec!["--verbose".to_string()],
        };
        assert_eq!(
            store.set_resume_flags("rk-sess", "term-dead", Some("startup"), flags.clone()),
            ResumeFlagsWrite::Written
        );

        let moved = rekey_over_dead_pane(&store);
        assert_eq!(moved.terminal_id, "term-live");
        assert_eq!(moved.resume_flags, Some(flags.clone()));
        // The live pane's next report finds the slot already filled.
        assert_eq!(
            store.set_resume_flags(
                "rk-sess",
                "term-live",
                Some("resume"),
                ResumeFlags::Replay { flags: Vec::new() }
            ),
            ResumeFlagsWrite::AlreadySet
        );
        assert_eq!(store.get("rk-sess").unwrap().resume_flags, Some(flags));
    }

    /// Review A2 on #3707: the gate's dispatch episode travels WITH the gate.
    /// Adopting the occupant's gate adopts its episode, and replaces an
    /// episode the fresh pin carried for another gate, even with `None`.
    #[test]
    fn a_rekey_over_a_dead_panes_record_keeps_its_gates_dispatch_episode() {
        const GATE: &str = "0f6b6b2e-8a52-4a4f-9a51-6a3c4c0d7a11";
        const EPISODE: &str = "2026-12-14T10:00:00.000000Z";

        // The occupant's gate comes with the episode it was claimed under.
        let (_d, store) = open_store();
        let mut pinned = rec("rk-pin", "term-live", Some(DIR_A));
        pinned.confirmed_at = None;
        store.record_open(pinned);
        let mut stale = rec("rk-sess", "term-dead", Some(DIR_A));
        stale.gate_id = Some(GATE.to_string());
        stale.gate_dispatched_at = Some(EPISODE.to_string());
        store.record_open(stale);
        store.forget_bound_for_test("rk-sess");
        let moved = rekey_over_dead_pane(&store);
        assert_eq!(moved.gate_id.as_deref(), Some(GATE));
        assert_eq!(moved.gate_dispatched_at.as_deref(), Some(EPISODE));

        // A pin bound to another gate under another episode: the occupant's
        // gate replaces both, its unknown episode included.
        let (_d2, store) = open_store();
        let mut pinned = rec("rk-pin", "term-live", Some(DIR_A));
        pinned.confirmed_at = None;
        pinned.gate_id = Some("7a2d4c1e-3b5f-4e6a-8c9d-0e1f2a3b4c5d".to_string());
        pinned.gate_dispatched_at = Some("2026-12-01T00:00:00.000000Z".to_string());
        store.record_open(pinned);
        let mut stale = rec("rk-sess", "term-dead", Some(DIR_A));
        stale.gate_id = Some(GATE.to_string());
        store.record_open(stale);
        store.forget_bound_for_test("rk-sess");
        let moved = rekey_over_dead_pane(&store);
        assert_eq!(moved.gate_id.as_deref(), Some(GATE));
        assert_eq!(moved.gate_dispatched_at, None);
    }
}
