//! A session reports finished (D2). It is still in its turn then, knows what it
//! did, and can put right what is open; later nobody is there to do it. So the
//! runner looks before the report counts: at what still runs or is armed, at
//! work that exists only here, at the session's pull requests, its question to
//! the operator and its messages. The report is then taken, refused with what is
//! open, or recorded as waiting for the operator.
//!
//! Only what was positively read refuses, at most twice for the same thing, and
//! only while the session is in a turn. A refused report that nobody repeats is
//! taken when that turn has ended.

use std::collections::HashMap;
use std::path::PathBuf;
use std::slice::from_ref;
use std::time::Duration;

use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use serde::Serialize;
use session_lifecycle::closing::finish::Answer;
use session_lifecycle::closing::{Ms, Read};
use tauri::AppHandle;
use tokio::time::{timeout_at, Instant};
use tracing::{info, warn};

use super::activity::Activity;
use super::coord::{self, SessionRow};
use super::facts::{AtWork, Round};
use super::open_things::{self, Readings, Thing};
use super::reports::{Next, Refused, Report, Since};
use super::tabs::Tab;
use super::{ci, pass, state, trees, Here};
use crate::session::finish_net_retire::{retire_before_finish, CoordNetRetirer, DOOR_BUDGET};

/// How long the whole look may take. What is not read by then is noted, and
/// refuses nothing.
const LIMIT: Duration = Duration::from_secs(10);
/// How much of that the session's own trees may take. The shared checkouts are
/// looked at after them.
const OWN_TREES: Duration = Duration::from_secs(7);

/// What becomes of a report.
pub(crate) enum Answered {
    /// The session is not one of this runner's, or the runner is still starting.
    NotJudged,
    Taken,
    /// It is not finished. This is what the session is told.
    Refused(Told),
    /// It waits for the operator, and whoever asked is to tell coord so.
    WaitsForTheOperator(Told),
}

pub(crate) struct Told {
    pub text: String,
    pub open: Vec<Thing>,
}

/// The session `id` reports finished.
pub(crate) async fn on_report(app: &AppHandle, id: &str, reason: Option<&str>) -> Answered {
    let Ok((here, tab)) = hosted(app, id).await else {
        return Answered::NotJudged;
    };
    let Some(seen) = look(&here, &tab).await else {
        return Answered::NotJudged;
    };
    let id = tab.claude_session_id();
    let report = Report {
        at: seen.now,
        reason,
        in_a_turn: seen.in_a_turn,
        things: &seen.things,
        perhaps_an_agents: seen.an_agent_runs,
    };
    let answer = state::with(|s| s.reports.answer(id, &report));
    info!(
        session = %id,
        answer = answer.word(),
        in_a_turn = ?seen.in_a_turn,
        open = ?open_things::to_keep(&seen.things),
        "closing: a session reported finished"
    );
    match answer {
        Answer::Taken => Answered::Taken,
        Answer::Refused => Answered::Refused(Told {
            text: open_things::refusal(&seen.things, !seen.an_agent_runs),
            open: seen.things,
        }),
        Answer::WaitingHuman => Answered::WaitsForTheOperator(Told {
            text: open_things::waiting(&seen.things),
            open: seen.things,
        }),
    }
}

/// The session `id` reported something else than finished.
pub(crate) fn on_another_report(id: &str) {
    state::with(|s| s.reports.over(id));
}

/// What is open for a session, and what a finish report would get now.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FinishCheck {
    claude_session_id: String,
    /// `None`: that could not be read.
    in_turn: Option<bool>,
    finished: bool,
    would: &'static str,
    open: Vec<Thing>,
}

/// Why nothing can be said about a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotChecked {
    /// The runner has not started completely, or its sessions could not be read.
    Starting,
    NotHosted,
}

/// Look, and change nothing.
pub(crate) async fn check(app: &AppHandle, id: &str) -> Result<FinishCheck, NotChecked> {
    let (here, tab) = hosted(app, id).await?;
    let seen = look(&here, &tab).await.ok_or(NotChecked::Starting)?;
    let id = tab.claude_session_id();
    let would = state::with(|s| {
        let reports = &s.reports;
        reports.would(id, seen.in_a_turn, &seen.things, seen.now)
    });
    Ok(FinishCheck {
        claude_session_id: id.to_string(),
        in_turn: match seen.in_a_turn {
            Read::Known(in_a_turn) => Some(in_a_turn),
            Read::Unread => None,
        },
        finished: tab.record.finished_at.is_some(),
        would: would.word(),
        open: seen.things,
    })
}

