//! Durable delivery for a gate continuation's OUTCOME post — plan
//! `2026-10-29-a-gate-continuation-spawned-through-a-claim-error-never-records-its-consume`,
//! Phase 2.
//!
//! ## The defect this closes
//!
//! `agent_runtime::post_continuation_outcome` used to make ONE 5 s attempt at
//! `POST /coord/gates/{gate_id}/continuation-consumed` and swallow a failure.
//! On the `SpawnDespiteClaimError` path (the consume CLAIM failed in transport
//! and the runner spawned anyway, availability over consistency) the `spawned`
//! OUTCOME is the only write that ever tells coord the row was consumed —
//! coord accepts an OUTCOME-first post as "the claiming call itself". During
//! the 2026-10-22 coord brownout the claim and the outcome posts each failed
//! hundreds of times, so coord read those rows as dispatched-and-never-consumed
//! and later expired them `ttl_7d_elapsed` while their sessions were running.
//!
//! ## What this module is
//!
//! A producer and a drain arm for ONE session-outbox kind,
//! [`SessionEventKind::GateContinuationOutcome`], mirroring
//! [`super::closeout_spool`]: its own module, a synthetic lane per gate, and
//! one install over the ONE shared [`OutboxWriter`].
//!
//! **Write-ahead.** A durable outcome is written to the outbox BEFORE the
//! direct post ([`Installer::write_ahead`]); the direct post is then the fast
//! path, and its answer only decides whether that row is ACKed now or left for
//! the drain:
//!
//! - a 2xx coord confirms (`consumed: true`) — the row is ACKed at once;
//! - a 400 / 404 / 409 / 422 — coord answered on the content, so the row is
//!   ACK-dropped and the refusal logged ([`handle_direct_failure`]);
//! - anything else (transport error, timeout, 5xx, 429, 401, 403, 408, an
//!   unconfirmed 2xx) — the row stays and the `coord_sync` drain retries it.
//!
//! So a runner that crashes during the 5 s attempt still has the record on
//! disk. A replay of a record coord already took is harmless: the route is
//! idempotent and the replay classifier ACKs a matching echo.
//!
//! [`push`] is the drain arm `coord_sync::push_record` dispatches the kind to.
//! It classifies coord's answer ([`classify_replay_answer`]) into ACK, retry,
//! or ACK-drop.
//!
//! ## Before the outbox exists
//!
//! `main.rs` builds the session outbox inside Tauri's `.setup()`, after the
//! agent runtime has started. An outcome posted in that window is held in a
//! bounded in-memory buffer ([`Installer`]) and written to the outbox when
//! [`install`] runs, instead of being lost.
//!
//! ## Lane, ordering, and the drop paths it opts out of
//!
//! One lane per GATE ([`lane`]), so a `spawned` queued for a gate stays ahead
//! of that gate's later `work_unreported`, and a retrying record never
//! head-of-line blocks a session's own `started`/`heartbeat`/`closed` chain. An
//! outcome for a gate that already has a pending record is written BEHIND it
//! and not posted directly ([`WriteAhead::Behind`]), so the fast path cannot
//! overtake the queue.
//!
//! The kind is NOT best-effort (`coord_sync::is_best_effort_kind`), so it is
//! never Ack-dropped after `BEST_EFFORT_MAX_ATTEMPTS`; it is exempt from the
//! serving-failure quarantine (`coord_sync::is_quarantine_exempt_kind`); and it
//! is exempt from the outbox's byte-cap trim (`local_store::is_trim_exempt_kind`),
//! which otherwise drops the OLDEST unacked rows first — exactly these, during
//! a long outage. Backoff is the drain's per-lane backoff (1 s doubling to
//! 60 s), kept across the lane's records.
//!
//! ## Dedupe
//!
//! "The same gate enqueued twice yields one coord-visible record" means: an
//! enqueue whose `(gate_id, outcome, dispatched_at)` is identical to a record
//! still PENDING in the outbox is not appended a second time
//! ([`Enqueued::Duplicate`]). A different outcome for the same gate is a
//! different fact and is appended, in order, on the same lane. Before
//! answering `Duplicate` the in-memory book is re-checked against the outbox,
//! so a record that left the outbox without the book hearing of it is written
//! again rather than silently skipped.
//!
//! ## Episode identity
//!
//! A record can arrive days late, after a re-clearance started a NEW dispatch
//! episode. The payload therefore carries the `dispatched_at` the runner polled
//! from `pending-continuations`, passed through verbatim, and coord answers a
//! stale one with `200` + `outcome_recorded: null` (terminal, logged with
//! coord's `stale_episode` detail). Unknown (a WS-delivered frame carries none)
//! means the field is omitted, which is coord's pre-guard behaviour.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};
use uuid::Uuid;

use super::local_store::{OutboxRecord, OutboxWriter};
use super::SessionEventKind;

/// One queued OUTCOME post. This is the outbox payload, verbatim.
///
/// `dispatched_at` is the string coord served in `pending-continuations`,
/// never reformatted: coord's episode guard compares it to the row's own
/// `continuation_dispatched_at` to the microsecond.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinuationOutcomeRecord {
    pub gate_id: Uuid,
    pub device_id: Uuid,
    /// coord's wire token: `spawned` / `spawn_failed` / `work_unreported`.
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_code_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatched_at: Option<String>,
}

impl ContinuationOutcomeRecord {
    /// The OUTCOME-shape body of `POST /coord/gates/{gate_id}/continuation-consumed`.
    ///
    /// Absent optionals are OMITTED, never sent as `null`: an absent
    /// `dispatched_at` is "episode unknown" and must keep coord's pre-guard
    /// behaviour, which a `null` might not.
    pub fn wire_body(&self) -> JsonValue {
        let mut body = json!({
            "device_id": self.device_id,
            "outcome": self.outcome,
        });
        let obj = body.as_object_mut().expect("json! object");
        if let Some(d) = &self.detail {
            obj.insert("detail".into(), JsonValue::String(d.clone()));
        }
        if let Some(s) = &self.claude_code_session_id {
            obj.insert(
                "claude_code_session_id".into(),
                JsonValue::String(s.clone()),
            );
        }
        if let Some(at) = &self.dispatched_at {
            obj.insert("dispatched_at".into(), JsonValue::String(at.clone()));
        }
        body
    }

    /// The dedupe rule, the same in the pre-install buffer as in the store:
    /// one gate, one `(outcome, dispatched_at)`. A differing `detail` or
    /// session id does not make a second record.
    fn same_pending_record(&self, other: &Self) -> bool {
        self.gate_id == other.gate_id && self.key() == other.key()
    }

    fn key(&self) -> PendingKey {
        PendingKey {
            outcome: self.outcome.clone(),
            dispatched_at: self.dispatched_at.clone(),
        }
    }
}

/// The synthetic outbox lane for one gate's outcome records. Coord never sees
/// this id; the drain arm builds its URL from the payload's `gate_id`.
pub fn lane(gate_id: Uuid) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("continuation-outcome:{gate_id}").as_bytes(),
    )
}

/// Most characters of an outcome's `detail` that are posted or queued — the
/// same 300 as [`bounded`]. A `spawn_failed` detail is an error chain, and a
/// trim-exempt row must stay small (see [`EXEMPT_PENDING_CEILING`]).
const DETAIL_CAP: usize = 300;

/// Bound an outcome's `detail` to [`DETAIL_CAP`] characters (plus `…`).
pub fn bound_detail(detail: String) -> String {
    if detail.chars().count() <= DETAIL_CAP {
        detail
    } else {
        bounded(&detail)
    }
}

// ---------------------------------------------------------------------------
// Direct-attempt hold — the lane is the direct post's while it is in flight
// ---------------------------------------------------------------------------

/// Lanes whose head record is being posted DIRECTLY right now, with how many
/// holds each has. The drain skips a lane with any ([`lane_held_by_direct_post`]),
/// so a tick cannot re-post the same row during the 5 s direct attempt — which
/// would double the load in a brownout and could put a later outcome for the
/// gate on the wire ahead of it.
///
/// A COUNT, not a set: two direct attempts can hold one lane at once (a head
/// buffered before install and a head written after it, or a head whose row
/// was ACKed while another attempt was starting), and the first to finish must
/// not release the other's hold.
fn direct_holds() -> MutexGuard<'static, HashMap<Uuid, usize>> {
    static HOLDS: OnceLock<Mutex<HashMap<Uuid, usize>>> = OnceLock::new();
    HOLDS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// Whether `lane` (an outbox `session_id`) is held by a direct post. The
/// drain checks this AFTER reading its pending snapshot: a hold is taken
/// before its row is appended ([`Installer::write_ahead_held`]), so a row the
/// snapshot holds is either still held or its direct attempt is over.
pub fn lane_held_by_direct_post(lane: Uuid) -> bool {
    direct_holds().get(&lane).is_some_and(|n| *n > 0)
}

/// RAII hold on one gate's lane for the duration of a direct post. Releases on
/// drop, so a cancelled or panicking post cannot strand the lane.
#[must_use = "the hold is released when this is dropped"]
pub struct DirectHold(Option<Uuid>);

impl DirectHold {
    fn acquire(lane: Uuid) -> Self {
        *direct_holds().entry(lane).or_insert(0) += 1;
        Self(Some(lane))
    }

    fn unheld() -> Self {
        Self(None)
    }

    /// Whether this hold is holding a lane.
    pub fn is_held(&self) -> bool {
        self.0.is_some()
    }
}

impl Drop for DirectHold {
    fn drop(&mut self) {
        if let Some(lane) = self.0.take() {
            let mut holds = direct_holds();
            if let Some(n) = holds.get_mut(&lane) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    holds.remove(&lane);
                }
            }
        }
    }
}

/// Whether an outcome post earns durable delivery at all.
///
/// - `spawned` — always. On the claim-error path it is the only record of the
///   consume, which is the whole defect.
/// - `work_unreported` — always. It is a real outcome on a consumed row, and
///   it rides the same lane as `spawned`, so it stays behind it.
/// - `spawn_failed` — only when coord CONFIRMED the claim (a 200). On an
///   unclaimed row, an unrecorded `spawn_failed` leaves the row pending and the
///   replay backstop re-serves it on every poll (at-least-once). A late durable
///   `spawn_failed` would instead consume and retire a row nothing ever ran.
pub fn durable_retry_applies(outcome: &str, claim_confirmed: bool) -> bool {
    match outcome {
        "spawn_failed" => claim_confirmed,
        _ => true,
    }
}

/// The statuses coord answers on the CONTENT of an outcome post: a retry would
/// get the same answer, so the record is terminal. 400/404/422 refuse the body
/// or the gate; 409 is coord's verdict on the row (cancelled, superseded, …).
/// Every other 4xx — 401, 403, 408, … — is about the request, not the record,
/// and is retried.
fn is_content_refusal(status: u16) -> bool {
    matches!(status, 400 | 404 | 409 | 422)
}

/// Why a DIRECT outcome post did not produce a confirmed answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectFailure {
    /// coord answered a non-2xx status.
    Status { status: u16, body: String },
    /// The request never got an answer: connect, TLS, DNS, a timeout. Carries
    /// the rendered cause chain.
    Transport(String),
    /// The runner had no shared coord client to send with. The drain has its
    /// own client, so this is retryable.
    NoClient,
}

impl DirectFailure {
    /// Whether the record should stay queued for the drain: everything except
    /// a content refusal ([`is_content_refusal`]).
    pub fn is_spoolable(&self) -> bool {
        match self {
            Self::Status { status, .. } => !is_content_refusal(*status),
            Self::Transport(_) | Self::NoClient => true,
        }
    }

    /// A 4xx retried anyway (401, 403, 408, …) is logged at ERROR: it is
    /// usually a credential or proxy fault someone has to fix.
    fn is_refused_retry(&self) -> bool {
        matches!(self, Self::Status { status, .. }
            if (400..500).contains(status) && *status != 429 && !is_content_refusal(*status))
    }

