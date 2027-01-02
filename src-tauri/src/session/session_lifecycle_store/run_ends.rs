//! An end is owed until it is queued (plan
//! `2027-01-01-session-run-records-count-each-run-once-and-lose-no-end`, D2).
//!
//! The write that closes a record also writes down the end of its run
//! ([`OwedEnd`]), all but the coord session, which is looked up when it is sent. The end is queued after the registry lock
//! is released, and then the mark is cleared. A runner that stops in between
//! leaves the mark, and the next start sends the end
//! ([`SessionLifecycleStore::send_owed_ends`]). Coord keeps the first end of a
//! run, so sending one twice changes nothing.
//!
//! A person's order to end a tab holds the ends of its session
//! ([`SessionLifecycleStore::hold_run_end`]): the order closes the record before
//! it knows whether the tab goes, and the window or the liveness poll may close
//! it too. What is written down meanwhile waits for what really happened.
//!
//! An end is NEVER queued under the registry lock. Queueing asks for the coord
//! session, which takes the lock on all terminals, and
//! `TerminalManager::create` holds that lock while it writes the registry.

use std::collections::HashMap;
use std::sync::MutexGuard;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tracing::warn;
use uuid::Uuid;

use super::{LifecycleDelta, SessionLifecycleStore, TerminalSessionRecord, CLOSE_REASON_EXPLICIT};
use crate::session::run_record_emitter::{
    previous_process_end_ms, process_boot_ms, RunAccounting, RunSnapshot,
};

/// A row whose end the outbox never accepted is dropped this long after its
/// close, so that it cannot stay for ever.
pub(super) const OWED_END_RETENTION_MS: i64 = 30 * 24 * 3600 * 1000;

/// The end of one run. It names its own session, because a
/// record can be re-keyed while it still owes one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwedEnd {
    /// The pane the run was on: where its coord session is looked up.
    pub terminal_id: String,
    pub run: RunSnapshot,
}

impl OwedEnd {
    fn is_of_the_run_of(&self, other: &OwedEnd) -> bool {
        self.run.run_seq == other.run.run_seq
            && self.run.claude_session_id == other.run.claude_session_id
    }
}

/// Write on `rec` that the run end `ended` describes is still to be queued.
/// Returns that end, for the caller to queue once the lock is released.
pub(crate) fn owe_end(
    rec: &mut TerminalSessionRecord,
    ended: &TerminalSessionRecord,
) -> Option<OwedEnd> {
    let end = OwedEnd {
        terminal_id: ended.terminal_id.clone(),
        run: RunSnapshot::from_record(ended, None)?,
    };
    rec.run
        .owed_ends
        .retain(|owed| !owed.is_of_the_run_of(&end));
    rec.run.owed_ends.push(end.clone());
    Some(end)
}

/// [`owe_end`] for a record that was just closed. A run that a previous runner
/// process opened, and that this one never saw alive, ended at its last
/// sighting and not when this process got round to closing it.
pub(super) fn owe_end_of_closed(rec: &mut TerminalSessionRecord) -> Option<OwedEnd> {
    let mut ended = rec.clone();
    if let Some(at) = previous_process_end_ms(rec, process_boot_ms()) {
        ended.closed_at = Some(at);
    }
    owe_end(rec, &ended)
}

/// Move what `from` still owes onto the record that replaces it.
pub(super) fn carry_owed_ends(to: &mut RunAccounting, from: &RunAccounting) {
    for end in &from.owed_ends {
        if !to.owed_ends.iter().any(|owed| owed.is_of_the_run_of(end)) {
            to.owed_ends.push(end.clone());
        }
    }
}

/// The holds on run ends, by session. Its lock is a leaf: it is taken under the
/// registry lock or alone, and takes none itself.
#[derive(Debug, Default)]
pub(super) struct RunEndHolds {
    held: HashMap<String, Held>,
    given_out: u64,
}

#[derive(Debug)]
struct Held {
    nr: u64,
    terminal_id: String,
    /// Runs whose end was written down before the hold. It changes none of them.
    before: Vec<u32>,
    /// The coord session of the tab. Its end is sent when the tab is gone, and
    /// then nobody can tell any more.
    coord_session: Option<Uuid>,
    /// When the window or the poll first said that the process was gone.
    arrival: Option<i64>,
}

impl Held {
    fn holds(&self, session: &str, end: &OwedEnd) -> bool {
        end.run.claude_session_id == session
            && end.terminal_id == self.terminal_id
            && !self.before.contains(&end.run.run_seq)
    }

    /// The run `rec` closed during the hold goes on. `false` when none did.
    fn cancel(&self, rec: &mut TerminalSessionRecord) -> bool {
        let (session, seq) = (rec.claude_session_id.clone(), rec.run.seq);
        let owed = rec.run.owed_ends.len();
        rec.run
            .owed_ends
            .retain(|end| end.run.run_seq != seq || !self.holds(&session, end));
        let cancelled = rec.run.owed_ends.len() != owed;
        if cancelled {
            rec.run.ended = false;
        }
        cancelled
    }
}

