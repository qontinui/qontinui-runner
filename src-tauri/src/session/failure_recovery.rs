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
//! | `resume_same_id` | respawn `--resume <id>` on the same account, claimed, paced and proven like every other mover ([`resume_in_place`]; Claude only; a gate continuation keeps its registration, [`start_crash_resume`]) | in-place restart on the same account, once a failure is recorded: a child that exits with stderr the classifier does not recognise and no typed failure before it records none, and is not restarted |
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
    /// Whether the restart is still wanted, asked AFTER any backoff wait and
    /// before restarting: `Err(why)` when the session the failure belonged to
    /// is no longer the one registered under its id (the operator closed it,
    /// or something replaced it) or the runner is draining. A backoff restart
    /// that skipped this check resurrected sessions closed during the wait.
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
    PtyResume {
        record: Box<TerminalSessionRecord>,
        /// Its pane hosted a registered continuation when this was decided.
        continuation: bool,
    },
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
    with_store(|store| {
        store
            .get(session_id.as_str())?
            .failures
            .iter()
            .filter(|s| s.failure.evidence.source == FailureEvidenceSource::StructuredEvent)
            .filter(|s| now.saturating_duration_since(s.observed_at) <= EXIT_FOLD_WINDOW)
            .max_by_key(|s| (fold_precedence(s.failure.kind), s.seq))
            .map(|s| s.failure.clone())
    })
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
                // Read first: one taken from here on is not resumed
                // ([`start_crash_resume`]).
                let continuation = crate::agent_runtime::hosts_live_continuation(terminal_id);
                if let Some(why) = continuation_not_to_resume(
                    terminal_id,
                    record,
                    crate::agent_runtime::pane_exit_code(terminal_id),
                ) {
                    return Plan::Declined(why.into());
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
                Plan::PtyResume {
                    record: record.clone(),
                    continuation,
                }
            }
            RecoveryPolicy::Never
            | RecoveryPolicy::WaitUntilReset
            | RecoveryPolicy::LoginThenResume => Plan::Nothing,
        },
        RecoveryTarget::Structured { session_id, .. } => {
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

/// Why the gate continuation on `terminal_id`, which exited with `code`, is not
/// resumed, or `None` when it is (or the pane is an ordinary one).
fn continuation_not_to_resume(
    terminal_id: &str,
    record: &TerminalSessionRecord,
    code: Option<i32>,
) -> Option<&'static str> {
    if crate::agent_runtime::hosts_live_continuation(terminal_id) {
        // Its exit hook reports the end, right after this.
        return crate::agent_runtime::continuation_ended_on_purpose(terminal_id, code)
            .then_some(CONTINUATION_ENDED_ON_PURPOSE);
    }
    // A gate this process bound, on a pane it no longer registers: the
    // dispatch that is still starting the session, or a move that holds the
    // registration, answers the gate. A second run would answer it twice.
    crate::session::session_lifecycle_store::gate_bound_by_this_process(
        record,
        crate::session::tracking_health::primary_boot_unix_millis_or_init(),
    )
    .then_some(GATE_IS_HELD)
}

const GATE_IS_HELD: &str = "its gate's outcome belongs to the dispatch or the move that holds it";

const CONTINUATION_ENDED_ON_PURPOSE: &str = "the continuation was ended on purpose";

/// The exited session's resume, as one task.
type ResumeTask = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Resume `record`'s exited session through `spawn`, on behalf of its gate when
/// it is a continuation.
///
/// The registration is lifted HERE, before the task exists: this runs on the
/// PTY waiter's thread, whose exit hook comes next and would otherwise report
/// the crash, and coord accepts one such report per dispatch.
///
/// `resume` answers the new pane's id and the session's in-flight hold, kept
/// until the message is delivered so that no other mover takes the pane.
fn start_crash_resume<H, Fut>(
    terminal_id: String,
    failure_id: String,
    record: Box<TerminalSessionRecord>,
    was_continuation: bool,
    resume: impl FnOnce(
        Box<TerminalSessionRecord>,
        Option<crate::commands::terminal::GateIdentity>,
    ) -> Fut,
    spawn: impl FnOnce(ResumeTask),
) where
    H: Send + 'static,
    Fut: std::future::Future<Output = Result<(String, H), String>> + Send + 'static,
{
    let continuation =
        crate::agent_runtime::lift_for_crash_resume(&terminal_id, &record.claude_session_id);
    if was_continuation && continuation.is_none() {
        // Its dispatch, a move or the reaper took the registration since the
        // plan, and answers its gate. Resumed now, it would run without one.
        declined(&TauriFailureSink, &terminal_id, &failure_id, GATE_IS_HELD);
        return;
    }
    let gate_identity = continuation.as_ref().and_then(|c| c.gate_identity());
    let resumed = resume(record, gate_identity);
    spawn(Box::pin(async move {
        let sink = TauriFailureSink;
        match resumed.await {
            Ok((new_terminal_id, in_flight)) => {
                // First, and with no await before it: until then an exit of the
                // new pane has no registration to report.
                let prompt = resumed_prompt(continuation.as_ref());
                if let Some(continuation) = continuation {
                    continuation.moved_to(&new_terminal_id);
                }
                info!(
                    terminal_id,
                    new_terminal_id,
                    "exited session respawned under the same id — its failure moves to the new pane until the session confirms"
                );
                hand_over(&sink, &terminal_id, &new_terminal_id);
                if let Some(prompt) = prompt {
                    prompt_resumed_continuation(&new_terminal_id, prompt).await;
                }
                // A usage-limit hint is refused while the session is held, and
                // a frozen screen sends only one: have it scanned again.
                drop(in_flight);
                crate::terminal::usage_limit::mark_due(&new_terminal_id);
            }
            Err(why) => {
                if let Some(continuation) = continuation {
                    continuation.report_unresumed();
                }
                declined(&sink, &terminal_id, &failure_id, &why);
            }
        }
    }));
}

/// The message a resumed continuation gets. Nobody is at its pane, so without
/// one it would sit at its prompt.
const CONTINUATION_RESUMED_PROMPT: &str = "The qontinui runner sent this message, not a person. \
Your claude process crashed and the runner resumed this session. Continue the work you were \
started for from where it stopped; check what the crash interrupted before you repeat it. If you \
were started for a gate (QONTINUI_GATE_ID is set), you must still report its outcome when you are \
done. If the work is finished and its outcome is already reported, there is nothing more to do.";

/// What to type into a resumed session: a continuation is told to go on, an
/// ordinary pane is left to its operator.
fn resumed_prompt(
    continuation: Option<&crate::agent_runtime::CrashHandoff>,
) -> Option<&'static str> {
    continuation.map(|_| CONTINUATION_RESUMED_PROMPT)
}

