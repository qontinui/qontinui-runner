//! The one place a session failure is recorded, announced and acted on.
//!
//! Plan
//! `2026-09-20-ai-session-handling-is-claude-shaped-provider-manifest-and-failure-taxonomy`,
//! Phase 7. Producers (the usage-limit grid scan, the stream-json lane's exit
//! path, the resume-handshake verifier, the PTY waiter) no longer act on what
//! they see: each hands a [`FailureSignal`] to [`report`], which
//!
//! 1. classifies it ([`super::failure::classify`]),
//! 2. DECIDES what it will do about it ([`Plan`]) — the kind's
//!    [`RecoveryPolicy`], unless that policy cannot run now (its cap is spent,
//!    the runner is draining, the lane has no mechanism for it), in which case
//!    the failure is re-stated as manual
//!    ([`super::failure::with_manual_recovery`]) BEFORE anyone hears of it,
//! 3. records it as the session's ACTIVE failure of that kind — readable at
//!    `GET /terminals/{id}/failures` so a headless consumer does not depend on
//!    having been subscribed,
//! 4. announces it on the `session-failure` Tauri event plus the WS
//!    re-broadcast `terminal::exit_notice` uses (and through the caller's own
//!    hook, [`report_then`], so a lane's in-conversation status line states
//!    exactly the decision that runs), and
//! 5. carries the decision out by calling the mechanism that already owns
//!    it — never a second copy of one:
//!
//! | policy | PTY lane | structured (stream-json) lane |
//! |---|---|---|
//! | `migrate_account` | `terminal::account_migration::handle_usage_limit_hint` — its usage probe confirms (Hint → Confirmed) or refutes (clears) the failure before anything moves; a stop that cannot move now is parked (`wait_until_reset`) and re-entered at its reset | the in-place restart on a rotated account ([`StructuredRestart`]) |
//! | `backoff_then_retry` | none: the CLI's TUI owns its own retry, and the runner holds the account (no rotation) | in-place restart on the SAME account after [`backoff_delay`] |
//! | `handoff_new_session` | `terminal::context_watcher`'s trigger (its flag, threshold and once-per-session debounce apply) | none: the lane has no handoff machinery, so the failure is stated as manual |
//! | `resume_same_id` | respawn `--resume <id>` on the same account, claimed, paced and proven like every other mover ([`resume_in_place`]; Claude only, never a gate continuation) | in-place restart on the same account, resuming the CLI's own conversation where this machine holds it. [`super::structured_exit`] decides which exits are crashes; one after an interrupt, of a session that had finished, or of one whose caller recovers it, is recorded but stated as manual |
//! | `never` (and the two unproduced policies) | none | none |
//!
//! Every automatic restart is bounded per session over a rolling window:
//! [`STRUCTURED_RESTART_CAP`] for the structured lane (all three policies
//! share it), [`RESUME_CAP`] for the PTY lane's crash resume — separate from
//! the account migration's own `MIGRATION_CAP`, so a crash loop cannot spend
//! the quota migrations and a quota migration cannot spend the crash resumes.
//! Past a cap the failure stays active and says no automatic action is coming.
//!
//! Everything runs in the runner process. Nothing here touches the dev
//! supervisor (`:9875`): an end user has no supervisor.
//!
//! **A failure clears by its policy's own evidence, never by a timer**
//! ([`Evidence`], [`cleared_by`]): a verified resume handshake, a usage probe
//! that finds the account not exhausted, a replacement session that PROVED it
//! is working (the structured restart's answered `initialize`; a respawned
//! pane's own `SessionStart` hook — never merely the spawn), or a real
//! successful turn on the structured lane. An operator may also dismiss one
//! explicitly, and a session's failures go when the session does.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use qontinui_types::cli_session::{
    FailureConfidence, FailureEvidenceSource, FailureKind, RecoveryPolicy, SessionFailure,
};
use serde::Serialize;
use tracing::{info, warn};

use super::failure::{classify_for, title_for, with_manual_recovery, FailureSignal};
use crate::session::session_lifecycle_store::TerminalSessionRecord;

mod resume_in_place;

use resume_in_place::{
    resume_in_place, resume_in_place_supported, take_resume_slot, RESUME_CAP, RESUME_WINDOW,
    SESSION_HAD_FINISHED,
};

/// The Tauri event (and WS channel) every failure notice travels on.
pub const SESSION_FAILURE_EVENT: &str = "session-failure";

/// Which lane a failure key belongs to. Decides pruning: a PTY key goes when
/// its terminal leaves the `TerminalManager`, a structured key when its
/// session leaves the `SessionManager`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// A PTY-hosted CLI; the key is the runner terminal id.
    Pty,
    /// A stream-json session; the key is the AI session id.
    Structured,
}

/// Restarts one stream-json session in place. Implemented by the lane itself
/// (`claude_session::session`), which owns spawn + conversation replay.
pub trait StructuredRestart: Send + Sync {
    /// Whether the restart is wanted: `Err(why)` when the exit itself rules
    /// one out ([`super::structured_exit::ExitReport::refusal`]), when the
    /// session the failure belonged to is no longer the one registered under
    /// its id (the operator closed it, or something replaced it), or when the
    /// runner is draining. Asked before a restart slot is spent, so the first
    /// announcement already says no restart is coming, and again AFTER any
    /// backoff wait: a backoff restart that skipped the second check
    /// resurrected sessions closed during the wait.
    fn still_wanted(&self) -> Result<(), String>;
    /// Restart the session under its existing id. With `rotate_account` the
    /// runner first moves to another account; without it the account stays.
    /// Returns once the new process has answered its `initialize` — that
    /// answer is the evidence the replacement works.
    fn restart(&self, rotate_account: bool) -> Result<(), String>;
}

/// Where a failure happened, carrying what its recovery needs.
pub enum RecoveryTarget {
    /// A PTY terminal. `record` is its lifecycle row, captured when the
    /// signal was observed (the frontend closes the row on a pane exit, so a
    /// later lookup could miss it). `None` for a terminal with no registered
    /// AI session.
    Pty {
        terminal_id: String,
        record: Option<Box<TerminalSessionRecord>>,
    },
    /// A stream-json session.
    Structured {
        session_id: String,
        restart: Arc<dyn StructuredRestart>,
    },
}

impl RecoveryTarget {
    fn key(&self) -> &str {
        match self {
            RecoveryTarget::Pty { terminal_id, .. } => terminal_id,
            RecoveryTarget::Structured { session_id, .. } => session_id,
        }
    }

