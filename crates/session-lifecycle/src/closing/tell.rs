//! What coord is told about a finished tab, and when.
//!
//! Coord counts from these events which sessions are held and why, how many
//! closed by themselves, and how many of those closes were looked at again. Its
//! contract: `closed` comes directly after the session's last `close_eligible`.

use super::audit::Look;
use super::{reason, Decision, Facts, Finish, Ms, Reason, Step, LEFT_OPEN, MINUTE};

/// A session whose state goes back and forth is reported at most this often.
const AGAIN: Ms = 5 * MINUTE;

/// The words of an event's `phase`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Only its quiet time is left.
    CloseEligible,
    /// The runner closed it, read back.
    Closed,
    /// Something holds it and it is on the list, or it still waits three hours
    /// after its finish. Or its user keeps it, which is no cause for an alarm.
    Held,
    /// A close that was near is not, or a hold ended without a close.
    Waiting,
    /// The tab ended some other way.
    Gone,
    /// The runner looked again at a session it had closed.
    Audited,
}

impl Phase {
    pub fn word(self) -> &'static str {
        match self {
            Phase::CloseEligible => "close_eligible",
            Phase::Closed => "closed",
            Phase::Held => "held",
            Phase::Waiting => "waiting",
            Phase::Gone => "gone",
            Phase::Audited => "audited",
        }
    }

    /// The phase a stored word stands for. `None` for a word of another build.
    pub fn from_word(word: &str) -> Option<Self> {
        [
            Phase::CloseEligible,
            Phase::Closed,
            Phase::Held,
            Phase::Waiting,
            Phase::Gone,
            Phase::Audited,
        ]
        .into_iter()
        .find(|phase| phase.word() == word)
    }
}

/// How a tab ended that the closer did not close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// Somebody asked for it: the X, a command, the page.
    ByAPerson,
    ByARestart,
    /// Claude Code left by itself, or somebody typed `/exit`.
    Exited,
}

/// One event about one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub phase: Phase,
    /// The row of D3 that decided.
    pub rule: Option<String>,
    pub reasons: Vec<&'static str>,
    pub action: Option<&'static str>,
    /// Its `event_kind` is `false_close` and not `lifecycle`.
    pub false_close: bool,
}

impl Event {
    fn of(phase: Phase, decision: &Decision) -> Self {
        Event {
            phase,
            rule: Some(decision.rule()),
            reasons: reason::words(&decision.reasons),
            action: None,
            false_close: false,
        }
    }
}

/// What coord was told last about a session. A hold it was told of outlives the
/// finish it was about: coord believes in it until it hears something else.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Told {
    last: Option<(Phase, Ms)>,
    reasons: Vec<&'static str>,
}

impl Told {
    /// From what was stored with the session.
    pub fn of(phase: Phase, at: Ms, reasons: Vec<&'static str>) -> Self {
        Told {
            last: Some((phase, at)),
            reasons,
        }
    }

    pub fn last(&self) -> Option<(Phase, Ms)> {
        self.last
    }

    pub fn reasons(&self) -> &[&'static str] {
        &self.reasons
    }

    fn phase(&self) -> Option<Phase> {
        self.last.map(|(phase, _)| phase)
    }

    /// Coord believes in a hold or in a near close.
    fn awaits_an_end(&self) -> bool {
        matches!(self.phase(), Some(Phase::CloseEligible | Phase::Held))
    }

    fn note(&mut self, event: &Event, now: Ms) {
        self.last = Some((event.phase, now));
        self.reasons.clone_from(&event.reasons);
    }
}

