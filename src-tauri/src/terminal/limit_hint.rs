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

use std::future::Future;

use crate::commands::ai_settings::AccountUsageInfo;
use crate::crew::limit_event::CrewLease;

use super::limit_reset::{
    decide, hint_wanted, migrated_since, probe_source, roster_probe_needed, row_for,
    unknown_park_backoff_ms, HintInputs, LimitAction, ParkReason, ProbeSource, ProbeVerdict,
    SkipReason,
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
    /// Post this stop to coord, once, and say whether the session's crew lease
    /// decides it ([`crate::crew::limit_event`]).
    fn report_limit(&self, stop: &LimitStop) -> impl Future<Output = CrewLease> + Send;
    /// Coord's latest answer about this session's crew lease, for a read with
    /// no stop of this account's to ask about.
    fn known_crew_lease(&self) -> CrewLease;
    /// The roster probe (every configured account; none below two).
    fn roster_probe(&self) -> impl Future<Output = Vec<AccountUsageInfo>> + Send;
    /// A probe of the session's own account.
    fn own_probe(&self) -> impl Future<Output = AccountUsageInfo> + Send;
    /// The cached exhaustion verdict for the session's account.
    fn known_exhausted(&self) -> bool;
    /// Whether one probe row reads exhausted.
    fn row_exhausted(&self, row: &AccountUsageInfo) -> bool;
    /// When the session last moved to another account, in this process.
    fn migrated_at(&self) -> Option<i64>;
    /// Count one more probe-unknown park of this stop; returns the count.
    fn note_unknown_park(&self, entry_uuid: &str) -> u32;
    /// A probe answered for this stop: restart its unknown-park backoff.
    fn clear_unknown_parks(&self, entry_uuid: &str);
    fn now_ms(&self) -> i64;
    /// Nothing to do: log why.
    fn skip(&self, why: SkipReason, read: &LimitStopRead);
    /// Park the session and report the park.
    fn park(&self, due_at_ms: i64, reason: ParkReason);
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
    /// read (for the cooldown); `park_fallback` parks a stop the cap or the
    /// target pick refuses.
    Migrate {
        park_fallback: Option<i64>,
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
    // Coord hears of the stop before anything is decided about it. A stop a
    // migration carried here was hit on the OLD account, so it is not this
    // account's to report. (Migration times are kept in memory only,
    // and a respawn records none; `report_pane_stop` checks the transcripts
    // for a move this time does not know of.)
    let migrated_at = env.migrated_at();
    let crew_lease = match &read {
        LimitStopRead::Stopped(stop) if migrated_since(stop, migrated_at).is_none() => {
            env.report_limit(stop).await
        }
        // Nothing to ask about: a stop carried here, one that could not be
        // read, or none. A session that held a lease is still not moved.
        _ => env.known_crew_lease(),
    };
    let config_dir_count = env.config_dir_count();
    // CONFIRM with a fresh probe: conversation text can quote a limit, and a
    // resume repaint can re-render a historical one.
    let usage = if roster_probe_needed(&read, auto_migrate, config_dir_count) {
        env.roster_probe().await
    } else {
        Vec::new()
    };
    let roster_row = row_for(&usage, config_dir);
    let probe = match probe_source(roster_row.is_some(), &read, auto_continue) {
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
        migrated_at_ms: migrated_at,
        continue_after_migration,
    });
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
            env.park(due_at_ms, ParkReason::ProbeUnknown);
            HintFlow::Done(HintEnd::Parked)
        }
        LimitAction::Park { due_at_ms, reason } => {
            env.park(due_at_ms, reason);
            HintFlow::Done(HintEnd::Parked)
        }
        // Coord re-opens a crew task elsewhere, so a session that held one is
        // never moved: it waits for its own account's reset. Telling it then
        // that its task is gone is the yield marker's job (the plan's crew
        // `yield_marker`), which must land before coord can answer `true`.
        LimitAction::Migrate {
            park_fallback: Some(due_at_ms),
        } if crew_lease == CrewLease::Held => {
            env.park(due_at_ms, ParkReason::CrewLease);
            HintFlow::Done(HintEnd::Parked)
        }
        // The same session with no stop read: there is no reset to wait for. A
        // transcript that could not be read keeps its pending park, which
        // brings the session back; a session that has taken a turn since comes
        // back with its next stop.
        LimitAction::Migrate {
            park_fallback: None,
        } if crew_lease == CrewLease::Held => {
            env.skip(SkipReason::CrewLeaseHeld, &read);
            HintFlow::Done(HintEnd::Skipped(SkipReason::CrewLeaseHeld))
        }
        LimitAction::Continue(stop) => HintFlow::Done(env.continue_stop(stop).await),
        LimitAction::Migrate { park_fallback } => HintFlow::Migrate {
            park_fallback,
            usage,
        },
    }
}

#[cfg(test)]
#[path = "limit_hint_tests.rs"]
mod tests;
