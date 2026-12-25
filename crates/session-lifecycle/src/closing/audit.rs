//! Did a close end something after all (D8)?
//!
//! One hour and twenty hours after every close the runner made it looks again, at
//! what was open **at the close**. What happened later does not count: a
//! question asked, a message sent or a file changed afterwards ended nothing.
//! One such close pauses closing on this computer.

use super::schedule::Ahead;
use super::{reason, Ms, Reason, HOUR};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    AfterOneHour,
    AfterTwentyHours,
}

impl Look {
    pub fn word(self) -> &'static str {
        match self {
            Look::AfterOneHour => "look_1h",
            Look::AfterTwentyHours => "look_20h",
        }
    }
}

/// The look that is due. One that was missed while the runner was down is made
/// late, the first before the second.
pub fn due(closed_at: Ms, first_done: bool, second_done: bool, now: Ms) -> Option<Look> {
    if !first_done && now >= closed_at + HOUR {
        Some(Look::AfterOneHour)
    } else if !second_done && now >= closed_at + 20 * HOUR {
        Some(Look::AfterTwentyHours)
    } else {
        None
    }
}

/// What a look found. A look that could not read one of these was not made; it
/// is tried again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Found {
    pub closed_at: Ms,
    /// Claude Code's record could not be read at the close, and in the transcript
    /// up to then the last turn had not ended.
    pub turn_open: bool,
    /// The same: something it had started had not reported its end.
    pub background_open: bool,
    /// The transcript up to the close: what it had armed.
    pub schedule: Ahead,
    /// When a question was asked that is still open and that no gate carries.
    pub question_asked: Option<Ms>,
    /// The oldest work in its own worktree that exists only there.
    pub only_here_since: Option<Ms>,
}

/// What the close ended, in the words of the reasons. Empty: nothing.
pub fn left_open(f: &Found) -> Vec<&'static str> {
    let before = |at: Option<Ms>| at.is_some_and(|at| at <= f.closed_at);
    let mut found = Vec::new();
    if f.turn_open || f.background_open {
        found.push(Reason::BackgroundWork);
    }
    if f.schedule.repeating {
        found.push(Reason::RepeatingSchedule);
    }
    if f.schedule.wakes(f.closed_at) {
        found.push(Reason::WakeUpPending);
    }
    if before(f.only_here_since) {
        found.push(Reason::OwnUnsavedWork);
    }
    let mut words = reason::words(&found);
    if before(f.question_asked) {
        words.push(QUESTION);
    }
    words
}

/// The page's word for a session that waits for the operator. No tab is ever
/// held for it, so it is not a [`Reason`].
const QUESTION: &str = "operator_question_open";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_looks_come_after_one_and_after_twenty_hours_late_if_need_be() {
        assert_eq!(due(0, false, false, HOUR - 1), None);
        assert_eq!(due(0, false, false, HOUR), Some(Look::AfterOneHour));
        assert_eq!(due(0, false, false, 90 * HOUR), Some(Look::AfterOneHour));
        assert_eq!(due(0, true, false, 20 * HOUR - 1), None);
        assert_eq!(due(0, true, false, 90 * HOUR), Some(Look::AfterTwentyHours));
        assert_eq!(due(0, true, true, 90 * HOUR), None);
    }

    #[test]
    fn a_clean_close_ended_nothing() {
        assert_eq!(left_open(&Found::default()), [""; 0]);
    }

    #[test]
    fn whatever_was_open_at_the_close_is_named() {
        let f = Found {
            closed_at: 1_000,
            turn_open: true,
            background_open: true,
            schedule: Ahead {
                wake_up: Some(5_000),
                repeating: true,
            },
            question_asked: Some(900),
            only_here_since: Some(1_000),
        };
        assert_eq!(
            left_open(&f),
            [
                "background_work",
                "repeating_schedule",
                "wake_up_pending",
                "own_unsaved_work",
                "operator_question_open"
            ]
        );
    }

    #[test]
    fn what_came_after_the_close_does_not_count() {
        let f = Found {
            closed_at: 1_000,
            question_asked: Some(1_001),
            only_here_since: Some(1_001),
            ..Found::default()
        };
        assert_eq!(left_open(&f), [""; 0]);
    }
}
