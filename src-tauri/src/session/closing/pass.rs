//! One pass over the tabs of this runner: which finish stands, what holds its
//! tab, and the closes.

use std::collections::HashMap;

use futures::future::join_all;
use futures::stream::{self, StreamExt};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use session_lifecycle::closing::tell::Ended;
use session_lifecycle::closing::{
    decide, may_be_told, Claude, Decision, ExitFailed, Finish, Ms, Read, Status, Step, Switch, Why,
    CLOSES_PER_PASS,
};
use tracing::{info, warn};

use super::closer::{self, Ending};
use super::coord::{self, SessionRow};
use super::events::{self, Message};
use super::facts::{Look, Round};
use super::memory::{Before, Kept, Pause};
use super::recently_closed::Gone;
use super::standing::Mark;
use super::state::{self, Leaving, State, ToRecord};
use super::tabs::{is_open, see, Seen, Tab};
use super::view::{Row, Whose};
use super::{audit, ci, finish_check, recently_closed, remind, trees, Here};
use crate::session::closed_sessions::ClosedBy;
use crate::session::session_lifecycle_store::{TerminalSessionRecord, CLOSE_REASON_EXPLICIT};
use crate::session::shutdown_marker::{boot_classification, BootClassification};
use crate::session::wind_down_observer::{finished_or_unknown, TerminalWorkStatusEvent};

/// How many tabs are looked at side by side.
const AT_ONCE: usize = 4;

/// Look at every finished session and close what nothing holds. Answers the
/// Claude session ids of the tabs it tried to close.
///
/// `clock_ok`: the clock has not jumped lately. While it has, no quiet time can
/// be measured, so tabs are listed and none is closed or typed in.
pub(super) async fn over_all_tabs(here: &Here, clock_ok: bool) -> Vec<String> {
    // What a session does while the pass runs may be in none of what it reads.
    let began = super::now();
    let Some(mut seen) = seen(here).await else {
        return Vec::new();
    };
    // Sessions of other computers finish there.
    seen.tabs.retain(|tab| !tab.mirror);
    let rows = rows_of(&seen.tabs).await;
    tell_the_window(here, &seen.tabs, &rows);
    settle(here, &seen.tabs, &rows).await;
    finish_check::take_refused_reports(here, &seen.tabs, &rows).await;
    say_what_ended(here, &seen).await;
    recently_closed::fill_up(here, &seen).await;
    let tried = decide_and_close(here, seen.tabs, rows, clock_ok).await;
    audit::look_again(here);
    // A pass that could not look is none: the list is as old as it says.
    if tried.is_some() {
        state::with(|s| {
            s.last_pass = Some(super::now());
            s.last_pass_began = Some(began);
        });
    }
    save().await;
    tried.unwrap_or_default()
}

pub(super) async fn seen(here: &Here) -> Option<Seen> {
    let here = here.clone();
    let seen = spawn_blocking_tracked(move || see(&here)).await;
    match seen.map_err(|e| e.to_string()).and_then(|seen| seen) {
        Ok(seen) => Some(seen),
        Err(why) => {
            warn!(%why, "closing: no pass");
            None
        }
    }
}

/// What coord says about the session of every tab.
pub(super) async fn rows_of(tabs: &[Tab]) -> HashMap<String, SessionRow> {
    let asked: Vec<_> = tabs
        .iter()
        .map(|tab| (tab.claude_session_id().to_string(), tab.home.scope))
        .collect();
    if asked.is_empty() {
        return HashMap::new();
    }
    let rows = coord::rows(&asked).await;
    let readable = rows.values().any(|row| matches!(row, Read::Known(_)));
    state::with(|s| s.coord_readable = Some(readable));
    rows
}

/// Tell the window which tabs host a finished session. It keeps fewer lines of
/// the hidden ones.
fn tell_the_window(here: &Here, tabs: &[Tab], rows: &HashMap<String, SessionRow>) {
    let open = tabs.iter().filter(|tab| tab.is_open());
    let said = open.map(|tab| (tab.id.as_str(), rows.get(tab.claude_session_id())));
    finished_by_tab(said).send(&here.app);
}