    fn lane(&self) -> Lane {
        match self {
            RecoveryTarget::Pty { .. } => Lane::Pty,
            RecoveryTarget::Structured { .. } => Lane::Structured,
        }
    }
}

/// An observation that a failure is over. Each clears the kinds [`cleared_by`]
/// lists for it — nothing clears on a timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    /// The resume handshake verified: the conversation is back.
    HandshakeVerified,
    /// The usage probe found the session's account NOT exhausted: the scraped
    /// limit phrase was echoed text or a historical repaint.
    QuotaNotExhausted,
    /// A replacement took the session over AND proved it works: a structured
    /// restart whose new process answered `initialize`, or a respawned PTY
    /// pane whose session's own `SessionStart` hook fired. A spawn alone is
    /// not this evidence — a `--resume` of a lost conversation spawns fine and
    /// then exits.
    SessionReplaced,
    /// The session completed a real, successful turn (a stream-json `result`
    /// that is a success and not `is_error`), so whatever failed before is
    /// not stopping it now.
    TurnSucceeded,
}

/// Which kinds a piece of evidence ends. Pure; the clear rules in one table.
pub fn cleared_by(kind: FailureKind, evidence: Evidence) -> bool {
    match evidence {
        Evidence::HandshakeVerified => kind == FailureKind::ResumeFailed,
        Evidence::QuotaNotExhausted => kind == FailureKind::QuotaExhausted,
        Evidence::SessionReplaced | Evidence::TurnSucceeded => true,
    }
}

/// Wire envelope of one `session-failure` notice: the failure, the session key
/// it belongs to (a terminal id on the PTY lane), and whether it is now active
/// (`false` = it just cleared).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionFailureNotice {
    pub terminal_id: String,
    pub failure: SessionFailure,
    pub active: bool,
}

/// Where notices go. Production is [`TauriFailureSink`]; tests record.
pub trait FailureNoticeSink {
    fn notify(&self, notice: &SessionFailureNotice);
}

/// The Tauri event plus the WS relay re-broadcast — the same pair
/// `terminal::exit_notice::TauriExitSink` sends, so a remote or headless
/// consumer hears it too.
pub struct TauriFailureSink;

impl FailureNoticeSink for TauriFailureSink {
    fn notify(&self, notice: &SessionFailureNotice) {
        use tauri::Emitter;
        let Some(app) = crate::tauri_app_handle::current() else {
            return;
        };
        if let Err(e) = app.emit(SESSION_FAILURE_EVENT, notice) {
            warn!(key = %notice.terminal_id, error = %e, "failed to emit session-failure");
        }
        if crate::event_system::ws_notification_has_receivers(&app) {
            match serde_json::to_value(notice) {
                Ok(v) => {
                    crate::event_system::broadcast_ws_notification(&app, SESSION_FAILURE_EVENT, &v)
                }
                Err(e) => warn!(error = %e, "session-failure notice did not serialize"),
            }
        }
    }
}

fn announce(sink: &dyn FailureNoticeSink, key: &str, failure: SessionFailure, active: bool) {
    sink.notify(&SessionFailureNotice {
        terminal_id: key.to_string(),
        failure,
        active,
    });
}

// ============================================================================
// The active-failure store
// ============================================================================

/// One active failure and when it was last observed.
struct Stored {
    failure: SessionFailure,
    /// Process-wide observation order (larger = later). Refreshed by every
    /// repeat of the kind, so "most recent" means most recently OBSERVED.
    seq: u64,
    observed_at: Instant,
    /// Moved here from a pane a replacement took over, and waiting for that
    /// replacement to prove it works ([`on_pty_session_confirmed`]).
    awaiting_replacement: bool,
}

struct Entry {
    lane: Lane,
    failures: Vec<Stored>,
}

/// Active failures per session key. Const-initializable (the `Option` wrap),
/// like the grid scanners' state maps.
static STORE: Mutex<Option<HashMap<String, Entry>>> = Mutex::new(None);

/// Source of [`Stored::seq`].
static NEXT_SEQ: AtomicU64 = AtomicU64::new(0);

fn with_store<R>(f: impl FnOnce(&mut HashMap<String, Entry>) -> R) -> R {
    let mut guard = STORE.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(HashMap::new))
}

/// Record `failure` as `key`'s active failure of its kind. A repeat of a kind
/// already active replaces it but keeps the original id, so a surface updates
/// one row instead of stacking duplicates; its observation order and time move
/// to now. Returns what was stored.
fn upsert(key: &str, lane: Lane, failure: SessionFailure) -> SessionFailure {
    upsert_at(key, lane, failure, Instant::now())
}

fn upsert_at(key: &str, lane: Lane, mut failure: SessionFailure, now: Instant) -> SessionFailure {
    let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
    with_store(|store| {
        let entry = store.entry(key.to_string()).or_insert_with(|| Entry {
            lane,
            failures: Vec::new(),
        });
        if let Some(existing) = entry
            .failures
            .iter_mut()
            .find(|s| s.failure.kind == failure.kind)
        {
            failure.id = existing.failure.id.clone();
            existing.failure = failure.clone();
            existing.seq = seq;
            existing.observed_at = now;
            existing.awaiting_replacement = false;
        } else {
            entry.failures.push(Stored {
                failure: failure.clone(),
                seq,
                observed_at: now,
                awaiting_replacement: false,
            });
        }
        failure
    })
}

/// Remove every failure under `key` that `pred` selects; returns them.
fn remove_where(key: &str, pred: impl Fn(&Stored) -> bool) -> Vec<SessionFailure> {
    with_store(|store| remove_where_in(store, key, pred))
}

fn remove_where_in(
    store: &mut HashMap<String, Entry>,
    key: &str,
    pred: impl Fn(&Stored) -> bool,
) -> Vec<SessionFailure> {
    let Some(entry) = store.get_mut(key) else {
        return Vec::new();
    };
    let (gone, kept): (Vec<_>, Vec<_>) = entry.failures.drain(..).partition(|s| pred(s));
    entry.failures = kept;
    if entry.failures.is_empty() {
        store.remove(key);
    }
    gone.into_iter().map(|s| s.failure).collect()
}

/// PTY panes whose provider `SessionStart` confirmed, and when. A replacement
/// pane can confirm BEFORE [`hand_over`] moves the failures to it (the
/// spawn returns after the CLI is already up); `hand_over` reads this so those
/// failures clear at once instead of waiting for a confirm that already came.
/// Only touched while holding [`STORE`] (lock order STORE → this), so a
/// confirm and a hand-over cannot interleave between the move and the check.
static CONFIRMED_PANES: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);