/// A hold on the run ends of one session. Give it back to
/// [`SessionLifecycleStore::settle_run_end`].
#[derive(Debug)]
pub(crate) struct RunEndHold {
    /// The session whose record a close of the tab lands on.
    pub session: String,
    nr: u64,
}

/// What came of the tab whose run end was held.
#[derive(Debug)]
pub(crate) enum TabEnd {
    /// It is gone since `at`, by a person's order.
    Gone { at: i64 },
    /// It is still there. `reopen`: the record as it was before the order closed
    /// it. With `None` the order closed nothing, and what somebody else wrote
    /// stands.
    Stays {
        reopen: Option<Box<TerminalSessionRecord>>,
    },
}

impl SessionLifecycleStore {
    fn run_end_holds(&self) -> MutexGuard<'_, RunEndHolds> {
        self.run_end_holds.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// From now on the end of the run in `terminal_id` is written down and not
    /// queued, whoever closes the record, until [`Self::settle_run_end`].
    pub(crate) fn hold_run_end(&self, claude_session_id: &str, terminal_id: &str) -> RunEndHold {
        let session = self
            .open_close_target(claude_session_id, Some(terminal_id))
            .map_or_else(|| claude_session_id.to_string(), |r| r.claude_session_id);
        let before = self.get(&session).map_or_else(Vec::new, |r| {
            r.run.owed_ends.iter().map(|end| end.run.run_seq).collect()
        });
        let coord_session = self
            .run_emitter
            .get()
            .and_then(|emitter| emitter.coord_session_on(terminal_id.trim()));
        let mut holds = self.run_end_holds();
        holds.given_out += 1;
        let nr = holds.given_out;
        holds.held.insert(
            session.clone(),
            Held {
                nr,
                terminal_id: terminal_id.trim().to_string(),
                before,
                coord_session,
                arrival: None,
            },
        );
        RunEndHold { session, nr }
    }

    /// A close of `session` arrived, and may have found it closed already. Anyone
    /// but the person who ordered the end closes it because its process is gone.
    pub(super) fn note_run_end_arrival(
        &self,
        session: &str,
        terminal_id: Option<&str>,
        reason: &str,
        now: i64,
    ) {
        if reason == CLOSE_REASON_EXPLICIT {
            return;
        }
        if let Some(held) = self.run_end_holds().held.get_mut(session) {
            if terminal_id.is_none_or(|t| t == held.terminal_id) {
                held.arrival = Some(held.arrival.map_or(now, |at| at.min(now)));
            }
        }
    }

    /// `rec` is about to open a record again. When it was closed on the same tab
    /// during a hold, its process still runs: the same run goes on.
    pub(super) fn continue_held_run(
        &self,
        m: &mut HashMap<String, TerminalSessionRecord>,
        rec: &TerminalSessionRecord,
    ) {
        let mut holds = self.run_end_holds();
        let Some(held) = holds.held.get_mut(&rec.claude_session_id) else {
            return;
        };
        let terminal = rec.terminal_id.trim();
        if !terminal.is_empty() && terminal != held.terminal_id {
            return;
        }
        let row = m
            .get_mut(&rec.claude_session_id)
            .filter(|row| row.state == "closed" && row.terminal_id == held.terminal_id);
        if let Some(row) = row {
            if held.cancel(row) {
                // Whoever said that the process was gone was wrong.
                held.arrival = None;
                row.state = "open".to_string();
                row.closed_at = None;
                row.close_reason = None;
            }
        }
    }