/// The tab of a session this runner hosts, also of one that has stopped.
async fn hosted(app: &AppHandle, id: &str) -> Result<(Here, Tab), NotChecked> {
    let here = Here::of(app).ok_or(NotChecked::Starting)?;
    let seen = pass::seen(&here).await.ok_or(NotChecked::Starting)?;
    let its = |tab: &Tab| !tab.mirror && tab.claude_session_id().eq_ignore_ascii_case(id);
    let tab = seen.tabs.into_iter().find(its);
    Ok((here, tab.ok_or(NotChecked::NotHosted)?))
}

/// One session, looked at for its finish report.
struct Seen {
    now: Ms,
    in_a_turn: Read<bool>,
    an_agent_runs: bool,
    things: Vec<Thing>,
}

/// Everything of D2's table, read side by side. `None` until the runner has
/// started completely.
async fn look(here: &Here, tab: &Tab) -> Option<Seen> {
    let until = Instant::now() + LIMIT;
    let now = super::now();
    let id = tab.claude_session_id();
    let row = async {
        let asked = [(id.to_string(), tab.home.scope)];
        let rows = timeout_at(until, coord::rows(&asked)).await;
        rows.ok().and_then(|mut rows| rows.remove(id))
    };
    let at_work = async {
        let round = Round::take(here, from_ref(tab), HashMap::new(), false, false).await?;
        Some(round.at_work(tab).await)
    };
    let pull_requests = ci::READINGS.ask_now(id, now, LIMIT, ci::read(id, tab.home.scope));
    let (row, at_work, pull_requests, own) = tokio::join!(
        row,
        timeout_at(until, at_work),
        pull_requests,
        trees::own_work_now(tab, now, OWN_TREES),
    );

    let row: SessionRow = row.unwrap_or(Read::Unread);
    let at_work = match at_work {
        Ok(at_work) => at_work?,
        Err(_) => AtWork {
            in_a_turn: Read::Unread,
            activity: Err("reading it took too long".into()),
        },
    };
    let activity = &at_work.activity;
    let pull_requests =
        pull_requests.unwrap_or_else(|| Err("coord did not answer in time".to_string()));
    let elsewhere = edited_elsewhere(activity, &own, until).await;
    let things = open_things::of(&Readings {
        now,
        activity: activity.as_ref().map_err(String::as_str),
        own: &own,
        elsewhere: elsewhere.as_deref().map_err(String::as_str),
        pull_requests: pull_requests.as_deref().map_err(String::as_str),
        question: coord::question(&row),
        messages: coord::messages(&row),
    });
    Some(Seen {
        now,
        in_a_turn: at_work.in_a_turn,
        an_agent_runs: activity.as_ref().is_ok_and(Activity::has_an_agent),
        things,
    })
}

/// What the session edited outside its own trees and is still modified there.
async fn edited_elsewhere(
    activity: &Result<Activity, String>,
    own: &trees::Own,
    until: Instant,
) -> Result<Vec<trees::Elsewhere>, String> {
    let Ok(activity) = activity else {
        return Err("its transcript was not read".into());
    };
    let edited = activity.ledger.edits().keys();
    let edited: Vec<PathBuf> = edited.map(PathBuf::from).collect();
    if edited.is_empty() {
        return Ok(Vec::new());
    }
    if !own.unread.is_empty() {
        return Err("its own worktrees were not all read".into());
    }
    let left = until.saturating_duration_since(Instant::now());
    trees::edited_elsewhere(edited, own.trees.clone(), left).await
}

/// Take the refused reports of sessions whose turn has ended without another
/// one. `rows`: what coord says about the sessions of `tabs`.
pub(super) async fn take_refused_reports(
    here: &Here,
    tabs: &[Tab],
    rows: &HashMap<String, SessionRow>,
) {
    let refused = state::with(|s| s.reports.refused());
    let refused: Vec<(Tab, Refused)> = refused
        .into_iter()
        .filter_map(|(id, report)| {
            let tab = tabs.iter().find(|tab| tab.claude_session_id() == id)?;
            Some((tab.clone(), report))
        })
        .collect();
    if refused.is_empty() {
        return;
    }
    let of: Vec<Tab> = refused.iter().map(|(tab, _)| tab.clone()).collect();
    let Some(round) = Round::take(here, &of, HashMap::new(), false, false).await else {
        return;
    };
    for (tab, report) in &refused {
        let id = tab.claude_session_id();
        let AtWork {
            in_a_turn,
            activity,
        } = round.at_work(tab).await;
        let row = rows.get(id).unwrap_or(&Read::Unread);
        let next = report.next(&since(id, row, in_a_turn, activity.ok().as_ref()));
        act_on(here, tab, report, next).await;
    }
}