/// How long a pane's confirmation is remembered for a late hand-over. A
/// hand-over follows its pane's spawn by seconds; this only bounds the map.
const CONFIRMED_PANE_TTL: Duration = Duration::from_secs(10 * 60);

/// Remember (`now = Some`) or ask about `terminal_id`'s confirmation, pruning
/// expired entries. Call only while holding [`STORE`].
fn confirmed_pane(terminal_id: &str, now: Option<Instant>) -> bool {
    let mut guard = CONFIRMED_PANES.lock().unwrap_or_else(|e| e.into_inner());
    let panes = guard.get_or_insert_with(HashMap::new);
    let at = Instant::now();
    panes.retain(|_, t| at.duration_since(*t) < CONFIRMED_PANE_TTL);
    match now {
        Some(t) => {
            panes.insert(terminal_id.to_string(), t);
            true
        }
        None => panes.contains_key(terminal_id),
    }
}

/// Replace `key`'s active failure `id` with `f(it)`; returns the new value.
fn update(
    key: &str,
    id: &str,
    f: impl FnOnce(SessionFailure) -> SessionFailure,
) -> Option<SessionFailure> {
    with_store(|store| {
        let stored = store
            .get_mut(key)?
            .failures
            .iter_mut()
            .find(|s| s.failure.id == id)?;
        stored.failure = f(stored.failure.clone());
        Some(stored.failure.clone())
    })
}

/// The failures currently active under `key` (a terminal id on the PTY lane,
/// an AI session id on the structured lane). Empty when there are none.
pub fn active(key: &str) -> Vec<SessionFailure> {
    with_store(|store| {
        store
            .get(key)
            .map(|e| e.failures.iter().map(|s| s.failure.clone()).collect())
            .unwrap_or_default()
    })
}

fn announce_cleared(sink: &dyn FailureNoticeSink, key: &str, gone: Vec<SessionFailure>) {
    for failure in gone {
        announce(sink, key, failure, false);
    }
}

/// Clear every failure under `key` that `evidence` ends, and announce each.
pub fn clear_on_evidence(key: &str, evidence: Evidence) {
    clear_on_evidence_with(&TauriFailureSink, key, evidence);
}

fn clear_on_evidence_with(sink: &dyn FailureNoticeSink, key: &str, evidence: Evidence) {
    let gone = remove_where(key, |s| cleared_by(s.failure.kind, evidence));
    if !gone.is_empty() {
        info!(
            key,
            ?evidence,
            cleared = gone.len(),
            "session failure(s) cleared by evidence"
        );
    }
    announce_cleared(sink, key, gone);
}

/// An operator explicitly acknowledged failure `failure_id`. Returns whether
/// it was active.
pub fn dismiss(key: &str, failure_id: &str) -> bool {
    let gone = remove_where(key, |s| s.failure.id == failure_id);
    let found = !gone.is_empty();
    announce_cleared(&TauriFailureSink, key, gone);
    found
}

/// Drop the failures of PTY terminals that are no longer live — the session a
/// failure described is gone. Called from the grid-scan tick, which already
/// holds the live set.
pub fn retain_live_terminals(live: &HashSet<&String>) {
    prune_dead(Lane::Pty, live, |_| true);
}

/// Drop the failures of structured sessions the `SessionManager` no longer
/// holds — the operator closed them, so there is nothing left to fail.
/// Called from the same tick as [`retain_live_terminals`].
pub fn retain_live_structured(live: &HashSet<&String>) {
    prune_dead(Lane::Structured, live, |_| true);
}

/// The pruning both retain calls share, over the keys `in_scope` selects — the
/// whole store in production; one test's own keys under the parallel runner.
fn prune_dead(lane: Lane, live: &HashSet<&String>, in_scope: impl Fn(&str) -> bool) {
    let gone: Vec<(String, Vec<SessionFailure>)> = with_store(|store| {
        let dead: Vec<String> = store
            .iter()
            .filter(|(k, e)| e.lane == lane && in_scope(k) && !live.contains(k))
            .map(|(k, _)| k.clone())
            .collect();
        dead.into_iter()
            .filter_map(|k| {
                store
                    .remove(&k)
                    .map(|e| (k, e.failures.into_iter().map(|s| s.failure).collect()))
            })
            .collect()
    });
    for (key, failures) in gone {
        announce_cleared(&TauriFailureSink, &key, failures);
    }
}

/// The usage probe confirmed a scraped quota hint: re-word and re-announce it
/// as confirmed. The evidence source stays what observed it.
fn confirm(sink: &dyn FailureNoticeSink, key: &str, kind: FailureKind) {
    let updated = with_store(|store| {
        let stored = store
            .get_mut(key)?
            .failures
            .iter_mut()
            .find(|s| s.failure.kind == kind)?;
        stored.failure.evidence.confidence = FailureConfidence::Confirmed;
        stored.failure.title = title_for(kind, FailureConfidence::Confirmed).to_string();
        Some(stored.failure.clone())
    });
    if let Some(failure) = updated {
        announce(sink, key, failure, true);
    }
}

/// The automatic recovery the runner chose not to (or could not) carry out:
/// re-state failure `id` as manual and re-announce it, so no surface keeps
/// promising an action that is not coming.
fn declined(sink: &dyn FailureNoticeSink, key: &str, id: &str, why: &str) {
    warn!(
        key,
        why, "automatic recovery declined — the failure is left for the operator"
    );
    if let Some(failure) = update(key, id, |f| with_manual_recovery(f, why)) {
        announce(sink, key, failure, true);
    }
}

/// A replacement pane `to` took over the session pane `from` hosted: its
/// failures move with it (announced cleared on `from`, active on `to`) and
/// wait for the replacement to prove itself. They clear on
/// [`on_pty_session_confirmed`], never on the spawn.
fn hand_over(sink: &dyn FailureNoticeSink, from: &str, to: &str) {
    let (moved, cleared): (Vec<Stored>, Vec<SessionFailure>) = with_store(|store| {
        let Some(entry) = store.remove(from) else {
            return (Vec::new(), Vec::new());
        };
        let target = store.entry(to.to_string()).or_insert_with(|| Entry {
            lane: Lane::Pty,
            failures: Vec::new(),
        });
        let mut moved = Vec::new();
        for mut s in entry.failures {
            s.awaiting_replacement = true;
            target.failures.retain(|t| t.failure.kind != s.failure.kind);
            moved.push(Stored {
                failure: s.failure.clone(),
                seq: s.seq,
                observed_at: s.observed_at,
                awaiting_replacement: true,
            });
            target.failures.push(s);
        }
        // The replacement already proved itself: its SessionStart arrived
        // before this hand-over, and no second one is coming.
        let cleared = if confirmed_pane(to, None) {
            remove_where_in(store, to, |s| s.awaiting_replacement)
        } else {
            Vec::new()
        };
        (moved, cleared)
    });
    for s in moved {
        announce(sink, from, s.failure.clone(), false);
        announce(sink, to, s.failure, true);
    }
    if !cleared.is_empty() {
        info!(
            terminal_id = to,
            cleared = cleared.len(),
            evidence = ?Evidence::SessionReplaced,
            "replacement session had already confirmed — the failures it took over are over"
        );
    }
    announce_cleared(sink, to, cleared);
}