/// Unknown where coord's word could not be read, and where coord has none.
fn finished_by_tab<'a>(
    tabs: impl Iterator<Item = (&'a str, Option<&'a SessionRow>)>,
) -> TerminalWorkStatusEvent {
    let finished = tabs.map(|(tab, row)| {
        let word = match row {
            Some(Read::Known(Some(row))) => row.session_status.as_deref(),
            _ => None,
        };
        (tab.to_string(), finished_or_unknown(word))
    });
    TerminalWorkStatusEvent {
        finished: finished.collect(),
    }
}

/// Bring the memory, the runner's records and coord together about which finish
/// stands.
pub(super) async fn settle(here: &Here, tabs: &[Tab], rows: &HashMap<String, SessionRow>) {
    let now = super::now();
    let mut changes = Vec::new();
    state::with(|s| {
        for tab in tabs {
            let id = tab.claude_session_id();
            if let Some(at) = tab.session.persons_use().last_used() {
                s.memory.person_used(id, at);
            }
            let mark = tab.record.finished_at.map(|at| Mark {
                at,
                synced: tab.record.finish_synced,
            });
            let row = match rows.get(id) {
                Some(Read::Known(row)) => Read::Known(row.as_ref().map(coord::says)),
                Some(Read::Unread) | None => Read::Unread,
            };
            let settled = s.settle(id, mark, row, tab.home.subject, tab.is_open(), now);
            s.say(settled.event.map(|event| Message {
                about: tab.home.subject,
                event,
                inputs: format!("{mark:?} {row:?}"),
                at: now,
            }));
            changes.extend(settled.record.map(|change| (tab.clone(), change)));
        }
    });
    if !changes.is_empty() {
        write_records(here, changes).await;
    }
    events::deliver(here).await;
}

async fn write_records(here: &Here, changes: Vec<(Tab, ToRecord)>) {
    let here = here.clone();
    let written = spawn_blocking_tracked(move || {
        for (tab, change) in changes {
            let id = tab.claude_session_id();
            match change {
                ToRecord::Adopt(at) => {
                    let row = tab.home.subject.map(|about| about.session_id);
                    if here.store.adopt_finish(id, at, row).is_some() {
                        info!(session = %id, at, "closing: took over a finish that only coord had");
                        // The store tells nobody about a finish it took over.
                        crate::agent_runtime::notify_continuation_holder_finished(
                            &tab.id,
                            Some(at),
                        );
                    }
                }
                ToRecord::Drop(at) => {
                    if here.store.take_finish_back(id, at, |_| ()).is_some() {
                        info!(session = %id, at, "closing: the session has reported something else since it finished");
                    }
                }
            }
        }
    });
    if let Err(e) = written.await {
        warn!(error = %e, "closing: the records were not written");
    }
}

/// Tell coord which remembered sessions have ended, and forget those about which
/// nothing is left to do.
async fn say_what_ended(here: &Here, seen: &Seen) {
    let (now, last_stop) = (super::now(), last_stop());
    let has_a_tab = |id: &str| seen.tabs.iter().any(|tab| tab.claude_session_id() == id);
    let closed = state::with(|s| {
        let closed = note_what_ended(s, &seen.remembered, has_a_tab, last_stop, now);
        s.forget(now, has_a_tab);
        closed
    });
    trees::retain(has_a_tab);
    ci::READINGS.retain(has_a_tab);
    events::deliver(here).await;
    recently_closed::add(here, closed).await;
}