fn since(id: &str, row: &SessionRow, in_a_turn: Read<bool>, activity: Option<&Activity>) -> Since {
    let (finish, taken_back) = state::with(|s| {
        let kept = s.memory.sessions.get(id);
        kept.map_or((None, None), |kept| (kept.finish, kept.taken_back))
    });
    Since {
        now: super::now(),
        finish,
        taken_back,
        row: match row {
            Read::Known(row) => row.as_ref().map(coord::says),
            Read::Unread => None,
        },
        question_open: match coord::question(row) {
            Read::Known(question) => Read::Known(question.is_some()),
            Read::Unread => Read::Unread,
        },
        in_a_turn,
        last_turn_opened: activity.and_then(|a| a.transcript.last_turn_opened),
    }
}

async fn act_on(here: &Here, tab: &Tab, report: &Refused, next: Next) {
    let id = tab.claude_session_id();
    let things = match next {
        Next::Wait => return,
        Next::Over | Next::TakenBack | Next::WaitsForTheOperator => Vec::new(),
        // What is open is kept with the finish, as it is by now.
        Next::Take => match look(here, tab).await {
            Some(seen) if seen.in_a_turn != Read::Known(true) => seen.things,
            Some(_) | None => return,
        },
    };
    let now = super::now();
    // The session may have reported again in the meantime.
    let still_there = state::with(|s| {
        let still_there = s.reports.claim(id, report);
        match next {
            _ if !still_there => {}
            Next::Take => s.reports.took(id, now, &things),
            Next::TakenBack => s.worked_on(id, tab.home.subject, now),
            Next::Wait | Next::Over | Next::WaitsForTheOperator => {}
        }
        still_there
    });
    if !still_there {
        return;
    }
    info!(session = %id, ?next, reported = report.at, "closing: its turn is over, and so is the refused report");
    match next {
        Next::Take => finish(here, tab, report.reason.clone()).await,
        Next::WaitsForTheOperator => tell_coord_it_waits(here, tab).await,
        Next::Wait | Next::Over | Next::TakenBack => {}
    }
}

/// Mark the session finished, as `POST /sessions/{id}/finish` does.
async fn finish(here: &Here, tab: &Tab, reason: Option<String>) {
    let id = tab.claude_session_id();
    retire_before_finish(
        &here.store,
        &CoordNetRetirer,
        id,
        true,
        reason.as_deref(),
        false,
        "a finish report, taken when its turn ended",
        DOOR_BUDGET,
    )
    .await;
    let (store, session) = (here.store.clone(), id.to_string());
    let marked =
        spawn_blocking_tracked(move || store.set_finished(&session, true, reason).map(|_| ()));
    match marked.await {
        Ok(Ok(())) => {}
        Ok(Err(why)) => warn!(session = %id, ?why, "closing: it could not be marked finished"),
        Err(e) => warn!(session = %id, error = %e, "closing: it could not be marked finished"),
    }
}

/// Coord shows the session as waiting for the operator from now on.
pub(crate) async fn record_waiting(app: &AppHandle, id: &str) {
    if let Ok((here, tab)) = hosted(app, id).await {
        tell_coord_it_waits(&here, &tab).await;
    }
}

/// The same. A finish it had goes.
async fn tell_coord_it_waits(here: &Here, tab: &Tab) {
    let (here, record) = (here.clone(), tab.record.clone());
    let told = spawn_blocking_tracked(move || {
        let id = record.claude_session_id.clone();
        let say = |record: &_| {
            let registrar = here.registrar.as_ref()?;
            Some(registrar.unfinish_session_as(record, "waiting_human"))
        };
        let told = match record.finished_at {
            Some(at) => here.store.take_finish_back(&id, at, say).flatten(),
            None => say(&record),
        };
        info!(session = %id, ?told, "closing: the session waits for the operator");
    });
    if let Err(e) = told.await {
        warn!(error = %e, "closing: coord was not told that a session waits for the operator");
    }
}