    /// The order is carried out, or it failed: write down what really happened,
    /// end the hold, and queue what the session owes. Writes files and, through
    /// the queue, asks for all terminals: not for an async thread.
    pub(crate) fn settle_run_end(&self, hold: RunEndHold, tab: TabEnd) {
        let session = hold.session;
        let (ends, reopened) = {
            let mut m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on settle_run_end");
                    return;
                }
            };
            let held = {
                let mut holds = self.run_end_holds();
                // A later order has the session now.
                if holds.held.get(&session).map(|held| held.nr) != Some(hold.nr) {
                    return;
                }
                holds.held.remove(&session)
            };
            let Some(held) = held else { return };
            let mut deltas = Vec::new();
            let mut reopened = None;
            match tab {
                TabEnd::Gone { at } => {
                    let at = held.arrival.map_or(at, |arrival| arrival.min(at));
                    for rec in m.values_mut() {
                        let mut changed = false;
                        for end in &mut rec.run.owed_ends {
                            if held.holds(&session, end) {
                                end.run.ended_at_ms = Some(at.max(end.run.started_at_ms));
                                end.run.close_reason = Some(CLOSE_REASON_EXPLICIT.to_string());
                                end.run.coord_session_id = held.coord_session;
                                changed = true;
                            }
                        }
                        if changed {
                            deltas.push(LifecycleDelta::Upsert {
                                rec: Box::new(rec.clone()),
                            });
                        }
                    }
                }
                TabEnd::Stays { reopen } => {
                    reopened = reopen.and_then(|before| {
                        let mut live = m.get(&session).cloned();
                        if live.as_ref().is_some_and(|live| {
                            live.state != "closed" || live.terminal_id != before.terminal_id
                        }) {
                            return None;
                        }
                        if let Some(live) = live.as_mut() {
                            held.cancel(live);
                        }
                        let (run, spawn) = live.map_or_else(
                            || (before.run.clone(), before.spawn.clone()),
                            |live| (live.run, live.spawn),
                        );
                        Some(TerminalSessionRecord {
                            last_seen_at: Utc::now().timestamp_millis(),
                            run,
                            spawn,
                            ..*before
                        })
                    });
                    if let Some(rec) = &reopened {
                        m.insert(session.clone(), rec.clone());
                        self.note_bound(&session, &rec.terminal_id);
                        deltas.push(LifecycleDelta::Upsert {
                            rec: Box::new(rec.clone()),
                        });
                    }
                }
            }
            let ends = m
                .values()
                .flat_map(|rec| &rec.run.owed_ends)
                .filter(|end| end.run.claude_session_id == session)
                .cloned()
                .collect();
            if !deltas.is_empty() {
                self.persist(m, &deltas);
            }
            (ends, reopened)
        };
        self.queue_ends(ends);
        if let Some(rec) = reopened {
            self.snapshot_change(std::iter::once(rec.clone()));
            self.mirror_restore_record(&rec);
        }
    }

    /// Queue `ends`, which the registry already holds as owed, and clear every
    /// one that needs no further attempt. An end of a session on hold stays owed.
    /// Only an end that is still owed, unchanged, is sent. The caller's copy can
    /// be out of date: the end was replaced or already sent, or a hold was settled
    /// and the end now says something else, or its run goes on.
    /// Call with no lock held.
    pub(super) fn queue_ends(&self, mut ends: Vec<OwedEnd>) {
        if ends.is_empty() {
            return;
        }
        {
            let m = match self.map.lock() {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "session_lifecycle_store: lock poisoned on queue_ends");
                    return;
                }
            };
            let holds = self.run_end_holds();
            ends.retain(|end| {
                !holds.held.contains_key(&end.run.claude_session_id)
                    && m.values().any(|rec| rec.run.owed_ends.contains(end))
            });
        }
        self.queue_ends_now(ends);
    }

    /// [`Self::queue_ends`], hold or not: for a row that is gone. The first end
    /// the outbox refuses is the last one tried: it takes no rows now.
    pub(super) fn queue_ends_now(&self, ends: Vec<OwedEnd>) {
        if ends.is_empty() {
            return;
        }
        // No emitter yet: they stay owed, and the boot sweep sends them.
        let Some(emitter) = self.run_emitter.get() else {
            return;
        };
        let mut done = ends;
        let mut refused = false;
        done.retain(|end| {
            refused = refused || !emitter.emit_end(end).is_settled();
            !refused
        });
        self.clear_owed_ends(&done);
    }

    fn clear_owed_ends(&self, done: &[OwedEnd]) {
        if done.is_empty() {
            return;
        }
        let mut m = match self.map.lock() {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on clear_owed_ends");
                return;
            }
        };
        let mut deltas = Vec::new();
        // Every row is looked at: the one that owes an end may have been
        // re-keyed or replaced since.
        for rec in m.values_mut() {
            let before = rec.run.owed_ends.len();
            rec.run.owed_ends.retain(|end| !done.contains(end));
            if rec.run.owed_ends.len() != before {
                deltas.push(LifecycleDelta::Upsert {
                    rec: Box::new(rec.clone()),
                });
            }
        }
        if !deltas.is_empty() {
            self.persist(m, &deltas);
        }
    }

    /// Send every end still owed: at boot, once the emitter is attached, and on
    /// each tick of the liveness poll for those the outbox refused.
    pub fn send_owed_ends(&self) {
        let owed: Vec<OwedEnd> = match self.map.lock() {
            Ok(m) => m
                .values()
                .flat_map(|rec| rec.run.owed_ends.iter().cloned())
                .collect(),
            Err(e) => {
                warn!(error = %e, "session_lifecycle_store: lock poisoned on send_owed_ends");
                return;
            }
        };
        self.queue_ends(owed);
    }
}

#[cfg(test)]
#[path = "run_ends_tests.rs"]
mod tests;