/// Answers the sessions that an `/exit` from here had ended and whose tab is gone
/// by now, whatever took it.
fn note_what_ended(
    s: &mut State,
    remembered: &[(String, Option<TerminalSessionRecord>)],
    has_a_tab: impl Fn(&str) -> bool,
    last_stop: Option<Ms>,
    now: Ms,
) -> Vec<Gone> {
    let mut closed = Vec::new();
    for (id, record) in remembered {
        if record.as_ref().is_some_and(is_open) {
            continue;
        }
        if s.has_left(id) {
            if !has_a_tab(id) {
                let ended = s.left_tab_is_gone(id).zip(record.clone());
                closed.extend(ended.map(|((by, at), record)| Gone {
                    record,
                    by: Some(by),
                    at,
                }));
            }
            continue;
        }
        let Some(record) = record else {
            s.memory.sessions.remove(id);
            continue;
        };
        let how = how_it_ended(record, s.has_seen(&record.terminal_id), last_stop);
        let said = s.ended(id, how, now);
        s.say(said.map(|(about, event)| Message {
            about: Some(about),
            event,
            inputs: format!("{:?}", record.close_reason),
            at: now,
        }));
    }
    closed
}

/// When the runner before this one began to stop. `None`: nobody knows.
pub(super) fn last_stop() -> Option<Ms> {
    boot_classification().map(stop_before)
}

/// A runner that crashed closed nothing while it went down, so whatever is
/// closed since this one began was ended by the crash.
fn stop_before(boot: BootClassification) -> Ms {
    let in_order = boot.prior_marker_at.filter(|_| !boot.crash_recovery);
    in_order.unwrap_or(boot.booted_at_ms)
}

/// `had_its_tab`: this process had it. What was closed before the last stop did
/// not end with it.
pub(super) fn how_it_ended(
    record: &TerminalSessionRecord,
    had_its_tab: bool,
    last_stop: Option<Ms>,
) -> Ended {
    let ended_before = |stop| record.closed_at.is_some_and(|closed| closed < stop);
    if record.close_reason.as_deref() == Some(CLOSE_REASON_EXPLICIT) {
        Ended::ByAPerson
    } else if had_its_tab || last_stop.is_some_and(ended_before) {
        Ended::Exited
    } else {
        Ended::ByARestart
    }
}

/// `None` when nothing could be looked at.
async fn decide_and_close(
    here: &Here,
    tabs: Vec<Tab>,
    rows: HashMap<String, SessionRow>,
    clock_ok: bool,
) -> Option<Vec<String>> {
    let (finished, paused) = state::with(|s| {
        let finished: Vec<(Tab, Kept, Option<ExitFailed>)> = tabs
            .into_iter()
            .filter_map(|tab| {
                let id = tab.claude_session_id();
                let kept = s.memory.sessions.get(id)?;
                kept.has_a_finish().then_some(())?;
                let failed = s.exit_failed(id, kept.finish);
                let kept = kept.clone();
                Some((tab, kept, failed))
            })
            .collect();
        (finished, s.memory.pause.as_ref().map(Pause::by))
    });
    if finished.is_empty() {
        state::with(|s| s.rows.clear());
        return Some(Vec::new());
    }
    let tabs: Vec<Tab> = finished.iter().map(|(tab, ..)| tab.clone()).collect();
    let Some(round) = Round::take(here, &tabs, rows, false, paused).await else {
        warn!("closing: the runner has not started completely, so nothing was looked at");
        return None;
    };
    // Made into a list first: rustc cannot tell that a stream which borrows
    // through a closure may move between threads.
    let looks: Vec<_> = finished
        .iter()
        .map(|(tab, kept, failed)| round.look(tab, kept, *failed))
        .collect();
    let looks: Vec<Option<Look>> = stream::iter(looks).buffered(AT_ONCE).collect().await;

    let looks = tabs.iter().zip(looks);
    let looks = looks.filter_map(|(tab, look)| Some((tab, look?)));
    let judged = judge(looks);
    if !judged.take_back.is_empty() {
        take_back(here, judged.take_back).await;
    }
    events::deliver(here).await;
    if !clock_ok {
        return Some(Vec::new());
    }
    let ids = judged.tell.iter().map(|tab| tab.claude_session_id());
    let ids = ids.map(str::to_string).collect();
    let next = state::with(|s| s.next_to_tell(ids, remind::PER_PASS, super::now()));
    let is_next = |tab: &&Tab| next.iter().any(|id| id == tab.claude_session_id());
    for tab in judged.tell.iter().filter(is_next) {
        remind::tell(here, tab, round.row(tab).clone()).await;
    }

    let mut to_close = judged.close;
    to_close.sort_by_key(|(finished_at, _)| *finished_at);
    to_close.truncate(CLOSES_PER_PASS);
    let closes = to_close.iter();
    join_all(closes.map(|(_, tab)| close(here, tab, By::TheRunner))).await;
    let tried = to_close.iter();
    let tried = tried.map(|(_, tab)| tab.claude_session_id().to_string());
    Some(tried.collect())
}