/// A provider's `SessionStart` hook confirmed a session on PTY `terminal_id`.
/// When that pane is a replacement the runner spawned for a failed session,
/// this is the proof it works: the failures handed over to it end
/// ([`Evidence::SessionReplaced`]). A pane that is no replacement keeps its
/// failures — a `SessionStart` after `/clear` says nothing about a quota.
pub fn on_pty_session_confirmed(terminal_id: &str) {
    on_pty_session_confirmed_with(&TauriFailureSink, terminal_id);
}

fn on_pty_session_confirmed_with(sink: &dyn FailureNoticeSink, terminal_id: &str) {
    let gone = with_store(|store| {
        confirmed_pane(terminal_id, Some(Instant::now()));
        remove_where_in(store, terminal_id, |s| s.awaiting_replacement)
    });
    if !gone.is_empty() {
        info!(
            terminal_id,
            cleared = gone.len(),
            evidence = ?Evidence::SessionReplaced,
            "replacement session confirmed — the failures it took over are over"
        );
    }
    announce_cleared(sink, terminal_id, gone);
}

// ============================================================================
// Report: classify → decide → record → announce → carry out
// ============================================================================

/// What the runner will do about one failure, decided before it is announced.
enum Plan {
    /// No automatic action, and the failure's policy says so already.
    Nothing,
    /// The policy cannot run now; `why` is stated on the failure.
    Declined(String),
    /// PTY: confirm the quota and migrate the account.
    PtyMigrate,
    /// PTY: route to the context-handoff trigger.
    PtyHandoff,
    /// PTY: respawn `--resume <id>` from this record.
    PtyResume(Box<TerminalSessionRecord>),
    /// PTY: the CLI retries a transient fault itself; the account stays.
    PtyHoldAccount,
    /// Structured: restart in place after `delay`.
    StructuredRestart { rotate: bool, delay: Duration },
}

/// Classify `signal` for a session of `provider`, decide, record, announce and
/// carry out its recovery. `None` when the signal reports no failure.
/// Structured-lane recovery runs on the calling thread (the lane's waiter
/// thread, which exists for this); PTY-lane recovery is spawned.
pub fn report(
    target: RecoveryTarget,
    provider: &str,
    account: Option<String>,
    signal: FailureSignal,
) -> Option<SessionFailure> {
    report_then(target, provider, account, signal, |_| {})
}

/// [`report`], calling `on_decided` with the failure exactly as recorded and
/// announced — policy and details reflecting the decision that will run — after
/// it is announced and BEFORE the recovery starts. A lane that also states the
/// failure in its own conversation does it here, from this value, so it can
/// never describe a different failure or a different decision than the one the
/// runner carries out.
pub fn report_then(
    target: RecoveryTarget,
    provider: &str,
    account: Option<String>,
    signal: FailureSignal,
    on_decided: impl FnOnce(&SessionFailure),
) -> Option<SessionFailure> {
    report_with(
        &TauriFailureSink,
        target,
        provider,
        account,
        signal,
        Instant::now(),
        &std::thread::sleep,
        on_decided,
    )
}

#[allow(clippy::too_many_arguments)]
fn report_with(
    sink: &dyn FailureNoticeSink,
    target: RecoveryTarget,
    provider: &str,
    account: Option<String>,
    signal: FailureSignal,
    now: Instant,
    sleep: &dyn Fn(Duration),
    on_decided: impl FnOnce(&SessionFailure),
) -> Option<SessionFailure> {
    let failure = match exit_tail_of_structured_failure(&target, &signal, now) {
        Some(prior) => {
            info!(
                key = target.key(),
                kind = ?prior.kind,
                "stream-json exit follows a typed failure already reported on the stream — one failure, executing its policy"
            );
            prior
        }
        None => {
            let profile = qontinui_runner_lib::cli_profile::profile_for(provider);
            let mut failure = classify_for(&signal, provider, profile)?;
            failure.account = account;
            failure
        }
    };
    let plan = plan_for(&target, &failure, now);
    let failure = decided_failure(failure, &plan);
    let stored = upsert_at(target.key(), target.lane(), failure, now);
    info!(
        key = target.key(),
        kind = ?stored.kind,
        confidence = ?stored.evidence.confidence,
        policy = ?stored.recovery_policy,
        "session failure recorded"
    );
    announce(sink, target.key(), stored.clone(), true);
    on_decided(&stored);
    carry_out(sink, target, &stored, plan, sleep);
    Some(stored)
}

/// How long after a typed failure frame the lane's exit still counts as that
/// failure's tail. The CLI exits right after an API-errored turn (Phase 2
/// probe Q3: the errored `result`, then a non-zero exit, within the same
/// second), so a minute is generous; an exit later than that is a new
/// observation, and an old typed failure the session went on past (without a
/// successful turn to clear it) must not dictate what that exit does.
pub const EXIT_FOLD_WINDOW: Duration = Duration::from_secs(60);

/// One failure, not two. On the structured lane an errored turn is stated
/// twice: by a typed frame on the stream (recorded then by
/// `claude_session::dispatcher`, without recovery, since the child is still
/// running) and by the child's exit that follows it. When the lane's exit
/// signal (its stderr) arrives for a session with a typed
/// failure observed within [`EXIT_FOLD_WINDOW`], the exit IS that failure's
/// tail, and [`report`] executes its policy instead of recording a second,
/// weaker one.
///
/// Several typed failures in one turn (a `rate_limit_event` reporting
/// `rejected`, then the `result` with HTTP 429) pick by [`fold_precedence`],
/// then by observation order — never by which the store happened to list last.
fn exit_tail_of_structured_failure(
    target: &RecoveryTarget,
    signal: &FailureSignal,
    now: Instant,
) -> Option<SessionFailure> {
    let RecoveryTarget::Structured { session_id, .. } = target else {
        return None;
    };
    if !matches!(
        signal,
        FailureSignal::Exit { .. } | FailureSignal::Stderr(_)
    ) {
        return None;
    }
    recent_typed_failure(session_id, now)
}