    fn describe(&self) -> String {
        match self {
            Self::Status { status, body } => format!("HTTP {status}: {}", bounded(body)),
            Self::Transport(cause) => cause.clone(),
            Self::NoClient => "no shared coord client".to_string(),
        }
    }
}

/// What [`ContinuationOutcomeOutbox::enqueue`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Enqueued {
    /// A new outbox row was written. `behind` is true when an earlier record
    /// for the same gate is still pending ahead of it.
    Queued { lane: Uuid, seq: i64, behind: bool },
    /// An identical record was already pending; nothing was written.
    Duplicate { lane: Uuid },
}

/// What [`Installer::write_ahead`] did with an outcome before its direct post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteAhead {
    /// Written (to the outbox, or to the pre-install buffer) and first in its
    /// gate's queue: post it directly, then settle it by the answer.
    Head,
    /// Written behind an earlier pending record for the same gate: do NOT post
    /// directly; the drain posts the lane in order.
    Behind,
    /// An identical record is already pending: do NOT post directly.
    Duplicate,
    /// This outcome earns no durable delivery ([`durable_retry_applies`]):
    /// nothing was written, the direct post is the only attempt.
    NotDurable,
    /// The outbox write failed: post directly, and the outcome is LOST if that
    /// fails too.
    WriteFailed(String),
}

impl WriteAhead {
    /// Whether the caller should make the direct attempt.
    pub fn posts_directly(&self) -> bool {
        matches!(self, Self::Head | Self::NotDurable | Self::WriteFailed(_))
    }
}

/// What [`handle_direct_failure`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureDisposition {
    /// The record stays queued for the drain.
    Queued,
    /// coord answered on the content (400/404/409/422): logged, not queued
    /// (a written-ahead row is ACK-dropped).
    NotSpoolable,
    /// This outcome earns no durable delivery ([`durable_retry_applies`]).
    NotDurable,
    /// Nothing durable holds it — the outcome is LOST, and said so.
    Lost(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingKey {
    outcome: String,
    dispatched_at: Option<String>,
}

/// The in-memory view of the pending outcome rows: per gate, each record's key
/// and outbox seq (the seq is what [`ContinuationOutcomeOutbox::complete`]
/// ACKs). `seen_dropped` is the outbox's trim counter at the last reconcile.
#[derive(Default)]
struct Book {
    by_gate: HashMap<Uuid, Vec<(PendingKey, i64)>>,
    seen_dropped: u64,
}

impl Book {
    fn row_count(&self) -> usize {
        self.by_gate.values().map(Vec::len).sum()
    }
}

/// Writer for the outcome kind, over the SAME [`OutboxWriter`] the
/// `CoordSync` drain reads (a second writer over one file mints colliding
/// seqs — see [`super::closeout_spool::CloseoutSpool`]).
///
/// It keeps an in-memory book of the records still pending per gate, seeded
/// from the outbox on construction (so a restart sees the records the last
/// process left). The book is what makes the dedupe and the "behind a queued
/// record" check cheap: the outbox file can be tens of MiB of transcript
/// chunks, and an outcome post must not rescan it.
pub struct ContinuationOutcomeOutbox {
    outbox: Arc<OutboxWriter>,
    machine_id: Uuid,
    book: Mutex<Book>,
    /// The book's row count, published under the book lock after every change
    /// and read WITHOUT it. `GET /health` reads this: the book lock is held
    /// across an enqueue's fsync (and its cap trim) and across a reconcile's
    /// full re-read of the outbox, so a health read that took it would stall
    /// the liveness probe for exactly as long as the disk does.
    pending_count: AtomicUsize,
    /// [`EXEMPT_PENDING_CEILING`], or a test's own.
    ceiling: usize,
}

/// Pending outcome rows past which an ERROR is logged (once per crossing) and
/// [`ContinuationOutcomeOutbox::over_ceiling`] reads true. The rows are exempt
/// from the outbox's cap trim, so nothing else bounds them; they are NEVER
/// dropped for crossing it. At a few hundred bytes a row (the detail is capped
/// at [`DETAIL_CAP`]), 10 000 rows is a few MiB, well inside the 64 MiB cap.
pub const EXEMPT_PENDING_CEILING: usize = 10_000;

impl ContinuationOutcomeOutbox {
    /// Build over `outbox`, seeding the pending book from its un-ACKed rows.
    pub fn new(outbox: Arc<OutboxWriter>, machine_id: Uuid) -> Self {
        Self::with_ceiling(outbox, machine_id, EXEMPT_PENDING_CEILING)
    }

    /// [`Self::new`] with a pending-row ceiling other than
    /// [`EXEMPT_PENDING_CEILING`].
    pub fn with_ceiling(outbox: Arc<OutboxWriter>, machine_id: Uuid, ceiling: usize) -> Self {
        let by_gate = match scan_pending(&outbox) {
            Ok(by_gate) => by_gate,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "continuation-outcome: could not read the outbox to seed the pending book — \
                     a replayed record may be enqueued a second time (coord is idempotent on it)"
                );
                HashMap::new()
            }
        };
        let seen_dropped = outbox.dropped_unacked();
        let book = Book {
            by_gate,
            seen_dropped,
        };
        let seeded = book.row_count();
        if seeded > ceiling {
            // Seeded PAST the ceiling (a restart mid-outage): the per-enqueue
            // crossing below would never fire, so say it here.
            log_over_ceiling(seeded, ceiling);
        }
        Self {
            outbox,
            machine_id,
            book: Mutex::new(book),
            pending_count: AtomicUsize::new(seeded),
            ceiling,
        }
    }

    /// The outbox this writes to — the one `CoordSync` drains.
    pub fn outbox(&self) -> &OutboxWriter {
        &self.outbox
    }

    /// Whether a record for `gate_id` is still pending.
    pub fn has_pending(&self, gate_id: Uuid) -> bool {
        self.lock()
            .by_gate
            .get(&gate_id)
            .is_some_and(|keys| !keys.is_empty())
    }

    /// Durably enqueue `rec` on its gate's lane, unless an identical record is
    /// already pending (see the module's "Dedupe").
    pub fn enqueue(&self, rec: &ContinuationOutcomeRecord) -> std::io::Result<Enqueued> {
        self.enqueue_inner(rec, false).map(|(enqueued, _)| enqueued)
    }

    /// [`Self::enqueue`], and when `hold_for_direct` and the record is the
    /// head of its lane, take the lane's [`DirectHold`] BEFORE the row is
    /// appended, so no drain snapshot can ever hold the row un-held.
    fn enqueue_inner(
        &self,
        rec: &ContinuationOutcomeRecord,
        hold_for_direct: bool,
    ) -> std::io::Result<(Enqueued, DirectHold)> {
        let lane = lane(rec.gate_id);
        // The book lock is held across the append, so two concurrent enqueues
        // of one record cannot both miss the other. Lock order is always
        // book → the outbox's own write lock.
        let mut book = self.lock();
        if self.outbox.dropped_unacked() != book.seen_dropped {
            // The cap trim dropped unacked rows since we last looked. Our kind
            // is exempt from it, but the book must agree with the file, so
            // re-read it and say which records (if any) are gone.
            self.reconcile_locked(&mut book, true);
        }
        let key = rec.key();
        let listed = |book: &Book| {
            book.by_gate
                .get(&rec.gate_id)
                .is_some_and(|keys| keys.iter().any(|(k, _)| *k == key))
        };
        if listed(&book) {
            // Confirm against the outbox before trusting the book: a record
            // that left the file without the book hearing of it must be
            // written again, not reported as a duplicate.
            self.reconcile_locked(&mut book, false);
            if listed(&book) {
                return Ok((Enqueued::Duplicate { lane }, DirectHold::unheld()));
            }
        }
        let behind = book
            .by_gate
            .get(&rec.gate_id)
            .is_some_and(|keys| !keys.is_empty());
        let payload = serde_json::to_value(rec).map_err(std::io::Error::other)?;
        // Taken before the append; an append error drops (releases) it.
        let hold = if hold_for_direct && !behind {
            DirectHold::acquire(lane)
        } else {
            DirectHold::unheld()
        };
        let row = self.outbox.record(
            self.machine_id,
            lane,
            SessionEventKind::GateContinuationOutcome,
            payload,
        )?;
        book.by_gate
            .entry(rec.gate_id)
            .or_default()
            .push((key, row.seq));
        let pending = self.publish_count(&book);
        if pending > self.ceiling && pending - 1 <= self.ceiling {
            // Crossing the ceiling, said once per crossing.
            log_over_ceiling(pending, self.ceiling);
        }
        Ok((
            Enqueued::Queued {
                lane,
                seq: row.seq,
                behind,
            },
            hold,
        ))
    }

    /// Pending outcome rows, across every gate. Takes no lock — it reads the
    /// count the book publishes on every change — so it never waits on disk I/O.
    pub fn pending_rows(&self) -> usize {
        self.pending_count.load(Ordering::Acquire)
    }

    /// Whether the pending outcome rows are past [`EXEMPT_PENDING_CEILING`]
    /// (`GET /health` `sessionOutbox.continuationOutcomes.overCeiling`, the
    /// health half of the ceiling's ERROR).
    pub fn over_ceiling(&self) -> bool {
        self.pending_rows() > self.ceiling
    }

    /// The `/health` view of this store: pending rows, the ceiling, and
    /// whether the rows are past it.
    pub fn health_json(&self) -> JsonValue {
        let pending = self.pending_rows();
        json!({
            "pending": pending,
            "ceiling": self.ceiling,
            "overCeiling": pending > self.ceiling,
        })
    }

    /// ACK the pending row for `rec` — a direct post reached a terminal
    /// answer, so the drain must not replay it. `false` when no such row was
    /// pending. An ACK write failure leaves the row for the drain, whose
    /// replay coord answers idempotently.
    pub fn complete(&self, rec: &ContinuationOutcomeRecord) -> bool {
        let mut book = self.lock();
        let key = rec.key();
        let Some(seq) = remove_key(&mut book, rec.gate_id, &key) else {
            return false;
        };
        self.publish_count(&book);
        if let Err(e) = self.outbox.ack(&[(lane(rec.gate_id), seq)]) {
            tracing::warn!(
                "continuation-outcome gate_id={} outcome={} answered, but its outbox row could \
                 not be ACKed ({e}) — the drain will replay it (coord is idempotent on it)",
                rec.gate_id,
                rec.outcome,
            );
        }
        true
    }

    /// Forget the pending row `(rec, seq)` — the drain reached a terminal
    /// verdict on THAT row and ACKs it itself. By seq, not key alone: a
    /// same-key row written after an earlier one whose ACK had not landed is a
    /// different pending row, and forgetting it would let a later outcome for
    /// the gate post directly ahead of it.
    fn settle(&self, rec: &ContinuationOutcomeRecord, seq: i64) {
        let mut book = self.lock();
        let key = rec.key();
        if let Some(keys) = book.by_gate.get_mut(&rec.gate_id) {
            keys.retain(|(k, s)| *k != key || *s != seq);
            if keys.is_empty() {
                book.by_gate.remove(&rec.gate_id);
            }
        }
        self.publish_count(&book);
    }

    /// Rebuild the book from the outbox. With `after_trim`, every record the
    /// book listed that the outbox no longer holds is logged at ERROR by gate:
    /// it left the outbox without coord ever answering it.
    fn reconcile_locked(&self, book: &mut Book, after_trim: bool) {
        let fresh = match scan_pending(&self.outbox) {
            Ok(fresh) => fresh,
            Err(e) => {
                tracing::warn!(
                    "continuation-outcome: could not re-read the outbox to reconcile the \
                     pending book ({e}) — keeping the book as it is"
                );
                return;
            }
        };
        if after_trim {
            for (gate, keys) in &book.by_gate {
                for (key, seq) in keys {
                    let still = fresh
                        .get(gate)
                        .is_some_and(|f| f.iter().any(|(k, s)| k == key && s == seq));
                    if !still {
                        tracing::error!(
                            "continuation-outcome record gate_id={gate} outcome={} \
                             dispatched_at={} seq={seq} is no longer in the outbox after a cap \
                             trim — it was LOST before coord answered it",
                            key.outcome,
                            key.dispatched_at.as_deref().unwrap_or("<unknown>"),
                        );
                    }
                }
            }
        }
        book.by_gate = fresh;
        book.seen_dropped = self.outbox.dropped_unacked();
        self.publish_count(book);
    }

    /// Publish `book`'s row count for the lock-free readers, returning it.
    /// Called with the book lock held, after every change to it.
    fn publish_count(&self, book: &Book) -> usize {
        let rows = book.row_count();
        self.pending_count.store(rows, Ordering::Release);
        rows
    }

    fn lock(&self) -> MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(|p| p.into_inner())
    }
}