/// What the decisions of one pass ask for.
#[derive(Default)]
struct Judged {
    take_back: Vec<(Tab, Ms, Why)>,
    /// They wait to hear that their finish was taken back.
    tell: Vec<Tab>,
    /// With the time of the finish.
    close: Vec<(Ms, Tab)>,
}

fn judge<'a>(looks: impl Iterator<Item = (&'a Tab, Look)>) -> Judged {
    let mut judged = Judged::default();
    state::with(|s| {
        let mut list = std::collections::BTreeMap::new();
        for (tab, look) in looks {
            let id = tab.claude_session_id();
            if look.process_started.is_some() {
                s.runs_again(id);
            }
            let Some((decision, event)) = s.judge(id, &look.facts, look.waits_for, tab.is_open())
            else {
                continue;
            };
            s.say(event.map(|event| Message {
                about: tab.home.subject,
                event,
                inputs: format!("{:?}", look.facts),
                at: look.facts.now,
            }));
            let standing = match look.facts.finish {
                Finish::Standing { at } => Some(at),
                Finish::TakenBack { .. } => None,
            };
            if let Some((at, why)) = standing.zip(decision.take_back) {
                judged.take_back.push((tab.clone(), at, why));
            }
            if let Some(at) = standing.filter(|_| decision.step == Step::Close) {
                judged.close.push((at, tab.clone()));
            }
            let kept = s.memory.sessions.get(id);
            let has_to_hear = kept.is_some_and(|kept| kept.to_say.is_some());
            if has_to_hear && may_be_told(&look.facts) {
                judged.tell.push(tab.clone());
            }
            let row = kept.and_then(|kept| Row::of(whose(tab), kept, &decision, &look.details));
            let Some(row) = row else {
                continue;
            };
            if s.rows
                .get(id)
                .is_none_or(|before| row.says_other_than(before))
            {
                info!(
                    session = %id,
                    tab = %tab.id,
                    decision = row.decision,
                    row = row.row,
                    reasons = ?row.reasons,
                    detail = row.detail.as_deref().unwrap_or("-"),
                    "closing: a finished session"
                );
            }
            list.insert(id.to_string(), row);
        }
        s.rows = list;
    });
    judged
}

fn whose(tab: &Tab) -> Whose {
    let record = &tab.record;
    Whose {
        terminal_id: tab.id.clone(),
        claude_session_id: record.claude_session_id.clone(),
        coord: tab.home.subject,
        name: record.session_name.clone().or_else(|| record.title.clone()),
        account: record.account_label.clone(),
        page: record.page_id.clone(),
    }
}

/// The finish does not stand: the session goes back to work, here and at coord.
async fn take_back(here: &Here, sessions: Vec<(Tab, Ms, Why)>) {
    let here = here.clone();
    let done = spawn_blocking_tracked(move || {
        // Before coord and the record hear of it. A finish that comes back after a
        // stop in between is looked at once more.
        state::save();
        for (tab, at, why) in sessions {
            let id = tab.claude_session_id();
            let told = here.store.take_finish_back(id, at, |record| {
                let registrar = here.registrar.as_ref()?;
                Some(registrar.unfinish_session_as(record, why.status()))
            });
            info!(session = %id, at, ?why, ?told, "closing: the finish was taken back");
        }
    });
    if let Err(e) = done.await {
        warn!(error = %e, "closing: a finish was not taken back");
    }
}

/// Who wants the tab closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum By {
    /// The closer itself, on its pass.
    TheRunner,
    /// A person or a command, about this one tab. The rule is the same; only the
    /// computer's switch and earlier failures do not count.
    ARequest,
}

