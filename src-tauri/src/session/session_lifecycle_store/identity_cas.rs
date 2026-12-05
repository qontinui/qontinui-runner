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
    /// The successor's id already keys an OPEN record (on any terminal):
    /// refused rather than pull that record onto this pane.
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
    /// keyed by `new_id` is evicted when it is still open on
    /// `dead_terminal_id` — a pane the caller found absent from the terminal
    /// manager. The re-keyed record replaces it in the same write and inherits
    /// its session-scoped fields ([`inherit_session_fields`]). An occupant on
    /// any other terminal (it moved since the caller looked), or a closed one,
    /// still refuses ([`RekeyOutcome::Occupied`]).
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
                dead_terminal_id.is_some_and(|dead| {
                    !dead.trim().is_empty()
                        && occupant.state == "open"
                        && occupant.terminal_id == dead
                })
            },
            |rec| {
                update.apply(rec);
                rec.origin = Some(ORIGIN_OBSERVED.to_string());
                rec.confirmed_at = Some(confirmed_at_ms);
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
    pub fn open_successor_if_unchanged(
        &self,
        predecessor_id: &str,
        successor: TerminalSessionRecord,
    ) -> SuccessorOutcome {
        let terminal_id = successor.terminal_id.clone();
        if terminal_id.trim().is_empty()
            || successor.confirmed_at.is_none()
            || successor.claude_session_id == predecessor_id
        {
            return SuccessorOutcome::Stale;
        }
        let now = Utc::now().timestamp_millis();
        let (merged, superseded) = {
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
            if m.get(&successor.claude_session_id)
                .is_some_and(|r| r.state == "open")
            {
                return SuccessorOutcome::Occupied;
            }
            let (merged, superseded) = Self::open_locked(&mut m, successor, now);
            self.persist(m, &open_deltas(&merged, &superseded));
            (merged, superseded)
        };
        let written = merged.clone();
        self.finish_open(merged, superseded);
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
            gate_dispatched_at: None,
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
}
