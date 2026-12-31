//! A session reports finished (D2). It is still in its turn then, knows what it
//! did, and can put right what is open; later nobody is there to do it. So the
//! runner looks before the report counts: at what still runs or is armed, at
//! work that exists only here, at the session's pull requests, its question to
//! the operator and its messages. The report is then taken, refused with what is
//! open, or recorded as waiting for the operator.
//!
//! Only what was positively read refuses, at most twice for the same thing and
//! four times in one turn, and only while the session is in a turn. A refused
//! report that nobody repeats is taken when that turn has ended.

use std::collections::HashMap;
use std::path::PathBuf;
use std::slice::from_ref;
use std::time::Duration;

use futures::stream::{self, StreamExt};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use serde::Serialize;
use session_lifecycle::closing::finish::{Answer, Turn};
use session_lifecycle::closing::{Ms, Read, LIST_AFTER};
use tauri::AppHandle;
use tokio::time::{timeout_at, Instant};
use tracing::{info, warn};

use super::activity::Activity;
use super::coord::{self, SessionRow};
use super::facts::{AtWork, Round};
use super::open_things::{self, Readings, Thing};
use super::reports::{Next, Refused, Report, Since};
use super::tabs::Tab;
use super::{ci, gates, pass, state, trees, Here};
use crate::session::finish_net_retire::{retire_before_finish, CoordNetRetirer, DOOR_BUDGET};
use crate::session::session_lifecycle_store::FinishSync;

/// How long the whole look may take. What is not read by then is noted, and
/// refuses nothing.
const LIMIT: Duration = Duration::from_secs(10);
/// How much of that the session's own trees may take. The shared checkouts are
/// looked at after them.
const OWN_TREES: Duration = Duration::from_secs(7);
/// How many refused reports one pass acts on, and how many of them side by side.
/// Each may take twenty seconds, and nothing closes meanwhile.
const PER_PASS: usize = 8;
const AT_ONCE: usize = 4;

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

/// Who makes a report.
#[derive(Debug)]
pub(crate) enum Caller {
    /// The session in this tab, by the key its call came with. `None`: that key
    /// belongs to no tab.
    Tab(Option<String>),
    /// Any program of this computer: the HTTP route has no key.
    Anybody,
}

impl Caller {
    /// Is it certainly another session than the one in `tab`?
    fn is_another(&self, tab: &str) -> bool {
        matches!(self, Caller::Tab(Some(its)) if its != tab)
    }
}

/// The session `id` reports finished, or `caller` does it for it.
pub(crate) async fn on_report(
    app: &AppHandle,
    id: &str,
    reason: Option<&str>,
    caller: &Caller,
) -> Answered {
    let until = Instant::now() + LIMIT;
    let Ok(Ok((here, tab))) = timeout_at(until, hosted(app, id)).await else {
        return Answered::NotJudged;
    };
    let Some(seen) = look(&here, &tab, until).await else {
        return Answered::NotJudged;
    };
    let id = tab.claude_session_id();
    let keep = !seen.an_agent_runs && !caller.is_another(&tab.id);
    let answer = state::with(|s| {
        let kept = s.memory.sessions.get(id);
        let report = Report {
            at: seen.now,
            reason,
            turn: seen.turn,
            things: &seen.things,
            keep,
            finish: tab.record.finished_at,
            taken_back: kept.and_then(|kept| kept.taken_back),
        };
        s.reports.answer(id, &report)
    });
    info!(
        session = %id,
        answer = answer.word(),
        keep,
        turn = ?seen.turn,
        open = ?open_things::positively_open(&seen.things)
            .iter()
            .map(|open| open.kind.word())
            .collect::<Vec<_>>(),
        "closing: a session reported finished"
    );
    answered(answer, seen.things, keep)
}

fn answered(answer: Answer, things: Vec<Thing>, keep: bool) -> Answered {
    let text = match answer {
        Answer::Taken => return Answered::Taken,
        Answer::Refused => open_things::refusal(&things, keep),
        Answer::WaitingHuman => open_things::waiting(&things),
    };
    let told = Told { text, open: things };
    match answer {
        Answer::WaitingHuman => Answered::WaitsForTheOperator(told),
        Answer::Taken | Answer::Refused => Answered::Refused(told),
    }
}

/// Another report of the session `id` counts: coord has it, or its mark is
/// written.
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
    let seen = look(&here, &tab, Instant::now() + LIMIT).await;
    let seen = seen.ok_or(NotChecked::Starting)?;
    let id = tab.claude_session_id();
    let would = state::with(|s| {
        let reports = &s.reports;
        reports.would(id, seen.turn, &seen.things, seen.now)
    });
    Ok(FinishCheck {
        claude_session_id: id.to_string(),
        in_turn: match seen.turn.running {
            Read::Known(in_a_turn) => Some(in_a_turn),
            Read::Unread => None,
        },
        finished: tab.record.finished_at.is_some(),
        would: would.word(),
        open: seen.things,
    })
}

