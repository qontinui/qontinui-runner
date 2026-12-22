//! Open-and-confirm of the id a pane runs NOW, as one atomic write (plan
//! `2026-11-27-in-tab-resume-leaves-the-tab-record-on-its-startup-id`, Phase 1).
//!
//! Two writers record "the provider is running session S on terminal T": the
//! SessionStart hook route (`POST /control/session-open`) and the reconcile
//! tick's resume adoption (`session::reconcile::resume_adoption`, which reads
//! the pane's own provider row). Both do the same three things — open the row,
//! confirm it, stamp it as the process now running in the terminal — and both go
//! through [`SessionLifecycleStore::record_open_confirmed`], so they cannot
//! diverge.
//!
//! The hook writes unconditionally. The tick DECIDED its write from evidence
//! read earlier, and the hook, a restore or a migration may have written in
//! between, so the tick passes an [`AdoptionGuard`]: the write lands only if the
//! terminal's ranked open row, and the row S itself was open on, are still what
//! the decision was made against. Both checks and the three writes happen under
//! the one `map` lock (lock order `map` then hooks, as
//! [`SessionLifecycleStore::ranked_open_id`]), so nothing can land between the
//! check and the write. [`SessionLifecycleStore::update_identity_if_unchanged`]
//! cannot do this: it guards identity fields only.

use super::*;

/// What an adoption was decided against. The write lands only while both still
/// hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionGuard {
    /// The id ranked first among the terminal's open rows
    /// ([`SessionLifecycleStore::latest_open_on_terminal`]'s order) when the
    /// decision was made; `None` when the terminal had no open row.
    pub ranked_open_id: Option<String>,
    /// The terminal the adopted id's row was OPEN on when the decision was made;
    /// `None` when the row was absent or closed. A row that moved to another
    /// terminal since (a migration) must not be re-terminaled by a stale
    /// decision.
    pub target_open_terminal: Option<String>,
}

/// What [`SessionLifecycleStore::record_open_confirmed`] did.
#[derive(Debug, Clone)]
pub enum OpenConfirmed {
    /// Opened, confirmed and stamped; carries the record as written.
    Written(Box<TerminalSessionRecord>),
    /// The guard no longer held: nothing was written. The caller decides again
    /// from fresh evidence.
    Stale,
    /// The store's lock was poisoned: nothing was written.
    Unavailable,
}