/// The typed failure a stream-json session's exit at `now` is the tail of.
fn recent_typed_failure(session_id: &str, now: Instant) -> Option<SessionFailure> {
    with_store(|store| {
        store
            .get(session_id)?
            .failures
            .iter()
            .filter(|s| s.failure.evidence.source == FailureEvidenceSource::StructuredEvent)
            .filter(|s| now.saturating_duration_since(s.observed_at) <= EXIT_FOLD_WINDOW)
            .max_by_key(|s| (fold_precedence(s.failure.kind), s.seq))
            .map(|s| s.failure.clone())
    })
}

/// Whether a stream-json session's exit already has a failure with a name: its
/// `stderr` is one the classifier recognises, or a typed failure frame came
/// within [`EXIT_FOLD_WINDOW`]. Without one the exit status is all there is.
pub fn structured_exit_is_named(session_id: &str, provider: &str, stderr: &str) -> bool {
    let profile = qontinui_runner_lib::cli_profile::profile_for(provider);
    recent_typed_failure(session_id, Instant::now()).is_some()
        || classify_for(
            &FailureSignal::Stderr(stderr.to_string()),
            provider,
            profile,
        )
        .is_some()
}

/// Which typed failure a session's exit executes when one turn stated several.
/// The account's capacity being gone is the most specific statement — another
/// account is the only fix, and a backoff on the dead account would wait for
/// nothing — so `quota_exhausted` / `budget_exhausted` win; an unnamed
/// failure loses to any named one.
fn fold_precedence(kind: FailureKind) -> u8 {
    match kind {
        FailureKind::QuotaExhausted | FailureKind::BudgetExhausted => 2,
        FailureKind::Unknown => 0,
        _ => 1,
    }
}

/// `failure` as announced once `plan` is decided: a declined plan is manual
/// recovery, and a PTY hold says the CLI retries (the runner does not).
fn decided_failure(failure: SessionFailure, plan: &Plan) -> SessionFailure {
    match plan {
        Plan::Declined(why) => with_manual_recovery(failure, why),
        Plan::PtyHoldAccount => super::failure::with_cli_retry(failure),
        _ => failure,
    }
}

/// Decide what to do about `failure`, consuming a restart slot when the
/// decision is to restart. Synchronous and cheap — everything that can refuse
/// up front refuses here, so the failure is announced with the decision.
fn plan_for(target: &RecoveryTarget, failure: &SessionFailure, now: Instant) -> Plan {
    plan_for_with(
        target,
        failure,
        now,
        &crate::terminal::account_migration::migration_unavailable,
    )
}

/// [`plan_for`] with the settings-derived migration precondition injected.
fn plan_for_with(
    target: &RecoveryTarget,
    failure: &SessionFailure,
    now: Instant,
    migration_unavailable: &dyn Fn() -> Result<(), &'static str>,
) -> Plan {
    let policy = failure.recovery_policy;
    match target {
        RecoveryTarget::Pty {
            terminal_id,
            record,
        } => match policy {
            // What settings alone rule out is known now: announce it as
            // manual up front rather than after the asynchronous confirm.
            RecoveryPolicy::MigrateAccount => match migration_unavailable() {
                Ok(()) => Plan::PtyMigrate,
                Err(why) => Plan::Declined(why.to_string()),
            },
            RecoveryPolicy::HandoffNewSession => Plan::PtyHandoff,
            RecoveryPolicy::BackoffThenRetry => Plan::PtyHoldAccount,
            RecoveryPolicy::ResumeSameId => {
                let Some(record) = record else {
                    return Plan::Declined("the exited pane has no session record".into());
                };
                if let Err(why) = resume_in_place_supported(record) {
                    return Plan::Declined(why);
                }
                // Asked again before the spawn: it may finish while this waits.
                if record.finished_at.is_some() {
                    return Plan::Declined(SESSION_HAD_FINISHED.into());
                }
                // Coord re-delivers a crashed gate continuation: its exit hook
                // reports it, right after this. A second runner of the same
                // work could not even answer the gate.
                if crate::agent_runtime::hosts_live_continuation(terminal_id) {
                    return Plan::Declined(
                        "it is a gate continuation, which coord delivers again".into(),
                    );
                }
                if crate::drain::is_draining() {
                    return Plan::Declined("the runner is draining".into());
                }
                // Another mover may hold the session right now — a migration
                // still typing its follow-up into the pane that just died.
                // [`resume_in_place`] waits for it rather than dropping the
                // crash: nobody looks at it again.
                if !take_resume_slot(&record.claude_session_id, now) {
                    return Plan::Declined(format!(
                        "its automatic resume cap ({RESUME_CAP} in {} hours) is spent",
                        RESUME_WINDOW.as_secs() / 3600
                    ));
                }
                info!(
                    terminal_id,
                    "exited session will be resumed under the same id"
                );
                Plan::PtyResume(record.clone())
            }
            RecoveryPolicy::Never
            | RecoveryPolicy::WaitUntilReset
            | RecoveryPolicy::LoginThenResume => Plan::Nothing,
        },
        RecoveryTarget::Structured {
            session_id,
            restart,
        } => {
            let rotate = match policy {
                RecoveryPolicy::MigrateAccount => true,
                RecoveryPolicy::ResumeSameId | RecoveryPolicy::BackoffThenRetry => false,
                RecoveryPolicy::HandoffNewSession => {
                    return Plan::Declined(
                        "a structured session has no handoff to a continuation session".into(),
                    )
                }
                RecoveryPolicy::Never
                | RecoveryPolicy::WaitUntilReset
                | RecoveryPolicy::LoginThenResume => return Plan::Nothing,
            };
            if let Err(why) = restart.still_wanted() {
                return Plan::Declined(why);
            }
            let Some(attempt) = take_restart_slot(session_id, now) else {
                return Plan::Declined(format!(
                    "its automatic restart cap ({STRUCTURED_RESTART_CAP} an hour) is spent"
                ));
            };
            let delay = if policy == RecoveryPolicy::BackoffThenRetry {
                backoff_delay(attempt)
            } else {
                Duration::ZERO
            };
            Plan::StructuredRestart { rotate, delay }
        }
    }
}