/// The session `id` was marked finished by somebody else: a person, or the result
/// of its gate. That is never refused. What is open is looked at beside it, and
/// kept with the finish.
pub(crate) fn look_after_a_finish(app: &AppHandle, id: &str) {
    let (app, id) = (app.clone(), id.to_string());
    tauri::async_runtime::spawn(async move {
        let Ok((here, tab)) = hosted(&app, &id).await else {
            return;
        };
        let Some(at) = tab.record.finished_at else {
            return;
        };
        if let Some(seen) = look(&here, &tab, Instant::now() + LIMIT).await {
            let id = tab.claude_session_id();
            state::with(|s| s.reports.took(id, at, &seen.things));
        }
    });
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
    turn: Turn,
    an_agent_runs: bool,
    things: Vec<Thing>,
}

/// Everything of D2's table, read side by side `until` then. `None` until the
/// runner has started completely.
async fn look(here: &Here, tab: &Tab, until: Instant) -> Option<Seen> {
    let left = until.saturating_duration_since(Instant::now());
    let now = super::now();
    let id = tab.claude_session_id();
    let row = async {
        let asked = [(id.to_string(), tab.home.scope)];
        let rows = timeout_at(until, coord::rows(&asked)).await;
        rows.ok().and_then(|mut rows| rows.remove(id))
    };
    let at_work = async {
        let round = Round::take(here, from_ref(tab), HashMap::new(), false, None).await?;
        Some(round.at_work(tab, None).await)
    };
    let pull_requests = ci::READINGS.ask_now(id, now, left, ci::read(id, tab.home.scope));
    let gates = gates::read(id, tab.home.scope, left);
    let (row, at_work, pull_requests, gates, own) = tokio::join!(
        row,
        timeout_at(until, at_work),
        pull_requests,
        timeout_at(until, gates),
        trees::own_work_now(tab, now, OWN_TREES.min(left)),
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
    let gates = gates.unwrap_or_else(|_| Err("coord did not answer in time".to_string()));
    let elsewhere = edited_elsewhere(activity, &own, until).await;
    let things = open_things::of(&Readings {
        now,
        activity: activity.as_ref().map_err(String::as_str),
        own: &own,
        elsewhere: &elsewhere,
        pull_requests: pull_requests.as_deref().map_err(String::as_str),
        gates: gates.as_ref().map_err(String::as_str),
        question: coord::question(&row),
        messages: coord::messages(&row),
    });
    let read = activity.as_ref().ok();
    let opened = read.and_then(|activity| activity.transcript.last_turn_opened);
    Some(Seen {
        now,
        turn: Turn {
            running: at_work.in_a_turn,
            opened,
        },
        an_agent_runs: activity.as_ref().is_ok_and(Activity::has_an_agent),
        things,
    })
}

/// What the session edited outside its own trees and is still modified there.
async fn edited_elsewhere(
    activity: &Result<Activity, String>,
    own: &trees::Own,
    until: Instant,
) -> trees::Edited {
    let Ok(activity) = activity else {
        return trees::Edited::unread("its transcript was not read".into());
    };
    let edited = activity.ledger.edits().keys();
    let edited: Vec<PathBuf> = edited.map(PathBuf::from).collect();
    if edited.is_empty() {
        return trees::Edited::default();
    }
    if !own.all_known {
        return trees::Edited::unread("which worktrees are its own was not all read".into());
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
    let Some(round) = Round::take(here, &of, HashMap::new(), false, None).await else {
        return;
    };
    // Made into lists first, as in the pass.
    let looks: Vec<_> = refused
        .iter()
        .map(|(tab, report)| what_next(&round, tab, report, row_in(rows, tab)))
        .collect();
    let nexts: Vec<Next> = stream::iter(looks).buffered(AT_ONCE).collect().await;
    let mut due: Vec<_> = refused.iter().zip(nexts).collect();
    due.retain(|(_, next)| *next != Next::Wait);
    due.sort_by_key(|((_, report), _)| report.at);
    due.truncate(PER_PASS);
    let acts: Vec<_> = due
        .into_iter()
        .map(|((tab, report), next)| act_on(here, tab, report, next, row_in(rows, tab)))
        .collect();
    stream::iter(acts)
        .buffer_unordered(AT_ONCE)
        .collect::<()>()
        .await;
}

fn row_in<'a>(rows: &'a HashMap<String, SessionRow>, tab: &Tab) -> &'a SessionRow {
    rows.get(tab.claude_session_id()).unwrap_or(&Read::Unread)
}

async fn what_next(round: &Round, tab: &Tab, report: &Refused, row: &SessionRow) -> Next {
    let AtWork {
        in_a_turn,
        activity,
    } = round.at_work(tab, Some(report.at)).await;
    let last_turn_opened = match activity {
        Ok(activity) => Read::Known(activity.transcript.last_turn_opened),
        Err(_) => Read::Unread,
    };
    let id = tab.claude_session_id();
    report.next(&since(id, row, in_a_turn, last_turn_opened))
}

fn since(
    id: &str,
    row: &SessionRow,
    in_a_turn: Read<bool>,
    last_turn_opened: Read<Option<Ms>>,
) -> Since {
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
        last_turn_opened,
    }
}