/// What coord has to hear about this decision. Called on every pass; most of
/// them say nothing. A session that has reported finished again begins anew at
/// coord, so what was told about its finish before is told once more.
pub fn news(told: &mut Told, decision: &Decision, f: &Facts) -> Option<Event> {
    let near = match decision.step {
        // `/exit` failed before: said together with `closed` when it works, so
        // that a try that fails again does not end the hold.
        Step::Close if f.exit_failed.is_some() => return None,
        Step::Close => true,
        Step::Wait => decision.reason.is_none(),
        Step::Elsewhere | Step::NotFinished | Step::List => false,
    };
    let left_open = matches!(f.finish, Finish::Standing { at } if f.now - at >= LEFT_OPEN);
    // Coord counts every finished session that stays open, until it hears that
    // its user keeps it.
    let its_user_keeps_it = decision.reason == Some(Reason::Exempt);
    let phase = if near && !f.person {
        Phase::CloseEligible
    } else if decision.step == Step::List
        || its_user_keeps_it
        || (decision.step == Step::Wait && !near && left_open)
    {
        Phase::Held
    } else {
        Phase::Waiting
    };
    let event = Event::of(phase, decision);
    let finished_again = !its_user_keeps_it
        && matches!(
            (f.finish, told.last),
            (Finish::Standing { at }, Some((_, told_at))) if told_at < at && at <= f.now
        );
    let is_news = finished_again
        || match phase {
            Phase::CloseEligible => told.phase() != Some(phase),
            Phase::Held => told.phase() != Some(phase) || told.reasons != event.reasons,
            _ => told.awaits_an_end(),
        };
    let too_soon = told.last.is_some_and(|(_, at)| f.now - at < AGAIN);
    if !is_news || (too_soon && phase != Phase::CloseEligible) {
        return None;
    }
    told.note(&event, f.now);
    Some(event)
}

/// The session reported something else than finished, so nothing is decided about
/// it any more. What coord still believes ends here.
pub fn let_go(told: &mut Told, now: Ms) -> Option<Event> {
    let event = Event {
        phase: Phase::Waiting,
        rule: None,
        reasons: Vec::new(),
        action: None,
        false_close: false,
    };
    told.awaits_an_end().then(|| {
        told.note(&event, now);
        event
    })
}

/// After the read-back of a close the closer made. A tab a person used gets no
/// `close_eligible`, so that the time between the two keeps meaning sessions
/// nobody attended.
pub fn closed(told: &mut Told, decision: &Decision, f: &Facts) -> Vec<Event> {
    let mut events = Vec::with_capacity(2);
    if !f.person && told.phase() != Some(Phase::CloseEligible) {
        events.push(Event::of(Phase::CloseEligible, decision));
    }
    let closed = Event {
        action: Some("runner"),
        ..Event::of(Phase::Closed, decision)
    };
    told.note(&closed, f.now);
    events.push(closed);
    events
}

/// The tab ended some other way.
pub fn gone(how: Ended) -> Event {
    Event {
        phase: Phase::Gone,
        rule: None,
        reasons: Vec::new(),
        action: Some(match how {
            Ended::ByAPerson => "person",
            Ended::ByARestart => "restart",
            Ended::Exited => "exited",
        }),
        false_close: false,
    }
}