async fn prompt_resumed_continuation(terminal_id: &str, prompt: &str) {
    use crate::terminal::account_migration::{prompt_when_idle, IdlePromptOutcome, IdleWait};
    match prompt_when_idle(
        terminal_id,
        prompt,
        "crash-resumed continuation",
        IdleWait {
            stand_down_on_limit: true,
            ..IdleWait::NUDGE
        },
    )
    .await
    {
        IdlePromptOutcome::Submitted | IdlePromptOutcome::AlreadyBusy => {}
        outcome => warn!(
            terminal_id,
            gate = ?crate::agent_runtime::live_gate_continuation_gate_id(terminal_id),
            ?outcome,
            "a crash-resumed continuation was not told to go on — it waits at its prompt"
        ),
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
        (
            RecoveryTarget::Pty { terminal_id, .. },
            Plan::PtyResume {
                record,
                continuation,
            },
        ) => {
            start_crash_resume(
                terminal_id,
                failure.id.clone(),
                record,
                continuation,
                |record, gate| async move { resume_in_place(&record, gate).await },
                |task| {
                    tauri::async_runtime::spawn(task);
                },
            );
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
        Plan::PtyResume { .. } => "pty_resume",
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
    FailureSignal::Exit { code: exit.code }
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

// ============================================================================
// resume_same_id on the PTY lane
// ============================================================================

/// Most automatic crash resumes one session gets within [`RESUME_WINDOW`].
/// Its own budget: the account migration's `MIGRATION_CAP` counts quota hops,
/// and a crash loop must neither spend those nor be allowed more because of
/// them.
pub const RESUME_CAP: usize = 3;
/// The rolling window [`RESUME_CAP`] counts over.
const RESUME_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

static RESUME_HISTORY: Mutex<Option<HashMap<String, Vec<Instant>>>> = Mutex::new(None);

/// Claim a crash-resume slot for session `claude_session_id`; `false` when
/// its [`RESUME_CAP`] is spent.
fn take_resume_slot(claude_session_id: &str, now: Instant) -> bool {
    take_slot(
        &RESUME_HISTORY,
        claude_session_id,
        now,
        RESUME_CAP,
        RESUME_WINDOW,
    )
    .is_some()
}

/// Whether [`resume_in_place`] can relaunch `record`'s session at all. Its
/// mechanism, `account_migration::spawn_resumed_pane`, launches the CLAUDE
/// binary with Claude's resume flags and pins `CLAUDE_CONFIG_DIR` — it cannot
/// drive another profile, so a record of any other provider is refused here
/// (and the failure stays active with its manual actions) rather than being
/// relaunched as `claude --resume <another CLI's id>`. The record must also
/// carry an account and a working dir, and an id that is safe on a command
/// line ([`qontinui_runner_lib::cli_profile::is_valid_session_id`]).
fn resume_in_place_supported(record: &TerminalSessionRecord) -> Result<(), String> {
    if record.provider != qontinui_runner_lib::cli_profile::claude::ID {
        return Err(format!(
            "in-place resume launches the Claude CLI and cannot resume a {} session",
            record.provider
        ));
    }
    if !qontinui_runner_lib::cli_profile::is_valid_session_id(&record.claude_session_id) {
        return Err("the session id is not safe to put on a command line".into());
    }
    if record.config_dir.is_none() {
        return Err("the session's account is unknown".into());
    }
    if record.working_dir.is_none() {
        return Err("the session has no working dir".into());
    }
    Ok(())
}

/// Why a finished session is not brought back after a crash.
const SESSION_HAD_FINISHED: &str = "the session had finished";

/// Why a crash resume that waited must not spawn after all: the operator
/// closed the session, it had finished its work, or it already runs in another
/// pane. `None` when its row
/// still describes the pane that died (open on it, or closed by its death).
///
/// `dead_pane_listed`: the dead pane is still in the terminal manager. An
/// exited pane stays listed until something closes it, so its absence IS a
/// close of its tab — and the only trace one leaves, because the row was
/// already closed (`pty-exit`) and a second close does not change its reason.
fn resume_overtaken(
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    record: &TerminalSessionRecord,
    dead_pane_listed: bool,
) -> Option<&'static str> {
    if !dead_pane_listed {
        return Some("its pane was closed");
    }
    let Some(row) = store.get(&record.claude_session_id) else {
        return Some("the session's record is gone");
    };
    // Nobody waits for a finished session, and its tab was about to be closed.
    // Every other mover leaves it alone too.
    if row.finished_at.is_some() {
        return Some(SESSION_HAD_FINISHED);
    }
    if row.state == "open" {
        return (row.terminal_id != record.terminal_id)
            .then_some("the session already runs in another pane");
    }
    (row.close_reason.as_deref()
        == Some(crate::session::session_lifecycle_store::CLOSE_REASON_EXPLICIT))
    .then_some("the operator closed the session")
}

/// Longest a crash resume waits for its turn (a loaded machine, a pace slot,
/// another mover of the session) before it is declined. Twice the unattended
/// gate's own hold deadline: the gate releases a loaded spawn after one.
const RESUME_WAIT_DEADLINE: Duration =
    Duration::from_secs(2 * crate::unattended_spawn_gate::UNATTENDED_HOLD_DEADLINE.as_secs());
/// How often a waiting crash resume renews its session's restore grace.
const KEEP_RESTORABLE_EVERY: Duration = Duration::from_secs(60);
/// How often a crash resume looks again while another mover holds its session.
const RESUME_WAIT_RECHECK: Duration = Duration::from_secs(5);

/// Respawn an exited PTY session with `--resume <id>` on the account it ran
/// under, by the rules every other mover of a session follows (the resume
/// door, the cross-machine respawn): coord's drain is asked first, the session
/// is claimed in the ONE in-flight registry, the unattended spawn gate paces
/// the PTY — a burst of dying panes must not come back as a burst — and the
/// new pane is PROVEN alive before the dead one is retired. [`plan_for`] has
/// already checked [`resume_in_place_supported`] and the resume cap.
/// `gate_identity` is the gate the session answers, when it is a continuation.
///
/// It WAITS for its turn, because no later tick would retry it, but holds
/// nothing while it does: each pass reads the drain, then asks the gate once,
/// so a drain that arms during the wait stops it, and the session is claimed
/// only when the PTY may open, so the resume door is not refused meanwhile.
async fn resume_in_place(
    record: &TerminalSessionRecord,
    gate_identity: Option<crate::commands::terminal::GateIdentity>,
) -> Result<(String, super::in_flight::SessionInFlight), String> {
    use crate::terminal::respawn_liveness::RespawnOutcome;
    use tauri::Manager;

    resume_in_place_supported(record)?;
    let id = record.claude_session_id.as_str();
    crate::claude_cli_spawn::await_cli_update_quiescent().await;
    let work_key = format!("crash-resume:{id}");
    super::resume_door::nothing_to_resume(
        record.config_dir.as_deref().unwrap_or_default(),
        record.working_dir.as_deref().unwrap_or_default(),
        id,
    )
    .map_or(Ok(()), Err)?;
    let app = crate::tauri_app_handle::current().ok_or("no app handle")?;
    let terminal_manager = app
        .try_state::<Arc<crate::terminal::TerminalManager>>()
        .ok_or("TerminalManager not managed")?
        .inner()
        .clone();
    let session_registry = app
        .try_state::<Arc<crate::session::SessionRegistry>>()
        .ok_or("SessionRegistry not managed")?
        .inner()
        .clone();
    let store = app
        .try_state::<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
        .ok_or("SessionLifecycleStore not managed")?
        .inner()
        .clone();
    // A CLI that stays missing is known before the pace slot is taken.
    let first_bin =
        crate::claude_cli_spawn::resolve_resume_claude_bin(&crate::claude_cli_spawn::RETRY_DELAYS)
            .await?;

    let dead_pane_listed = || terminal_manager.get(&record.terminal_id).is_some();
    let give_up_at = tokio::time::Instant::now() + RESUME_WAIT_DEADLINE;
    let mut kept_restorable_at = tokio::time::Instant::now();
    let (in_flight, released) = loop {
        if crate::drain::is_draining() {
            return Err("the runner is draining".to_string());
        }
        if let crate::coord_drain_state::DrainGate::Defer { reason, .. } =
            crate::coord_drain_state::drain_gate_for_work(CRASH_RESUME_ORIGIN, &work_key)
        {
            return Err(reason);
        }
        if let Some(why) = resume_overtaken(&store, record, dead_pane_listed()) {
            return Err(why.to_string());
        }
        // Asked before the gate, so a pass that could not claim takes no slot.
        let (waiting_for, wait) = if super::in_flight::is_in_flight(id) {
            (
                "another move of this session".to_string(),
                RESUME_WAIT_RECHECK,
            )
        } else {
            match crate::unattended_spawn_gate::admit_or_defer(
                CRASH_RESUME_ORIGIN,
                "crash resume",
                &work_key,
                crate::unattended_spawn_gate::UNATTENDED_SPAWN_SPACING,
            )
            .await
            {
                Ok(released) => {
                    match super::in_flight::SessionInFlight::claim(id, CRASH_RESUME_HOLDER) {
                        Ok(claim) => break (claim, released),
                        Err(holder) => {
                            released.refund();
                            (holder.to_string(), RESUME_WAIT_RECHECK)
                        }
                    }
                }
                Err(loaded) => (
                    loaded.reason.clone(),
                    Duration::from_millis(loaded.retry_after_ms)
                        .clamp(Duration::from_millis(250), RESUME_WAIT_RECHECK),
                ),
            }
        };
        if tokio::time::Instant::now() + wait > give_up_at {
            return Err(format!("it waited too long for {waiting_for}"));
        }
        // The wait can outlast the restore grace of an exited pane. A runner
        // that dies during it must still find the session in its restore set.
        if kept_restorable_at.elapsed() >= KEEP_RESTORABLE_EVERY {
            store.keep_restorable(id);
            kept_restorable_at = tokio::time::Instant::now();
        }
        tokio::time::sleep(wait).await;
    };
    // The gate may have waited a slot; the operator may have acted meanwhile.
    // The process read also sees a resume typed into a pane no row names yet.
    let overtaken = match resume_overtaken(&store, record, dead_pane_listed()) {
        Some(why) => Some(why.to_string()),
        None => match super::resume_door::live_holder(id).await {
            Ok(None) => None,
            Ok(Some(pid)) => Some(format!(
                "a live process already runs the session (pid {pid})"
            )),
            Err(why) => Some(format!("no live process could be ruled out: {why}")),
        },
    };
    if let Some(why) = overtaken {
        released.refund();
        return Err(why);
    }

    // Run ledger (plan 2026-10-23-session-duration-by-work-type-and-per-device-
    // session-load, Phase 4): the instant before the first attempt's pane
    // exists. Every attempt's pane opens after it, so the stamp below lands on
    // the record the PROVEN attempt opened (it is keyed by that terminal).
    let spawn_since = crate::session::run_record_emitter::spawn_clock_ms();
    let mut effects = CrashResume {
        first_bin: Some(first_bin),
        app,
        terminal_manager: terminal_manager.clone(),
        session_registry,
        store: store.clone(),
        record,
        gate_identity,
        current: None,
    };
    let outcome = crate::terminal::respawn_liveness::confirm_respawn(
        &mut effects,
        &store,
        None,
        crate::terminal::respawn_liveness::MAX_RESPAWN_ATTEMPTS,
    )
    .await;
    if matches!(outcome, RespawnOutcome::NotSpawned(_)) {
        released.refund();
    }
    let new_terminal_id = resumed_terminal(outcome)?;
    terminal_manager.move_isolated_edit_ctx(&record.terminal_id, &new_terminal_id);
    // Run ledger: a crashed session resumed in place. Its closed record
    // re-opens on the new terminal, so this is its next run (`run_seq + 1`).
    crate::session::run_record_emitter::stamp_spawn_facts(
        // `app` moved into the effects; the proven attempt spawned with it.
        &effects.app,
        &new_terminal_id,
        crate::session::run_record_emitter::SpawnFacts::new(
            crate::coord_drain_state::SpawnOrigin::Respawn,
        )
        .spawn_kind("crash_resume"),
        spawn_since,
    );
    // Only now is the dead pane's row the new terminal's for good: a later
    // close naming the dead one answers `TerminalSuperseded`. Marking it at the
    // spawn would swallow an operator's close of its tab during the proof.
    store.mark_terminal_superseded(&record.terminal_id, &new_terminal_id);
    if let Err(e) = terminal_manager.close(&record.terminal_id) {
        store.unmark_terminal_superseded(&record.terminal_id);
        info!(
            terminal_id = %record.terminal_id,
            error = %e,
            "dead pane already gone after the resume"
        );
    }
    Ok((new_terminal_id, in_flight))
}

/// The terminal a crash resume landed on, or why it did not. A pane that runs
/// without having painted yet KEEPS the session: it is not a failed resume.
fn resumed_terminal(
    outcome: crate::terminal::respawn_liveness::RespawnOutcome,
) -> Result<String, String> {
    use crate::terminal::respawn_liveness::RespawnOutcome;
    match outcome {
        RespawnOutcome::Alive { terminal_id, .. } | RespawnOutcome::Unconfirmed { terminal_id } => {
            Ok(terminal_id)
        }
        RespawnOutcome::NotSpawned(e) => Err(format!("the resume could not be spawned: {e}")),
        RespawnOutcome::Died {
            exit_code,
            attempts,
            retry_spawn_error,
            ..
        } => Err(RespawnOutcome::died_detail(
            exit_code,
            attempts,
            retry_spawn_error.as_deref(),
        )),
        RespawnOutcome::ClosedByUser { .. } | RespawnOutcome::OldPaneClosed { .. } => {
            Err("the operator closed the session".to_string())
        }
        RespawnOutcome::UnconfirmedRolledBack { .. } => {
            Err("the resumed CLI never painted".to_string())
        }
    }
}

/// The label a crash resume holds its session under in the in-flight registry.
const CRASH_RESUME_HOLDER: &str = "crash-resume";
/// A crash resume is the runner's own act, never an operator's.
const CRASH_RESUME_ORIGIN: crate::coord_drain_state::SpawnOrigin =
    crate::coord_drain_state::SpawnOrigin::Respawn;

/// The crash resume's side of
/// [`crate::terminal::respawn_liveness::RespawnEffects`]: one pane resuming
/// `record`'s session on its own account, tile and title.
struct CrashResume<'a> {
    /// The binary resolved before the pace slot was taken, for the first spawn.
    first_bin: Option<String>,
    app: tauri::AppHandle,
    terminal_manager: Arc<crate::terminal::TerminalManager>,
    session_registry: Arc<crate::session::SessionRegistry>,
    store: Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>,
    record: &'a TerminalSessionRecord,
    /// The gate the session answers; `None` for an ordinary pane.
    gate_identity: Option<crate::commands::terminal::GateIdentity>,
    /// The pane under proof.
    current: Option<String>,
}

/// The dead pane's tab was closed while `current` was being proven: file the
/// operator's close on `current`, where the respawn's close hold reads it as
/// the user's answer and ends the respawn, closing that pane.
fn forward_close_of_dead_pane(
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    record: &TerminalSessionRecord,
    current: &str,
) {
    info!(
        terminal_id = %record.terminal_id,
        current,
        "the dead pane was closed while its session was being resumed — the resume is abandoned"
    );
    store.record_close_checked(
        &record.claude_session_id,
        Some(current),
        crate::session::session_lifecycle_store::CLOSE_REASON_EXPLICIT,
    );
}

/// `proof`'s verdict, ended early (`Pending`) once the dead pane is no longer
/// listed. Whichever came first, a dead pane gone by then is an operator's
/// close, and `on_closed` files it.
async fn proof_while_dead_pane_listed(
    proof: impl std::future::Future<Output = crate::terminal::respawn_liveness::LivenessVerdict>,
    dead_pane_listed: impl Fn() -> bool,
    poll: Duration,
    on_closed: impl FnOnce(),
) -> crate::terminal::respawn_liveness::LivenessVerdict {
    let dead_pane_closed = async {
        while dead_pane_listed() {
            tokio::time::sleep(poll).await;
        }
    };
    let verdict = tokio::select! {
        verdict = proof => verdict,
        () = dead_pane_closed => crate::terminal::respawn_liveness::LivenessVerdict::Pending,
    };
    if !dead_pane_listed() {
        on_closed();
    }
    verdict
}

impl CrashResume<'_> {
    fn dead_pane_listed(&self) -> bool {
        self.terminal_manager
            .get(&self.record.terminal_id)
            .is_some()
    }
}