/// Note what came of a close. Answers how the list of closed sessions says that
/// this one ended, and when. `None`: something of it is still there.
fn note_the_ending(
    s: &mut State,
    id: &str,
    ending: Ending,
    leaving: Leaving,
) -> Option<(ClosedBy, Ms)> {
    let now = leaving.at;
    match ending {
        Ending::Closed => {
            s.left(id, leaving);
            // Nothing is remembered of it when a person's order was faster.
            Some(s.left_tab_is_gone(id).unwrap_or((ClosedBy::Person, now)))
        }
        Ending::Emptied => {
            s.left(id, leaving);
            None
        }
        // Who removes what is left of a tab has not ended its session.
        Ending::Removed => Some(s.left_tab_is_gone(id).unwrap_or((ClosedBy::Exited, now))),
        Ending::Failed { stuck } => {
            s.close_failed(id, stuck, now);
            None
        }
        Ending::LeftAlone => None,
    }
}

/// What came of closing one tab.
pub(super) struct Came {
    pub decision: Result<Decision, Undecided>,
    pub ending: Option<Ending>,
}

/// Why nothing was decided about a tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Undecided {
    /// It never finished, or its finish was gone before it was looked at.
    NotFinished,
    RecordsUnreadable,
    /// The runner has not started completely.
    Starting,
}

/// The finish of `kept` when it is still the one on the session's record.
fn still_finished(kept: Option<Kept>, finished_at: Option<Ms>) -> Result<Kept, Undecided> {
    kept.filter(|kept| kept.has_a_finish() && kept.finish == finished_at)
        .ok_or(Undecided::NotFinished)
}

/// Look at the tab once more, end it when the rule still says so, and note and
/// tell what came of it. Between the pass and this moment somebody may have
/// typed there, and coord may have heard something else.
pub(super) async fn close(here: &Here, tab: &Tab, by: By) -> Came {
    let nothing = |why| Came {
        decision: Err(why),
        ending: None,
    };
    let id = tab.claude_session_id();
    let rows = coord::rows(&[(id.to_string(), tab.home.scope)]).await;
    // The record as it is now: the session may have reported something else.
    let record = match here.store.get_checked(id) {
        Ok(Some(record)) => record,
        Ok(None) => return nothing(Undecided::NotFinished),
        Err(_) => return nothing(Undecided::RecordsUnreadable),
    };
    let tab = &Tab {
        record,
        ..tab.clone()
    };
    let (kept, failed, paused) = state::with(|s| {
        let kept = s.memory.sessions.get(id).cloned();
        let finish = kept.as_ref().and_then(|kept| kept.finish);
        (
            kept,
            s.exit_failed(id, finish),
            s.memory.pause.as_ref().map(Pause::by),
        )
    });
    let kept = match still_finished(kept, tab.record.finished_at) {
        Ok(kept) => kept,
        Err(why) => return nothing(why),
    };
    let round = Round::take(here, std::slice::from_ref(tab), rows, true, paused).await;
    let Some(round) = round else {
        return nothing(Undecided::Starting);
    };
    let Some(Look {
        mut facts,
        details,
        process_started,
        ..
    }) = round.look(tab, &kept, failed).await
    else {
        return nothing(Undecided::NotFinished);
    };
    if by == By::ARequest {
        facts.switch = Switch::On;
        facts.exit_failed = None;
    }
    let decision = decide(&facts, &kept.holds());
    if decision.step != Step::Close {
        return Came {
            decision: Ok(decision),
            ending: None,
        };
    }

    let ending = closer::end(here, tab, &decision, &facts).await;
    let leaving = Leaving {
        decision: &decision,
        facts: &facts,
        was: Before {
            process_started,
            trees: details.trees,
            nothing_ran: facts.claude == Claude::Says(Status::Idle),
        },
        on_request: by == By::ARequest,
        at: super::now(),
    };
    let ended = state::with(|s| note_the_ending(s, id, ending, leaving));
    info!(session = %id, tab = %tab.id, ?ending, ?by, "closing: tried to close a finished tab");
    events::deliver(here).await;
    let gone = ended.map(|(by, at)| Gone {
        record: tab.record.clone(),
        by: Some(by),
        at,
    });
    recently_closed::add(here, gone.into_iter().collect()).await;
    Came {
        decision: Ok(decision),
        ending: Some(ending),
    }
}