fn carry_out(
    sink: &dyn FailureNoticeSink,
    target: RecoveryTarget,
    failure: &SessionFailure,
    plan: Plan,
    sleep: &dyn Fn(Duration),
) {
    let key = target.key().to_string();
    match (target, plan) {
        (_, Plan::Nothing | Plan::Declined(_)) => {}
        (RecoveryTarget::Pty { terminal_id, .. }, Plan::PtyMigrate) => {
            // The matched phrase, for the migration's own log lines.
            let phrase = failure.reason.clone().unwrap_or_default();
            tauri::async_runtime::spawn(run_usage_limit_hint(terminal_id, phrase));
        }
        (RecoveryTarget::Pty { terminal_id, .. }, Plan::PtyHandoff) => {
            let outcome = crate::terminal::context_watcher::on_precompact_signal(
                &terminal_id,
                &serde_json::json!({ "trigger": "auto" }),
            );
            info!(
                terminal_id,
                fired = outcome.fired,
                mode = outcome.mode,
                reason = %outcome.reason,
                "context-exhausted failure routed to the context-handoff trigger"
            );
            if !outcome.fired {
                declined(sink, &terminal_id, &failure.id, &outcome.reason);
            }
        }
        (RecoveryTarget::Pty { terminal_id, .. }, Plan::PtyResume(record)) => {
            let id = failure.id.clone();
            tauri::async_runtime::spawn(async move {
                let sink = TauriFailureSink;
                match resume_in_place(&record).await {
                    Ok(new_terminal_id) => {
                        info!(
                            terminal_id,
                            new_terminal_id,
                            "exited session respawned under the same id — its failure moves to the new pane until the session confirms"
                        );
                        hand_over(&sink, &terminal_id, &new_terminal_id);
                    }
                    Err(why) => declined(&sink, &terminal_id, &id, &why),
                }
            });
        }
        (RecoveryTarget::Pty { terminal_id, .. }, Plan::PtyHoldAccount) => info!(
            terminal_id,
            kind = ?failure.kind,
            "transient provider failure on a PTY session — the CLI retries, the account stays"
        ),
        (RecoveryTarget::Structured { restart, .. }, Plan::StructuredRestart { rotate, delay }) => {
            if !delay.is_zero() {
                info!(
                    session_id = %key,
                    delay_secs = delay.as_secs(),
                    "backing off before an in-place restart"
                );
                sleep(delay);
            }
            if let Err(why) = restart.still_wanted() {
                declined(sink, &key, &failure.id, &why);
                return;
            }
            match restart.restart(rotate) {
                Ok(()) => clear_on_evidence_with(sink, &key, Evidence::SessionReplaced),
                Err(e) => declined(sink, &key, &failure.id, &format!("the restart failed: {e}")),
            }
        }
        // A plan is only ever made for its own lane.
        (_, plan) => warn!(
            key,
            plan = plan_name(&plan),
            "recovery plan does not match its lane — nothing done"
        ),
    }
}

/// Run the usage-limit path for a PTY session and settle the failure it is
/// about with what the path concluded. The ONE door to
/// [`crate::terminal::account_migration::handle_usage_limit_hint`]: a fresh
/// failure comes through [`carry_out`], and a parked stop whose limit reset
/// through [`crate::terminal::limit_reentry`].
pub async fn run_usage_limit_hint(terminal_id: String, phrase: String) {
    let outcome =
        crate::terminal::account_migration::handle_usage_limit_hint(terminal_id.clone(), phrase)
            .await;
    settle_usage_limit_hint(&TauriFailureSink, &terminal_id, outcome);
}

/// Apply a usage-limit outcome to the pane's active usage-limit failures. A
/// pane with none (a stop enrolled from its transcript alone) is a no-op.
fn settle_usage_limit_hint(
    sink: &dyn FailureNoticeSink,
    terminal_id: &str,
    outcome: crate::terminal::account_migration::HintOutcome,
) {
    use crate::terminal::account_migration::HintOutcome;
    let limits: Vec<SessionFailure> = active(terminal_id)
        .into_iter()
        .filter(|f| {
            matches!(
                f.kind,
                FailureKind::QuotaExhausted | FailureKind::BudgetExhausted
            )
        })
        .collect();
    match outcome {
        // Not exhausted, or exhausted no longer: either way the account is
        // not what the session is stopped on now.
        HintOutcome::NotConfirmed | HintOutcome::Continued => {
            clear_on_evidence_with(sink, terminal_id, Evidence::QuotaNotExhausted)
        }
        HintOutcome::Confirmed { migrated_to } => {
            for f in &limits {
                confirm(sink, terminal_id, f.kind);
            }
            match migrated_to {
                Some(new_terminal) => hand_over(sink, terminal_id, &new_terminal),
                None => {
                    for f in &limits {
                        declined(
                            sink,
                            terminal_id,
                            &f.id,
                            "no account could take the session over",
                        );
                    }
                }
            }
        }
        HintOutcome::Parked => {
            for f in &limits {
                if let Some(failure) =
                    update(terminal_id, &f.id, super::failure::with_wait_until_reset)
                {
                    announce(sink, terminal_id, failure, true);
                }
            }
        }
        HintOutcome::HandledElsewhere => {}
        HintOutcome::NotApplicable(why) => {
            for f in &limits {
                declined(sink, terminal_id, &f.id, why);
            }
        }
    }
}

fn plan_name(plan: &Plan) -> &'static str {
    match plan {
        Plan::Nothing => "nothing",
        Plan::Declined(_) => "declined",
        Plan::PtyMigrate => "pty_migrate",
        Plan::PtyHandoff => "pty_handoff",
        Plan::PtyResume(_) => "pty_resume",
        Plan::PtyHoldAccount => "pty_hold_account",
        Plan::StructuredRestart { .. } => "structured_restart",
    }
}

// ============================================================================
// The PTY waiter's report
// ============================================================================

/// The AI CLI a PTY pane's own child process IS — known at spawn from its
/// argv, and carried by the pane's waiter to its exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneCli {
    /// The CLI profile id the argv head names.
    pub provider: String,
    /// The argv resumes or continues an existing session.
    pub resumed: bool,
    /// How long the child had already run when this runner began waiting on it:
    /// zero for a pane it spawned, its age for an adopted one.
    pub ran_before: Duration,
}

/// What a pane's waiter knows about its child — a cell, because an ADOPTED
/// pane's child is identified from the process table after the pane is built
/// ([`identify_adopted_child`]), while a spawned pane's is known at once.
pub type PaneCliCell = Arc<std::sync::OnceLock<PaneCli>>;

