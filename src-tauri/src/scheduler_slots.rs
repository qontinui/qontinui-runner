//! Which waiting slot a start of the scheduler must leave alone, and which
//! slot a late run stands for.
//!
//! Plan `2026-12-25-a-scheduled-slot-that-never-ran-leaves-no-record`, D1.
//! A routine whose slot has passed without a start is *waiting*: held by a
//! drain, queued for a seat, or parked on its conditions. Until this module, a
//! runner start recomputed every `next_run`, which moved a waiting routine to
//! its next slot (a day later for a daily one), and the reconciler could not
//! find the slot again while the drain still stood.
//!
//! # The rule
//!
//! At a start, an enabled `run_once` routine whose schedule declares slots
//! (`Cron`, `Interval` or `Once`), whose stored `next_run` has passed, and
//! whose history holds no row with a `started_at` at or after that instant,
//! keeps its `next_run`. The reconciler returns for it before it does anything
//! else. The ordinary pass then starts it in its turn, under the seat limit
//! and the drain gate.
//!
//! The test is "no row", not "no successful row": a run that was killed,
//! failed or was refused left a row, and today's behaviour stays for it. (The
//! row is written once the launch has returned, and for a config-file workflow
//! or a watcher only at its end. A runner that dies before that leaves none,
//! and the slot is started again.) A
//! history that cannot be read keeps today's behaviour too, because keeping
//! the slot on a guess could start a finished run twice. So does a routine
//! whose own time zone is unusable: it must not run until that is corrected
//! (`scheduler::compute_task_next_run`).

use crate::database::pg::PgDb;
use crate::scheduler::{CatchUpPolicy, ScheduleExpression, ScheduleZone, ScheduledTask};
use crate::scheduler_service::{iter_slots_in_window, CatchUpContext, SchedulerService};
use chrono::{DateTime, Duration, Utc};
use tracing::warn;

/// What a start (and the reconciler) does with a routine's stored `next_run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SlotAtStart {
    /// The slot is waiting and nothing has run for it: leave `next_run` alone.
    Keep,
    /// The rule does not cover it: today's behaviour.
    Recompute,
    /// The rule would cover it, but whether a run has begun for the slot is
    /// UNKNOWN: today's behaviour, and the caller logs why.
    HistoryUnreadable(String),
}

fn parse_instant(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// The stored `next_run` of a routine the rule can cover, whatever its history
/// says and whether or not the instant has passed.
fn pending_slot(task: &ScheduledTask) -> Option<DateTime<Utc>> {
    if !task.enabled
        || task.catch_up_policy != CatchUpPolicy::RunOnce
        || matches!(task.schedule, ScheduleExpression::Condition(_))
    {
        return None;
    }
    task.next_run.as_deref().and_then(parse_instant)
}

/// The rule of D1 over the task row, the `started_at` of its newest history
/// row (`Ok(None)`: it has none; `Err`: the read failed) and the clock. Pure.
pub(crate) fn slot_at_start(
    task: &ScheduledTask,
    newest_started_at: Result<Option<&str>, &str>,
    now: DateTime<Utc>,
) -> SlotAtStart {
    let Some(slot) = pending_slot(task).filter(|slot| *slot <= now) else {
        return SlotAtStart::Recompute;
    };
    match newest_started_at {
        Err(e) => SlotAtStart::HistoryUnreadable(e.to_string()),
        Ok(None) => SlotAtStart::Keep,
        Ok(Some(started)) => match parse_instant(started) {
            Some(started) if started >= slot => SlotAtStart::Recompute,
            Some(_) => SlotAtStart::Keep,
            None => SlotAtStart::HistoryUnreadable(format!(
                "started_at '{started}' of its newest row is not RFC 3339"
            )),
        },
    }
}

/// The slot a late run stands for: the LATEST instant of the schedule in the
/// closed span from the waiting `next_run` to `now`, or `next_run` itself where
/// the schedule has no other instant in the span. For an `Interval` it is
/// `now`: the reconciler counts its slots on from the last success, so an
/// earlier stamp would bring the next one, and a second run, that much closer.
///
/// `None` unless the routine is `run_once` and its `next_run` is earlier than
/// `service_started`: only a slot that waited across a start of this process's
/// scheduler is a catch-up. Pure.
pub(crate) fn late_run_slot(
    task: &ScheduledTask,
    service_started: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    zone: ScheduleZone,
) -> Option<DateTime<Utc>> {
    let waiting = pending_slot(task).filter(|slot| Some(*slot) < service_started)?;
    if matches!(task.schedule, ScheduleExpression::Interval(_)) {
        return Some(now);
    }
    // Look back from `now` in widening windows, so the latest slot of a dense
    // cron is found without walking every slot of a long outage. (A window
    // lists at most 100,000 slots; only a cron that dense which also stopped
    // firing before `now` can get an earlier slot than its last.)
    let mut width = Duration::hours(1);
    loop {
        let from = (now - width).max(waiting);
        // The window excludes `from`; `waiting` itself is the fallback below.
        if let Some(latest) = iter_slots_in_window(&task.schedule, from, now, zone).last() {
            return Some(*latest);
        }
        if from == waiting {
            return Some(waiting);
        }
        width = width * 4;
    }
}

impl SchedulerService {
    /// Whether the slot `task` waits on must be left where it is (see the
    /// module docs). Reads the newest history row only for a routine the rule
    /// can cover; an unreadable history is logged and answers `false`.
    pub(crate) async fn keeps_waiting_slot(
        &self,
        pg: &PgDb,
        task: &ScheduledTask,
        now: DateTime<Utc>,
    ) -> bool {
        if pending_slot(task).is_none_or(|slot| slot > now)
            || ScheduleZone::for_task(task.timezone.as_deref(), ScheduleZone::Utc).is_err()
        {
            return false;
        }
        let newest = pg
            .get_execution_history(&task.id, 1)
            .await
            .map(|rows| rows.into_iter().next().map(|row| row.started_at));
        let verdict = slot_at_start(
            task,
            newest
                .as_ref()
                .map(|s| s.as_deref())
                .map_err(|e| e.as_str()),
            now,
        );
        if let SlotAtStart::HistoryUnreadable(e) = &verdict {
            warn!(
                "Scheduler: task '{}' (id={}) waits on its slot {} but its history could not be \
                 read ({e}); the slot is not kept",
                task.name,
                task.id,
                task.next_run.as_deref().unwrap_or("unset")
            );
        }
        verdict == SlotAtStart::Keep
    }

    /// The catch-up context of a run that a pass is about to start, when the
    /// slot it serves waited across a start of this scheduler; `None` for
    /// every other run.
    pub(crate) async fn late_run_context(&self, task: &ScheduledTask) -> Option<CatchUpContext> {
        let started = self.service_started_at();
        // Cheap check first: the zone is a settings read.
        pending_slot(task).filter(|slot| Some(*slot) < started)?;
        let zone = self.schedule_zone().await;
        let zone = ScheduleZone::for_task(task.timezone.as_deref(), zone).ok()?;
        let scheduled_for = late_run_slot(task, started, Utc::now(), zone)?;
        Some(CatchUpContext { scheduled_for })
    }
}
