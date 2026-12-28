//! The answer to a finish report (D2): taken, refused with what is still open,
//! or recorded as waiting for the operator.
//!
//! A session that reports finished is still in its turn, knows what it did, and
//! can put right what is open at once. Later nobody is there to do it.

use super::{Ms, Read, MINUTE};

/// A session is refused this often for the same thing. Then its report is taken
/// and what is open is stored, so a wrong reading costs a step, never a loop.
const REFUSALS: u32 = 2;
/// And this often in one turn, whatever for: a session that is sent a message
/// after the other always has something new open.
const REFUSALS_IN_A_TURN: u32 = 4;
/// The same report again within this time gets the same answer and does not
/// count: the commands try one door after the other within seconds.
const SAME_REPORT: Ms = 2 * MINUTE;

/// What can still be open when a session reports finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A command, an agent or a monitor of its own.
    BackgroundWork,
    WakeUp,
    RepeatingSchedule,
    /// Files or commits in its own worktree that exist only on this computer.
    OwnUnsavedWork,
    /// Files it edited in a shared checkout that are still modified.
    SharedCheckoutEdits,
    /// One of its own that failed a check, conflicts, or has no gate.
    PullRequest,
    /// A gate of its own that nobody watches. Coord does not take a finish while
    /// there is one.
    UnwatchedGate,
    /// Unanswered, and no gate carries the answer.
    OperatorQuestion,
    WaitingMessages,
}

impl Kind {
    pub fn word(self) -> &'static str {
        match self {
            Kind::BackgroundWork => "background_work",
            Kind::WakeUp => "wake_up",
            Kind::RepeatingSchedule => "repeating_schedule",
            Kind::OwnUnsavedWork => "own_unsaved_work",
            Kind::SharedCheckoutEdits => "shared_checkout_edits",
            Kind::PullRequest => "pull_request",
            Kind::UnwatchedGate => "unwatched_gate",
            Kind::OperatorQuestion => "operator_question",
            Kind::WaitingMessages => "waiting_messages",
        }
    }

    /// Whether a report is refused for it.
    fn refuses(self) -> bool {
        self != Kind::OperatorQuestion
    }
}

/// One thing that was positively read as open. What could not be read is stored
/// and never refuses, so it is not handed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Open {
    pub kind: Kind,
    /// Tells two of the same kind apart: a task, a worktree, a pull request, a
    /// message.
    pub which: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Finished.
    Taken,
    Refused,
    /// Coord's row reads `waiting_human`: only this session can act on the
    /// answer to its question.
    WaitingHuman,
}

impl Answer {
    /// `would` of the read-only check.
    pub fn word(self) -> &'static str {
        match self {
            Answer::Taken => "accept",
            Answer::Refused => "refuse",
            Answer::WaitingHuman => "record_waiting_human",
        }
    }
}

/// The turn a report is made in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Turn {
    /// The session is in one now.
    pub running: Read<bool>,
    /// When its newest turn was opened. `None`: that could not be read, and it
    /// counts as the turn of the report before.
    pub opened: Option<Ms>,
}

/// What one session was refused for. In memory only: a session whose tab
/// outlives a restart is refused anew, as often as before.
#[derive(Debug, Clone, Default)]
pub struct Refusals {
    of: Vec<Refusal>,
    /// The turn of the last refusal, and how many there were in it.
    turn: Option<Ms>,
    in_this_turn: u32,
}

#[derive(Debug, Clone)]
struct Refusal {
    what: Open,
    times: u32,
    last: Ms,
}

impl Refusal {
    /// A clock that was set back makes no report the same.
    fn was_just_now(&self, now: Ms) -> bool {
        (0..SAME_REPORT).contains(&(now - self.last))
    }
}