/// The cell of a pane whose child is known now (`None`: a shell pane).
pub fn pane_cli_cell(cli: Option<PaneCli>) -> PaneCliCell {
    let cell = std::sync::OnceLock::new();
    if let Some(cli) = cli {
        let _ = cell.set(cli);
    }
    Arc::new(cell)
}

impl PaneCli {
    /// The CLI an argv launches, by its head's profile, or `None` for any
    /// other program.
    pub fn from_argv(argv: &[String]) -> Option<Self> {
        let profile = qontinui_runner_lib::cli_profile::profile_for_program(argv.first()?)?;
        Some(Self {
            provider: profile.id.clone(),
            resumed: qontinui_runner_lib::cli_profile::resumes_existing_session(
                profile,
                &argv[1..],
            ),
            ran_before: Duration::ZERO,
        })
    }
}

/// Identify the child of a pane this runner ADOPTED from a holder. The holder
/// does not record what it launched, so its command line is read from the
/// process table; without this a session kept across a runner restart would
/// crash unreported. Fail-open: an unreadable child leaves the cell empty and
/// its exit is nobody's failure, as for a shell.
pub fn identify_adopted_child(cell: PaneCliCell, terminal_id: String, child_pid: Option<u32>) {
    let Some(pid) = child_pid else { return };
    tauri::async_runtime::spawn(async move {
        use crate::process_capture::process_tree as pt;
        let argv = pt::raw_argvs_for_pids(&[pid], ADOPTED_CHILD_READ_BUDGET, ())
            .await
            .and_then(|mut m| m.remove(&pid));
        let Some(mut cli) = argv.and_then(|argv| PaneCli::from_argv(&argv_words(&argv))) else {
            return;
        };
        let started = pt::snapshot_process_table_public()
            .await
            .creation_times
            .get(&pid)
            .copied();
        cli.ran_before = started
            .and_then(|s| u64::try_from(chrono::Utc::now().timestamp() - s).ok())
            .map_or(RESUME_EXIT_GRACE, Duration::from_secs);
        info!(
            terminal_id,
            pid,
            provider = %cli.provider,
            resumed = cli.resumed,
            "adopted pane's child is an AI CLI"
        );
        let _ = cell.set(cli);
    });
}

/// A process's argv as words. Windows answers its raw command line, split here
/// by the rules every CLI's own runtime applies: whitespace separates, double
/// quotes group, and backslashes are special only before a double quote (so a
/// path's separators survive).
fn argv_words(argv: &session_lifecycle::Argv) -> Vec<String> {
    let line = match argv {
        session_lifecycle::Argv::Elements(words) => return words.clone(),
        session_lifecycle::Argv::Line(line) => line,
    };
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                // A run of backslashes is literal unless a quote follows it:
                // then each pair is one backslash, and an odd one left over
                // escapes the quote (an even run leaves it a real quote).
                let mut run = 1;
                while chars.next_if_eq(&'\\').is_some() {
                    run += 1;
                }
                let w = word.get_or_insert_default();
                if chars.peek() == Some(&'"') {
                    w.extend(std::iter::repeat_n('\\', run / 2));
                    if run % 2 == 1 {
                        chars.next();
                        w.push('"');
                    }
                } else {
                    w.extend(std::iter::repeat_n('\\', run));
                }
            }
            '"' => {
                quoted = !quoted;
                word.get_or_insert_default();
            }
            c if c.is_whitespace() && !quoted => words.extend(word.take()),
            c => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}

/// Bound on reading an adopted child's command line.
const ADOPTED_CHILD_READ_BUDGET: Duration = Duration::from_secs(5);

/// How the pane whose child exited was launched and how its exit looked — what
/// the PTY waiter knows when its child goes.
#[derive(Debug, Clone)]
pub struct PtyExit<'a> {
    /// The exit code; `None` when it could not be read.
    pub code: Option<i32>,
    /// The CLI profile id of the pane's own child, when that child was an AI
    /// CLI (a direct exec); `None` for a shell pane or a remote pane.
    pub provider: Option<&'a str>,
    /// The child's argv resumed or continued an existing session.
    pub resumed: bool,
    /// How long the child ran.
    pub lifetime: Duration,
    /// The pane's rendered screen at exit.
    pub screen: &'a str,
}

/// A resumed CLI that exits sooner than this, unsuccessfully, never got its
/// conversation back: a working resume does not exit by itself within seconds,
/// and an operator's own quick `/exit` exits 0.
pub const RESUME_EXIT_GRACE: Duration = Duration::from_secs(20);

/// The PTY waiter's report: pane `terminal_id`'s child exited.
///
/// Not a failure when the runner closed the pane itself, when the exit was
/// clean (the classifier's `Exit { code: Some(0) }` is `None`), or when
/// [`pty_exit_session`] finds no AI session the exit ended — a plain shell's
/// exit is nobody's failure. The lifecycle row is read HERE, synchronously on
/// the waiter thread, before the exit notice lets the frontend close it.
pub fn report_pty_exit(terminal_id: &str, closed_deliberately: bool, exit: &PtyExit<'_>) {
    use tauri::Manager;
    if closed_deliberately {
        return;
    }
    let Some(app) = crate::tauri_app_handle::current() else {
        return;
    };
    let Some(store) =
        app.try_state::<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
    else {
        return;
    };
    let Some(record) = pty_exit_session(&store, terminal_id, exit.provider) else {
        return;
    };
    if exit_under_proof(&store, &record) {
        info!(
            terminal_id,
            session = %record.claude_session_id,
            "a resumed pane exited while its mover was still proving it — the mover answers for it"
        );
        return;
    }
    let provider = record.provider.clone();
    let account = record.config_dir.clone();
    let signal = pty_exit_signal(
        qontinui_runner_lib::cli_profile::profile_for(&provider),
        exit,
    );
    report(
        RecoveryTarget::Pty {
            terminal_id: terminal_id.to_string(),
            record: Some(Box::new(record)),
        },
        &provider,
        account,
        signal,
    );
}