/// A look at a closed session was made. `left_open` names what the close ended;
/// empty when it ended nothing.
pub fn looked(look: Look, left_open: Vec<&'static str>) -> Event {
    Event {
        phase: Phase::Audited,
        rule: None,
        action: Some(look.word()),
        false_close: !left_open.is_empty(),
        reasons: left_open,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{at, finished, AGO, NOW};
    use super::super::{
        decide, Claude, ExitFailed, Holds, OwnWork, Prompt, Read, Status, EXIT_TRIES, HOUR,
    };
    use super::*;

    /// The phases said over a row of passes.
    fn said(told: &mut Told, passes: &[Facts]) -> Vec<&'static str> {
        let mut holds = Holds::default();
        let mut words = Vec::new();
        for f in passes {
            let decision = decide(f, &holds);
            words.extend(news(told, &decision, f).map(|e| e.phase.word()));
            holds = decision.holds;
        }
        words
    }

    fn running(mut f: Facts) -> Facts {
        f.claude = Claude::Says(Status::Shell);
        f
    }

    #[test]
    fn a_near_close_is_said_once_and_closed_comes_directly_after_it() {
        let mut told = Told::default();
        let quiet = [at(finished(), NOW - AGO + 1), finished()];
        assert_eq!(said(&mut told, &quiet), ["close_eligible"]);

        let f = finished();
        let events = closed(&mut told, &decide(&f, &Holds::default()), &f);
        let words: Vec<_> = events.iter().map(|e| e.phase.word()).collect();
        assert_eq!(words, ["closed"]);
        assert_eq!(events[0].action, Some("runner"));
        assert_eq!(events[0].rule.as_deref(), Some("row_9"));
    }

    #[test]
    fn a_close_nobody_announced_is_said_with_both() {
        let f = finished();
        let mut told = Told::of(Phase::Held, NOW - HOUR, vec!["exit_stuck"]);
        let events = closed(&mut told, &decide(&f, &Holds::default()), &f);
        let words: Vec<_> = events.iter().map(|e| e.phase.word()).collect();
        assert_eq!(words, ["close_eligible", "closed"]);
    }

    #[test]
    fn a_tab_a_person_used_is_closed_without_a_near_close() {
        let mut f = finished();
        f.person = true;
        f.now += HOUR;
        let mut told = Told::default();
        assert_eq!(said(&mut told, std::slice::from_ref(&f)), [""; 0]);
        let events = closed(&mut told, &decide(&f, &Holds::default()), &f);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].phase, Phase::Closed);
    }

    #[test]
    fn a_near_close_that_is_not_near_any_more_waits_and_begins_anew() {
        let mut told = Told::default();
        let passes = [
            finished(),
            running(at(finished(), NOW + 6 * MINUTE)),
            at(finished(), NOW + 7 * MINUTE),
        ];
        assert_eq!(
            said(&mut told, &passes),
            ["close_eligible", "waiting", "close_eligible"]
        );
    }

    #[test]
    fn going_back_and_forth_is_not_said_every_time() {
        let mut told = Told::default();
        let passes: Vec<Facts> = (0..20)
            .map(|i| {
                let f = at(finished(), NOW + i * MINUTE / 2);
                if i % 2 == 0 {
                    f
                } else {
                    running(f)
                }
            })
            .collect();
        assert_eq!(said(&mut told, &passes).len(), 3);
    }

    /// Coord would count it as left open otherwise, and raise an alarm.
    #[test]
    fn a_session_its_user_keeps_is_said_once_with_that_reason() {
        let mut kept = finished();
        kept.exempt = Read::Known(true);
        let mut told = Told::default();
        let days: Vec<Facts> = (0..50).map(|h| at(kept.clone(), NOW + h * HOUR)).collect();
        assert_eq!(said(&mut told, &days), ["held"]);
        assert_eq!(told.reasons(), ["overlord_exempt"]);
        // Its user lets go of it.
        let free = at(finished(), NOW + 50 * HOUR);
        assert_eq!(said(&mut told, &[free]), ["close_eligible"]);
    }

    #[test]
    fn a_hold_is_said_when_listed_and_again_when_its_reasons_change() {
        let mut own_work = finished();
        own_work.own_work = OwnWork::OnlyHere;
        let mut told = Told::default();
        let mut and_a_draft = at(own_work.clone(), NOW + 3 * HOUR);
        and_a_draft.prompt = Read::Known(Prompt::UnsentText);
        let later = at(own_work.clone(), NOW + HOUR);
        assert_eq!(
            said(&mut told, &[own_work.clone(), later, and_a_draft.clone()]),
            ["held", "held"]
        );
        assert_eq!(told.reasons, ["unsent_text", "own_unsaved_work"]);
        // Saved now: only the quiet time is left.
        assert_eq!(
            said(&mut told, &[at(finished(), NOW + 4 * HOUR)]),
            ["close_eligible"]
        );
    }

    /// The session as it is `after` its next finish, which came at `NOW + HOUR`.
    fn finished_again(mut f: Facts, after: Ms) -> Facts {
        f.finish = Finish::Standing { at: NOW + HOUR };
        at(f, NOW + HOUR + after)
    }

    #[test]
    fn a_hold_is_said_again_for_the_next_finish_and_then_not_any_more() {
        let mut own_work = finished();
        own_work.own_work = OwnWork::OnlyHere;
        let mut told = Told::default();
        let passes: Vec<Facts> = std::iter::once(own_work.clone())
            .chain((1..60).map(|minute| finished_again(own_work.clone(), minute * MINUTE)))
            .collect();
        assert_eq!(said(&mut told, &passes), ["held", "held"]);
    }

    #[test]
    fn the_other_states_are_said_again_for_the_next_finish_too() {
        for phase in [Phase::CloseEligible, Phase::Waiting, Phase::Gone] {
            let mut told = Told::of(phase, NOW, vec![]);
            let quiet = |after| finished_again(finished(), after);
            let passes = [quiet(MINUTE), quiet(2 * MINUTE)];
            assert_eq!(said(&mut told, &passes), ["close_eligible"], "{phase:?}");
        }
        let mut told = Told::of(Phase::Waiting, NOW, vec![]);
        let busy = |after| running(finished_again(finished(), after));
        let passes = [busy(MINUTE), busy(20 * MINUTE)];
        assert_eq!(said(&mut told, &passes), ["waiting"]);
        // A finish of a clock that is ahead is said when its time has come.
        let mut told = Told::of(Phase::Waiting, NOW, vec![]);
        assert!(said(&mut told, &[busy(-MINUTE)]).is_empty());
        assert_eq!(said(&mut told, &[busy(0)]), ["waiting"]);
    }

    #[test]
    fn a_session_its_user_keeps_is_not_said_again_for_the_next_finish() {
        let mut kept = finished();
        kept.exempt = Read::Known(true);
        let mut told = Told::default();
        let next = finished_again(kept.clone(), HOUR);
        assert_eq!(said(&mut told, &[kept, next]), ["held"]);
    }

    #[test]
    fn what_still_waits_is_held_three_hours_after_the_finish() {
        let f = finished();
        let Finish::Standing { at: finish } = f.finish else {
            unreachable!()
        };
        let mut told = Told::default();
        let mut wake = f.clone();
        let Read::Known(t) = &mut wake.transcript else {
            unreachable!()
        };
        t.schedule.wake_up = Some(finish + 10 * HOUR);
        let before = at(wake.clone(), finish + LEFT_OPEN - 1);
        assert_eq!(said(&mut told, &[before]), [""; 0]);
        let after = at(wake, finish + LEFT_OPEN);
        assert_eq!(said(&mut told, &[after]), ["held"]);
        assert_eq!(told.reasons, ["wake_up_pending"]);
    }

    #[test]
    fn a_listed_session_that_starts_a_turn_ends_its_hold() {
        let mut listed = finished();
        listed.own_work = OwnWork::OnlyHere;
        let mut told = Told::default();
        assert_eq!(said(&mut told, &[listed.clone()]), ["held"]);
        let mut turn = at(listed, NOW + HOUR);
        let Read::Known(t) = &mut turn.transcript else {
            unreachable!()
        };
        t.last_turn_opened = Some(NOW + HOUR - MINUTE);
        assert_eq!(said(&mut told, &[turn]), ["waiting"]);
    }

    #[test]
    fn what_coord_believes_ends_when_the_session_goes_on() {
        let mut told = Told::of(Phase::Held, NOW, vec!["own_unsaved_work"]);
        let event = let_go(&mut told, NOW + 1).unwrap();
        assert_eq!(event.phase, Phase::Waiting);
        assert_eq!(event.rule, None);
        assert_eq!(let_go(&mut told, NOW + 2), None);
        assert_eq!(let_go(&mut Told::default(), NOW), None);
    }

    #[test]
    fn a_failed_exit_keeps_its_hold_over_every_further_try() {
        let mut f = finished();
        f.exit_failed = Some(ExitFailed {
            stuck: true,
            times: EXIT_TRIES,
            first: NOW - MINUTE,
            last: NOW,
        });
        let mut told = Told::default();
        let again = at(f.clone(), NOW + HOUR);
        assert_eq!(decide(&again, &Holds::default()).step, Step::Close);
        assert_eq!(said(&mut told, &[f, again]), ["held"]);
    }

    #[test]
    fn a_stored_phase_reads_back() {
        for phase in [Phase::CloseEligible, Phase::Held, Phase::Gone] {
            assert_eq!(Phase::from_word(phase.word()), Some(phase));
        }
        assert_eq!(Phase::from_word("not_a_phase"), None);
    }

    #[test]
    fn the_other_events() {
        assert_eq!(gone(Ended::ByARestart).action, Some("restart"));
        assert!(!looked(Look::AfterOneHour, vec![]).false_close);
        let found = looked(Look::AfterTwentyHours, vec!["wake_up_pending"]);
        assert!(found.false_close);
        assert_eq!(found.action, Some("look_20h"));
        assert_eq!(found.phase.word(), "audited");
    }
}