impl Refusals {
    /// What a report would get now. Counts nothing.
    ///
    /// It is refused only while the session is in a turn: then somebody is there
    /// to act on the answer, and nobody else should be finishing it.
    pub fn would(&self, turn: Turn, open: &[Open], now: Ms) -> Answer {
        let often = !self.is_another(turn) && self.in_this_turn >= REFUSALS_IN_A_TURN;
        let refuse = turn.running == Read::Known(true)
            && open.iter().any(|o| {
                o.kind.refuses()
                    && match self.of(o) {
                        Some(r) if r.was_just_now(now) => true,
                        Some(r) => r.times < REFUSALS && !often,
                        None => !often,
                    }
            });
        if refuse {
            Answer::Refused
        } else if open.iter().any(|o| o.kind == Kind::OperatorQuestion) {
            Answer::WaitingHuman
        } else {
            Answer::Taken
        }
    }

    /// The answer to a report. A refusal counts for everything it names.
    pub fn answer(&mut self, turn: Turn, open: &[Open], now: Ms) -> Answer {
        let answer = self.would(turn, open, now);
        if answer != Answer::Refused {
            return answer;
        }
        if self.is_another(turn) {
            self.in_this_turn = 0;
        }
        self.turn = turn.opened.or(self.turn);
        let mut counts = false;
        for o in open.iter().filter(|o| o.kind.refuses()) {
            match self.of.iter_mut().find(|r| r.what == *o) {
                Some(r) if r.was_just_now(now) => continue,
                Some(r) => {
                    r.times += 1;
                    r.last = now;
                }
                None => self.of.push(Refusal {
                    what: o.clone(),
                    times: 1,
                    last: now,
                }),
            }
            counts = true;
        }
        self.in_this_turn += u32::from(counts);
        answer
    }

    fn is_another(&self, turn: Turn) -> bool {
        let both = self.turn.zip(turn.opened);
        both.is_some_and(|(before, now)| before != now)
    }

