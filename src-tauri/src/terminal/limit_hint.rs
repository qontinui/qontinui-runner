//! The usage-limit hint's decision path, from the settings to the action
//! (plan
//! `2026-11-05-runner-terminal-pages-collide-crowd-and-overfill-and-limit-stalled-sessions-never-resume`,
//! Phase 2). [`run_hint`] is what
//! [`super::account_migration::handle_usage_limit_hint`] runs once it has the
//! session's record and account. It reads the transcript, picks and reads
//! the probe, decides ([`super::limit_reset::decide`]), and then skips, parks
//! or continues. A migration is handed back to the handler, which owns it.
//!
//! Every effect goes through [`HintEnv`], so a test drives the real path with
//! a fake env. That is how the wiring is pinned: the single-account continue,
//! the split kill switch, the finished-session skip and the park report.

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Mutex, PoisonError};

use crate::commands::ai_settings::AccountUsageInfo;

use super::limit_reset::{
    decide, hint_wanted, probe_source, roster_probe_needed, row_for, unknown_park_backoff_ms,
    HintInputs, LimitAction, ParkReason, ProbeSource, ProbeVerdict, SkipReason,
};
use super::limit_stop::{LimitStop, LimitStopRead};

/// What the hint path reads and does, for one session.
pub(crate) trait HintEnv {
    /// The three switches, as [`hint_switches`] reads them.
    fn switches(&self) -> HintSwitches;
    /// The session's lifecycle record has `finished_at` set.
    fn finished(&self) -> bool;
    /// How many Claude config dirs (accounts) are configured.
    fn config_dir_count(&self) -> usize;
    /// The session transcript's limit-stop read.
    fn read_stop(&self) -> impl Future<Output = LimitStopRead> + Send;
    /// The roster probe (every configured account; none below two).
    fn roster_probe(&self) -> impl Future<Output = Vec<AccountUsageInfo>> + Send;
    /// A probe of the session's own account.
    fn own_probe(&self) -> impl Future<Output = AccountUsageInfo> + Send;
    /// The cached exhaustion verdict for the session's account.
    fn known_exhausted(&self) -> bool;
    /// Whether one probe row reads exhausted.
    fn row_exhausted(&self, row: &AccountUsageInfo) -> bool;
    /// When the session last moved to another account.
    fn migrated_at(&self) -> Option<i64>;
    /// Count one more probe-unknown park of this stop; returns the count.
    fn note_unknown_park(&self, entry_uuid: &str) -> u32;
    /// A probe answered for this stop: restart its unknown-park backoff.
    fn clear_unknown_parks(&self, entry_uuid: &str);
    fn now_ms(&self) -> i64;
    /// Nothing to do: log why.
    fn skip(&self, why: SkipReason, read: &LimitStopRead);
    /// Park the session for its stop `entry_uuid` and report the park.
    fn park(&self, entry_uuid: &str, due_at_ms: i64, reason: ParkReason);
    /// The session no longer stops at a limit: drop its pane's pending park
    /// and reported reason, so a later stop's park is news again.
    fn forget_park(&self);
    /// Continue the session in place; how that ended.
    fn continue_stop(&self, stop: LimitStop) -> impl Future<Output = HintEnd> + Send;
}

/// What the hint path did with a hint it finished itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HintEnd {
    /// Nothing to do, and why.
    Skipped(SkipReason),
    /// Parked until its due time.
    Parked,
    /// Prompted in place, or already working.
    Continued,
    /// Another continue of the same session is running and settles the stop.
    HandledElsewhere,
    /// The continue is out of attempts.
    GaveUp,
}

/// How [`run_hint`] ended.
#[derive(Debug, Clone)]
pub(crate) enum HintFlow {
    /// Skipped, parked or continued: nothing left for the handler.
    Done(HintEnd),
    /// The handler's existing migration runs. `usage` is the roster probe it
    /// read (for the cooldown); `park_fallback` parks the stop `stop_uuid`
    /// (empty when the read was not a stop, which has no fallback) when the
    /// migration is refused or fails.
    Migrate {
        park_fallback: Option<i64>,
        stop_uuid: String,
        usage: Vec<AccountUsageInfo>,
    },
}

/// The switches the hint path reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HintSwitches {
    /// `claude_cli.auto_migrate_on_token_exhaustion`.
    pub auto_migrate: bool,
    /// `claude_cli.auto_continue_after_limit_reset`.
    pub auto_continue: bool,
    /// `claude_cli.auto_continue_after_migration`.
    pub continue_after_migration: bool,
}

/// The switches the hint path reads, from the Claude CLI settings.
pub(crate) fn hint_switches(cli: &crate::settings::ClaudeCliSettings) -> HintSwitches {
    HintSwitches {
        auto_migrate: cli.auto_migrate_on_token_exhaustion,
        auto_continue: cli.auto_continue_after_limit_reset,
        continue_after_migration: cli.auto_continue_after_migration,
    }
}