fn remove_key(book: &mut Book, gate_id: Uuid, key: &PendingKey) -> Option<i64> {
    let keys = book.by_gate.get_mut(&gate_id)?;
    let i = keys.iter().position(|(k, _)| k == key)?;
    let (_, seq) = keys.remove(i);
    if keys.is_empty() {
        book.by_gate.remove(&gate_id);
    }
    Some(seq)
}

/// The pending outcome rows of `outbox`, by gate, in seq order.
fn scan_pending(outbox: &OutboxWriter) -> std::io::Result<HashMap<Uuid, Vec<(PendingKey, i64)>>> {
    let mut by_gate: HashMap<Uuid, Vec<(PendingKey, i64)>> = HashMap::new();
    for row in outbox
        .pending()?
        .iter()
        .filter(|r| r.event_kind == SessionEventKind::GateContinuationOutcome.as_str())
    {
        if let Ok(rec) = serde_json::from_value::<ContinuationOutcomeRecord>(row.payload.clone()) {
            by_gate
                .entry(rec.gate_id)
                .or_default()
                .push((rec.key(), row.seq));
        }
    }
    Ok(by_gate)
}

/// The ceiling's ERROR. Nothing is dropped: these rows are trim-exempt because
/// each may be the only record of a consume. The count is what is wrong, and
/// someone has to look.
fn log_over_ceiling(pending: usize, ceiling: usize) {
    tracing::error!(
        "continuation-outcome: {pending} outcome rows are pending in the session outbox, past \
         the ceiling of {ceiling} — every one is KEPT (they are exempt from the cap trim), but \
         this many unanswered consumes means coord has not taken them for a long time: check \
         coord reachability and the device credential"
    );
}

/// `GET /health` `sessionOutbox.continuationOutcomes`: the installed store's
/// [`ContinuationOutcomeOutbox::health_json`], or `null` before `main.rs`
/// installs it — UNKNOWN, never zero.
pub fn health_json(store: Option<&ContinuationOutcomeOutbox>) -> JsonValue {
    store.map_or(JsonValue::Null, ContinuationOutcomeOutbox::health_json)
}

/// Most records held before the outbox exists. Far above any real boot-window
/// count (one per continuation outcome posted in the first seconds); when it
/// is exceeded the OLDEST is dropped with an ERROR naming it.
const PRE_INSTALL_CAP: usize = 1024;

/// The install point for the outcome store, plus the bounded buffer that holds
/// outcomes posted before the store exists.
///
/// `install` and `write_ahead` both take the buffer lock, and `install` sets
/// the store while holding it, so a record is either buffered before the
/// install (and flushed by it) or written to the store after it — never
/// stranded in the buffer.
pub struct Installer {
    store: OnceLock<Arc<ContinuationOutcomeOutbox>>,
    buffer: Mutex<VecDeque<ContinuationOutcomeRecord>>,
}

impl Default for Installer {
    fn default() -> Self {
        Self::new()
    }
}

impl Installer {
    pub const fn new() -> Self {
        Self {
            store: OnceLock::new(),
            buffer: Mutex::new(VecDeque::new()),
        }
    }

    /// Install the store and write every buffered record into it, in order.
    /// `false` (and nothing changes) when a store was already installed.
    pub fn install(&self, store: Arc<ContinuationOutcomeOutbox>) -> bool {
        let mut buf = self.lock_buffer();
        if self.store.set(store.clone()).is_err() {
            return false;
        }
        for rec in buf.drain(..) {
            match store.enqueue(&rec) {
                Ok(enqueued) => tracing::info!(
                    "continuation-outcome gate_id={} outcome={} held before the outbox \
                     existed is now queued ({enqueued:?})",
                    rec.gate_id,
                    rec.outcome,
                ),
                Err(e) => tracing::error!(
                    "continuation-outcome gate_id={} outcome={} device_id={} was held before \
                     the outbox existed and could not be written to it ({e}) — LOST",
                    rec.gate_id,
                    rec.outcome,
                    rec.device_id,
                ),
            }
        }
        true
    }

    /// The installed store, if any.
    pub fn store(&self) -> Option<Arc<ContinuationOutcomeOutbox>> {
        self.store.get().cloned()
    }

    /// Write a durable outcome down BEFORE its direct post (see the module's
    /// "Write-ahead"). Never blocks on the network. The lane hold is released
    /// at once; a caller that posts directly uses [`Self::write_ahead_held`].
    pub fn write_ahead(&self, rec: &ContinuationOutcomeRecord, durable: bool) -> WriteAhead {
        self.write_ahead_held(rec, durable).0
    }

    /// [`Self::write_ahead`], plus the lane's [`DirectHold`] when the outcome
    /// is the [`WriteAhead::Head`] of its gate. Keep the hold alive until the
    /// direct attempt is settled: while it lives the drain does not post the
    /// lane, so the same row is never on the wire twice at once.
    pub fn write_ahead_held(
        &self,
        rec: &ContinuationOutcomeRecord,
        durable: bool,
    ) -> (WriteAhead, DirectHold) {
        if !durable {
            return (WriteAhead::NotDurable, DirectHold::unheld());
        }
        let mut buf = self.lock_buffer();
        if let Some(store) = self.store.get().cloned() {
            drop(buf);
            return match store.enqueue_inner(rec, true) {
                Ok((Enqueued::Queued { behind: false, .. }, hold)) => (WriteAhead::Head, hold),
                Ok((Enqueued::Queued { behind: true, .. }, _)) => {
                    tracing::warn!(
                        "continuation-outcome queued for retry gate_id={} outcome={} \
                         device_id={} cause=behind_a_record_already_queued_for_this_gate",
                        rec.gate_id,
                        rec.outcome,
                        rec.device_id,
                    );
                    (WriteAhead::Behind, DirectHold::unheld())
                }
                Ok((Enqueued::Duplicate { .. }, _)) => {
                    (WriteAhead::Duplicate, DirectHold::unheld())
                }
                Err(e) => {
                    tracing::error!(
                        "continuation-outcome gate_id={} outcome={} could not be written to the \
                         outbox ({e}) — posting directly with no durable copy",
                        rec.gate_id,
                        rec.outcome,
                    );
                    (WriteAhead::WriteFailed(e.to_string()), DirectHold::unheld())
                }
            };
        }
        if buf.iter().any(|r| r.same_pending_record(rec)) {
            return (WriteAhead::Duplicate, DirectHold::unheld());
        }
        let behind = buf.iter().any(|r| r.gate_id == rec.gate_id);
        if buf.len() >= PRE_INSTALL_CAP {
            if let Some(lost) = buf.pop_front() {
                tracing::error!(
                    "continuation-outcome gate_id={} outcome={} device_id={} was held before the \
                     outbox existed and the {PRE_INSTALL_CAP}-record buffer is full — evicted; \
                     LOST unless its direct post succeeded",
                    lost.gate_id,
                    lost.outcome,
                    lost.device_id,
                );
            }
        }
        // Held from here: `install` may flush this record into the outbox
        // while its direct attempt is still in flight.
        let hold = if behind {
            DirectHold::unheld()
        } else {
            DirectHold::acquire(lane(rec.gate_id))
        };
        buf.push_back(rec.clone());
        tracing::warn!(
            "continuation-outcome gate_id={} outcome={} posted before the session outbox \
             exists — held in memory until it is installed",
            rec.gate_id,
            rec.outcome,
        );
        if behind {
            (WriteAhead::Behind, hold)
        } else {
            (WriteAhead::Head, hold)
        }
    }

    /// The direct post reached a terminal answer: remove the written-ahead
    /// copy (from the buffer, or ACK its outbox row) so nothing replays it.
    pub fn complete(&self, rec: &ContinuationOutcomeRecord) {
        let mut buf = self.lock_buffer();
        if let Some(i) = buf.iter().position(|r| r.same_pending_record(rec)) {
            buf.remove(i);
            return;
        }
        let store = self.store.get().cloned();
        drop(buf);
        if let Some(store) = store {
            store.complete(rec);
        }
    }

    /// Records held in the pre-install buffer.
    pub fn buffered(&self) -> usize {
        self.lock_buffer().len()
    }

    fn lock_buffer(&self) -> MutexGuard<'_, VecDeque<ContinuationOutcomeRecord>> {
        self.buffer.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Process-wide install point, filled once by `main.rs` from the SAME outbox
/// `Arc` the drain reads — the [`super::closeout_spool`] pattern, for the same
/// reason: the caller (`agent_runtime`) has no state handle to thread it
/// through, and the outbox is a process singleton.
static GLOBAL: Installer = Installer::new();

/// Install the process-wide store, flushing anything held before it. `false`
/// if one was already installed (the second call is ignored).
pub fn install(outbox: Arc<OutboxWriter>, machine_id: Uuid) -> bool {
    GLOBAL.install(Arc::new(ContinuationOutcomeOutbox::new(outbox, machine_id)))
}

/// The process-wide install point every production post goes through.
pub fn installer() -> &'static Installer {
    &GLOBAL
}

/// The installed store, or `None` before `main.rs` installs it.
pub fn global() -> Option<Arc<ContinuationOutcomeOutbox>> {
    GLOBAL.store()
}

/// After a DIRECT post that did not get a 2xx: decide what happens to the
/// written-ahead copy, and log it. The single place a direct refusal is
/// turned into "not queued".
pub fn handle_direct_failure(
    installer: &Installer,
    written: &WriteAhead,
    failure: &DirectFailure,
    rec: &ContinuationOutcomeRecord,
) -> FailureDisposition {
    let cause = failure.describe();
    if !failure.is_spoolable() {
        // coord reached a verdict on the content; a retry replays it.
        tracing::warn!(
            "continuation-outcome POST gate_id={} outcome={} device_id={} refused by coord \
             ({cause}) — not queued",
            rec.gate_id,
            rec.outcome,
            rec.device_id,
        );
        if *written == WriteAhead::Head {
            installer.complete(rec);
        }
        return FailureDisposition::NotSpoolable;
    }
    match written {
        WriteAhead::Head | WriteAhead::Behind | WriteAhead::Duplicate => {
            if failure.is_refused_retry() {
                tracing::error!(
                    "continuation-outcome POST gate_id={} outcome={} device_id={} refused \
                     ({cause}) — kept queued and retried: a 401/403/408 is about the request, \
                     not the record (check the device credential)",
                    rec.gate_id,
                    rec.outcome,
                    rec.device_id,
                );
            } else {
                tracing::warn!(
                    "continuation-outcome queued for retry gate_id={} outcome={} device_id={} \
                     dispatched_at={} cause={cause}",
                    rec.gate_id,
                    rec.outcome,
                    rec.device_id,
                    rec.dispatched_at.as_deref().unwrap_or("<unknown>"),
                );
            }
            FailureDisposition::Queued
        }
        WriteAhead::NotDurable => {
            tracing::warn!(
                "continuation-outcome POST gate_id={} outcome={} device_id={} failed ({cause}) — \
                 not queued: a spawn_failed on an unconfirmed claim is left for the replay \
                 backstop, which re-serves the unconsumed row",
                rec.gate_id,
                rec.outcome,
                rec.device_id,
            );
            FailureDisposition::NotDurable
        }
        WriteAhead::WriteFailed(e) => {
            tracing::error!(
                "continuation-outcome POST gate_id={} outcome={} device_id={} failed ({cause}) \
                 and its outbox write had failed ({e}) — the outcome is LOST",
                rec.gate_id,
                rec.outcome,
                rec.device_id,
            );
            FailureDisposition::Lost(e.clone())
        }
    }
}