impl SessionLifecycleStore {
    /// [`Self::record_open`] of `rec`, then [`Self::confirm_session`] and
    /// [`Self::note_session_start_hook`] for its id, under ONE `map` lock and
    /// one durable write. `guard` `None` is the unconditional hook write; `Some`
    /// writes only while it still holds (see [`AdoptionGuard`]).
    ///
    /// `rec` is opened exactly as `record_open` opens it (an UNCONFIRMED
    /// incoming evicts only unconfirmed siblings; confirmation follows and runs
    /// no supersede scan), so a pane's confirmed startup row stays open beside
    /// the adopted one.
    pub fn record_open_confirmed(
        &self,
        rec: TerminalSessionRecord,
        guard: Option<&AdoptionGuard>,
    ) -> OpenConfirmed {
        let id = rec.claude_session_id.clone();
        let terminal_id = rec.terminal_id.clone();
        let (merged, superseded, runs) = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on record_open_confirmed");
                    return OpenConfirmed::Unavailable;
                }
            };
            if let Some(guard) = guard {
                let ranked = self.ranked_open_id(&m, &terminal_id, |_| true);
                let target_terminal = m
                    .get(&id)
                    .filter(|r| r.state == "open")
                    .map(|r| r.terminal_id.clone());
                if ranked != guard.ranked_open_id || target_terminal != guard.target_open_terminal {
                    return OpenConfirmed::Stale;
                }
                // Moving the id's open row off another pane is an eviction of
                // that pane's record, and a live set can miss a pane: the same
                // test every other move off a gone pane passes
                // ([`evictable_dead_occupant`]: never a worker's record, never
                // one this process bound). A held row (blank terminal) is not
                // on another pane.
                if let Some(row) = m.get(&id).filter(|r| {
                    r.state == "open"
                        && !r.terminal_id.trim().is_empty()
                        && r.terminal_id != terminal_id
                }) {
                    let bound = self.bound_by_this_process(&id);
                    if !evictable_dead_occupant(row, Some(row.terminal_id.as_str()), bound) {
                        return OpenConfirmed::Stale;
                    }
                }
            }
            let now = Utc::now().timestamp_millis();
            let launch_facts = rec.spawn.clone();
            // `open_locked` normalizes `rec`; the bind is the INCOMING
            // terminal, as in `record_open`.
            let (_, superseded, mut runs) =
                Self::open_locked(&mut m, rec, now, PaneInherit::FromPane);
            self.note_bound(&id, &terminal_id);
            let pane_facts = m
                .values()
                .filter(|o| {
                    o.state == "open" && o.terminal_id == terminal_id && o.claude_session_id != id
                })
                .chain(superseded.iter())
                .find_map(|o| o.spawn.clone());
            let merged = match m.get_mut(&id) {
                Some(entry) => {
                    if entry.confirmed_at.is_none() {
                        entry.confirmed_at = Some(now);
                    }
                    entry.last_session_start_at = Some(now);
                    // Confirmation is what makes an open record a run (as in
                    // `confirm_session`); the merge above may already have
                    // claimed its start when `rec` arrived confirmed.
                    // An entry whose run already ended (a terminal-only
                    // restore) begins its next one: `rec` arrived unconfirmed,
                    // so the merge above did not.
                    if begin_next_interval(entry, now, process_boot_ms()) {
                        // This launch's facts win; the pane's fill in only when
                        // the interval kept none of its own.
                        if launch_facts.is_some() {
                            entry.spawn = launch_facts;
                        } else if entry.spawn.is_none() {
                            entry.spawn = pane_facts;
                        }
                    } else {
                        begin_run_if_due(entry);
                    }
                    runs.began = claim_start(entry, false) || runs.began;
                    entry.clone()
                }
                // `open_locked` inserts the row it merges.
                None => return OpenConfirmed::Unavailable,
            };
            {
                let mut hooks = self.hook_order();
                hooks.0 += 1;
                let seq = hooks.0;
                hooks.1.insert(id.clone(), seq);
            }
            self.persist(m, &open_deltas(&merged, &superseded));
            (merged, superseded, runs)
        };
        self.finish_open(merged.clone(), superseded, runs);
        OpenConfirmed::Written(Box::new(merged))
    }

    /// The id ranked first among each terminal's open rows
    /// ([`Self::latest_open_on_terminal`]'s order), keyed by terminal id. A
    /// terminal with no open row is absent. One lock acquisition, so the answer
    /// is one consistent read.
    pub fn ranked_open_ids_by_terminal(&self) -> HashMap<String, String> {
        let m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on ranked_open_ids_by_terminal");
                return HashMap::new();
            }
        };
        let terminals: std::collections::HashSet<&str> = m
            .values()
            .filter(|r| r.state == "open" && !r.terminal_id.trim().is_empty())
            .map(|r| r.terminal_id.as_str())
            .collect();
        terminals
            .into_iter()
            .filter_map(|t| {
                self.ranked_open_id(&m, t, |_| true)
                    .map(|id| (t.to_string(), id))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn open_store() -> (tempfile::TempDir, SessionLifecycleStore) {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        (dir, store)
    }

    fn rec(sid: &str, terminal_id: &str, confirmed: bool) -> TerminalSessionRecord {
        TerminalSessionRecord {
            claude_session_id: sid.to_string(),
            config_dir: None,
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
            confirmed_at: confirmed.then_some(1),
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
            spawn: None,
            run: Default::default(),
            gate_dispatched_at: None,
            resume_flags: None,
            pane_native_terminal: None,
        }
    }

    /// An unconditional write opens, confirms and stamps in one step, and the
    /// row outranks the pane's confirmed startup row on the terminal.
    #[test]
    fn an_unconditional_open_confirms_stamps_and_ranks_first() {
        let (_d, store) = open_store();
        store.record_open(rec("rcf-pane", "term-1", true));

        let out = store.record_open_confirmed(rec("rcf-resumed", "term-1", false), None);
        let OpenConfirmed::Written(written) = out else {
            panic!("expected Written, got {out:?}");
        };
        assert!(written.confirmed_at.is_some());
        assert!(written.last_session_start_at.is_some());
        assert_eq!(written.origin.as_deref(), Some(ORIGIN_AUTHORITATIVE));
        assert_eq!(
            store
                .latest_open_on_terminal("term-1", "")
                .unwrap()
                .claude_session_id,
            "rcf-resumed"
        );
        assert_eq!(
            store.get("rcf-pane").unwrap().state,
            "open",
            "a CONFIRMED startup row stays open beside the resumed one"
        );
    }

    /// The guard holds only while the terminal's ranked open row is still the
    /// one the decision saw. A write in between makes the call `Stale` and
    /// writes nothing.
    #[test]
    fn a_guarded_open_lands_only_while_the_ranked_row_is_unchanged() {
        let (_d, store) = open_store();
        store.record_open(rec("rcf-p", "term-1", true));
        let guard = AdoptionGuard {
            ranked_open_id: Some("rcf-p".to_string()),
            target_open_terminal: None,
        };

        // A hook write for another id lands between the decision and the write.
        store.record_open_confirmed(rec("rcf-hook", "term-1", false), None);
        let out = store.record_open_confirmed(rec("rcf-x", "term-1", false), Some(&guard));
        assert!(matches!(out, OpenConfirmed::Stale), "{out:?}");
        assert!(store.get("rcf-x").is_none(), "a stale guard writes nothing");
        assert_eq!(
            store
                .latest_open_on_terminal("term-1", "")
                .unwrap()
                .claude_session_id,
            "rcf-hook"
        );

        // Decided against what is there now: lands.
        let guard = AdoptionGuard {
            ranked_open_id: Some("rcf-hook".to_string()),
            target_open_terminal: None,
        };
        let out = store.record_open_confirmed(rec("rcf-x", "term-1", false), Some(&guard));
        assert!(matches!(out, OpenConfirmed::Written(_)), "{out:?}");
    }

    /// The target's own row moving to another terminal since the decision is
    /// also stale: a migration's row is not re-terminaled by an old decision.
    #[test]
    fn a_guarded_open_refuses_a_target_row_that_moved_terminals() {
        let (_d, store) = open_store();
        store.record_open(rec("rcf-p", "term-1", true));
        store.record_open(rec("rcf-x", "term-9", true));
        let guard = AdoptionGuard {
            ranked_open_id: Some("rcf-p".to_string()),
            target_open_terminal: None, // decided while X was closed
        };
        let out = store.record_open_confirmed(rec("rcf-x", "term-1", false), Some(&guard));
        assert!(matches!(out, OpenConfirmed::Stale), "{out:?}");
        assert_eq!(store.get("rcf-x").unwrap().terminal_id, "term-9");
    }

    /// The per-terminal ranked read agrees with `latest_open_on_terminal`, and
    /// a terminal with no open row is absent.
    #[test]
    fn ranked_open_ids_by_terminal_names_the_first_ranked_row_of_each_terminal() {
        let (_d, store) = open_store();
        store.record_open(rec("rk-a", "term-1", true));
        // A second CONFIRMED `record_open` on the terminal would retire rk-a as
        // a superseded sibling (`SessionLifecycleStore::open_locked`), so rk-b is recorded
        // unconfirmed and confirmed afterwards, which runs no supersede scan:
        // the shape a typed `claude --resume` produces beside the pane's row.
        store.record_open(rec("rk-b", "term-1", false));
        store.confirm_session("rk-b");
        store.note_session_start_hook("rk-a");
        store.record_open(rec("rk-c", "term-2", true));
        store.record_open(rec("rk-d", "term-3", true));
        store.record_close("rk-d", "exited");

        let ranked = store.ranked_open_ids_by_terminal();
        assert_eq!(ranked.get("term-1").map(String::as_str), Some("rk-a"));
        assert_eq!(ranked.get("term-2").map(String::as_str), Some("rk-c"));
        assert_eq!(ranked.get("term-3"), None);
        assert_eq!(ranked.len(), 2);
    }
}