/// The report goes off the list only when what it leads to is done. What fails is
/// tried again on the next pass.
async fn act_on(here: &Here, tab: &Tab, report: &Refused, next: Next, row: &SessionRow) {
    let id = tab.claude_session_id();
    let taken = match next {
        Next::Wait => return,
        Next::Over | Next::TakenBack => None,
        Next::WaitsForTheOperator => {
            let given_up = super::now() - report.at >= LIST_AFTER;
            if !tell_coord_it_waits(here, tab).await && !given_up {
                return;
            }
            None
        }
        Next::Take => match take(here, tab, report, row).await {
            Some(taken) => Some(taken),
            None => return,
        },
    };
    let now = super::now();
    state::with(|s| {
        let still_there = s.reports.claim(id, report);
        if let Some((at, things)) = &taken {
            s.reports.took(id, *at, things);
        }
        // The session may have reported again in the meantime.
        if still_there && next == Next::TakenBack {
            s.worked_on(id, tab.home.subject, now);
        }
    });
    info!(session = %id, ?next, reported = report.at, "closing: its turn is over, and so is the refused report");
}

/// Take the refused report: mark the session finished. Answers when it finished,
/// with what was open then. `None`: the report does not stand any more, or the
/// mark could not be written.
async fn take(
    here: &Here,
    tab: &Tab,
    report: &Refused,
    row: &SessionRow,
) -> Option<(Ms, Vec<Thing>)> {
    let id = tab.claude_session_id();
    let seen = look(here, tab, Instant::now() + LIMIT).await?;
    if seen.turn.running == Read::Known(true) {
        return None;
    }
    retire_nets(here, id, report.reason.as_deref()).await;
    // All that took seconds, and somebody may have typed a prompt since.
    let round = Round::take(here, from_ref(tab), HashMap::new(), true, None).await?;
    let next = what_next(&round, tab, report, row).await;
    if next != Next::Take || !state::with(|s| s.reports.is_there(id, report)) {
        return None;
    }
    let (store, session) = (here.store.clone(), id.to_string());
    let reason = report.reason.clone().unwrap_or_default();
    let marked = spawn_blocking_tracked(move || store.set_finished_if_unfinished(&session, reason));
    match marked.await {
        Ok(Ok(outcome)) => Some((outcome.record.finished_at?, seen.things)),
        Ok(Err(why)) => {
            warn!(session = %id, ?why, "closing: it could not be marked finished");
            None
        }
        Err(e) => {
            warn!(session = %id, error = %e, "closing: it could not be marked finished");
            None
        }
    }
}

/// As `POST /sessions/{id}/finish` does before it marks a session finished.
async fn retire_nets(here: &Here, id: &str, reason: Option<&str>) {
    retire_before_finish(
        &here.store,
        &CoordNetRetirer,
        id,
        true,
        reason,
        true,
        "a finish report, taken when its turn ended",
        DOOR_BUDGET,
    )
    .await;
}

/// Coord shows the session as waiting for the operator from now on. Answers what
/// the session is told: `told`, or that coord does not know it.
pub(crate) async fn record_waiting(app: &AppHandle, id: &str, told: Told) -> Told {
    let recorded = match hosted(app, id).await {
        Ok((here, tab)) => tell_coord_it_waits(&here, &tab).await,
        Err(_) => false,
    };
    match recorded {
        true => told,
        false => Told {
            text: open_things::waiting_unrecorded(&told.open),
            open: told.open,
        },
    }
}

/// The same. A finish it had goes. `false` when nothing was queued for coord.
async fn tell_coord_it_waits(here: &Here, tab: &Tab) -> bool {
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
        matches!(told, Some(FinishSync::Queued { .. }))
    });
    told.await.unwrap_or_else(|e| {
        warn!(error = %e, "closing: coord was not told that a session waits for the operator");
        false
    })
}

#[cfg(test)]
mod tests {
    use session_lifecycle::closing::finish::Kind;

    use super::*;

    fn message() -> Vec<Thing> {
        let what = "a message to you is waiting".into();
        vec![Thing::open(Kind::WaitingMessages, "m", what, "Read it.")]
    }

    #[test]
    fn a_report_for_another_session_is_known_by_its_key() {
        let in_tab = |id: &str| Caller::Tab(Some(id.into()));
        assert!(in_tab("t2").is_another("t1"));
        assert!(!in_tab("t1").is_another("t1"));
        // Nobody can tell.
        assert!(!Caller::Tab(None).is_another("t1"));
        assert!(!Caller::Anybody.is_another("t1"));
    }

    #[test]
    fn a_refusal_promises_to_take_the_report_only_when_it_is_kept() {
        assert!(matches!(
            answered(Answer::Taken, message(), true),
            Answered::Taken
        ));
        for keep in [true, false] {
            let Answered::Refused(told) = answered(Answer::Refused, message(), keep) else {
                panic!("it is refused");
            };
            assert_eq!(told.text.contains("the runner takes this one"), keep);
            assert_eq!(told.open, message());
        }
        let waits = answered(Answer::WaitingHuman, message(), true);
        assert!(matches!(waits, Answered::WaitsForTheOperator(_)));
    }
}