/// After a DIRECT post that got a 2xx: ACK the written-ahead copy when coord
/// confirmed the consume, keep it for the drain when it did not. Returns
/// whether the answer was terminal.
pub fn handle_direct_answer(
    installer: &Installer,
    written: &WriteAhead,
    rec: &ContinuationOutcomeRecord,
    status: u16,
    body: &str,
) -> bool {
    let answer = classify_replay_answer(rec, status, body);
    let (verdict, is_error) = disposition(&answer, body);
    if let ReplayVerdict::Retry(why) = &verdict {
        if *written == WriteAhead::Head {
            tracing::warn!(
                "continuation-outcome queued for retry gate_id={} outcome={} device_id={} \
                 cause=unconfirmed_2xx ({why})",
                rec.gate_id,
                rec.outcome,
                rec.device_id,
            );
        }
        return false;
    }
    if is_error {
        log_terminal_error(rec, status, &answer, body);
    }
    if *written == WriteAhead::Head {
        installer.complete(rec);
    }
    true
}

// ---------------------------------------------------------------------------
// Episode book — the `dispatched_at` a live continuation was spawned under
// ---------------------------------------------------------------------------

/// Upper bound on remembered episodes. At the cap the OLDEST entry is evicted
/// (an evicted entry only means a later `work_unreported` omits the field,
/// which is coord's pre-guard behaviour).
const EPISODE_BOOK_CAP: usize = 4096;

#[derive(Default)]
struct EpisodeBook {
    /// gate → (insertion stamp, dispatched_at).
    entries: HashMap<Uuid, (u64, String)>,
    next: u64,
}

impl EpisodeBook {
    /// Insert, evicting the single OLDEST entry when a new gate would exceed
    /// `cap`. The scan is O(n) and runs only at the cap.
    fn remember(&mut self, gate_id: Uuid, at: &str, cap: usize) {
        if self.entries.len() >= cap && !self.entries.contains_key(&gate_id) {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, (stamp, _))| *stamp)
                .map(|(g, _)| *g);
            if let Some(g) = oldest {
                self.entries.remove(&g);
            }
        }
        let stamp = self.next;
        self.next += 1;
        self.entries.insert(gate_id, (stamp, at.to_string()));
    }

    fn take(&mut self, gate_id: Uuid) -> Option<String> {
        self.entries.remove(&gate_id).map(|(_, at)| at)
    }
}

fn episode_book() -> MutexGuard<'static, EpisodeBook> {
    static BOOK: OnceLock<Mutex<EpisodeBook>> = OnceLock::new();
    BOOK.get_or_init(|| Mutex::new(EpisodeBook::default()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// Remember the `dispatched_at` gate `gate_id` was claimed under, so the PTY
/// exit fallback (which knows only the gate id) can name the same episode.
///
/// `None` (a claim whose poll named no episode) FORGETS any entry an earlier
/// claim of the gate left, so this run's fallback cannot name that stale
/// episode as its own.
pub fn remember_episode(gate_id: Uuid, dispatched_at: Option<&str>) {
    let mut book = episode_book();
    match dispatched_at {
        Some(at) => book.remember(gate_id, at, EPISODE_BOOK_CAP),
        None => {
            book.take(gate_id);
        }
    }
}

/// The remembered episode for `gate_id`, left in the book (`None` when
/// unknown). How a spawn path copies the episode onto the durable lifecycle
/// record (`TerminalSessionRecord::gate_dispatched_at`) without taking it from
/// the PTY exit fallback.
pub fn peek_episode(gate_id: Uuid) -> Option<String> {
    episode_book()
        .entries
        .get(&gate_id)
        .map(|(_, at)| at.clone())
}

/// Take the remembered episode for `gate_id` (`None` when unknown). Also how
/// a path that will never post `work_unreported` forgets it.
pub fn take_episode(gate_id: Uuid) -> Option<String> {
    episode_book().take(gate_id)
}

// ---------------------------------------------------------------------------
// Drain arm
// ---------------------------------------------------------------------------

/// The drain's verdict on one record, mapped by `coord_sync::push_record` onto
/// its own `PushOutcome`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayVerdict {
    /// Terminal: ACK the row (coord recorded it, or answered in a way no retry
    /// can change).
    Acked,
    /// Retry on the lane's backoff. The string leads with the HTTP status when
    /// there was one, which the drain's failure typing reads.
    Retry(String),
    /// Terminal: coord refused the content (400/404/422); ACK-drop the row.
    Drop(String),
}

/// What coord's answer to an outcome post means. Pure over
/// `(record, status, body)` so every arm is testable without a coord.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayAnswer {
    /// 2xx, `consumed: true`, and `outcome_recorded` is the token we posted.
    Recorded,
    /// 2xx, and a session work outcome (`work_completed` / `work_abandoned`)
    /// or the runner's own `work_unreported` stands — the legal supersede.
    SupersededByWork(String),
    /// 2xx, and some OTHER standing value: our write did not land.
    Superseded(String),
    /// 2xx, `consumed: true`, and coord's `consumed_by_other_device` block:
    /// another device consumed the continuation, so our outcome is not
    /// recorded. Whether anything ran here is the posted outcome's to say: a
    /// `spawn_failed` gets this answer too (plan
    /// `2026-12-29-a-queued-continuation-outcome-is-starved-by-heartbeat-timeouts-and-loses-to-the-stranded-reroute`,
    /// Phase 5).
    ConsumedByOther(OtherConsumer),
    /// 2xx with `consumed: false` and a `refused` tag this runner knows
    /// ([`MISROUTED_SESSION_ABANDONED`]): coord's final answer to this record.
    RefusedByCoord(String),
    /// 2xx with `outcome_recorded: null` and no block naming the owner: a
    /// foreign consumer, a rerouted row, or a stale episode. D3's
    /// duplicate-run evidence.
    NullEcho,
    /// 2xx, `consumed: true`, and no `outcome_recorded` field: a coord that
    /// predates the echo took it.
    NoEcho,
    /// 2xx whose body is not JSON carrying `consumed: true`, and is not
    /// [`Self::RefusedByCoord`] — a `refused` tag this runner does not know
    /// included: nothing confirms the write landed, so it is retried. Carries
    /// the status.
    Unconfirmed(u16),
    /// 409 `{"error": "cancelled"}`.
    Cancelled(Option<String>),
    /// 409 with another `error` (`superseded` / `rerouted` / unparsed).
    Conflict(String),
    /// A status worth retrying quietly (5xx, 429, anything not 4xx).
    RetryStatus(u16),
    /// A 4xx about the request rather than the record (401, 403, 408, …):
    /// retried, at ERROR.
    RefusedRetry(u16),
    /// A status coord will repeat for this body (400, 404, 422).
    DropStatus(u16),
}

/// The device coord names as a continuation row's consumer when it is not the
/// one that posted: the `consumed_by_other_device` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherConsumer {
    pub consumed_by: Uuid,
    /// coord's timestamp, verbatim. `None` when it sent none (or not a string):
    /// the owner is what a reader acts on, so that alone does not void the block.
    pub consumed_at: Option<String>,
}

impl std::fmt::Display for OtherConsumer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "device {} (consumed_at {})",
            self.consumed_by,
            self.consumed_at.as_deref().unwrap_or("<not sent>")
        )
    }
}

/// Read the `consumed_by_other_device` block of coord's parsed answer. `None`
/// when it is absent or names no device uuid, so a malformed block reads as the
/// plain null echo it rides beside, and without `consumed: true`, which alone
/// says that the row was consumed at all. Shared by the drain and the direct post.
pub fn other_consumer(answer: &JsonValue) -> Option<OtherConsumer> {
    if answer.get("consumed")?.as_bool() != Some(true) {
        return None;
    }
    let block = answer.get("consumed_by_other_device")?;
    Some(OtherConsumer {
        consumed_by: Uuid::parse_str(block.get("consumed_by")?.as_str()?).ok()?,
        consumed_at: block
            .get("consumed_at")
            .and_then(JsonValue::as_str)
            .map(str::to_string),
    })
}

/// The `refused` tag of a post coord attributed to a session that a
/// `work_misrouted` re-open abandoned. Retrying it is wrong, not just useless.
/// A `work_unreported` that names no session is refused because the row still
/// owed one such fallback, and the refusal SPENDS it: the same post sent again
/// would be accepted, and would record the abandoned session's exit on the
/// episode that replaced it. (A post naming an abandoned session is refused
/// every time.)
const MISROUTED_SESSION_ABANDONED: &str = "misrouted_session_abandoned";

/// The tag when coord's parsed answer is a refusal this runner knows to be
/// final: `consumed: false` with that `refused` tag. Any other tag is `None`,
/// so its row is retried: the row may be the only record of the consume, and a
/// needless retry costs less than losing it. Shared by the drain and the direct
/// post.
pub fn final_refusal(answer: &JsonValue) -> Option<&str> {
    let refused = answer.get("refused")?.as_str()?;
    (answer.get("consumed")?.as_bool() == Some(false) && refused == MISROUTED_SESSION_ABANDONED)
        .then_some(refused)
}

fn marker_matches(marker: &str, recorded: &str) -> bool {
    recorded == marker
        || recorded
            .strip_prefix(marker)
            .is_some_and(|rest| rest.starts_with(": "))
}

fn is_work_outcome(recorded: &str) -> bool {
    ["work_completed", "work_abandoned", "work_unreported"]
        .iter()
        .any(|m| marker_matches(m, recorded))
}

/// Classify coord's answer to an outcome post.
pub fn classify_replay_answer(
    rec: &ContinuationOutcomeRecord,
    status: u16,
    body: &str,
) -> ReplayAnswer {
    let parsed: Option<JsonValue> = serde_json::from_str(body).ok();
    if (200..300).contains(&status) {
        if let Some(tag) = parsed.as_ref().and_then(final_refusal) {
            return ReplayAnswer::RefusedByCoord(tag.to_string());
        }
        let confirmed = parsed
            .as_ref()
            .and_then(|v| v.get("consumed"))
            .and_then(JsonValue::as_bool)
            == Some(true);
        if !confirmed {
            return ReplayAnswer::Unconfirmed(status);
        }
        // Before the echo: with another device as the consumer, no echo can be
        // about our record.
        if let Some(owner) = parsed.as_ref().and_then(other_consumer) {
            return ReplayAnswer::ConsumedByOther(owner);
        }
        return match parsed.as_ref().and_then(|v| v.get("outcome_recorded")) {
            Some(JsonValue::Null) => ReplayAnswer::NullEcho,
            Some(JsonValue::String(recorded)) if marker_matches(&rec.outcome, recorded) => {
                ReplayAnswer::Recorded
            }
            Some(JsonValue::String(recorded)) if is_work_outcome(recorded) => {
                ReplayAnswer::SupersededByWork(recorded.clone())
            }
            Some(JsonValue::String(recorded)) => ReplayAnswer::Superseded(recorded.clone()),
            _ => ReplayAnswer::NoEcho,
        };
    }
    if status == 409 {
        let error = parsed
            .as_ref()
            .and_then(|v| v.get("error"))
            .and_then(JsonValue::as_str);
        return match error {
            Some("cancelled") => ReplayAnswer::Cancelled(
                parsed
                    .as_ref()
                    .and_then(|v| v.get("cancel_reason"))
                    .and_then(JsonValue::as_str)
                    .map(str::to_string),
            ),
            Some(other) => ReplayAnswer::Conflict(other.to_string()),
            None => ReplayAnswer::Conflict(format!("unparsed: {}", bounded(body))),
        };
    }
    if is_content_refusal(status) {
        return ReplayAnswer::DropStatus(status);
    }
    if (400..500).contains(&status) && status != 429 {
        return ReplayAnswer::RefusedRetry(status);
    }
    ReplayAnswer::RetryStatus(status)
}

