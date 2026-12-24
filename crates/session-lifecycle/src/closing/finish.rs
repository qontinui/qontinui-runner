//! The answer to a finish report (D2): taken, refused with what is still open,
//! or recorded as waiting for the operator.
//!
//! A session that reports finished is still in its turn, knows what it did, and
//! can put right what is open at once. Later nobody is there to do it.

use super::{Ms, Read, MINUTE};

/// A session is refused this often for the same thing. Then its report is taken
/// and what is open is stored, so a wrong reading costs a step, never a loop.
const REFUSALS: u32 = 2;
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
    /// Unanswered, and no gate carries the answer.
    OperatorQuestion,
    WaitingMessages,
    /// Other programs it started. They end with the tab.
    Programs,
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
            Kind::OperatorQuestion => "operator_question",
            Kind::WaitingMessages => "waiting_messages",
            Kind::Programs => "programs",
        }
    }

    /// Whether a report is refused for it.
    fn refuses(self) -> bool {
        !matches!(self, Kind::OperatorQuestion | Kind::Programs)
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

/// What one session was refused for. In memory only: a restart ends the session
/// anyway.
#[derive(Debug, Clone, Default)]
pub struct Refusals(Vec<Refusal>);

#[derive(Debug, Clone)]
struct Refusal {
    what: Open,
    times: u32,
    last: Ms,
}

impl Refusals {
    /// What a report would get now. Counts nothing.
    ///
    /// It is refused only while the session is in a turn: then somebody is there
    /// to act on the answer, and nobody else should be finishing it.
    pub fn would(&self, in_turn: Read<bool>, open: &[Open], now: Ms) -> Answer {
        let refuse = in_turn == Read::Known(true)
            && open.iter().any(|o| {
                o.kind.refuses()
                    && self
                        .of(o)
                        .is_none_or(|r| r.times < REFUSALS || now - r.last < SAME_REPORT)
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
    pub fn answer(&mut self, in_turn: Read<bool>, open: &[Open], now: Ms) -> Answer {
        let answer = self.would(in_turn, open, now);
        if answer == Answer::Refused {
            for o in open.iter().filter(|o| o.kind.refuses()) {
                match self.0.iter_mut().find(|r| r.what == *o) {
                    Some(r) if now - r.last < SAME_REPORT => {}
                    Some(r) => {
                        r.times += 1;
                        r.last = now;
                    }
                    None => self.0.push(Refusal {
                        what: o.clone(),
                        times: 1,
                        last: now,
                    }),
                }
            }
        }
        answer
    }

    fn of(&self, open: &Open) -> Option<&Refusal> {
        self.0.iter().find(|r| r.what == *open)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::closing::SECOND;

    const IN_TURN: Read<bool> = Read::Known(true);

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
        assert_eq!(r.answer(Read::Known(false), &task, 0), Answer::Taken);
        assert_eq!(r.answer(Read::Unread, &task, 0), Answer::Taken);
    }

    #[test]
    fn an_open_question_is_recorded_and_never_refused() {
        let question = [open(Kind::OperatorQuestion, "q")];
        let mut r = Refusals::default();
        for in_turn in [IN_TURN, Read::Known(false), Read::Unread] {
            assert_eq!(r.answer(in_turn, &question, 0), Answer::WaitingHuman);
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

    #[test]
    fn programs_never_refuse() {
        let programs = [open(Kind::Programs, "node.exe")];
        assert_eq!(
            Refusals::default().answer(IN_TURN, &programs, 0),
            Answer::Taken
        );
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
