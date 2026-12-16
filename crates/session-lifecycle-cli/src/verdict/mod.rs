//! `qontinui-lifecycle verdict --at-stop <prepare_id>` (lifecycle plan Phase
//! 40, items 5 and 7a; architecture v2 §9.4 item 4), and the caller of
//! [`crate::act::remedy::rescue_draft`].
//!
//! For every FINISHED session on the device, evaluate the close guard G1-G9
//! with the interim narrowing, I8 read as "no drain on the device but this
//! run's own hold" ([`drain`]). Each verdict is stamped with what it read: the
//! transcript's size and last record, the pending coord-message count
//! INCLUDING leased messages, the composer witness, `(pid, procStart)`, and
//! the custody evidence. A session is `cleared` only when the guard's Kleene
//! verdict is `True` AND every stamp was read AND nothing else refused
//! ([`fold`]); anything else is `not_cleared`, with every reason listed.
//!
//! - **Fresh reads only.** Every verdict is taken from reads made by this
//!   invocation. Nothing here reads the lifecycle journal or any earlier
//!   verdict: the module does not import the journal at all (a test asserts
//!   it, and another plants a "cleared" journal entry to show it changes
//!   nothing).
//! - **The pending count is UNKNOWN on today's coord** ([`CoordPendingCount`]).
//!   coord serves no read of a session's pending messages that includes
//!   leased ones: `GET /coord/session-messages/pending` withholds rows under a
//!   live lease, and the lease routes serve acquire/read/release only. So every
//!   verdict reads `not_cleared` until that read exists; [`PendingCount`] is
//!   the seam it slots into.
//! - **Drafts are rescued.** A composer that reads Draft, or Unknown with text
//!   on its located input rows, is snapshotted owner-only (0600) through
//!   `rescue_draft`; a failed rescue is recorded and refuses the verdict.
//! - **Read-only toward the runner and coord.** [`AtStopReads`] has no write
//!   method; the only write is the local draft snapshot.
//!
//! Exit codes: 0 every finished session cleared (or there is none), 3 at least
//! one `not_cleared`, 5 the session list could not be read (nothing is claimed
//! cleared), 2 a `prepare_id` the lease label would refuse (refused before any
//! read).

pub mod assemble;
pub mod drain;
pub mod host;

#[cfg(test)]
mod tests;

use std::path::PathBuf;

use serde::Serialize;
use session_lifecycle::{evaluate_guard, GuardId, Timestamp, Tri};

use crate::coord::lease::restart_label;
use crate::runner::{OpenSession, SessionRow};
use crate::witness::State;
pub use assemble::{
    assemble, Assembled, ComposerRead, CustodyRead, ExtraAxes, LastRecord, Narrowings, ProcStamp,
    SessionReads, TranscriptStamp,
};
pub use drain::DrainRead;

/// The plan phase that is to add a leased-inclusive pending count to Phase
/// 26's lease module.
pub const PENDING_COUNT_PHASE: u32 = 112;

/// Why the pending-count stamp is UNKNOWN on today's coord.
pub const PENDING_COUNT_UNSERVED: &str = "coord serves no pending-message count that includes \
     leased messages: GET /coord/session-messages/pending accepts only `live` and `session` and \
     withholds rows under a live lease, and the lease routes serve acquire/read/release only \
     (prerequisite: Phase 112, a leased-inclusive count in Phase 26's lease module)";

/// The pending coord-message count, leased messages included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PendingRead {
    Read { count: u64 },
    Unknown { reason: String },
}

/// The seam the leased-inclusive count slots into once coord serves it.
pub trait PendingCount {
    fn pending_count(&self, claude_session_id: &str, coord_session_id: Option<&str>)
        -> PendingRead;
}

/// Today's coord: no such read exists, so the count is UNKNOWN. It calls
/// nothing: `/pending` is NOT this count (it hides leased rows).
pub struct CoordPendingCount;

impl PendingCount for CoordPendingCount {
    fn pending_count(&self, _claude: &str, _coord: Option<&str>) -> PendingRead {
        PendingRead::Unknown {
            reason: PENDING_COUNT_UNSERVED.into(),
        }
    }
}

/// Every read the at-stop verdict takes. No method writes.
pub trait AtStopReads {
    /// The runner's device id, for the manifest.
    fn device_id(&self) -> Result<String, String>;
    /// The runner's open session records.
    fn open_sessions(&self) -> Result<Vec<OpenSession>, String>;
    /// One session's finish mark and coord row.
    fn session_row(&self, claude_session_id: &str) -> Result<SessionRow, String>;
    /// The device's drain, against this run's `prepare_id`.
    fn drain(&self, prepare_id: &str) -> DrainRead;
    /// The per-session reads.
    fn session(&self, s: &OpenSession) -> SessionReads;
}