/// Map an answer onto the drain verdict, and whether it is ERROR-worthy (a
/// terminal answer that means the consume did NOT land the way the runner
/// recorded it, or a retry someone has to fix). `ConsumedByOther` and
/// `RefusedByCoord` are not: each says why, on its own line ([`log_replay`],
/// or the direct post's caller). Pure, so the ACK/retry/drop table is pinned by a test.
pub fn disposition(answer: &ReplayAnswer, body: &str) -> (ReplayVerdict, bool) {
    match answer {
        ReplayAnswer::Recorded
        | ReplayAnswer::SupersededByWork(_)
        | ReplayAnswer::NoEcho
        | ReplayAnswer::ConsumedByOther(_)
        | ReplayAnswer::RefusedByCoord(_) => (ReplayVerdict::Acked, false),
        ReplayAnswer::Superseded(_)
        | ReplayAnswer::NullEcho
        | ReplayAnswer::Cancelled(_)
        | ReplayAnswer::Conflict(_) => (ReplayVerdict::Acked, true),
        ReplayAnswer::Unconfirmed(status) => (
            // The status first: the drain reads it to tell an answer from none.
            ReplayVerdict::Retry(format!("{status} without consumed:true: {}", bounded(body))),
            false,
        ),
        ReplayAnswer::RetryStatus(status) => (
            ReplayVerdict::Retry(format!("{status}: {}", bounded(body))),
            false,
        ),
        ReplayAnswer::RefusedRetry(status) => (
            ReplayVerdict::Retry(format!("{status}: {}", bounded(body))),
            true,
        ),
        ReplayAnswer::DropStatus(status) => (
            ReplayVerdict::Drop(format!("{status}: {}", bounded(body))),
            true,
        ),
    }
}

/// The drain arm: replay one queued outcome under the DEVICE credential.
///
/// `TenantScope::Device`, not the lane's session tenant: the lane is synthetic,
/// so a session lookup resolves `Unresolved`, and coord binds the
/// `claude_code_session_id` only for a request carrying a principal. The
/// route itself is keyed `gate_id + device_id` with no tenant dimension — the
/// same credential the direct post presents (`attach_device_auth`).
pub(crate) async fn push(http: &reqwest::Client, base: &str, row: &OutboxRecord) -> ReplayVerdict {
    let rec = match serde_json::from_value::<ContinuationOutcomeRecord>(row.payload.clone()) {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(
                session = %row.session_id,
                seq = row.seq,
                "continuation-outcome replay: unreadable payload ({e}) — ACK-dropping"
            );
            return ReplayVerdict::Drop(format!(
                "unreadable gate_continuation_outcome payload: {e}"
            ));
        }
    };
    let url = format!(
        "{}/coord/gates/{}/continuation-consumed",
        base.trim_end_matches('/'),
        rec.gate_id
    );
    let sent = crate::auth::attach_device_auth_for(
        http.post(&url).json(&rec.wire_body()),
        crate::auth::TenantScope::Device,
    )
    .send()
    .await;
    let resp = match sent {
        Ok(r) => r,
        Err(e) => {
            let cause = super::coord_sync::transport_error(&e);
            tracing::warn!(
                "continuation-outcome replay gate_id={} outcome={} failed in transport \
                 ({cause}) — retrying on the lane's backoff",
                rec.gate_id,
                rec.outcome,
            );
            return ReplayVerdict::Retry(cause);
        }
    };
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    let answer = classify_replay_answer(&rec, status, &body);
    let (verdict, is_error) = disposition(&answer, &body);
    log_replay(&rec, status, &answer, &verdict, is_error, &body);
    if !matches!(verdict, ReplayVerdict::Retry(_)) {
        if let Some(store) = global() {
            store.settle(&rec, row.seq);
        }
    }
    verdict
}

/// Coord's own explanation of a refusal or a null echo, when it sent one: the
/// `stale_episode` object (the episode guard) and any `expired` detail.
fn coord_detail(body: &str) -> String {
    let Ok(v) = serde_json::from_str::<JsonValue>(body) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for field in ["stale_episode", "expired", "expired_at", "expired_reason"] {
        if let Some(value) = v.get(field).filter(|x| !x.is_null()) {
            parts.push(format!("{field}={value}"));
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" coord_detail: {}", parts.join(" "))
    }
}

/// The one line for a replayed outcome coord refused because another device
/// consumed the row. The direct post's callers log their own.
fn log_consumed_by_other(rec: &ContinuationOutcomeRecord, owner: &OtherConsumer) {
    tracing::warn!(
        "continuation-outcome replay gate_id={} outcome={} device_id={} NOT recorded — the \
         continuation was consumed by {owner}; terminal, not retried",
        rec.gate_id,
        rec.outcome,
        rec.device_id,
    );
}

/// The one line for a replayed outcome coord refused for good
/// ([`final_refusal`]). The direct post's callers log their own.
fn log_refused_by_coord(rec: &ContinuationOutcomeRecord, tag: &str) {
    tracing::warn!(
        "continuation-outcome replay gate_id={} outcome={} device_id={} REFUSED by coord ({tag}) \
         — it is from a session a misroute re-open abandoned, not the gate's current episode; \
         terminal, not retried",
        rec.gate_id,
        rec.outcome,
        rec.device_id,
    );
}

fn log_terminal_error(
    rec: &ContinuationOutcomeRecord,
    status: u16,
    answer: &ReplayAnswer,
    body: &str,
) {
    let session = rec.claude_code_session_id.as_deref().unwrap_or("<none>");
    let episode = rec.dispatched_at.as_deref().unwrap_or("<unknown>");
    let detail = coord_detail(body);
    tracing::error!(
        "continuation-outcome gate_id={} outcome={} device_id={} \
         claude_code_session_id={session} dispatched_at={episode} HTTP {status} \
         answer={answer:?}{detail} — coord did NOT record this outcome; terminal, not retried \
         (a null echo, a differing standing outcome or a refusal means another device, a \
         reroute or a newer episode owns the row: a possible duplicate run, made visible here)",
        rec.gate_id,
        rec.outcome,
        rec.device_id,
    );
}

fn log_replay(
    rec: &ContinuationOutcomeRecord,
    status: u16,
    answer: &ReplayAnswer,
    verdict: &ReplayVerdict,
    is_error: bool,
    body: &str,
) {
    match answer {
        ReplayAnswer::ConsumedByOther(owner) => return log_consumed_by_other(rec, owner),
        ReplayAnswer::RefusedByCoord(tag) => return log_refused_by_coord(rec, tag),
        _ => {}
    }
    match verdict {
        ReplayVerdict::Retry(_) if is_error => tracing::error!(
            "continuation-outcome replay gate_id={} outcome={} device_id={} answered HTTP \
             {status} — retrying on the lane's backoff; a 401/403/408 is about the request, \
             not the record (check the device credential)",
            rec.gate_id,
            rec.outcome,
            rec.device_id,
        ),
        ReplayVerdict::Retry(_) => tracing::warn!(
            "continuation-outcome replay gate_id={} outcome={} answered HTTP {status} \
             ({answer:?}) — retrying on the lane's backoff",
            rec.gate_id,
            rec.outcome,
        ),
        ReplayVerdict::Acked if !is_error => tracing::info!(
            "continuation-outcome replay acked gate_id={} outcome={} device_id={} answer={answer:?}",
            rec.gate_id,
            rec.outcome,
            rec.device_id,
        ),
        _ => log_terminal_error(rec, status, answer, body),
    }
}

fn bounded(body: &str) -> String {
    const CAP: usize = 300;
    if body.chars().count() <= CAP {
        body.to_string()
    } else {
        let mut s: String = body.chars().take(CAP).collect();
        s.push('…');
        s
    }
}

/// A raw-TCP fake of coord's consume route, shared by the drain tests in
/// `coord_sync` and the wiring tests in `agent_runtime`. Raw TCP rather than
/// axum, because a TRANSPORT failure (a connection closed with no response) is
/// one of the answers it has to give.
#[cfg(test)]
pub(crate) mod fake_coord {
    use std::collections::{HashMap, VecDeque};
    use std::sync::Arc;

    use serde_json::{json, Value as JsonValue};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Mutex as TokMutex;
    use uuid::Uuid;

    #[derive(Debug, Clone)]
    pub(crate) enum Reply {
        /// Read the request, then close the connection with no response.
        Drop,
        Status(u16, JsonValue),
    }

    /// coord's confirmed 200 for `outcome`.
    pub(crate) fn recorded(outcome: &str) -> Reply {
        Reply::Status(200, json!({"consumed": true, "outcome_recorded": outcome}))
    }

    #[derive(Default)]
    pub(crate) struct Script {
        /// Scripted answers per gate; once a gate's queue is empty it answers
        /// `200 {"consumed": true, "outcome_recorded": <the posted outcome>}`.
        pub(crate) replies: HashMap<Uuid, VecDeque<Reply>>,
        /// Every request that reached the fake: `(gate, body, status)`, with
        /// status `0` for a dropped connection.
        pub(crate) seen: Vec<(Uuid, JsonValue, u16)>,
    }

    impl Script {
        pub(crate) fn answered(&self, gate: Uuid) -> Vec<u16> {
            self.seen
                .iter()
                .filter(|(g, _, _)| *g == gate)
                .map(|(_, _, s)| *s)
                .collect()
        }
    }

    /// One HTTP/1.1 request's path and JSON body; `None` if the peer closed
    /// before sending a whole head.
    pub(crate) async fn read_request(
        sock: &mut tokio::net::TcpStream,
    ) -> Option<(String, JsonValue)> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let path = head.split_whitespace().nth(1)?.to_string();
        let len = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        while buf.len() < header_end + len {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let end = (header_end + len).min(buf.len());
        let body = serde_json::from_slice(&buf[header_end..end]).unwrap_or(JsonValue::Null);
        Some((path, body))
    }