impl crate::terminal::respawn_liveness::RespawnEffects for CrashResume<'_> {
    fn claude_session_id(&self) -> &str {
        &self.record.claude_session_id
    }

    async fn spawn_next(
        &mut self,
        _spawned: &[String],
    ) -> Result<
        crate::terminal::respawn_launch::SpawnedPane,
        crate::terminal::respawn_launch::SpawnNextError,
    > {
        use crate::terminal::respawn_launch::SpawnNextError;
        let record = self.record;
        let config_dir = record
            .config_dir
            .as_deref()
            .ok_or_else(|| SpawnNextError::Spawn("the session's account is unknown".into()))?;
        let working_dir = record
            .working_dir
            .as_deref()
            .ok_or_else(|| SpawnNextError::Spawn("the session has no working dir".into()))?;
        // The async pre-steps the synchronous seam requires of every caller:
        // the ABSOLUTE binary, the model the session's own transcript names
        // (`--resume` alone falls back to the account's default), and the
        // tenant whose policy body the system-prompt file carries.
        let claude_bin = match self.first_bin.take() {
            Some(bin) => bin,
            None => crate::claude_cli_spawn::resolve_resume_claude_bin(
                &crate::claude_cli_spawn::RETRY_DELAYS,
            )
            .await
            .map_err(SpawnNextError::Spawn)?,
        };
        let model = crate::terminal::account_migration::sniff_transcript_model(
            crate::terminal::transcript::session_transcript_path(
                std::path::Path::new(config_dir),
                working_dir,
                &record.claude_session_id,
            ),
        )
        .await;
        let policy_tenant =
            crate::mcp::policy_tenant::new_session_policy_tenant(std::path::Path::new(working_dir))
                .await;
        let pane = crate::terminal::account_migration::spawn_resumed_pane(
            &self.app,
            &self.terminal_manager,
            &self.session_registry,
            crate::terminal::account_migration::ResumeSpawn {
                claude_bin,
                claude_session_id: &record.claude_session_id,
                working_dir,
                model,
                config_dir,
                title: record
                    .title
                    .clone()
                    .unwrap_or_else(|| "Resumed session".to_string()),
                page_id: record.page_id.clone(),
                zone_index: record.zone_index,
                // The same session continuing: no new work unit, topic, repo
                // or lineage claim.
                work_unit_slug: None,
                correlation_topic: None,
                intent_repo: None,
                coord_lineage: None,
                // The source already exited, so this is something genuinely
                // new on the box: the resource gate may refuse it.
                resource_override: false,
                gate_identity: self.gate_identity,
                origin: CRASH_RESUME_ORIGIN,
                policy_tenant,
            },
        )
        .map_err(SpawnNextError::Spawn)?;
        self.current = Some(pane.terminal_id.clone());
        Ok(pane)
    }

    async fn await_liveness(
        &mut self,
        terminal_id: &str,
    ) -> crate::terminal::respawn_liveness::LivenessVerdict {
        let proof = crate::terminal::respawn_liveness::await_resumed_cli(
            &self.terminal_manager,
            terminal_id,
            crate::terminal::respawn_liveness::RESUME_LIVENESS_DEADLINE,
        );
        proof_while_dead_pane_listed(
            proof,
            || self.dead_pane_listed(),
            Duration::from_millis(500),
            || forward_close_of_dead_pane(&self.store, self.record, terminal_id),
        )
        .await
    }

    async fn pause_before_retry(&mut self, retry: usize) {
        tokio::time::sleep(crate::terminal::respawn_liveness::retry_delay(retry)).await;
        if let (Some(current), false) = (&self.current, self.dead_pane_listed()) {
            forward_close_of_dead_pane(&self.store, self.record, current);
        }
    }

    fn panes(&self) -> Arc<dyn crate::terminal::respawn_liveness::PaneOps> {
        Arc::new(crate::terminal::respawn_liveness::ManagerPanes(Arc::clone(
            &self.terminal_manager,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::failure::classify;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<SessionFailureNotice>>);

    impl FailureNoticeSink for Recorder {
        fn notify(&self, notice: &SessionFailureNotice) {
            self.0.lock().unwrap().push(notice.clone());
        }
    }

    impl Recorder {
        fn take(&self) -> Vec<(FailureKind, bool)> {
            self.0
                .lock()
                .unwrap()
                .drain(..)
                .map(|n| (n.failure.kind, n.active))
                .collect()
        }

        fn notices(&self) -> Vec<SessionFailureNotice> {
            self.0.lock().unwrap().drain(..).collect()
        }
    }

    /// A structured restart that records each call and refuses (or, with
    /// `wanted == false`, reports the session gone).
    struct Counting {
        calls: Mutex<Vec<bool>>,
        wanted: Mutex<bool>,
    }

    impl Counting {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                wanted: Mutex::new(true),
            })
        }
        fn calls(&self) -> Vec<bool> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl StructuredRestart for Counting {
        fn still_wanted(&self) -> Result<(), String> {
            if *self.wanted.lock().unwrap() {
                Ok(())
            } else {
                Err("the session was closed".into())
            }
        }
        fn restart(&self, rotate: bool) -> Result<(), String> {
            self.calls.lock().unwrap().push(rotate);
            Err("not in a test".into())
        }
    }

    fn pty(key: &str) -> RecoveryTarget {
        RecoveryTarget::Pty {
            terminal_id: key.to_string(),
            record: None,
        }
    }

    fn structured(key: &str, restart: Arc<Counting>) -> RecoveryTarget {
        RecoveryTarget::Structured {
            session_id: key.to_string(),
            restart,
        }
    }

    fn provider() -> &'static str {
        qontinui_runner_lib::cli_profile::claude::ID
    }

    fn grid(phrase: &str) -> FailureSignal {
        FailureSignal::GridPhrase {
            provider: provider().to_string(),
            phrase: phrase.to_string(),
        }
    }

    fn no_sleep(_: Duration) {}

    /// Classify, record and announce — no decision, no recovery.
    fn record_and_announce(
        sink: &dyn FailureNoticeSink,
        target: &RecoveryTarget,
        provider: &str,
        account: Option<String>,
        signal: &FailureSignal,
    ) -> Option<SessionFailure> {
        let profile = qontinui_runner_lib::cli_profile::profile_for(provider);
        let mut failure = classify_for(signal, provider, profile)?;
        failure.account = account;
        let stored = upsert(target.key(), target.lane(), failure);
        announce(sink, target.key(), stored.clone(), true);
        Some(stored)
    }

    /// [`report_with`] on the structured lane, synchronously, sleeping
    /// through `sleep`.
    fn report_structured(
        sink: &dyn FailureNoticeSink,
        key: &str,
        restart: &Arc<Counting>,
        signal: FailureSignal,
        now: Instant,
        sleep: &dyn Fn(Duration),
    ) -> Option<SessionFailure> {
        report_with(
            sink,
            structured(key, restart.clone()),
            provider(),
            None,
            signal,
            now,
            sleep,
            |_| {},
        )
    }

    fn structured_frame(rate_limit_status: Option<&str>, api_status: Option<u16>) -> FailureSignal {
        FailureSignal::StructuredEvent {
            error_code: None,
            api_status,
            rate_limit_status: rate_limit_status.map(str::to_string),
            message: None,
            reset_at: None,
        }
    }

    /// Every kind has exactly the clear rule the module docs state.
    #[test]
    fn clear_rules_table() {
        assert!(cleared_by(
            FailureKind::ResumeFailed,
            Evidence::HandshakeVerified
        ));
        assert!(!cleared_by(
            FailureKind::QuotaExhausted,
            Evidence::HandshakeVerified
        ));
        assert!(cleared_by(
            FailureKind::QuotaExhausted,
            Evidence::QuotaNotExhausted
        ));
        assert!(!cleared_by(
            FailureKind::RateLimited,
            Evidence::QuotaNotExhausted
        ));
        assert!(!cleared_by(
            FailureKind::ResumeFailed,
            Evidence::QuotaNotExhausted
        ));
        for kind in [
            FailureKind::Unknown,
            FailureKind::ProcessExited,
            FailureKind::QuotaExhausted,
            FailureKind::BadRequest,
        ] {
            assert!(cleared_by(kind, Evidence::SessionReplaced));
            assert!(cleared_by(kind, Evidence::TurnSucceeded));
        }
    }

    /// Plan Phase 8: an errored stream-json turn recorded from its frame, then
    /// the child's non-zero exit (and its stderr), is ONE failure — the exit
    /// executes the recorded failure's policy instead of recording another.
    #[test]
    fn structured_exit_after_a_typed_failure_is_one_failure() {
        let key = "fr-test-structured-dedupe";
        let restart = Counting::new();
        let sink = Recorder::default();
        let now = Instant::now();
        // The stream's rate_limit_event said `rejected`: recorded, not executed.
        let frame = record_only(
            key,
            Lane::Structured,
            provider(),
            &structured_frame(Some("rejected"), None),
        )
        .unwrap();
        assert_eq!(frame.kind, FailureKind::QuotaExhausted);
        assert!(
            restart.calls().is_empty(),
            "no recovery while the child runs"
        );

        // The exit, carrying a stderr the classifier would call a rate limit.
        let exit = report_structured(
            &sink,
            key,
            &restart,
            FailureSignal::Stderr("API error (429): rate limit".into()),
            now,
            &no_sleep,
        )
        .unwrap();
        assert_eq!(exit.id, frame.id, "the exit is the recorded failure");
        assert_eq!(active(key).len(), 1, "one failure, not two");
        // Its policy ran once, at exit: migrate (rotate) for a quota.
        assert_eq!(restart.calls(), vec![true]);

        // A non-zero exit with no stderr folds the same way.
        report_structured(
            &sink,
            key,
            &restart,
            FailureSignal::Exit { code: Some(1) },
            now,
            &no_sleep,
        )
        .unwrap();
        assert_eq!(active(key).len(), 1);

        // A successful turn clears it; a later exit is then its own failure.
        clear_on_evidence_with(&Recorder::default(), key, Evidence::TurnSucceeded);
        assert!(active(key).is_empty());
        let fresh = report_structured(
            &sink,
            key,
            &restart,
            FailureSignal::Exit { code: Some(1) },
            now,
            &no_sleep,
        )
        .unwrap();
        assert_ne!(fresh.id, frame.id);
        assert_eq!(fresh.kind, FailureKind::ProcessExited);
        remove_where(key, |_| true);

        // The PTY lane never folds: its exit is always its own observation.
        let pty_key = "fr-test-structured-dedupe-pty";
        record_only(
            pty_key,
            Lane::Pty,
            provider(),
            &FailureSignal::StructuredEvent {
                error_code: Some("model_not_found".into()),
                api_status: None,
                rate_limit_status: None,
                message: None,
                reset_at: None,
            },
        )
        .unwrap();
        assert!(exit_tail_of_structured_failure(
            &pty(pty_key),
            &FailureSignal::Exit { code: Some(1) },
            Instant::now(),
        )
        .is_none());
        remove_where(pty_key, |_| true);
    }

    /// M1: one turn states a quota (`rate_limit_event` `rejected`) and then a
    /// rate limit (the errored `result`, HTTP 429). The exit executes the
    /// QUOTA's `migrate_account` — the account is the fault — not the more
    /// recently stored rate limit's backoff on the dead account. And the
    /// choice does not depend on store order: a quota re-observed after the
    /// rate limit wins the same way.
    #[test]
    fn a_quota_beats_a_later_rate_limit_in_the_same_turn() {
        let key = "fr-test-m1-precedence";
        let restart = Counting::new();
        let sink = Recorder::default();
        let now = Instant::now();
        record_only(
            key,
            Lane::Structured,
            provider(),
            &structured_frame(Some("rejected"), None),
        )
        .unwrap();
        record_only(
            key,
            Lane::Structured,
            provider(),
            &structured_frame(None, Some(429)),
        )
        .unwrap();
        assert_eq!(active(key).len(), 2);
        let slept = Mutex::new(Vec::new());
        let decided = report_structured(
            &sink,
            key,
            &restart,
            FailureSignal::Exit { code: Some(1) },
            now,
            &|d| slept.lock().unwrap().push(d),
        )
        .unwrap();
        assert_eq!(decided.kind, FailureKind::QuotaExhausted);
        assert_eq!(decided.recovery_policy, RecoveryPolicy::MigrateAccount);
        assert_eq!(restart.calls(), vec![true], "migrated, with a rotation");
        assert!(
            slept.lock().unwrap().is_empty(),
            "no backoff on a dead account"
        );
        remove_where(key, |_| true);
    }

    /// Minor: a typed failure observed long before the exit (the session went
    /// on past it with no successful turn to clear it) does not dictate what a
    /// later, unrelated exit does — the exit is its own observation.
    #[test]
    fn a_stale_typed_failure_does_not_capture_a_later_exit() {
        let key = "fr-test-stale-fold";
        let restart = Counting::new();
        let sink = Recorder::default();
        let then = Instant::now();
        upsert_at(
            key,
            Lane::Structured,
            classify(
                &structured_frame(Some("rejected"), None),
                qontinui_runner_lib::cli_profile::profile_for(provider()).unwrap(),
            )
            .unwrap(),
            then,
        );
        let later = then + EXIT_FOLD_WINDOW + Duration::from_secs(1);
        let decided = report_structured(
            &sink,
            key,
            &restart,
            FailureSignal::Exit { code: Some(1) },
            later,
            &no_sleep,
        )
        .unwrap();
        assert_eq!(decided.kind, FailureKind::ProcessExited);
        assert_eq!(restart.calls(), vec![false], "resumed, not migrated");
        remove_where(key, |_| true);
    }

    /// M2: a backoff restart re-checks, after its wait, that the session it
    /// would restart is still the one that failed. The operator closed it
    /// during the wait: nothing is restarted, and the failure stays recorded,
    /// re-stated as manual.
    #[test]
    fn a_session_closed_during_the_backoff_is_not_resurrected() {
        let key = "fr-test-m2-closed";
        let restart = Counting::new();
        let sink = Recorder::default();
        let closer = restart.clone();
        let decided = report_structured(
            &sink,
            key,
            &restart,
            FailureSignal::Stderr("API error (529): overloaded".into()),
            Instant::now(),
            // The operator closes the session while the runner waits.
            &move |_| *closer.wanted.lock().unwrap() = false,
        )
        .unwrap();
        assert_eq!(decided.recovery_policy, RecoveryPolicy::BackoffThenRetry);
        assert!(
            restart.calls().is_empty(),
            "a closed session is not restarted"
        );
        let left = active(key);
        assert_eq!(left.len(), 1, "the failure stays recorded");
        assert_eq!(left[0].recovery_policy, RecoveryPolicy::Never);
        assert!(left[0]
            .details
            .as_deref()
            .unwrap_or_default()
            .contains("closed"));
        remove_where(key, |_| true);
    }

    /// M3 + U3: every structured restart policy shares one per-session cap.
    /// Past it the failure stays active, announced as manual — never as the
    /// automatic action that is not coming.
    #[test]
    fn structured_restarts_share_one_bounded_cap() {
        let key = "fr-test-m3-cap";
        let restart = Counting::new();
        let sink = Recorder::default();
        let now = Instant::now();
        let quota = || structured_frame(Some("rejected"), None);
        for _ in 0..STRUCTURED_RESTART_CAP {
            record_only(key, Lane::Structured, provider(), &quota()).unwrap();
            report_structured(
                &sink,
                key,
                &restart,
                FailureSignal::Exit { code: Some(1) },
                now,
                &no_sleep,
            )
            .unwrap();
        }
        assert_eq!(restart.calls(), vec![true; STRUCTURED_RESTART_CAP]);
        sink.notices();

        record_only(key, Lane::Structured, provider(), &quota()).unwrap();
        let capped = report_structured(
            &sink,
            key,
            &restart,
            FailureSignal::Exit { code: Some(1) },
            now,
            &no_sleep,
        )
        .unwrap();
        assert_eq!(
            restart.calls().len(),
            STRUCTURED_RESTART_CAP,
            "no restart past the cap"
        );
        assert_eq!(capped.recovery_policy, RecoveryPolicy::Never);
        assert!(capped.details.as_deref().unwrap().contains("cap"));
        assert_eq!(active(key).len(), 1, "still active and visible");
        let announced = sink.notices();
        assert!(
            announced
                .iter()
                .all(|n| n.failure.recovery_policy == RecoveryPolicy::Never),
            "the capped failure is never announced as an automatic migration: {announced:?}"
        );

        // A different policy (a crash resume) is under the SAME cap.
        clear_on_evidence_with(&Recorder::default(), key, Evidence::TurnSucceeded);
        report_structured(
            &sink,
            key,
            &restart,
            FailureSignal::Exit { code: Some(1) },
            now,
            &no_sleep,
        )
        .unwrap();
        assert_eq!(restart.calls().len(), STRUCTURED_RESTART_CAP);
        remove_where(key, |_| true);
    }

    /// The structured backoff doubles within the window.
    #[test]
    fn structured_backoff_doubles() {
        assert_eq!(backoff_delay(0), Duration::from_secs(30));
        assert_eq!(backoff_delay(1), Duration::from_secs(60));
        assert_eq!(backoff_delay(2), Duration::from_secs(120));

        // A LOCAL history: a far-future `now` against the process-global
        // RESTART_HISTORY pruned every concurrently running test's slots.
        let history: Mutex<Option<HashMap<String, Vec<Instant>>>> = Mutex::new(None);
        let take = |now| {
            take_slot(
                &history,
                "fr-test-backoff",
                now,
                STRUCTURED_RESTART_CAP,
                STRUCTURED_RESTART_WINDOW,
            )
        };
        let t0 = Instant::now();
        assert_eq!(take(t0), Some(0));
        assert_eq!(take(t0), Some(1));
        assert_eq!(take(t0), Some(2));
        assert_eq!(take(t0), None);
        assert_eq!(
            take(t0 + STRUCTURED_RESTART_WINDOW + Duration::from_secs(1)),
            Some(0)
        );
    }

    /// Minor: the restart history keeps only keys restarted within the
    /// window — it does not grow with every session ever restarted.
    #[test]
    fn restart_history_is_pruned_by_window() {
        let history: Mutex<Option<HashMap<String, Vec<Instant>>>> = Mutex::new(None);
        let t0 = Instant::now();
        let window = Duration::from_secs(10);
        assert_eq!(take_slot(&history, "a", t0, 3, window), Some(0));
        assert_eq!(take_slot(&history, "b", t0, 3, window), Some(0));
        take_slot(
            &history,
            "c",
            t0 + window + Duration::from_secs(1),
            3,
            window,
        );
        let keys: Vec<String> = history
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(keys, vec!["c".to_string()]);
    }

    /// Minor: crash resumes and quota migrations are separate budgets.
    /// Spending every crash resume leaves the migration cap untouched.
    #[test]
    fn crash_resumes_do_not_spend_the_migration_cap() {
        let session = "fr-test-separate-budgets";
        let now = Instant::now();
        for _ in 0..RESUME_CAP {
            assert!(take_resume_slot(session, now));
        }
        assert!(!take_resume_slot(session, now), "the resume cap is spent");
        assert!(
            crate::terminal::account_migration::migration_cap_permits(
                session,
                chrono::Utc::now().timestamp_millis()
            ),
            "the migration cap is its own"
        );
    }

    /// Structured arms with no mechanism do not restart; a handoff on this
    /// lane is stated as manual.
    #[test]
    fn structured_arms_that_do_not_restart() {
        let restart = Counting::new();
        let target = || structured("fr-test-arms", restart.clone());
        let failure = |policy| {
            let mut f = classify(
                &FailureSignal::Exit { code: Some(1) },
                qontinui_runner_lib::cli_profile::profile_for(provider()).unwrap(),
            )
            .unwrap();
            f.recovery_policy = policy;
            f
        };
        let now = Instant::now();
        for policy in [
            RecoveryPolicy::Never,
            RecoveryPolicy::LoginThenResume,
            RecoveryPolicy::WaitUntilReset,
        ] {
            assert!(matches!(
                plan_for(&target(), &failure(policy), now),
                Plan::Nothing
            ));
        }
        assert!(matches!(
            plan_for(&target(), &failure(RecoveryPolicy::HandoffNewSession), now),
            Plan::Declined(_)
        ));
        assert!(matches!(
            plan_for(&target(), &failure(RecoveryPolicy::MigrateAccount), now),
            Plan::StructuredRestart { rotate: true, delay } if delay.is_zero()
        ));
        assert!(matches!(
            plan_for(&target(), &failure(RecoveryPolicy::ResumeSameId), now),
            Plan::StructuredRestart { rotate: false, delay } if delay.is_zero()
        ));
    }

    /// Single source: the caller's hook sees the failure exactly as recorded
    /// and announced — the folded typed failure, with the decided policy —
    /// never its own re-classification of the exit signal.
    #[test]
    fn the_caller_hook_sees_what_report_decided() {
        let key = "fr-test-single-source";
        let restart = Counting::new();
        let sink = Recorder::default();
        let recorded = record_only(
            key,
            Lane::Structured,
            provider(),
            &structured_frame(Some("rejected"), None),
        )
        .unwrap();
        let seen = Mutex::new(None);
        report_with(
            &sink,
            structured(key, restart.clone()),
            provider(),
            None,
            FailureSignal::Stderr("API error (529): overloaded".into()),
            Instant::now(),
            &no_sleep,
            |f| *seen.lock().unwrap() = Some(f.clone()),
        );
        let seen = seen.lock().unwrap().clone().unwrap();
        assert_eq!(seen.id, recorded.id);
        assert_eq!(seen.kind, FailureKind::QuotaExhausted);
        let announced = sink.notices();
        assert_eq!(announced[0].failure, seen, "hook and notice agree");
        remove_where(key, |_| true);
    }

    /// Record → announce; a repeat of the same kind updates the same id; the
    /// right evidence clears it and announces the clear; wrong evidence does
    /// nothing.
    #[test]
    fn record_upsert_and_clear_by_evidence() {
        let sink = Recorder::default();
        let key = "fr-test-term-1";
        let target = pty(key);
        let first = record_and_announce(
            &sink,
            &target,
            provider(),
            Some("/acct".into()),
            &grid("usage limit reached"),
        )
        .unwrap();
        assert_eq!(first.kind, FailureKind::QuotaExhausted);
        assert_eq!(first.account.as_deref(), Some("/acct"));
        let again = record_and_announce(
            &sink,
            &target,
            provider(),
            None,
            &grid("usage limit reached"),
        )
        .unwrap();
        assert_eq!(again.id, first.id, "a repeat keeps the row's id");
        assert_eq!(active(key).len(), 1);
        assert_eq!(
            sink.take(),
            vec![
                (FailureKind::QuotaExhausted, true),
                (FailureKind::QuotaExhausted, true)
            ]
        );

        // A different kind stacks beside it.
        record_and_announce(
            &sink,
            &target,
            provider(),
            None,
            &FailureSignal::HandshakeTimeout,
        )
        .unwrap();
        assert_eq!(active(key).len(), 2);
        sink.take();

        clear_on_evidence_with(&sink, key, Evidence::HandshakeVerified);
        assert_eq!(sink.take(), vec![(FailureKind::ResumeFailed, false)]);
        assert_eq!(active(key).len(), 1);

        // The probe confirms: re-worded, re-announced, still active.
        confirm(&sink, key, FailureKind::QuotaExhausted);
        let confirmed = active(key);
        assert_eq!(
            confirmed[0].evidence.confidence,
            FailureConfidence::Confirmed
        );
        assert_eq!(confirmed[0].title, "Usage quota exhausted");
        assert_eq!(sink.take(), vec![(FailureKind::QuotaExhausted, true)]);

        clear_on_evidence_with(&sink, key, Evidence::SessionReplaced);
        assert!(active(key).is_empty());
        assert_eq!(sink.take(), vec![(FailureKind::QuotaExhausted, false)]);
    }

    /// U2: a replacement pane does not clear the failure it took over when it
    /// SPAWNS — the failure moves to it and waits. Only that pane's session
    /// confirming (its `SessionStart` hook) clears it; a confirmation on a
    /// pane that is no replacement clears nothing.
    #[test]
    fn a_replacement_clears_the_failure_only_once_its_session_confirms() {
        let sink = Recorder::default();
        let old = "fr-test-u2-old";
        let new = "fr-test-u2-new";
        let f = record_and_announce(
            &sink,
            &pty(old),
            provider(),
            None,
            &FailureSignal::Exit { code: Some(1) },
        )
        .unwrap();
        sink.take();

        hand_over(&sink, old, new);
        assert!(active(old).is_empty());
        let moved = active(new);
        assert_eq!(moved.len(), 1, "still active after the spawn");
        assert_eq!(moved[0].id, f.id);
        assert_eq!(
            sink.take(),
            vec![
                (FailureKind::ProcessExited, false),
                (FailureKind::ProcessExited, true)
            ]
        );

        // A failure observed on the new pane itself is not the replacement's
        // to clear.
        record_and_announce(
            &sink,
            &pty(new),
            provider(),
            None,
            &grid("usage limit reached"),
        )
        .unwrap();
        sink.take();
        on_pty_session_confirmed_with(&sink, new);
        assert_eq!(sink.take(), vec![(FailureKind::ProcessExited, false)]);
        assert_eq!(
            active(new).iter().map(|f| f.kind).collect::<Vec<_>>(),
            vec![FailureKind::QuotaExhausted]
        );

        // A pane that is no replacement keeps its failures on a confirm.
        on_pty_session_confirmed_with(&sink, new);
        assert_eq!(active(new).len(), 1);
        remove_where(new, |_| true);
    }

    /// A replacement whose SessionStart confirmed BEFORE the hand-over (the
    /// spawn returned after the CLI was up) clears the failures it takes over
    /// at once — no second confirm is coming to clear them.
    #[test]
    fn a_replacement_confirmed_before_the_hand_over_clears_at_once() {
        let sink = Recorder::default();
        let old = "fr-test-early-old";
        let new = "fr-test-early-new";
        record_and_announce(
            &sink,
            &pty(old),
            provider(),
            None,
            &FailureSignal::Exit { code: Some(1) },
        )
        .unwrap();
        sink.take();

        on_pty_session_confirmed_with(&sink, new); // early: nothing there yet
        assert!(sink.take().is_empty());
        hand_over(&sink, old, new);
        assert!(active(old).is_empty());
        assert!(
            active(new).is_empty(),
            "not left awaiting a confirm that came already"
        );
        assert_eq!(
            sink.take(),
            vec![
                (FailureKind::ProcessExited, false),
                (FailureKind::ProcessExited, true),
                (FailureKind::ProcessExited, false)
            ]
        );
    }

    /// PTY lane: a backoff-then-retry failure says the CLI retries and the
    /// account is kept — never that the runner waits or retries, since
    /// `Plan::PtyHoldAccount` does nothing. A migration settings rule out is
    /// declined (manual) at decision time.
    #[test]
    fn pty_plans_are_worded_and_declined_up_front() {
        let f = classify_for(
            &FailureSignal::Stderr("API error (529): overloaded".into()),
            provider(),
            qontinui_runner_lib::cli_profile::profile_for(provider()),
        )
        .unwrap();
        assert_eq!(f.recovery_policy, RecoveryPolicy::BackoffThenRetry);
        let now = Instant::now();
        let plan = plan_for_with(&pty("fr-test-hold"), &f, now, &|| Ok(()));
        assert!(matches!(plan, Plan::PtyHoldAccount));
        let details = decided_failure(f, &plan).details.unwrap();
        assert!(
            details.contains("The CLI retries on its own; the account is kept."),
            "{details}"
        );
        assert!(!details.contains("The runner waits"), "{details}");

        let mut q = classify_for(
            &grid("usage limit reached"),
            provider(),
            qontinui_runner_lib::cli_profile::profile_for(provider()),
        )
        .unwrap();
        q.recovery_policy = RecoveryPolicy::MigrateAccount;
        let plan = plan_for_with(&pty("fr-test-mig"), &q, now, &|| {
            Err("fewer than two accounts")
        });
        assert!(matches!(&plan, Plan::Declined(why) if why == "fewer than two accounts"));
        let manual = decided_failure(q.clone(), &plan);
        assert_eq!(manual.recovery_policy, RecoveryPolicy::Never);
        assert!(matches!(
            plan_for_with(&pty("fr-test-mig"), &q, now, &|| Ok(())),
            Plan::PtyMigrate
        ));
        assert_eq!(
            crate::terminal::account_migration::migration_precondition(false, false, 3),
            Err("auto-migration disabled")
        );
        assert_eq!(
            crate::terminal::account_migration::migration_precondition(true, false, 1),
            Err("fewer than two accounts")
        );
        assert_eq!(
            crate::terminal::account_migration::migration_precondition(true, false, 2),
            Ok(())
        );
        // The reset-continue needs neither auto-migration nor a second
        // account, so with it on the hint path must always get to run.
        assert_eq!(
            crate::terminal::account_migration::migration_precondition(false, true, 1),
            Ok(())
        );
    }

    /// Every way the usage-limit path can end leaves the pane's failure
    /// saying what is true next: gone, parked until the reset, or manual.
    #[test]
    fn a_usage_limit_outcome_settles_the_recorded_failure() {
        use crate::terminal::account_migration::HintOutcome;
        let key = "fr-test-hint-outcome";
        let settle = |outcome: HintOutcome| {
            remove_where(key, |_| true);
            record_only(key, Lane::Pty, provider(), &grid("usage limit reached")).unwrap();
            settle_usage_limit_hint(&Recorder::default(), key, outcome);
            active(key).pop().map(|f| f.recovery_policy)
        };
        assert_eq!(settle(HintOutcome::NotConfirmed), None);
        assert_eq!(settle(HintOutcome::Continued), None);
        assert_eq!(
            settle(HintOutcome::Parked),
            Some(RecoveryPolicy::WaitUntilReset)
        );
        assert_eq!(
            settle(HintOutcome::HandledElsewhere),
            Some(RecoveryPolicy::MigrateAccount)
        );
        for manual in [
            HintOutcome::Confirmed { migrated_to: None },
            HintOutcome::NotApplicable("why"),
        ] {
            assert_eq!(settle(manual), Some(RecoveryPolicy::Never));
        }
        remove_where(key, |_| true);
    }

    /// A signal that reports no failure records and announces nothing.
    #[test]
    fn a_non_failure_records_nothing() {
        let sink = Recorder::default();
        let key = "fr-test-term-2";
        assert!(record_and_announce(
            &sink,
            &pty(key),
            provider(),
            None,
            &FailureSignal::Exit { code: Some(0) }
        )
        .is_none());
        assert!(active(key).is_empty());
        assert!(sink.take().is_empty());
    }

    /// Dismissal and dead-session pruning remove, and only for their lane
    /// and key.
    #[test]
    fn dismiss_and_prune() {
        let sink = Recorder::default();
        let live_key = "fr-prune-live".to_string();
        let dead_key = "fr-prune-dead".to_string();
        let structured_key = "fr-prune-structured".to_string();
        let dead_structured_key = "fr-prune-structured-gone".to_string();
        let f = record_and_announce(
            &sink,
            &pty(&live_key),
            provider(),
            None,
            &FailureSignal::HandshakeTimeout,
        )
        .unwrap();
        record_and_announce(
            &sink,
            &pty(&dead_key),
            provider(),
            None,
            &FailureSignal::HandshakeTimeout,
        )
        .unwrap();
        for key in [&structured_key, &dead_structured_key] {
            record_and_announce(
                &sink,
                &structured(key, Counting::new()),
                provider(),
                None,
                &FailureSignal::Stderr("API error (529): overloaded".into()),
            )
            .unwrap();
        }

        let live: HashSet<&String> = [&live_key].into_iter().collect();
        prune_dead(Lane::Pty, &live, |k| k.starts_with("fr-prune-"));
        assert!(
            active(&dead_key).is_empty(),
            "a closed terminal's failures go with it"
        );
        assert_eq!(active(&live_key).len(), 1);
        assert_eq!(
            active(&structured_key).len(),
            1,
            "structured keys are not terminals"
        );

        // A structured session the SessionManager no longer holds.
        let live: HashSet<&String> = [&structured_key].into_iter().collect();
        prune_dead(Lane::Structured, &live, |k| k.starts_with("fr-prune-"));
        assert!(active(&dead_structured_key).is_empty());
        assert_eq!(active(&structured_key).len(), 1);
        assert_eq!(active(&live_key).len(), 1, "terminals are not sessions");

        assert!(!dismiss(&live_key, "not-an-id"));
        assert!(dismiss(&live_key, &f.id));
        assert!(active(&live_key).is_empty());
        remove_where(&structured_key, |_| true);
    }

    /// C1: a PTY exit is an AI session's failure only when the exiting
    /// process was an AI CLI AND a CONFIRMED session of that provider is open
    /// on the pane. The spawn-time provisional row every pane gets — a plain
    /// shell's included — never is, so a shell's `exit 1` resumes nothing.
    #[test]
    fn a_pty_exit_needs_an_ai_child_and_a_confirmed_session() {
        use crate::session::session_lifecycle_store::SessionLifecycleStore;
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let claude = qontinui_runner_lib::cli_profile::claude::ID;
        let open = |id: &str, term: &str| {
            crate::commands::terminal::record_pinned_session_open(
                &store,
                id.to_string(),
                term.to_string(),
                Some("/acct".to_string()),
                "/w".to_string(),
                "t".to_string(),
                "default".to_string(),
                0,
                claude.to_string(),
                None,
            )
        };

        // The identity seam's provisional row on a plain shell pane.
        open("minted-uuid", "shell-pane");
        assert!(
            pty_exit_session(&store, "shell-pane", Some(claude)).is_none(),
            "an unconfirmed spawn-time row is not a session"
        );
        assert!(pty_exit_session(&store, "shell-pane", None).is_none());

        // A real, confirmed claude session on a pane whose child is a shell
        // (`claude`, then its own `/exit`, then the shell's `exit 3`): the
        // PTY exit is the shell's.
        open("real-sess", "shell-with-claude");
        store.confirm_session("real-sess");
        assert!(
            pty_exit_session(&store, "shell-with-claude", None).is_none(),
            "a shell's exit is not the AI session's"
        );

        // A direct-exec claude whose session is confirmed: its exit is.
        open("direct-sess", "direct-pane");
        store.confirm_session("direct-sess");
        assert_eq!(
            pty_exit_session(&store, "direct-pane", Some(claude)).map(|r| r.claude_session_id),
            Some("direct-sess".to_string())
        );
        // ...but not when the confirmed session is another CLI's.
        assert!(pty_exit_session(
            &store,
            "direct-pane",
            Some(qontinui_runner_lib::cli_profile::codex::ID)
        )
        .is_none());
    }

    /// U1: a respawned `--resume` that fails — its screen shows the profile's
    /// resume-failure marker, or it exits within seconds — is `resume_failed`
    /// (never retried), not `process_exited` (resumed again, up to the cap).
    #[test]
    fn a_failed_resume_exit_is_resume_failed_not_a_crash_to_resume() {
        let profile = qontinui_runner_lib::cli_profile::profile_for(provider()).unwrap();
        let exit = |resumed: bool, lifetime: u64, screen: &'static str, code: i32| PtyExit {
            code: Some(code),
            provider: Some(provider()),
            resumed,
            lifetime: Duration::from_secs(lifetime),
            screen,
        };
        let kind_of = |e: &PtyExit<'_>| {
            classify(&pty_exit_signal(Some(profile), e), profile)
                .map(|f| (f.kind, f.recovery_policy))
        };

        let marker =
            "No conversation found with session ID: 0b7e2a3c-1d4f-4a5b-9c8d-7e6f5a4b3c2d\n$ ";
        // The marker on screen, however long it ran.
        assert_eq!(
            kind_of(&exit(true, 300, marker, 1)),
            Some((FailureKind::ResumeFailed, RecoveryPolicy::Never))
        );
        // No marker, but gone within seconds.
        assert_eq!(
            kind_of(&exit(true, 2, "", 1)),
            Some((FailureKind::ResumeFailed, RecoveryPolicy::Never))
        );
        // A resumed session that ran a while and then crashed is a crash.
        assert_eq!(
            kind_of(&exit(true, 300, "", 1)),
            Some((FailureKind::ProcessExited, RecoveryPolicy::ResumeSameId))
        );
        // A fresh launch is never a failed resume, marker or not.
        assert_eq!(
            kind_of(&exit(false, 2, marker, 1)),
            Some((FailureKind::ProcessExited, RecoveryPolicy::ResumeSameId))
        );
        // A clean exit (an operator's own `/exit`) is no failure at all.
        assert_eq!(kind_of(&exit(true, 2, marker, 0)), None);
        // The marker in the scrollback ABOVE the last rows — a long resumed
        // session that quoted it, then crashed — is a crash, not a failed
        // resume that is never retried.
        let quoted: &'static str = Box::leak(
            format!(
                "{marker}\n{}",
                (0..RESUME_MARKER_ROWS)
                    .map(|i| format!("later output {i}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
            .into_boxed_str(),
        );
        assert_eq!(
            kind_of(&exit(true, 300, quoted, 1)),
            Some((FailureKind::ProcessExited, RecoveryPolicy::ResumeSameId))
        );
    }

    /// C2: the PTY resume relaunches the Claude CLI, so it refuses any other
    /// provider's record (and an id unsafe on a command line) instead of
    /// typing `claude --resume <codex id>`.
    #[test]
    fn in_place_resume_refuses_a_session_it_cannot_relaunch() {
        use crate::session::session_lifecycle_store::SessionLifecycleStore;
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let record = |id: &str, provider: &str| {
            crate::commands::terminal::record_pinned_session_open(
                &store,
                id.to_string(),
                format!("term-{id}"),
                Some("/acct".to_string()),
                "/w".to_string(),
                "t".to_string(),
                "default".to_string(),
                0,
                provider.to_string(),
                None,
            );
            store.get(id).unwrap()
        };
        let claude = record(
            "0b7e2a3c-1d4f-4a5b-9c8d-7e6f5a4b3c2d",
            qontinui_runner_lib::cli_profile::claude::ID,
        );
        assert_eq!(resume_in_place_supported(&claude), Ok(()));
        let codex = record(
            "01a0ef49-1234-7abc-8def-0123456789ab",
            qontinui_runner_lib::cli_profile::codex::ID,
        );
        let why = resume_in_place_supported(&codex).unwrap_err();
        assert!(why.contains("codex"), "{why}");
        let mut unsafe_id = claude.clone();
        unsafe_id.claude_session_id = "x;rm -rf ~".to_string();
        assert!(resume_in_place_supported(&unsafe_id).is_err());

        // And the decision says so up front: a codex exit is never planned
        // as a resume, even under a policy that asks for one.
        let mut f = classify(
            &FailureSignal::Exit { code: Some(1) },
            qontinui_runner_lib::cli_profile::profile_for(
                qontinui_runner_lib::cli_profile::claude::ID,
            )
            .unwrap(),
        )
        .unwrap();
        f.recovery_policy = RecoveryPolicy::ResumeSameId;
        let target = RecoveryTarget::Pty {
            terminal_id: "term-codex".into(),
            record: Some(Box::new(codex)),
        };
        assert!(matches!(
            plan_for(&target, &f, Instant::now()),
            Plan::Declined(why) if why.contains("codex")
        ));
    }

    /// A session another mover holds is still planned — the resume waits for
    /// that mover — so its crash is never dropped. A crashed gate continuation
    /// is resumed like any pane, unless its gate belongs to someone else.
    #[test]
    fn a_crash_resume_stands_down_for_another_owner_of_the_session() {
        use crate::session::session_lifecycle_store::SessionLifecycleStore;
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let sid = uuid::Uuid::new_v4().to_string();
        let term = format!("term-{sid}");
        crate::commands::terminal::record_pinned_session_open(
            &store,
            sid.clone(),
            term.clone(),
            Some("/acct".to_string()),
            "/w".to_string(),
            "t".to_string(),
            "default".to_string(),
            0,
            qontinui_runner_lib::cli_profile::claude::ID.to_string(),
            None,
        );
        let record = store.get(&sid).unwrap();
        let f = classify(
            &FailureSignal::Exit { code: Some(1) },
            qontinui_runner_lib::cli_profile::profile_for(
                qontinui_runner_lib::cli_profile::claude::ID,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(f.recovery_policy, RecoveryPolicy::ResumeSameId);
        let target = RecoveryTarget::Pty {
            terminal_id: term.clone(),
            record: Some(Box::new(record)),
        };
        let now = Instant::now();

        let _registry = crate::agent_runtime::CONTINUATION_REGISTRY_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let claim =
            super::super::in_flight::SessionInFlight::claim(&sid, "account-migration").unwrap();
        assert!(matches!(plan_for(&target, &f, now), Plan::PtyResume { .. }));
        drop(claim);

        let bound_here = |boot_ms: i64| {
            let mut r = store.get(&sid).unwrap();
            r.gate_id = Some(uuid::Uuid::new_v4().to_string());
            r.gate_bound_boot_ms = Some(boot_ms);
            r
        };
        let this_boot = crate::session::tracking_health::primary_boot_unix_millis_or_init();
        let here = bound_here(this_boot);
        crate::agent_runtime::register_restored_continuation(
            term.clone(),
            uuid::Uuid::new_v4(),
            None,
        );
        assert_eq!(continuation_not_to_resume(&term, &here, Some(1)), None);
        assert_eq!(continuation_not_to_resume(&term, &here, None), None);
        assert_eq!(
            continuation_not_to_resume(&term, &here, Some(130)),
            Some(CONTINUATION_ENDED_ON_PURPOSE)
        );
        assert!(
            crate::agent_runtime::hosts_live_continuation(&term),
            "a declined one stays registered for its exit hook"
        );
        assert!(matches!(plan_for(&target, &f, now), Plan::PtyResume { .. }));
        crate::agent_runtime::deregister_continuation_for_test(&term);

        // This process bound the gate and no longer registers the pane: the
        // dispatch or the move that holds it answers.
        let unregistered = RecoveryTarget::Pty {
            terminal_id: term.clone(),
            record: Some(Box::new(here)),
        };
        assert!(matches!(
            plan_for(&unregistered, &f, now),
            Plan::Declined(why) if why.contains("the move that holds it")
        ));
        // An earlier process's binding is nobody's now.
        assert_eq!(
            continuation_not_to_resume(&term, &bound_here(this_boot - 1), Some(1)),
            None
        );

        // One that had finished is not announced as coming back.
        store.set_finished(&sid, true, None).unwrap();
        let finished = RecoveryTarget::Pty {
            terminal_id: term,
            record: store.get(&sid).map(Box::new),
        };
        assert!(matches!(
            plan_for(&finished, &f, now),
            Plan::Declined(why) if why == SESSION_HAD_FINISHED
        ));
    }

    /// The registration leaves the dead pane BEFORE the resume task runs at
    /// all: the exit hook, which comes next on the same thread, must find
    /// nothing. An ordinary pane has nothing to lift.
    #[test]
    fn a_continuation_is_lifted_before_its_resume_task_runs() {
        let _registry = crate::agent_runtime::CONTINUATION_REGISTRY_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let store = crate::session::session_lifecycle_store::SessionLifecycleStore::open(
            dir.path().join("s.json"),
        )
        .unwrap();
        let sid = uuid::Uuid::new_v4().to_string();
        let term = format!("term-{sid}");
        let record = open_claude_row(&store, &sid, &term);
        crate::agent_runtime::register_restored_continuation(
            term.clone(),
            uuid::Uuid::new_v4(),
            None,
        );
        assert!(crate::agent_runtime::hosts_live_continuation(&term));
        let mut unpolled = None;
        start_crash_resume(
            term.clone(),
            "f".into(),
            Box::new(record),
            true,
            |_, _| std::future::pending::<Result<(String, ()), String>>(),
            |task| unpolled = Some(task),
        );
        assert!(unpolled.is_some());
        assert!(!crate::agent_runtime::hosts_live_continuation(&term));
    }

    /// The resume gets the gate, and its result decides who is the
    /// continuation afterwards. One whose registration was taken since the plan
    /// is not resumed: it would run without its gate.
    #[test]
    fn a_resumes_result_settles_the_continuation() {
        let _amb = crate::test_env::isolated_ambient();
        let _registry = crate::agent_runtime::CONTINUATION_REGISTRY_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let store = crate::session::session_lifecycle_store::SessionLifecycleStore::open(
            dir.path().join("s.json"),
        )
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        let hosts = crate::agent_runtime::hosts_live_continuation;
        /// The session's hold: notes whether its pane was the continuation
        /// already when the hold ended.
        struct Hold(String, Arc<std::sync::Mutex<Option<bool>>>);
        impl Drop for Hold {
            fn drop(&mut self) {
                *self.1.lock().unwrap() =
                    Some(crate::agent_runtime::hosts_live_continuation(&self.0));
            }
        }
        let released = Arc::new(std::sync::Mutex::new(None));
        let run = |registered: bool, succeeds: bool| {
            let sid = uuid::Uuid::new_v4().to_string();
            let (term, new) = (format!("term-{sid}"), format!("new-{sid}"));
            let record = Box::new(open_claude_row(&store, &sid, &term));
            let gate = uuid::Uuid::new_v4();
            if registered {
                crate::agent_runtime::register_restored_continuation(
                    term.clone(),
                    gate,
                    Some(uuid::Uuid::new_v4()),
                );
            }
            let result = if succeeds {
                Ok((new.clone(), Hold(new.clone(), Arc::clone(&released))))
            } else {
                Err("no".to_string())
            };
            let (mut given, mut task) = (None, None::<ResumeTask>);
            start_crash_resume(
                term.clone(),
                "f".into(),
                record,
                true,
                |_, id| {
                    given = id.map(|i| i.gate_id);
                    std::future::ready(result)
                },
                |t| task = Some(t),
            );
            if let Some(task) = task {
                rt.block_on(task);
            }
            assert!(!hosts(&term));
            (given == Some(gate), new)
        };

        let (given, new) = run(true, true);
        assert!(given, "the resumed pane is spawned with the gate");
        assert!(hosts(&new), "the new pane is the continuation");
        assert_eq!(*released.lock().unwrap(), Some(true));
        crate::agent_runtime::deregister_continuation_for_test(&new);

        let (given, new) = run(true, false);
        assert!(given && !hosts(&new));

        let (given, new) = run(false, true);
        assert!(!given && !hosts(&new), "not resumed without its gate");
    }

    /// Only a continuation is told to go on, and the text says who sent it and
    /// that the outcome is still owed.
    #[test]
    fn only_a_resumed_continuation_is_prompted() {
        let _registry = crate::agent_runtime::CONTINUATION_REGISTRY_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        assert_eq!(resumed_prompt(None), None);
        let term = format!("term-{}", uuid::Uuid::new_v4());
        let (gate, device) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        crate::agent_runtime::register_restored_continuation(term.clone(), gate, Some(device));
        let handoff = crate::agent_runtime::lift_for_crash_resume(&term, "s").unwrap();
        let text = resumed_prompt(Some(&handoff)).unwrap();
        assert!(text.contains("runner sent this message"), "{text}");
        assert!(text.contains("report its outcome"), "{text}");
        assert!(
            !text.contains('\n'),
            "one line: a newline would submit early"
        );
        let id = handoff.gate_identity().unwrap();
        assert_eq!((id.gate_id, id.consuming_device_id), (gate, device));
    }

    fn open_claude_row(
        store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
        sid: &str,
        term: &str,
    ) -> TerminalSessionRecord {
        crate::commands::terminal::record_pinned_session_open(
            store,
            sid.to_string(),
            term.to_string(),
            Some("/acct".to_string()),
            "/w".to_string(),
            "t".to_string(),
            "default".to_string(),
            0,
            qontinui_runner_lib::cli_profile::claude::ID.to_string(),
            None,
        );
        store.confirm_session(sid);
        store.get(sid).unwrap()
    }

    /// An exit inside a mover's proof is the mover's. One while the mover only
    /// still holds the session — a migration typing its follow-up — is a
    /// failure to report.
    #[test]
    fn an_exit_under_proof_is_its_movers() {
        use crate::session::session_lifecycle_store::SessionLifecycleStore;
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let sid = uuid::Uuid::new_v4().to_string();
        let record = open_claude_row(&store, &sid, "pane");

        let _claim =
            super::super::in_flight::SessionInFlight::claim(&sid, "account-migration").unwrap();
        store.hold_session_closes(&sid);
        assert!(exit_under_proof(&store, &record));
        store.release_session_hold(&sid);
        assert!(
            !exit_under_proof(&store, &record),
            "the claim outlives the proof and answers for nothing"
        );
    }

    /// An adopted pane's child is known by its command line: the AI CLI and
    /// whether it resumed, on both platforms' forms; a shell stays a shell.
    #[test]
    fn an_adopted_child_is_identified_by_its_command_line() {
        use session_lifecycle::Argv;
        let cli = |argv: Argv| PaneCli::from_argv(&argv_words(&argv));
        let sid = "0b7e2a3c-1d4f-4a5b-9c8d-7e6f5a4b3c2d";
        let resumed = cli(Argv::Line(format!(
            r#""C:\Program Files\claude\claude.exe" --resume {sid} "do \"it\" now""#
        )))
        .unwrap();
        assert_eq!(
            resumed.provider,
            qontinui_runner_lib::cli_profile::claude::ID
        );
        assert!(resumed.resumed);
        let fresh = cli(Argv::Elements(vec![
            "/home/u/.local/bin/claude".into(),
            "--resume is only prompt text".into(),
        ]))
        .unwrap();
        assert!(!fresh.resumed);
        assert_eq!(cli(Argv::Line("powershell.exe -NoLogo".into())), None);
        assert_eq!(
            argv_words(&Argv::Line(r#"a "b \"c\" d" "" e"#.into())),
            ["a", "b \"c\" d", "", "e"]
        );
        // A quoted path ending in an escaped backslash does not swallow what
        // follows it.
        let after_dir = cli(Argv::Line(format!(
            r#"claude.exe --add-dir "D:\my dir\\" --resume {sid}"#
        )))
        .unwrap();
        assert!(after_dir.resumed);
    }

    /// The proof watches the dead pane for as long as it runs: closed mid-proof
    /// it ends the proof at once, closed by the time the proof answers it is
    /// still filed, and a pane that stays listed changes nothing.
    #[tokio::test]
    async fn the_proof_ends_when_the_dead_pane_is_closed() {
        use crate::terminal::respawn_liveness::LivenessVerdict;
        use std::cell::Cell;
        let tick = Duration::from_millis(1);

        let (looks, closed) = (Cell::new(0), Cell::new(false));
        let verdict = proof_while_dead_pane_listed(
            std::future::pending(),
            || {
                looks.set(looks.get() + 1);
                looks.get() < 4
            },
            tick,
            || closed.set(true),
        )
        .await;
        assert_eq!(verdict, LivenessVerdict::Pending);
        assert!(closed.get());

        let (listed, closed) = (Cell::new(true), Cell::new(false));
        let proof = async {
            listed.set(false);
            LivenessVerdict::Alive
        };
        proof_while_dead_pane_listed(proof, || listed.get(), tick, || closed.set(true)).await;
        assert!(closed.get());

        let closed = Cell::new(false);
        let proof = std::future::ready(LivenessVerdict::Alive);
        let verdict = proof_while_dead_pane_listed(proof, || true, tick, || closed.set(true)).await;
        assert_eq!(verdict, LivenessVerdict::Alive);
        assert!(!closed.get());
    }

    /// The operator closing the DEAD pane's tab during the proof reaches the
    /// respawn as a user close of the pane under proof.
    #[test]
    fn a_dead_pane_closed_during_the_proof_ends_the_resume() {
        use crate::session::session_lifecycle_store::SessionLifecycleStore;
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let sid = uuid::Uuid::new_v4().to_string();
        let dead = open_claude_row(&store, &sid, "dead");
        store.hold_session_closes(&sid);
        open_claude_row(&store, &sid, "new");
        forward_close_of_dead_pane(&store, &dead, "new");
        assert!(store
            .peek_held_user_close(&sid, &["new".to_string()])
            .is_some());
    }

    /// What happened while a crash resume waited for its slot decides whether
    /// it still spawns.
    #[test]
    fn a_waiting_crash_resume_yields_to_the_operator() {
        use crate::session::session_lifecycle_store::{
            SessionLifecycleStore, CLOSE_REASON_EXPLICIT, CLOSE_REASON_PTY_EXIT,
        };
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let open = |term: &str| {
            crate::commands::terminal::record_pinned_session_open(
                &store,
                "sess".to_string(),
                term.to_string(),
                Some("/acct".to_string()),
                "/w".to_string(),
                "t".to_string(),
                "default".to_string(),
                0,
                qontinui_runner_lib::cli_profile::claude::ID.to_string(),
                None,
            )
        };
        open("dead");
        store.confirm_session("sess");
        let record = store.get("sess").unwrap();
        assert_eq!(resume_overtaken(&store, &record, true), None);
        store.record_close_checked("sess", Some("dead"), CLOSE_REASON_PTY_EXIT);
        assert_eq!(
            resume_overtaken(&store, &record, true),
            None,
            "the pane's own death does not cancel its resume"
        );
        // A session that had finished has nothing to come back for.
        store.set_finished("sess", true, None).unwrap();
        assert_eq!(
            resume_overtaken(&store, &record, true),
            Some("the session had finished")
        );
        store.set_finished("sess", false, None).unwrap();
        assert_eq!(resume_overtaken(&store, &record, true), None);
        // The operator closes the dead tab: the row's reason stays `pty-exit`.
        store.record_close_checked("sess", Some("dead"), CLOSE_REASON_EXPLICIT);
        assert_eq!(resume_overtaken(&store, &record, true), None);
        assert_eq!(
            resume_overtaken(&store, &record, false),
            Some("its pane was closed")
        );
        open("elsewhere");
        assert_eq!(
            resume_overtaken(&store, &record, true),
            Some("the session already runs in another pane")
        );
        store.record_close_checked("sess", Some("elsewhere"), CLOSE_REASON_EXPLICIT);
        assert_eq!(
            resume_overtaken(&store, &record, true),
            Some("the operator closed the session")
        );
    }

    /// The notice's wire shape: camelCase envelope around the schemas type.
    #[test]
    fn notice_wire_shape() {
        let profile = qontinui_runner_lib::cli_profile::profile_for(provider()).unwrap();
        let failure = classify(&FailureSignal::HandshakeTimeout, profile).unwrap();
        let v = serde_json::to_value(SessionFailureNotice {
            terminal_id: "t".into(),
            failure,
            active: true,
        })
        .unwrap();
        assert_eq!(v["terminalId"], "t");
        assert_eq!(v["active"], true);
        assert_eq!(v["failure"]["kind"], "resume_failed");
        assert_eq!(v["failure"]["evidence"]["confidence"], "hint");
        assert_eq!(v["failure"]["recoveryPolicy"], "never");
    }
}
