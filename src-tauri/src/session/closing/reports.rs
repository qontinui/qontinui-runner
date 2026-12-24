//! The finish reports of the sessions here (D2): which were refused, for what,
//! and what was open when one was taken.
//!
//! In memory only: a restart ends every session anyway.

use std::collections::HashMap;

use session_lifecycle::closing::finish::{Answer, Refusals};
use session_lifecycle::closing::{Ms, Read, CLOCK_BAND, LIST_AFTER, MINUTE};

use super::open_things::{positively_open, to_keep, Thing};
use super::standing::Row;

/// By Claude session id.
#[derive(Debug, Default)]
pub(super) struct Reports(HashMap<String, Session>);

#[derive(Debug, Default)]
struct Session {
    refusals: Refusals,
    /// The last report, while it is refused and nothing was reported since.
    refused: Option<Refused>,
    /// What was open at the last report that was taken, and when that was.
    taken: Option<(Ms, Vec<String>)>,
}

/// A refused report. It is taken when the turn it was made in ends without
/// another one, so that a session that does not know the answer, or ignores it,
/// still ends up finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Refused {
    pub at: Ms,
    pub reason: Option<String>,
}

/// A report of a session, and what was read about it.
pub(super) struct Report<'a> {
    pub at: Ms,
    pub reason: Option<&'a str>,
    pub in_a_turn: Read<bool>,
    pub things: &'a [Thing],
    /// An agent of the session is at work. It has the identity of the session,
    /// so this may be its report.
    pub perhaps_an_agents: bool,
}

impl Reports {
    /// What a report would get now. Counts nothing.
    pub fn would(&self, id: &str, in_a_turn: Read<bool>, things: &[Thing], now: Ms) -> Answer {
        let open = positively_open(things);
        match self.0.get(id) {
            Some(session) => session.refusals.would(in_a_turn, &open, now),
            None => Refusals::default().would(in_a_turn, &open, now),
        }
    }

    /// The answer to a report.
    pub fn answer(&mut self, id: &str, report: &Report<'_>) -> Answer {
        let session = self.0.entry(id.to_string()).or_default();
        let open = positively_open(report.things);
        let answer = session.refusals.answer(report.in_a_turn, &open, report.at);
        match answer {
            Answer::Refused if report.perhaps_an_agents => {}
            Answer::Refused => {
                session.refused = Some(Refused {
                    at: report.at,
                    reason: report.reason.map(str::to_string),
                });
            }
            Answer::WaitingHuman => session.refused = None,
            Answer::Taken => {
                session.refused = None;
                session.taken = Some((report.at, to_keep(report.things)));
            }
        }
        answer
    }

    /// A refused report is taken after all.
    pub fn took(&mut self, id: &str, at: Ms, things: &[Thing]) {
        let session = self.0.entry(id.to_string()).or_default();
        session.taken = Some((at, to_keep(things)));
    }

    /// The session has reported something else, so its refused report is over.
    pub fn over(&mut self, id: &str) {
        if let Some(session) = self.0.get_mut(id) {
            session.refused = None;
        }
    }

    /// The reports that are refused now, by session.
    pub fn refused(&self) -> Vec<(String, Refused)> {
        let all = self.0.iter();
        all.filter_map(|(id, session)| Some((id.clone(), session.refused.clone()?)))
            .collect()
    }

    /// Take this refused report off the list, to act on it. `false` when it is
    /// no longer the one that is there.
    pub fn claim(&mut self, id: &str, report: &Refused) -> bool {
        self.0
            .get_mut(id)
            .and_then(|session| session.refused.take_if(|refused| refused == report))
            .is_some()
    }

    /// What was open at the report that led to the finish of this time. Given
    /// out once.
    pub fn open_at(&mut self, id: &str, finished: Ms) -> Option<Vec<String>> {
        // The time of a finish that went through coord is by coord's clock.
        let led_to_it = |at: Ms| (at - MINUTE..=at + 2 * MINUTE).contains(&finished);
        let taken = &mut self.0.get_mut(id)?.taken;
        taken
            .take_if(|(at, _)| led_to_it(*at))
            .map(|(_, open)| open)
    }

    pub fn forget(&mut self, has_a_tab: impl Fn(&str) -> bool) {
        self.0.retain(|id, _| has_a_tab(id));
    }
}

/// How things stand with a session that had a report refused.
#[derive(Debug, Clone, Copy)]
pub(super) struct Since {
    pub now: Ms,
    /// The finish that stands.
    pub finish: Option<Ms>,
    /// When the closer last took one back.
    pub taken_back: Option<Ms>,
    /// What coord's row says.
    pub row: Option<Row>,
    pub question_open: Read<bool>,
    pub in_a_turn: Read<bool>,
    pub last_turn_opened: Option<Ms>,
}

/// What becomes of a refused report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Next {
    /// The session has reported again since, through whatever door.
    Over,
    /// Its turn is not over, or something that decides cannot be read.
    Wait,
    /// Another turn was opened since. That takes a finish back, this one too.
    TakenBack,
    WaitsForTheOperator,
    Take,
}

impl Refused {
    pub fn next(&self, since: &Since) -> Next {
        let after = |at: Ms| at > self.at + CLOCK_BAND;
        // A finish that was taken back since has changed coord's row too.
        let own_doing = since.taken_back.is_some_and(|back| back >= self.at);
        let row_changed = since.row.and_then(|row| row.since).is_some_and(after);
        let finished = since.finish.is_some_and(|at| at + CLOCK_BAND >= self.at);
        if finished || (row_changed && !own_doing) {
            return Next::Over;
        }
        // What stays unreadable is taken in the end: a finish that cannot be
        // judged is on the list, where somebody sees it.
        let patient = since.now - self.at < LIST_AFTER;
        match since.in_a_turn {
            Read::Known(true) => return Next::Wait,
            Read::Unread if patient => return Next::Wait,
            Read::Known(false) | Read::Unread => {}
        }
        if since.last_turn_opened.is_some_and(after) {
            return Next::TakenBack;
        }
        match since.question_open {
            Read::Known(true) => Next::WaitsForTheOperator,
            Read::Unread if patient => Next::Wait,
            Read::Known(false) | Read::Unread => Next::Take,
        }
    }
}

#[cfg(test)]
#[path = "reports_tests.rs"]
mod tests;