    fn of(&self, open: &Open) -> Option<&Refusal> {
        self.of.iter().find(|r| r.what == *open)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::closing::{HOUR, SECOND};

    const IN_TURN: Turn = Turn {
        running: Read::Known(true),
        opened: Some(0),
    };

    fn turn(running: Read<bool>) -> Turn {
        Turn { running, ..IN_TURN }
    }

    fn open(kind: Kind, which: &str) -> Open {
        Open {
            kind,
            which: which.into(),
        }
    }

    #[test]
    fn it_is_refused_twice_for_the_same_thing_and_then_taken() {
        let task = [open(Kind::BackgroundWork, "b1")];
        let mut r = Refusals::default();
        assert_eq!(r.answer(IN_TURN, &task, 0), Answer::Refused);
        assert_eq!(r.answer(IN_TURN, &task, 3 * MINUTE), Answer::Refused);
        assert_eq!(r.answer(IN_TURN, &task, 6 * MINUTE), Answer::Taken);
        // Something else counts from the start.
        let tree = [open(Kind::OwnUnsavedWork, "D:/w")];
        assert_eq!(r.answer(IN_TURN, &tree, 7 * MINUTE), Answer::Refused);
    }

    #[test]
    fn three_reports_within_seconds_count_as_one() {
        let task = [open(Kind::BackgroundWork, "b1")];
        let mut r = Refusals::default();
        for second in [0, 5, 10] {
            assert_eq!(r.answer(IN_TURN, &task, second * SECOND), Answer::Refused);
        }
        assert_eq!(r.answer(IN_TURN, &task, 3 * MINUTE), Answer::Refused);
        // The second refusal, repeated at once, gets the same answer too.
        assert_eq!(
            r.answer(IN_TURN, &task, 3 * MINUTE + SECOND),
            Answer::Refused
        );
        assert_eq!(r.answer(IN_TURN, &task, 6 * MINUTE), Answer::Taken);
    }

    #[test]
    fn whoever_retries_without_a_pause_is_taken_too() {
        let task = [open(Kind::WakeUp, "")];
        let mut r = Refusals::default();
        let taken =
            (0..60).position(|i| r.answer(IN_TURN, &task, i * 10 * SECOND) == Answer::Taken);
        assert_eq!(taken, Some(24)); // after four minutes
    }

    #[test]
    fn outside_a_turn_nothing_is_refused() {
        let task = [open(Kind::BackgroundWork, "b1")];
        let mut r = Refusals::default();
        assert_eq!(r.answer(turn(Read::Known(false)), &task, 0), Answer::Taken);
        assert_eq!(r.answer(turn(Read::Unread), &task, 0), Answer::Taken);
    }

    #[test]
    fn an_open_question_is_recorded_and_never_refused() {
        let question = [open(Kind::OperatorQuestion, "q")];
        let mut r = Refusals::default();
        for running in [Read::Known(true), Read::Known(false), Read::Unread] {
            assert_eq!(r.answer(turn(running), &question, 0), Answer::WaitingHuman);
        }
        // Beside work that can still be saved, the work comes first.
        let both = [
            open(Kind::OperatorQuestion, "q"),
            open(Kind::OwnUnsavedWork, "D:/w"),
        ];
        assert_eq!(r.answer(IN_TURN, &both, 0), Answer::Refused);
        assert_eq!(r.answer(IN_TURN, &both, 3 * MINUTE), Answer::Refused);
        assert_eq!(r.answer(IN_TURN, &both, 6 * MINUTE), Answer::WaitingHuman);
    }

    /// What `r` answers to twelve reports three minutes apart, each with
    /// something new open.
    fn always_something_new(r: &mut Refusals, turn: Turn, from: Ms) -> Vec<Answer> {
        let reports = (0..12).map(|i| {
            let now = from + i * 3 * MINUTE;
            let message = [open(Kind::WaitingMessages, &now.to_string())];
            r.answer(turn, &message, now)
        });
        reports.collect()
    }

    #[test]
    fn four_refusals_in_one_turn_are_enough_whatever_is_open() {
        let mut r = Refusals::default();
        let refused = |answers: &[Answer]| {
            let first = answers.iter().take_while(|a| **a == Answer::Refused);
            let first = first.count();
            assert!(answers[first..].iter().all(|a| *a == Answer::Taken));
            first
        };
        assert_eq!(refused(&always_something_new(&mut r, IN_TURN, 0)), 4);
        // The turn whose opening cannot be read is the same one.
        let unread = Turn {
            opened: None,
            ..IN_TURN
        };
        assert_eq!(refused(&always_something_new(&mut r, unread, HOUR)), 0);
        // In another turn it is told again.
        let next = Turn {
            opened: Some(2 * HOUR),
            ..IN_TURN
        };
        assert_eq!(refused(&always_something_new(&mut r, next, 2 * HOUR)), 4);
    }

    #[test]
    fn the_fourth_refusal_repeated_at_once_is_the_same() {
        let mut r = Refusals::default();
        let message = |i: Ms| [open(Kind::WaitingMessages, &i.to_string())];
        for i in 0..4 {
            assert_eq!(r.answer(IN_TURN, &message(i), i), Answer::Refused);
        }
        assert_eq!(r.answer(IN_TURN, &message(3), 5), Answer::Refused);
        assert_eq!(r.answer(IN_TURN, &message(4), 5), Answer::Taken);
    }

    #[test]
    fn a_clock_set_back_does_not_make_every_report_the_same() {
        let task = [open(Kind::BackgroundWork, "b1")];
        let mut r = Refusals::default();
        assert_eq!(r.answer(IN_TURN, &task, HOUR), Answer::Refused);
        assert_eq!(r.answer(IN_TURN, &task, 0), Answer::Refused);
        assert_eq!(r.answer(IN_TURN, &task, 3 * MINUTE), Answer::Taken);
    }

    #[test]
    fn asking_what_a_report_would_get_counts_nothing() {
        let task = [open(Kind::PullRequest, "qontinui/qontinui-web#1")];
        let mut r = Refusals::default();
        for minute in 0..9 {
            assert_eq!(r.would(IN_TURN, &task, minute * MINUTE), Answer::Refused);
        }
        assert_eq!(r.answer(IN_TURN, &task, 9 * MINUTE), Answer::Refused);
    }
}