    /// Spawn the fake; returns its base URL and the shared script.
    pub(crate) async fn spawn() -> (String, Arc<TokMutex<Script>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let script = Arc::new(TokMutex::new(Script::default()));
        let shared = script.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let script = shared.clone();
                tokio::spawn(async move {
                    let Some((path, body)) = read_request(&mut sock).await else {
                        return;
                    };
                    let gate = path
                        .strip_prefix("/coord/gates/")
                        .and_then(|rest| rest.split('/').next())
                        .and_then(|g| Uuid::parse_str(g).ok())
                        .unwrap_or_default();
                    let reply = {
                        let mut s = script.lock().await;
                        let reply = s
                            .replies
                            .get_mut(&gate)
                            .and_then(VecDeque::pop_front)
                            .unwrap_or_else(|| {
                                Reply::Status(
                                    200,
                                    json!({
                                        "gate_id": gate,
                                        "consumed": true,
                                        "outcome_recorded": body["outcome"],
                                    }),
                                )
                            });
                        let status = match &reply {
                            Reply::Drop => 0,
                            Reply::Status(s, _) => *s,
                        };
                        s.seen.push((gate, body.clone(), status));
                        reply
                    };
                    match reply {
                        Reply::Drop => drop(sock),
                        Reply::Status(status, json) => {
                            let payload = json.to_string();
                            let resp = format!(
                                "HTTP/1.1 {status} Scripted\r\nContent-Type: application/json\r\n\
                                 Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                                payload.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.shutdown().await;
                        }
                    }
                });
            }
        });
        (format!("http://{addr}"), script)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn record(gate: Uuid, outcome: &str, at: Option<&str>) -> ContinuationOutcomeRecord {
        ContinuationOutcomeRecord {
            gate_id: gate,
            device_id: Uuid::from_u128(0xeb21_55ed),
            outcome: outcome.to_string(),
            detail: None,
            claude_code_session_id: Some("0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b".into()),
            dispatched_at: at.map(str::to_string),
        }
    }

    fn store() -> (ContinuationOutcomeOutbox, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let outbox = Arc::new(OutboxWriter::open(dir.path().join("outbox.jsonl")).unwrap());
        (ContinuationOutcomeOutbox::new(outbox, Uuid::new_v4()), dir)
    }

    /// An [`Installer`] with a fresh store installed, and that store's outbox.
    fn installed() -> (Installer, Arc<OutboxWriter>, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let outbox = Arc::new(OutboxWriter::open(dir.path().join("outbox.jsonl")).unwrap());
        let inst = Installer::new();
        assert!(inst.install(Arc::new(ContinuationOutcomeOutbox::new(
            outbox.clone(),
            Uuid::new_v4()
        ))));
        (inst, outbox, dir)
    }

    /// Lane key: one lane per gate, deterministic, and distinct across gates.
    #[test]
    fn lane_is_one_per_gate() {
        let (s, _d) = store();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        assert_eq!(lane(a), lane(a));
        assert_ne!(lane(a), lane(b));
        s.enqueue(&record(a, "spawned", None)).unwrap();
        s.enqueue(&record(a, "work_unreported", None)).unwrap();
        s.enqueue(&record(b, "spawned", None)).unwrap();
        let rows = s.outbox().pending().unwrap();
        let on = |g: Uuid| rows.iter().filter(|r| r.session_id == lane(g)).count();
        assert_eq!(on(a), 2, "two records for one gate share its lane");
        assert_eq!(on(b), 1, "a different gate is a different lane");
        // Ordered within the lane: `spawned` stays ahead of `work_unreported`.
        let a_rows: Vec<_> = rows.iter().filter(|r| r.session_id == lane(a)).collect();
        assert!(a_rows[0].seq < a_rows[1].seq);
        assert_eq!(a_rows[0].payload["outcome"], json!("spawned"));
        assert_eq!(a_rows[1].payload["outcome"], json!("work_unreported"));
    }

    /// Repetition: the same gate+outcome+episode enqueued twice is ONE row.
    #[test]
    fn the_same_record_enqueued_twice_is_one_pending_row() {
        let (s, _d) = store();
        let g = Uuid::new_v4();
        let first = s
            .enqueue(&record(g, "spawned", Some("2026-10-22T18:48:46.1Z")))
            .unwrap();
        let second = s
            .enqueue(&record(g, "spawned", Some("2026-10-22T18:48:46.1Z")))
            .unwrap();
        assert!(matches!(first, Enqueued::Queued { behind: false, .. }));
        assert_eq!(second, Enqueued::Duplicate { lane: lane(g) });
        assert_eq!(s.outbox().pending().unwrap().len(), 1);
        // A different episode is a different fact.
        s.enqueue(&record(g, "spawned", Some("2026-10-25T00:00:00Z")))
            .unwrap();
        assert_eq!(s.outbox().pending().unwrap().len(), 2);
    }

    /// Restart: a fresh writer over the same file seeds its book from the
    /// un-ACKed rows, so the pending record is still known (and not re-added).
    #[test]
    fn a_fresh_writer_sees_the_records_a_previous_one_left() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("outbox.jsonl");
        let g = Uuid::new_v4();
        {
            let outbox = Arc::new(OutboxWriter::open(&path).unwrap());
            let s = ContinuationOutcomeOutbox::new(outbox, Uuid::new_v4());
            s.enqueue(&record(g, "spawned", None)).unwrap();
        }
        let outbox = Arc::new(OutboxWriter::open(&path).unwrap());
        let s = ContinuationOutcomeOutbox::new(outbox, Uuid::new_v4());
        assert!(s.has_pending(g));
        assert_eq!(
            s.enqueue(&record(g, "spawned", None)).unwrap(),
            Enqueued::Duplicate { lane: lane(g) }
        );
        assert_eq!(s.outbox().pending().unwrap().len(), 1);
    }

    /// A record that left the outbox without the book hearing of it is written
    /// again, not reported as a duplicate.
    #[test]
    fn a_record_gone_from_the_outbox_is_requeued_not_deduped() {
        let (s, _d) = store();
        let g = Uuid::new_v4();
        let Enqueued::Queued { seq, .. } = s.enqueue(&record(g, "spawned", None)).unwrap() else {
            panic!("first enqueue must write");
        };
        // Out of band: the row leaves the outbox, and the book is not told.
        s.outbox().ack(&[(lane(g), seq)]).unwrap();
        assert!(s.outbox().pending().unwrap().is_empty());
        assert!(matches!(
            s.enqueue(&record(g, "spawned", None)).unwrap(),
            Enqueued::Queued { .. }
        ));
        assert_eq!(s.outbox().pending().unwrap().len(), 1);
    }

    /// The byte-cap trim drops the OLDEST unacked rows first; a queued consume
    /// outcome is exempt, so a long outage cannot evict it, and the book still
    /// agrees with the file afterwards.
    #[test]
    fn the_cap_trim_never_evicts_a_queued_outcome() {
        let dir = tempdir().unwrap();
        let cap = 8 * 1024;
        let outbox = Arc::new(
            OutboxWriter::open_with_max_bytes(dir.path().join("outbox.jsonl"), cap).unwrap(),
        );
        let s = ContinuationOutcomeOutbox::new(outbox.clone(), Uuid::new_v4());
        let g = Uuid::new_v4();
        // The OLDEST unacked row in the file.
        s.enqueue(&record(
            g,
            "spawned",
            Some("2026-10-22T18:48:46.123456+00:00"),
        ))
        .unwrap();
        // Fill far past the cap with another kind.
        let filler = Uuid::new_v4();
        for i in 0..200 {
            outbox
                .record(
                    Uuid::new_v4(),
                    filler,
                    SessionEventKind::Heartbeat,
                    json!({ "i": i, "pad": "x".repeat(200) }),
                )
                .unwrap();
        }
        assert!(outbox.dropped_unacked() > 0, "the trim ran");
        let rows = outbox.pending().unwrap();
        assert_eq!(
            rows.iter().filter(|r| r.session_id == lane(g)).count(),
            1,
            "the consume outcome survived the trim"
        );
        // The book reconciles after the trim and still dedupes the survivor.
        assert_eq!(
            s.enqueue(&record(
                g,
                "spawned",
                Some("2026-10-22T18:48:46.123456+00:00")
            ))
            .unwrap(),
            Enqueued::Duplicate { lane: lane(g) }
        );
    }

    /// The payload carries `dispatched_at` verbatim when known, and the wire
    /// body omits it (never `null`) when not.
    #[test]
    fn payload_carries_dispatched_at_when_known_and_omits_it_when_not() {
        let (s, _d) = store();
        let g = Uuid::new_v4();
        let served = "2026-10-22T18:48:46.123456+00:00";
        s.enqueue(&record(g, "spawned", Some(served))).unwrap();
        let row = &s.outbox().pending().unwrap()[0];
        assert_eq!(row.event_kind, "gate_continuation_outcome");
        assert_eq!(row.payload["dispatched_at"], json!(served));
        assert_eq!(row.payload["gate_id"], json!(g));
        let replayed: ContinuationOutcomeRecord =
            serde_json::from_value(row.payload.clone()).unwrap();
        assert_eq!(replayed.wire_body()["dispatched_at"], json!(served));
        assert!(
            replayed.wire_body().get("gate_id").is_none(),
            "gate rides the path"
        );

        let unknown = record(g, "work_unreported", None).wire_body();
        assert!(unknown.get("dispatched_at").is_none());
        assert_eq!(unknown["outcome"], json!("work_unreported"));
    }

    /// Written ahead, then: a direct 400/404/409/422 is coord answering on the
    /// content — the row is ACK-dropped. 401/403/408/429/5xx/transport keep it.
    #[test]
    fn only_the_retryable_class_of_direct_failure_is_queued() {
        let (inst, outbox, _d) = installed();
        for status in [400u16, 404, 409, 422] {
            let rec = record(Uuid::new_v4(), "spawned", None);
            let wa = inst.write_ahead(&rec, true);
            assert_eq!(wa, WriteAhead::Head);
            let d = handle_direct_failure(
                &inst,
                &wa,
                &DirectFailure::Status {
                    status,
                    body: r#"{"error":"cancelled"}"#.into(),
                },
                &rec,
            );
            assert_eq!(d, FailureDisposition::NotSpoolable, "{status}");
        }
        assert!(
            outbox.pending().unwrap().is_empty(),
            "a direct content refusal leaves nothing queued"
        );
        let kept = [
            DirectFailure::Status {
                status: 503,
                body: String::new(),
            },
            DirectFailure::Status {
                status: 429,
                body: String::new(),
            },
            DirectFailure::Status {
                status: 401,
                body: String::new(),
            },
            DirectFailure::Status {
                status: 403,
                body: String::new(),
            },
            DirectFailure::Status {
                status: 408,
                body: String::new(),
            },
            DirectFailure::Transport("[timeout] operation timed out".into()),
            DirectFailure::NoClient,
        ];
        for failure in &kept {
            let rec = record(Uuid::new_v4(), "spawned", None);
            let wa = inst.write_ahead(&rec, true);
            let d = handle_direct_failure(&inst, &wa, failure, &rec);
            assert_eq!(d, FailureDisposition::Queued, "{failure:?}");
        }
        assert_eq!(outbox.pending().unwrap().len(), kept.len());
        assert!(DirectFailure::Status {
            status: 401,
            body: String::new()
        }
        .is_refused_retry());
        assert!(!DirectFailure::Status {
            status: 429,
            body: String::new()
        }
        .is_refused_retry());
    }

    /// A confirmed 2xx ACKs the written-ahead row; an unconfirmed one keeps it.
    #[test]
    fn a_confirmed_direct_2xx_acks_the_written_ahead_row() {
        let (inst, outbox, _d) = installed();
        let rec = record(Uuid::new_v4(), "spawned", None);
        let wa = inst.write_ahead(&rec, true);
        assert_eq!(
            outbox.pending().unwrap().len(),
            1,
            "written before the post"
        );
        assert!(!handle_direct_answer(&inst, &wa, &rec, 200, "{}"));
        assert_eq!(outbox.pending().unwrap().len(), 1, "unconfirmed: kept");
        assert!(handle_direct_answer(
            &inst,
            &wa,
            &rec,
            200,
            r#"{"consumed":true,"outcome_recorded":"spawned"}"#
        ));
        assert!(outbox.pending().unwrap().is_empty(), "confirmed: ACKed");
    }

    /// `spawn_failed` after a claim ERROR is not written; after a confirmed
    /// claim it is. `spawned` and `work_unreported` always are.
    #[test]
    fn spawn_failed_is_durable_only_on_a_confirmed_claim() {
        assert!(!durable_retry_applies("spawn_failed", false));
        assert!(durable_retry_applies("spawn_failed", true));
        assert!(durable_retry_applies("spawned", false));
        assert!(durable_retry_applies("work_unreported", false));

        let (inst, outbox, _d) = installed();
        let rec = record(Uuid::new_v4(), "spawn_failed", None);
        let wa = inst.write_ahead(&rec, durable_retry_applies("spawn_failed", false));
        assert_eq!(wa, WriteAhead::NotDurable);
        let d = handle_direct_failure(
            &inst,
            &wa,
            &DirectFailure::Transport("[connect] refused".into()),
            &rec,
        );
        assert_eq!(d, FailureDisposition::NotDurable);
        assert!(outbox.pending().unwrap().is_empty());
    }

    /// Before the store is installed a durable outcome is held in memory, a
    /// terminal direct answer removes it, and the install writes the rest to
    /// the outbox in order.
    #[test]
    fn an_outcome_posted_before_install_is_held_then_flushed() {
        let inst = Installer::new();
        let g = Uuid::new_v4();
        let spawned = record(g, "spawned", None);
        let unreported = record(g, "work_unreported", None);
        let answered = record(Uuid::new_v4(), "spawned", None);
        assert_eq!(inst.write_ahead(&spawned, true), WriteAhead::Head);
        assert_eq!(inst.write_ahead(&unreported, true), WriteAhead::Behind);
        assert_eq!(inst.write_ahead(&spawned, true), WriteAhead::Duplicate);
        assert_eq!(inst.write_ahead(&answered, true), WriteAhead::Head);
        assert_eq!(inst.buffered(), 3);
        // The direct post of `answered` got coord's confirmation.
        inst.complete(&answered);
        assert_eq!(inst.buffered(), 2);

        let dir = tempdir().unwrap();
        let outbox = Arc::new(OutboxWriter::open(dir.path().join("outbox.jsonl")).unwrap());
        assert!(inst.install(Arc::new(ContinuationOutcomeOutbox::new(
            outbox.clone(),
            Uuid::new_v4()
        ))));
        assert_eq!(inst.buffered(), 0);
        let rows = outbox.pending().unwrap();
        let outcomes: Vec<&str> = rows
            .iter()
            .map(|r| r.payload["outcome"].as_str().unwrap())
            .collect();
        assert_eq!(outcomes, ["spawned", "work_unreported"]);
        // A second install is refused and changes nothing.
        let (other, _d2) = store();
        assert!(!inst.install(Arc::new(other)));
        // After install, a write-ahead goes to the store.
        let late = record(Uuid::new_v4(), "spawned", None);
        assert_eq!(inst.write_ahead(&late, true), WriteAhead::Head);
        assert_eq!(outbox.pending().unwrap().len(), 3);
    }

    /// A gate with a queued record writes its next outcome behind it, so a
    /// direct `work_unreported` cannot overtake a queued `spawned`.
    #[test]
    fn a_post_for_a_gate_with_a_queued_record_goes_behind_it() {
        let (inst, outbox, _d) = installed();
        let g = Uuid::new_v4();
        assert_eq!(
            inst.write_ahead(&record(g, "spawned", None), true),
            WriteAhead::Head
        );
        assert_eq!(
            inst.write_ahead(&record(g, "work_unreported", None), true),
            WriteAhead::Behind
        );
        assert!(!WriteAhead::Behind.posts_directly());
        assert!(!WriteAhead::Duplicate.posts_directly());
        assert!(WriteAhead::Head.posts_directly());
        // A non-durable outcome is never written.
        assert_eq!(
            inst.write_ahead(&record(g, "spawn_failed", None), false),
            WriteAhead::NotDurable
        );
        let rows = outbox.pending().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].payload["outcome"], json!("work_unreported"));
        // Settling the head leaves the second still pending.
        let s = inst.store().unwrap();
        s.settle(&record(g, "spawned", None), rows[0].seq);
        assert!(s.has_pending(g));
        s.settle(&record(g, "work_unreported", None), rows[1].seq);
        assert!(!s.has_pending(g));
    }

    /// `settle` forgets the exact `(key, seq)` row the drain answered, not
    /// every row with that key: a same-key row written after an earlier one
    /// whose ACK had not landed is still pending, and must keep the gate's
    /// later outcomes behind it.
    #[test]
    fn settle_forgets_only_the_row_it_answered() {
        let (s, _d) = store();
        let g = Uuid::new_v4();
        let rec = record(g, "spawned", Some("2026-10-22T18:48:46.123456+00:00"));
        let Enqueued::Queued { seq: first, .. } = s.enqueue(&rec).unwrap() else {
            panic!("queued");
        };
        // The direct answer completed the first row in the book, but its
        // outbox ACK did not land; the same record is then written again.
        {
            let mut book = s.lock();
            book.by_gate.remove(&g);
            s.publish_count(&book);
        }
        let Enqueued::Queued { seq: second, .. } = s.enqueue(&rec).unwrap() else {
            panic!("a record gone from the book is written again");
        };
        assert_ne!(first, second);
        // The drain answers the FIRST row.
        s.settle(&rec, first);
        assert!(
            s.has_pending(g),
            "the second same-key row is still pending and must stay in the book"
        );
        let next = record(g, "work_unreported", None);
        assert!(
            matches!(
                s.enqueue(&next).unwrap(),
                Enqueued::Queued { behind: true, .. }
            ),
            "a later outcome stays behind the still-pending row"
        );
        s.settle(&rec, second);
        let next_seq = s.lock().by_gate[&g][0].1;
        s.settle(&next, next_seq);
        assert!(!s.has_pending(g));
    }

    /// coord's typed refusal: another device consumed the row.
    fn consumed_by_other_body(owner: Uuid) -> String {
        json!({
            "consumed": true,
            "outcome_recorded": null,
            "consumed_by_other_device": {
                "consumed_by": owner,
                "consumed_at": "2026-12-29T16:31:00+00:00",
            },
        })
        .to_string()
    }

    /// A 200 naming another device as the consumer is terminal and names the
    /// owner; it is not a bare null echo.
    #[test]
    fn a_row_consumed_by_another_device_is_terminal_and_names_the_owner() {
        let owner = Uuid::new_v4();
        let body = consumed_by_other_body(owner);
        let answer = classify_replay_answer(&record(Uuid::new_v4(), "spawned", None), 200, &body);
        assert_eq!(
            answer,
            ReplayAnswer::ConsumedByOther(OtherConsumer {
                consumed_by: owner,
                consumed_at: Some("2026-12-29T16:31:00+00:00".into()),
            })
        );
        assert_eq!(
            disposition(&answer, &body),
            (ReplayVerdict::Acked, false),
            "terminal, never retried"
        );
    }

    /// A block that names no device uuid is a bare null echo; a missing or
    /// malformed timestamp costs only the timestamp.
    #[test]
    fn a_malformed_consumed_by_other_device_is_a_null_echo() {
        let rec = record(Uuid::new_v4(), "spawned", None);
        let answer = |block: JsonValue| {
            let body = json!({
                "consumed": true,
                "outcome_recorded": null,
                "consumed_by_other_device": block,
            });
            classify_replay_answer(&rec, 200, &body.to_string())
        };
        for block in [
            JsonValue::Null,
            json!("a device"),
            json!([]),
            json!({}),
            json!({"consumed_by": null}),
            json!({"consumed_by": 7, "consumed_at": "2026-12-29T16:31:00Z"}),
            json!({"consumed_by": "not-a-uuid"}),
        ] {
            assert_eq!(answer(block.clone()), ReplayAnswer::NullEcho, "{block}");
        }
        let owner = Uuid::new_v4();
        for block in [
            json!({"consumed_by": owner}),
            json!({"consumed_by": owner, "consumed_at": 5}),
        ] {
            assert_eq!(
                answer(block.clone()),
                ReplayAnswer::ConsumedByOther(OtherConsumer {
                    consumed_by: owner,
                    consumed_at: None
                }),
                "{block}"
            );
        }
    }

    /// coord's refusal of a post from an abandoned misrouted session.
    fn abandoned_session_body() -> String {
        json!({
            "consumed": false,
            "outcome_recorded": null,
            "refused": "misrouted_session_abandoned",
        })
        .to_string()
    }

    /// The refusal tag coord means as final ends the row. Any other
    /// `consumed: false` still retries, a tag this runner does not know
    /// included.
    #[test]
    fn only_a_known_refusal_tag_is_terminal() {
        let rec = record(Uuid::new_v4(), "work_unreported", None);
        let body = abandoned_session_body();
        let answer = classify_replay_answer(&rec, 200, &body);
        assert_eq!(
            answer,
            ReplayAnswer::RefusedByCoord("misrouted_session_abandoned".into())
        );
        assert_eq!(disposition(&answer, &body), (ReplayVerdict::Acked, false));

        for body in [
            r#"{"consumed":false}"#,
            r#"{"consumed":false,"refused":"a_later_coords_tag"}"#,
            r#"{"consumed":false,"refused":null}"#,
            r#"{"consumed":false,"refused":true}"#,
            r#"{"consumed":false,"refused":{"tag":"x"}}"#,
            r#"{"refused":"misrouted_session_abandoned"}"#,
        ] {
            let answer = classify_replay_answer(&rec, 200, body);
            assert_eq!(answer, ReplayAnswer::Unconfirmed(200), "{body}");
            assert!(
                matches!(disposition(&answer, body).0, ReplayVerdict::Retry(_)),
                "{body}"
            );
        }
    }

    /// The replay logs a final refusal once, with the tag; the direct post
    /// leaves the line to its caller, and settles the written-ahead row.
    #[test]
    fn a_final_refusal_is_logged_once_with_its_tag() {
        let rec = record(Uuid::new_v4(), "work_unreported", None);
        let body = abandoned_session_body();
        let answer = classify_replay_answer(&rec, 200, &body);
        let (verdict, is_error) = disposition(&answer, &body);
        let ((), logs) = crate::resource_guard::capture_logs(|| {
            log_replay(&rec, 200, &answer, &verdict, is_error, &body);
        });
        assert_eq!(logs.lines().count(), 1, "{logs}");
        assert!(logs.contains("misrouted_session_abandoned"), "{logs}");
        assert!(logs.contains(&rec.gate_id.to_string()), "{logs}");

        let (inst, outbox, _d) = installed();
        let wa = inst.write_ahead(&rec, true);
        let (terminal, logs) = crate::resource_guard::capture_logs(|| {
            handle_direct_answer(&inst, &wa, &rec, 200, &body)
        });
        assert!(terminal);
        assert_eq!(logs, "", "the caller logs it");
        assert!(outbox.pending().unwrap().is_empty());
    }

    /// The replay's one line for a row another device consumed: WARN, naming
    /// the gate, the owner and the posted outcome. The direct post leaves the
    /// line to its caller, and still settles the written-ahead row.
    #[test]
    fn a_row_consumed_by_another_device_is_logged_once_with_its_owner() {
        for outcome in ["spawned", "spawn_failed"] {
            assert_consumed_by_other_is_logged_once(outcome);
        }
    }

    fn assert_consumed_by_other_is_logged_once(outcome: &str) {
        let gate = Uuid::new_v4();
        let owner = Uuid::new_v4();
        let rec = record(gate, outcome, None);
        let body = consumed_by_other_body(owner);
        let answer = classify_replay_answer(&rec, 200, &body);
        let (verdict, is_error) = disposition(&answer, &body);
        let ((), logs) = crate::resource_guard::capture_logs(|| {
            log_replay(&rec, 200, &answer, &verdict, is_error, &body);
        });
        assert_eq!(logs.lines().count(), 1, "{logs}");
        assert!(logs.contains("WARN"), "{logs}");
        for part in [
            gate.to_string(),
            owner.to_string(),
            format!("outcome={outcome}"),
        ] {
            assert!(logs.contains(&part), "{part} missing: {logs}");
        }
        assert!(
            !logs.contains("both devices"),
            "a spawn_failed ran nothing here: {logs}"
        );

        let (inst, outbox, _d) = installed();
        let wa = inst.write_ahead(&rec, true);
        let (terminal, logs) = crate::resource_guard::capture_logs(|| {
            handle_direct_answer(&inst, &wa, &rec, 200, &body)
        });
        assert!(terminal);
        assert_eq!(logs, "", "the caller logs it at its own level");
        assert!(outbox.pending().unwrap().is_empty());
    }

    #[test]
    fn replay_answers_classify_and_dispose() {
        let g = Uuid::new_v4();
        let spawned = record(g, "spawned", None);
        let cases: Vec<(u16, &str, ReplayAnswer, ReplayVerdict, bool)> = vec![
            (
                200,
                r#"{"consumed":true,"outcome_recorded":"spawned"}"#,
                ReplayAnswer::Recorded,
                ReplayVerdict::Acked,
                false,
            ),
            (
                200,
                r#"{"consumed":true,"outcome_recorded":"work_completed"}"#,
                ReplayAnswer::SupersededByWork("work_completed".into()),
                ReplayVerdict::Acked,
                false,
            ),
            (
                200,
                r#"{"consumed":true,"outcome_recorded":"spawn_failed: x"}"#,
                ReplayAnswer::Superseded("spawn_failed: x".into()),
                ReplayVerdict::Acked,
                true,
            ),
            (
                200,
                r#"{"consumed":true,"outcome_recorded":null}"#,
                ReplayAnswer::NullEcho,
                ReplayVerdict::Acked,
                true,
            ),
            (
                200,
                r#"{"consumed":true}"#,
                ReplayAnswer::NoEcho,
                ReplayVerdict::Acked,
                false,
            ),
            (
                200,
                r#"{}"#,
                ReplayAnswer::Unconfirmed(200),
                ReplayVerdict::Retry("200 without consumed:true: {}".into()),
                false,
            ),
            (
                200,
                "not json",
                ReplayAnswer::Unconfirmed(200),
                ReplayVerdict::Retry("200 without consumed:true: not json".into()),
                false,
            ),
            (
                409,
                r#"{"error":"cancelled","cancel_reason":"withdrawn"}"#,
                ReplayAnswer::Cancelled(Some("withdrawn".into())),
                ReplayVerdict::Acked,
                true,
            ),
            (
                409,
                r#"{"error":"superseded"}"#,
                ReplayAnswer::Conflict("superseded".into()),
                ReplayVerdict::Acked,
                true,
            ),
            (
                503,
                "down",
                ReplayAnswer::RetryStatus(503),
                ReplayVerdict::Retry("503: down".into()),
                false,
            ),
            (
                429,
                "slow",
                ReplayAnswer::RetryStatus(429),
                ReplayVerdict::Retry("429: slow".into()),
                false,
            ),
            (
                401,
                "who",
                ReplayAnswer::RefusedRetry(401),
                ReplayVerdict::Retry("401: who".into()),
                true,
            ),
            (
                403,
                "no",
                ReplayAnswer::RefusedRetry(403),
                ReplayVerdict::Retry("403: no".into()),
                true,
            ),
            (
                408,
                "slow",
                ReplayAnswer::RefusedRetry(408),
                ReplayVerdict::Retry("408: slow".into()),
                true,
            ),
            (
                404,
                "nf",
                ReplayAnswer::DropStatus(404),
                ReplayVerdict::Drop("404: nf".into()),
                true,
            ),
            (
                400,
                "bad",
                ReplayAnswer::DropStatus(400),
                ReplayVerdict::Drop("400: bad".into()),
                true,
            ),
            (
                422,
                "shape",
                ReplayAnswer::DropStatus(422),
                ReplayVerdict::Drop("422: shape".into()),
                true,
            ),
        ];
        for (status, body, want_answer, want_verdict, want_error) in cases {
            let answer = classify_replay_answer(&spawned, status, body);
            assert_eq!(answer, want_answer, "{status} {body}");
            assert_eq!(
                disposition(&answer, body),
                (want_verdict, want_error),
                "{status} {body}"
            );
        }
        // A detail-suffixed echo of OUR token is Recorded, not a supersede.
        let unreported = record(g, "work_unreported", None);
        assert_eq!(
            classify_replay_answer(
                &unreported,
                200,
                r#"{"consumed":true,"outcome_recorded":"work_unreported: exit=crashed code=1"}"#
            ),
            ReplayAnswer::Recorded
        );
        // A null echo's explanation reaches the log.
        let detail = coord_detail(
            r#"{"consumed":true,"outcome_recorded":null,"stale_episode":{"row":"2026-10-25T00:00:00+00:00"}}"#,
        );
        assert!(detail.contains("stale_episode="), "{detail}");
        assert_eq!(coord_detail(r#"{"consumed":true}"#), "");
    }

    #[test]
    fn the_episode_book_round_trips_and_ignores_unknown() {
        let g = Uuid::new_v4();
        remember_episode(g, None);
        assert_eq!(take_episode(g), None);
        remember_episode(g, Some("2026-10-22T18:48:46Z"));
        assert_eq!(take_episode(g).as_deref(), Some("2026-10-22T18:48:46Z"));
        assert_eq!(take_episode(g), None, "taken once");
    }

    /// `peek_episode` copies without taking: the PTY exit fallback still finds
    /// the episode after the spawn path copied it onto the lifecycle record.
    #[test]
    fn peeking_the_episode_leaves_it_for_the_exit_fallback() {
        let g = Uuid::new_v4();
        assert_eq!(peek_episode(g), None);
        remember_episode(g, Some("e1"));
        assert_eq!(peek_episode(g).as_deref(), Some("e1"));
        assert_eq!(
            peek_episode(g).as_deref(),
            Some("e1"),
            "a peek takes nothing"
        );
        assert_eq!(take_episode(g).as_deref(), Some("e1"));
        assert_eq!(peek_episode(g), None);
    }

    /// At the cap the OLDEST entry is evicted, not the whole book.
    #[test]
    fn the_episode_book_evicts_the_oldest_entry_at_the_cap() {
        let mut book = EpisodeBook::default();
        let gates: Vec<Uuid> = (0..4).map(|_| Uuid::new_v4()).collect();
        for (i, g) in gates.iter().enumerate() {
            book.remember(*g, &format!("e{i}"), 3);
        }
        assert_eq!(book.entries.len(), 3, "one in, one out — never cleared");
        assert_eq!(book.take(gates[0]), None, "the oldest was evicted");
        assert_eq!(book.take(gates[1]).as_deref(), Some("e1"));
        assert_eq!(book.take(gates[3]).as_deref(), Some("e3"));
        // Re-remembering a present gate at the cap evicts nothing.
        book.remember(gates[2], "again", 1);
        assert_eq!(book.take(gates[2]).as_deref(), Some("again"));
    }

    /// A later claim of the same gate whose poll named NO episode forgets the
    /// earlier claim's, so its fallback cannot post under a stale episode.
    #[test]
    fn a_claim_with_no_episode_forgets_the_previous_claims() {
        let g = Uuid::new_v4();
        remember_episode(g, Some("e1"));
        remember_episode(g, None);
        assert_eq!(take_episode(g), None, "the stale e1 is gone");
        remember_episode(g, Some("e1"));
        remember_episode(g, Some("e2"));
        assert_eq!(take_episode(g).as_deref(), Some("e2"), "the newer one wins");
    }

    /// Past the pending ceiling every row is KEPT and the store reports it;
    /// below it, it does not.
    #[test]
    fn the_pending_ceiling_is_reported_and_never_drops_a_row() {
        let dir = tempdir().unwrap();
        let outbox = Arc::new(OutboxWriter::open(dir.path().join("outbox.jsonl")).unwrap());
        let s = ContinuationOutcomeOutbox::with_ceiling(outbox.clone(), Uuid::new_v4(), 2);
        for _ in 0..2 {
            s.enqueue(&record(Uuid::new_v4(), "spawned", None)).unwrap();
        }
        assert!(!s.over_ceiling(), "at the ceiling is not past it");
        for _ in 0..3 {
            s.enqueue(&record(Uuid::new_v4(), "spawned", None)).unwrap();
        }
        assert!(s.over_ceiling());
        assert_eq!(s.pending_rows(), 5);
        assert_eq!(outbox.pending().unwrap().len(), 5, "nothing dropped");
        assert_eq!(EXEMPT_PENDING_CEILING, 10_000);
        assert_eq!(
            health_json(Some(&s)),
            json!({"pending": 5, "ceiling": 2, "overCeiling": true}),
        );
        assert_eq!(health_json(None), JsonValue::Null, "uninstalled is UNKNOWN");

        // A store seeded past the ceiling (a restart mid-outage) reports it
        // from the first read, with no enqueue needed to cross it.
        let (reseeded, logs) = crate::resource_guard::capture_logs(|| {
            ContinuationOutcomeOutbox::with_ceiling(outbox, Uuid::new_v4(), 2)
        });
        assert_eq!(reseeded.pending_rows(), 5);
        assert!(reseeded.over_ceiling());
        assert!(
            logs.contains("past the ceiling of 2"),
            "a store seeded past the ceiling says so at once: {logs}"
        );
    }

    /// `/health` answers while the book lock is held — as it is across an
    /// enqueue's fsync and cap trim, and across a reconcile's re-read of the
    /// whole outbox — and its count follows every change to the book.
    #[test]
    fn health_answers_while_the_book_lock_is_held() {
        let (s, _d) = store();
        let rec = record(Uuid::new_v4(), "spawned", None);
        s.enqueue(&rec).unwrap();
        s.enqueue(&record(Uuid::new_v4(), "spawned", None)).unwrap();
        let s = Arc::new(s);
        let held = s.lock();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = s.clone();
        let t = std::thread::spawn(move || {
            let _ = tx.send(reader.health_json());
        });
        let got = rx.recv_timeout(std::time::Duration::from_secs(10));
        drop(held);
        t.join().unwrap();
        let got = got.expect("health answered while the book lock was held");
        assert_eq!(got["pending"], 2);
        assert!(s.complete(&rec));
        assert_eq!(s.pending_rows(), 1, "an ACK is reflected in the count");
    }

    /// A detail is capped at 300 characters (plus the ellipsis); a short one
    /// passes untouched.
    #[test]
    fn an_outcome_detail_is_capped_at_300_chars() {
        assert_eq!(bound_detail("spawn failed".into()), "spawn failed");
        let long = "x".repeat(1000);
        let capped = bound_detail(long);
        assert_eq!(capped.chars().count(), DETAIL_CAP + 1);
        assert!(capped.ends_with('…'));
        assert_eq!(
            bound_detail("y".repeat(DETAIL_CAP)).chars().count(),
            DETAIL_CAP
        );
    }

    /// The head of a lane is held for its direct post — from the store and
    /// from the pre-install buffer — and released on drop; a record written
    /// behind it is not held.
    #[test]
    fn a_head_write_holds_its_lane_until_the_hold_drops() {
        let (inst, _outbox, _d) = installed();
        let g = Uuid::new_v4();
        let (w, hold) = inst.write_ahead_held(&record(g, "spawned", None), true);
        assert_eq!(w, WriteAhead::Head);
        assert!(hold.is_held());
        assert!(lane_held_by_direct_post(lane(g)));
        let (w2, hold2) = inst.write_ahead_held(&record(g, "work_unreported", None), true);
        assert_eq!(w2, WriteAhead::Behind);
        assert!(!hold2.is_held());
        drop(hold);
        assert!(!lane_held_by_direct_post(lane(g)), "released on drop");

        let pre = Installer::new();
        let g2 = Uuid::new_v4();
        let (w3, hold3) = pre.write_ahead_held(&record(g2, "spawned", None), true);
        assert_eq!(w3, WriteAhead::Head);
        assert!(
            lane_held_by_direct_post(lane(g2)),
            "a buffered head is held too"
        );
        drop(hold3);
        assert!(!lane_held_by_direct_post(lane(g2)));
    }

    /// Two holds on one lane are counted: dropping one leaves the lane held
    /// for the other, and only the last drop releases it.
    #[test]
    fn a_lane_stays_held_until_its_last_hold_drops() {
        let l = lane(Uuid::new_v4());
        let first = DirectHold::acquire(l);
        let second = DirectHold::acquire(l);
        drop(first);
        assert!(
            lane_held_by_direct_post(l),
            "one hold dropped, the other still holds the lane"
        );
        drop(second);
        assert!(!lane_held_by_direct_post(l), "the last drop releases it");
        assert!(!direct_holds().contains_key(&l), "a zero count is removed");
    }

    /// The pre-install buffer dedupes by the store's rule — one gate, one
    /// `(outcome, dispatched_at)` — not by the whole record.
    #[test]
    fn the_buffer_dedupes_by_the_same_rule_as_the_store() {
        let pre = Installer::new();
        let g = Uuid::new_v4();
        let first = record(g, "spawned", Some("e1"));
        let mut other_detail = first.clone();
        other_detail.detail = Some("a different detail".into());
        assert_eq!(pre.write_ahead(&first, true), WriteAhead::Head);
        assert_eq!(pre.write_ahead(&other_detail, true), WriteAhead::Duplicate);
        assert_eq!(pre.buffered(), 1);
        let (s, _d) = store();
        s.enqueue(&first).unwrap();
        assert!(matches!(
            s.enqueue(&other_detail).unwrap(),
            Enqueued::Duplicate { .. }
        ));
    }
}