/// The hint path for a session whose record is open; `config_dir` is its
/// account.
pub(crate) async fn run_hint(env: &impl HintEnv, config_dir: &str) -> HintFlow {
    let HintSwitches {
        auto_migrate,
        auto_continue,
        continue_after_migration,
    } = env.switches();
    let no_stop = LimitStopRead::NotStopped;
    if !hint_wanted(auto_migrate, auto_continue) {
        env.skip(SkipReason::Disabled, &no_stop);
        return HintFlow::Done(HintEnd::Skipped(SkipReason::Disabled));
    }
    // Did the session STOP at a limit? The transcript says; the screen match
    // that brought the hint here is only a hint.
    let read = env.read_stop().await;
    if matches!(read, LimitStopRead::NotStopped) {
        env.forget_park();
    }
    let config_dir_count = env.config_dir_count();
    // CONFIRM with a fresh probe: conversation text can quote a limit, and a
    // resume repaint can re-render a historical one.
    let usage = if roster_probe_needed(&read, auto_migrate, config_dir_count) {
        env.roster_probe().await
    } else {
        Vec::new()
    };
    let roster_row = row_for(&usage, config_dir);
    let probe = match probe_source(
        roster_row.is_some(),
        &read,
        auto_continue,
        auto_migrate,
        config_dir_count,
    ) {
        ProbeSource::Roster => ProbeVerdict::from_row(roster_row, env.known_exhausted()),
        ProbeSource::OwnAccount => {
            let row = env.own_probe().await;
            ProbeVerdict::from_row(Some(&row), env.row_exhausted(&row))
        }
        ProbeSource::NoRow => ProbeVerdict::from_row(None, env.known_exhausted()),
    };
    if let (false, LimitStopRead::Stopped(stop)) = (probe.unknown, &read) {
        env.clear_unknown_parks(&stop.entry_uuid);
    }
    let now_ms = env.now_ms();
    let action = decide(&HintInputs {
        finished: env.finished(),
        read: read.clone(),
        probe,
        now_ms,
        auto_migrate,
        auto_continue,
        config_dir_count,
        migrated_at_ms: env.migrated_at(),
        continue_after_migration,
    });
    // Only a stop is ever parked, so a park always has its stop's uuid.
    let stop_uuid = match &read {
        LimitStopRead::Stopped(stop) => stop.entry_uuid.clone(),
        LimitStopRead::NotStopped | LimitStopRead::Unreadable(_) => String::new(),
    };
    match action {
        LimitAction::Skip(why) => {
            env.skip(why, &read);
            // A decided skip of a stop, or of a finished session, is final:
            // drop the pane's pending park, including a re-entry's retry
            // park, so it does not come back every hour. An unreadable
            // transcript is not a decision and keeps it; a read that is not a
            // stop dropped it above.
            if matches!(read, LimitStopRead::Stopped(_)) || why == SkipReason::Finished {
                env.forget_park();
            }
            HintFlow::Done(HintEnd::Skipped(why))
        }
        LimitAction::Park {
            due_at_ms,
            reason: ParkReason::ProbeUnknown,
        } => {
            // A probe that keeps failing is re-tried less and less often.
            let due_at_ms = match &read {
                LimitStopRead::Stopped(stop) => {
                    now_ms + unknown_park_backoff_ms(env.note_unknown_park(&stop.entry_uuid))
                }
                _ => due_at_ms,
            };
            env.park(&stop_uuid, due_at_ms, ParkReason::ProbeUnknown);
            HintFlow::Done(HintEnd::Parked)
        }
        LimitAction::Park { due_at_ms, reason } => {
            env.park(&stop_uuid, due_at_ms, reason);
            HintFlow::Done(HintEnd::Parked)
        }
        LimitAction::Continue(stop) => HintFlow::Done(env.continue_stop(stop).await),
        LimitAction::Migrate { park_fallback } => HintFlow::Migrate {
            park_fallback,
            stop_uuid,
            usage,
        },
    }
}

// ── One hint per session at a time ───────────────────────────────────────────

/// The sessions whose usage-limit hint is being handled right now.
static RUNNING_HINTS: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Held by [`super::account_migration::handle_usage_limit_hint`] for the whole
/// of one hint. A screen hint and a due park (or a first-sight stop at boot)
/// can reach one session together, and until one of them claims it as a mover
/// both would decide: an unknown probe would be counted twice, and the slower
/// one's refused migration would be told to the operator as "no account could
/// take the session over" while the first is moving it.
///
/// Its own registry, not the movers' ([`crate::session::in_flight`]): a hint
/// that only reads must not stop a respawn from starting.
#[derive(Debug)]
#[must_use = "dropping the guard lets the next hint run at once"]
pub(crate) struct RunningHint(String);

impl RunningHint {
    /// `None` when a hint of this session is already running.
    pub(crate) fn begin(claude_session_id: &str) -> Option<Self> {
        let mut running = RUNNING_HINTS.lock().unwrap_or_else(PoisonError::into_inner);
        running
            .get_or_insert_with(HashSet::new)
            .insert(claude_session_id.to_string())
            .then(|| Self(claude_session_id.to_string()))
    }
}

impl Drop for RunningHint {
    fn drop(&mut self) {
        let mut running = RUNNING_HINTS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(running) = running.as_mut() {
            running.remove(&self.0);
        }
    }
}

#[cfg(test)]
#[path = "limit_hint_tests.rs"]
mod tests;