/// Where a draft snapshot goes.
pub trait Rescuer {
    /// Snapshot `text` owner-only; the path written.
    fn rescue(&self, claude_session_id: &str, text: &str) -> Result<String, String>;
}

/// The real rescuer: [`crate::act::remedy::rescue_draft`] under the lifecycle
/// dir.
pub struct DraftRescuer {
    pub lifecycle_dir: Result<PathBuf, String>,
    pub now_unix: i64,
}

impl Rescuer for DraftRescuer {
    fn rescue(&self, claude_session_id: &str, text: &str) -> Result<String, String> {
        let dir = self.lifecycle_dir.as_ref().map_err(Clone::clone)?;
        crate::act::remedy::rescue_draft(dir, claude_session_id, text, self.now_unix)
            .map(|p| p.display().to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Cleared,
    NotCleared,
}

/// A stamp: read, or UNKNOWN with why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Stamp<T> {
    Read(T),
    Unknown { reason: String },
}

impl<T: Clone> Stamp<T> {
    fn of<E: ToString>(r: &Result<T, E>) -> Stamp<T> {
        match r {
            Ok(v) => Stamp::Read(v.clone()),
            Err(e) => Stamp::Unknown {
                reason: e.to_string(),
            },
        }
    }
    fn is_read(&self) -> bool {
        matches!(self, Stamp::Read(_))
    }
}

/// The custody stamp's body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CustodyEvidence {
    pub evidence: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ComposerStamp {
    pub state: State,
    pub reason: String,
    /// The snapshot's path, or `null` when none was written.
    pub snapshot: Option<String>,
    /// Why no snapshot was written (`null` when one was).
    pub snapshot_absent_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rescue_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stamps {
    pub transcript: Stamp<TranscriptStamp>,
    pub pending_count: PendingRead,
    pub composer: ComposerStamp,
    pub proc: Stamp<ProcStamp>,
    pub custody: Stamp<CustodyEvidence>,
}

impl Stamps {
    /// Every stamp read: a composer witness is read when it says Clear or
    /// Draft.
    pub fn all_read(&self) -> bool {
        self.transcript.is_read()
            && matches!(self.pending_count, PendingRead::Read { .. })
            && self.composer.state != State::Unknown
            && self.proc.is_read()
            && self.custody.is_read()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GuardOut {
    pub id: String,
    pub value: String,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionVerdict {
    pub claude_session_id: String,
    pub terminal_id: String,
    pub coord_session_id: Option<String>,
    /// `true` (the runner's finish mark), or the reason finished-ness could
    /// not be read (the session is then included, never dropped).
    pub finished: serde_json::Value,
    pub verdict: Verdict,
    pub reasons: Vec<String>,
    pub guards: Vec<GuardOut>,
    pub stamps: Stamps,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub cleared: usize,
    pub not_cleared: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Manifest {
    pub prepare_id: String,
    /// Unix milliseconds.
    pub evaluated_at: i64,
    pub device_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id_error: Option<String>,
    pub drain: Option<DrainRead>,
    pub sessions: Vec<SessionVerdict>,
    /// Open sessions whose finish mark read unset: not evaluated.
    pub not_finished: usize,
    pub summary: Summary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub exit_code: i32,
}

/// `cleared` iff the guard is `True`, every stamp was read, and nothing else
/// refused.
pub fn fold(guard: &Tri, stamps_read: bool, other_refusals: usize) -> Verdict {
    if guard.is_true() && stamps_read && other_refusals == 0 {
        Verdict::Cleared
    } else {
        Verdict::NotCleared
    }
}

fn tri_str(t: &Tri) -> String {
    match t {
        Tri::True => "true".into(),
        Tri::False => "false".into(),
        Tri::Unknown(u) => format!("unknown ({}: {})", u.probe, u.reason),
    }
}

/// Run the at-stop verdict.
pub fn run_at_stop(
    prepare_id: &str,
    reads: &dyn AtStopReads,
    pending: &dyn PendingCount,
    rescuer: &dyn Rescuer,
    now_ms: i64,
) -> Manifest {
    let mut m = Manifest {
        prepare_id: prepare_id.to_string(),
        evaluated_at: now_ms,
        device_id: None,
        device_id_error: None,
        drain: None,
        sessions: Vec::new(),
        not_finished: 0,
        summary: Summary::default(),
        note: None,
        error: None,
        exit_code: 5,
    };
    // An opaque stamp, validated exactly as the lease label is, before any read.
    if let Err(e) = restart_label(prepare_id) {
        m.error = Some(e);
        m.exit_code = 2;
        return m;
    }
    let open = match reads.open_sessions() {
        Ok(o) => o,
        Err(e) => {
            m.error = Some(format!(
                "the session list is unreadable; nothing is claimed cleared: {e}"
            ));
            m.exit_code = 5;
            return m;
        }
    };
    match reads.device_id() {
        Ok(d) => m.device_id = Some(d),
        Err(e) => m.device_id_error = Some(e),
    }
    let drain = reads.drain(prepare_id);
    m.drain = Some(drain.clone());
    let now = Timestamp(u64::try_from(now_ms).unwrap_or(0));
    for s in open {
        let row = reads.session_row(&s.claude_session_id);
        if matches!(&row, Ok(r) if !r.finished) {
            m.not_finished += 1;
            continue;
        }
        m.sessions
            .push(evaluate_one(&s, row, reads, pending, rescuer, &drain, now));
    }
    m.summary.cleared = m
        .sessions
        .iter()
        .filter(|v| v.verdict == Verdict::Cleared)
        .count();
    m.summary.not_cleared = m.sessions.len() - m.summary.cleared;
    if m.sessions.is_empty() {
        m.note = Some("no finished session on this device: nothing to clear".into());
    }
    m.exit_code = if m.summary.not_cleared == 0 { 0 } else { 3 };
    m
}

fn evaluate_one(
    s: &OpenSession,
    row: Result<SessionRow, String>,
    reads: &dyn AtStopReads,
    pending: &dyn PendingCount,
    rescuer: &dyn Rescuer,
    drain: &DrainRead,
    now: Timestamp,
) -> SessionVerdict {
    let r = reads.session(s);
    let coord_session_id = row.as_ref().ok().and_then(|r| r.coord_session_id.clone());
    let pend = pending.pending_count(&s.claude_session_id, coord_session_id.as_deref());
    let a = assemble(&s.claude_session_id, now, row.as_ref().ok(), &r, drain);
    let mut report = evaluate_guard(&a.state, &[], &a.dials, a.host, now);
    // An unreadable drain, and an own hold on a device not proven
    // single-tenant, are UNKNOWN, not False (both refuse).
    let i8_unknown = match drain {
        DrainRead::Unknown { reason } => Some(reason.clone()),
        DrainRead::OwnHold {
            single_tenant: false,
            ..
        } => Some(drain::OWN_HOLD_MULTI_TENANT.to_string()),
        _ => None,
    };
    if let Some(reason) = i8_unknown {
        for g in report.guards.iter_mut().filter(|g| g.id == GuardId::I8) {
            g.value = Tri::unknown("drain", reason.clone());
        }
    }

    let mut reasons = Vec::new();
    let mut other = 0usize;
    if let Err(e) = &row {
        reasons.push(format!(
            "finished-ness unreadable (included, not dropped): {e}"
        ));
        other += 1;
    }
    for g in report.guards.iter().filter(|g| !g.value.is_true()) {
        reasons.push(format!("{:?} {}: {}", g.id, tri_str(&g.value), g.note));
    }
    match drain {
        DrainRead::Clear
        | DrainRead::OwnHold {
            single_tenant: true,
            ..
        } => {}
        DrainRead::OwnHold {
            single_tenant: false,
            ..
        } => reasons.push(format!("drain UNKNOWN: {}", drain::OWN_HOLD_MULTI_TENANT)),
        DrainRead::Foreign { reason, .. } => {
            reasons.push(format!(
                "drained by other than this run's own hold: {reason}"
            ));
        }
        DrainRead::Unknown { reason } => reasons.push(format!("drain UNKNOWN: {reason}")),
    }

    let transcript = Stamp::of(&r.transcript);
    if let Stamp::Unknown { reason } = &transcript {
        reasons.push(format!("transcript stamp UNKNOWN: {reason}"));
    }
    match &pend {
        PendingRead::Unknown { reason } => reasons.push(format!(
            "pending coord-message count (leased included) UNKNOWN: {reason}"
        )),
        PendingRead::Read { count } if *count > 0 => {
            reasons.push(format!("{count} pending coord message(s), leased included"));
            other += 1;
        }
        PendingRead::Read { .. } => {}
    }
    let proc = Stamp::of(&r.proc);
    if let Stamp::Unknown { reason } = &proc {
        reasons.push(format!("(pid, procStart) UNKNOWN: {reason}"));
    }
    let custody = match &r.custody {
        Ok(c) => Stamp::Read(CustodyEvidence {
            evidence: c.evidence.clone(),
        }),
        Err(e) => Stamp::Unknown { reason: e.clone() },
    };
    if let Stamp::Unknown { reason } = &custody {
        reasons.push(format!("custody UNKNOWN: {reason}"));
    }
    if let Err(e) = &r.host_caps {
        reasons.push(format!("I1 unreadable: {e}"));
    }
    // The interim narrowings the kernel does not carry (I2 is the composer
    // stamp): each refuses unless a read says True.
    let mut narrowing_out = Vec::new();
    for (id, v) in r.narrowings.each() {
        let value = v.cloned().unwrap_or_else(|| {
            Tri::unknown(id, "not evaluated on the interim host (Phases 52/54)")
        });
        if !value.is_true() {
            reasons.push(match v {
                None => format!("{id} UNKNOWN (not evaluated on the interim host; Phases 52/54)"),
                Some(_) => format!("{id} {}", tri_str(&value)),
            });
            other += 1;
        }
        narrowing_out.push(GuardOut {
            id: id.to_string(),
            value: tri_str(&value),
            note: narrowing_note(id).to_string(),
        });
    }

    let composer = composer_stamp(&s.claude_session_id, &r.composer, rescuer);
    match composer.state {
        State::Clear => {}
        State::Draft => reasons.push("composer holds a draft".into()),
        State::Unknown => reasons.push(format!("composer UNKNOWN: {}", composer.reason)),
    }
    if let Some(e) = &composer.rescue_error {
        reasons.push(format!("draft snapshot failed: {e}"));
        other += 1;
    }

    let stamps = Stamps {
        transcript,
        pending_count: pend,
        composer,
        proc,
        custody,
    };
    let verdict = fold(&report.verdict(), stamps.all_read(), other);
    if verdict == Verdict::NotCleared && reasons.is_empty() {
        // fold refuses only on a reason pushed above; never leave it unnamed.
        reasons.push("not cleared".into());
    }
    SessionVerdict {
        claude_session_id: s.claude_session_id.clone(),
        terminal_id: s.terminal_id.clone(),
        coord_session_id,
        finished: match &row {
            Ok(_) => serde_json::Value::Bool(true),
            Err(e) => serde_json::Value::String(format!("unknown: {e}")),
        },
        verdict,
        reasons,
        guards: report
            .guards
            .iter()
            .map(|g| GuardOut {
                id: format!("{:?}", g.id),
                value: tri_str(&g.value),
                note: g.note.clone(),
            })
            .chain(narrowing_out)
            .collect(),
        stamps,
    }
}

/// What each interim narrowing outside the kernel stands for.
fn narrowing_note(id: &str) -> &'static str {
    match id {
        "I3" => "continuation-permit pacing",
        "I4" => "root-cwd move",
        "I5" => "close rate limit",
        "I7" => "tenant proof",
        _ => "",
    }
}

/// Snapshot what the composer holds: a Draft's text, or whatever an Unknown's
/// input rows render as (bounded by `MAX_DRAFT_BYTES`). Clear keeps nothing.
fn composer_stamp(session: &str, c: &ComposerRead, rescuer: &dyn Rescuer) -> ComposerStamp {
    let mut out = ComposerStamp {
        state: c.state,
        reason: c.reason.clone(),
        snapshot: None,
        snapshot_absent_reason: None,
        snapshot_truncated: None,
        rescue_error: None,
    };
    let text = match c.state {
        State::Clear => {
            out.snapshot_absent_reason = Some("composer reads Clear: nothing to keep".into());
            return out;
        }
        State::Draft => match &c.input {
            Some(t) => t.clone(),
            None => {
                let why = "a Draft reading with no text to snapshot".to_string();
                out.snapshot_absent_reason = Some(why.clone());
                out.rescue_error = Some(why);
                return out;
            }
        },
        State::Unknown => match c.input.as_deref().filter(|t| !t.trim().is_empty()) {
            Some(t) => {
                let (b, cut) = bounded(t, crate::act::remedy::MAX_DRAFT_BYTES);
                out.snapshot_truncated = Some(cut);
                b.to_string()
            }
            None => {
                out.snapshot_absent_reason = Some(c.input_absent.clone().unwrap_or_else(|| {
                    "unreadable, nothing renderable on the located input rows".into()
                }));
                return out;
            }
        },
    };
    match rescuer.rescue(session, &text) {
        Ok(p) => out.snapshot = Some(p),
        Err(e) => {
            out.snapshot_absent_reason = Some(format!("rescue failed: {e}"));
            out.rescue_error = Some(e);
        }
    }
    out
}

/// `t` cut to at most `max` bytes on a char boundary.
fn bounded(t: &str, max: usize) -> (&str, bool) {
    if t.len() <= max {
        return (t, false);
    }
    let mut end = max;
    while !t.is_char_boundary(end) {
        end -= 1;
    }
    (t.get(..end).unwrap_or_default(), true)
}