/// The AI session a PTY exit ended, or `None` when the exit is no AI
/// session's failure. Two pieces of evidence are both required:
///
/// - **The exiting process was an AI CLI** (`exit_provider`, from the pane's
///   own argv head). A shell pane's PTY exit is the SHELL's: `exit 1` in a
///   plain pane is not a crashed agent, even if `claude` ran in it earlier
///   and ended with its own clean `/exit`.
/// - **A CONFIRMED session of that provider is open on the pane.** The
///   spawn-time identity seam writes a provisional `open` row for EVERY pane,
///   shells included, under a minted id no CLI ever ran under
///   ([`SessionLifecycleStore::find_confirmed_open_by_terminal`] says why).
///   Treating that row as a session made a shell's exit a `process_exited`
///   whose `resume_same_id` typed `claude --resume <an id that never
///   existed>` — which exits again, up to the respawn cap.
///
/// [`SessionLifecycleStore::find_confirmed_open_by_terminal`]:
/// crate::session::session_lifecycle_store::SessionLifecycleStore::find_confirmed_open_by_terminal
pub(crate) fn pty_exit_session(
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    terminal_id: &str,
    exit_provider: Option<&str>,
) -> Option<TerminalSessionRecord> {
    let provider = exit_provider?;
    let record = store.find_confirmed_open_by_terminal(terminal_id)?;
    (record.provider == provider).then_some(record)
}

/// Whether an exit belongs to a mover (a migration, the resume door, a
/// respawn, a crash resume) that is still proving the pane it spawned: the
/// mover retries the pane or reports its death itself.
///
/// The evidence is the respawn's own close hold, which spans exactly the
/// proof. The in-flight claim is not enough: a migration keeps it through its
/// follow-up, long after the proof, and answers for no exit then.
fn exit_under_proof(
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    record: &TerminalSessionRecord,
) -> bool {
    store.is_session_held(&record.claude_session_id)
}

/// The failure signal a PTY AI-CLI exit reports. A RESUMED child that exits
/// unsuccessfully is a failed resume — `resume_failed`, whose policy never
/// retries — not a crash to resume again: either its screen shows one of its
/// profile's resume-failure markers (`No conversation found with session ID`),
/// or it went within [`RESUME_EXIT_GRACE`]. Every other exit is the exit.
/// Without this, a respawned `--resume` of a lost conversation exited as
/// `process_exited` → `resume_same_id` → the same respawn, until the cap.
pub(crate) fn pty_exit_signal(
    profile: Option<&qontinui_types::cli_session::CliProfile>,
    exit: &PtyExit<'_>,
) -> FailureSignal {
    if exit.resumed && exit.code != Some(0) {
        if let (Some(profile), Some(provider)) = (profile, exit.provider) {
            let tail = screen_tail(exit.screen, RESUME_MARKER_ROWS);
            if let Some(line) = super::failure::resume_failure_line(profile, &tail) {
                return FailureSignal::GridPhrase {
                    provider: provider.to_string(),
                    phrase: line,
                };
            }
        }
        if exit.lifetime < RESUME_EXIT_GRACE {
            return FailureSignal::HandshakeTimeout;
        }
    }
    // The PTY layer folds a signal into the code (`terminal::pane_io`).
    FailureSignal::Exit {
        code: exit.code,
        signal: None,
    }
}

/// How many of the exit screen's last non-blank rows a resume-failure marker
/// is looked for in.
///
/// Rows, not time: a failed resume's marker is the CLI's LAST output — it
/// prints it and exits — so it is always at the bottom of the screen, however
/// long the resume took to fail (a slow start can run past
/// [`RESUME_EXIT_GRACE`], and a time bound would then miss a real marker).
/// What a row bound excludes is the scrollback above: a resumed session that
/// ran for an hour, discussing or quoting the marker phrase, and then crashed,
/// is a crash — not a failed resume that is never retried.
pub const RESUME_MARKER_ROWS: usize = 6;

/// The last `rows` non-blank lines of `screen`, in order.
fn screen_tail(screen: &str, rows: usize) -> String {
    let lines: Vec<&str> = screen.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(rows)..].join("\n")
}

/// Steps 1 and 3–4 of [`report`], without deciding or executing anything. The
/// door for a producer whose recovery is someone else's (the frontend's resume
/// verifier owns its own retry) or comes later (a structured frame, whose
/// recovery runs at the child's exit).
pub fn record_only(
    key: &str,
    lane: Lane,
    provider: &str,
    signal: &FailureSignal,
) -> Option<SessionFailure> {
    let profile = qontinui_runner_lib::cli_profile::profile_for(provider);
    let failure = classify_for(signal, provider, profile)?;
    let stored = upsert(key, lane, failure);
    announce(&TauriFailureSink, key, stored.clone(), true);
    Some(stored)
}

// ============================================================================
// Bounded restarts (structured lane)
// ============================================================================

/// Most automatic restarts one structured session gets within
/// [`STRUCTURED_RESTART_WINDOW`] — migrate, backoff and resume alike. Without
/// one shared cap a session whose every account is exhausted would migrate in
/// a loop, and a backoff and a resume could each spend their own budget on the
/// same broken session.
pub const STRUCTURED_RESTART_CAP: usize = 3;
/// The rolling window [`STRUCTURED_RESTART_CAP`] counts over.
const STRUCTURED_RESTART_WINDOW: Duration = Duration::from_secs(60 * 60);
/// First backoff delay; each further restart in the window doubles it.
const BACKOFF_BASE: Duration = Duration::from_secs(30);

/// The delay before a backoff restart that is restart `attempt` (0-based) in
/// the window: 30 s, 60 s, 120 s.
pub fn backoff_delay(attempt: usize) -> Duration {
    BACKOFF_BASE * 2u32.pow(attempt.min(STRUCTURED_RESTART_CAP) as u32)
}

static RESTART_HISTORY: Mutex<Option<HashMap<String, Vec<Instant>>>> = Mutex::new(None);

/// Claim the next restart slot for `key` at `now`: how many restarts it had in
/// the window before this one, or `None` when the cap is spent. Every key's
/// history is trimmed to the window on the way, and a key left with none is
/// dropped — the map holds only sessions restarted within the last hour.
fn take_restart_slot(key: &str, now: Instant) -> Option<usize> {
    take_slot(
        &RESTART_HISTORY,
        key,
        now,
        STRUCTURED_RESTART_CAP,
        STRUCTURED_RESTART_WINDOW,
    )
}

fn take_slot(
    history: &Mutex<Option<HashMap<String, Vec<Instant>>>>,
    key: &str,
    now: Instant,
    cap: usize,
    window: Duration,
) -> Option<usize> {
    let mut guard = history.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    map.retain(|_, stamps| {
        stamps.retain(|t| now.saturating_duration_since(*t) < window);
        !stamps.is_empty()
    });
    let stamps = map.entry(key.to_string()).or_default();
    let before = stamps.len();
    if before >= cap {
        return None;
    }
    stamps.push(now);
    Some(before)
}

#[cfg(test)]
mod tests;