pub(super) async fn save() {
    if let Err(e) = spawn_blocking_tracked(state::save).await {
        warn!(error = %e, "closing: the memory was not written");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::session_work_status::ObservedRow;

    #[test]
    fn a_tab_this_process_never_had_was_ended_by_the_restart() {
        let mut record: TerminalSessionRecord = serde_json::from_value(serde_json::json!({
            "claudeSessionId": "s", "configDir": "", "workingDir": "", "pageId": "p",
            "zoneIndex": 0, "terminalId": "t", "openedAt": 1, "lastSeenAt": 1,
            "state": "closed", "closeReason": "no-terminal", "closedAt": 50,
        }))
        .unwrap();
        assert_eq!(how_it_ended(&record, false, Some(50)), Ended::ByARestart);
        assert_eq!(how_it_ended(&record, false, None), Ended::ByARestart);
        // It had ended before the runner was stopped.
        assert_eq!(how_it_ended(&record, false, Some(51)), Ended::Exited);
        assert_eq!(how_it_ended(&record, true, Some(50)), Ended::Exited);
        record.close_reason = Some(CLOSE_REASON_EXPLICIT.into());
        assert_eq!(how_it_ended(&record, true, Some(50)), Ended::ByAPerson);
        assert_eq!(how_it_ended(&record, false, Some(50)), Ended::ByAPerson);
    }

    #[test]
    fn a_stop_in_order_began_before_this_process_and_a_crash_is_seen_by_it() {
        let boot = |crash_recovery, prior_marker_at| BootClassification {
            crash_recovery,
            prior_marker_at,
            booted_at_ms: 90,
            teardown_complete: false,
        };
        assert_eq!(stop_before(boot(false, Some(60))), 60);
        // There the marker holds when the runner began that crashed.
        assert_eq!(stop_before(boot(true, Some(10))), 90);
        assert_eq!(stop_before(boot(true, None)), 90);
    }

    #[test]
    fn the_window_hears_of_every_tab_what_coord_says_or_that_it_is_unknown() {
        let row = |word: Option<&str>| {
            Read::Known(Some(ObservedRow {
                session_status: word.map(str::to_string),
                ..ObservedRow::default()
            }))
        };
        let (done, busy, silent) = (row(Some("finished")), row(Some("working")), row(None));
        let event = finished_by_tab(
            [
                ("t-done", Some(&done)),
                ("t-busy", Some(&busy)),
                ("t-silent", Some(&silent)),
                ("t-no-row", Some(&Read::Known(None))),
                ("t-unread", Some(&Read::Unread)),
                ("t-not-asked", None),
            ]
            .into_iter(),
        );
        let want = [
            ("t-busy", Some(false)),
            ("t-done", Some(true)),
            ("t-no-row", None),
            ("t-not-asked", None),
            ("t-silent", None),
            ("t-unread", None),
        ];
        assert_eq!(
            event.finished.into_iter().collect::<Vec<_>>(),
            want.map(|(tab, finished)| (tab.to_string(), finished))
                .to_vec()
        );
    }

    #[test]
    fn only_the_finish_on_the_record_closes_a_tab() {
        let mut memory = super::super::memory::Memory::default();
        let kept = memory.finished("s", 5).clone();
        assert!(still_finished(Some(kept.clone()), Some(5)).is_ok());
        for (kept, record) in [
            (Some(kept.clone()), Some(6)),
            (Some(kept), None),
            (None, None),
        ] {
            let answer = still_finished(kept, record);
            assert_eq!(answer.err(), Some(Undecided::NotFinished));
        }
        // It was never finished, on either side.
        let used = memory.sessions.remove("s").map(|kept| Kept {
            finish: None,
            ..kept
        });
        assert!(still_finished(used, None).is_err());
    }
}

#[cfg(test)]
#[path = "pass_ending_tests.rs"]
mod endings;
