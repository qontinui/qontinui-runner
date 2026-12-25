use session_lifecycle::closing::{
    Claude, Finish, FirstResult, Holds, OffBy, OwnWork, Prompt, Status, Step, Switch, Transcript,
    HOUR,
};
use uuid::Uuid;

use super::super::standing::Status as Word;
use super::*;

pub const NOW: Ms = 1_000 * HOUR;
const FINISHED: Ms = NOW - HOUR;

const MARK: Option<Mark> = Some(Mark {
    at: FINISHED,
    synced: true,
});

fn about() -> Option<Subject> {
    Some(Subject {
        session_id: Uuid::from_u128(7),
        tenant_id: None,
    })
}

fn says(status: Word, since: Ms) -> Read<Option<CoordRow>> {
    Read::Known(Some(CoordRow {
        status,
        since: Some(since),
    }))
}

/// Nothing holds it, except what `own_work` says.
pub fn facts(finish: Finish, own_work: OwnWork) -> Facts {
    Facts {
        now: NOW,
        finish,
        elsewhere: None,
        exempt: Read::Known(false),
        opened_at: Some(0),
        question_open: Read::Known(false),
        coord_reads_finished: Read::Known(true),
        first_result: FirstResult::Nothing,
        claude: Claude::Says(Status::Idle),
        transcript: Read::Known(Transcript {
            last_work: Some(FINISHED),
            turn_ended: true,
            ..Transcript::default()
        }),
        prompt: Read::Known(Prompt::Clear),
        own_work,
        person: false,
        last_input: None,
        last_in_front: None,
        switch: Switch::On,
        exit_failed: None,
    }
}

pub const STANDING: Finish = Finish::Standing { at: FINISHED };

pub fn leaving<'a>(decision: &'a Decision, facts: &'a Facts, was: Before, at: Ms) -> Leaving<'a> {
    Leaving {
        decision,
        facts,
        was,
        on_request: false,
        at,
    }
}

/// What coord is to hear, each with its action.
pub fn said(s: &State) -> Vec<String> {
    let words = s.memory.unsent.iter().map(|waiting| {
        let word = |key: &str| waiting.body[key].as_str().unwrap_or("-").to_string();
        format!("{} {}", word("phase"), word("action"))
    });
    words.collect()
}

/// A state in which session `s` has finished and is known to coord.
pub fn finished() -> State {
    let mut s = State::default();
    s.settle("s", MARK, Read::Unread, about(), true, NOW);
    s
}

/// The same, and coord was told that its work holds it.
fn held() -> State {
    let mut s = finished();
    let (decision, event) = s
        .judge("s", &facts(STANDING, OwnWork::OnlyHere), None, true)
        .unwrap();
    assert_eq!(decision.step, Step::List);
    assert_eq!(event.unwrap().phase.word(), "held");
    s
}

#[test]
fn a_mark_is_remembered_with_its_place_at_coord() {
    let s = finished();
    let kept = &s.memory.sessions["s"];
    assert_eq!((kept.finish, kept.coord), (Some(FINISHED), about()));
}

#[test]
fn a_finish_only_coord_has_is_taken_over() {
    let mut s = State::default();
    let row = says(Word::Finished, FINISHED);
    let settled = s.settle("s", None, row, about(), true, NOW);
    assert_eq!(settled.record, Some(ToRecord::Adopt(FINISHED)));
    assert_eq!(s.memory.sessions["s"].finish, Some(FINISHED));
}

#[test]
fn a_later_report_drops_the_mark_and_ends_the_hold_at_coord() {
    let mut s = held();
    let row = says(Word::Other, FINISHED + HOUR / 2);
    let settled = s.settle("s", MARK, row, about(), true, NOW + HOUR);
    assert_eq!(settled.record, Some(ToRecord::Drop(FINISHED)));
    assert_eq!(settled.event.unwrap().phase.word(), "waiting");
    // Said and done once.
    let again = s.settle("s", None, row, about(), true, NOW + HOUR);
    assert_eq!(again, Settled::default());
}

#[test]
fn a_tool_call_after_the_finish_takes_it_back_and_is_told() {
    let mut s = held();
    let row = says(Word::Other, FINISHED + 60_000);
    let settled = s.settle("s", MARK, row, about(), true, NOW);
    assert_eq!(settled.record, Some(ToRecord::Drop(FINISHED)));
    let kept = &s.memory.sessions["s"];
    assert_eq!(kept.the_finish(), Some(Finish::TakenBack { at: NOW }));
    assert_eq!(kept.to_say, Some(ToSay::WorkedOn));
    // The next pass, when the mark is gone, leaves it so.
    let again = s.settle("s", None, row, about(), true, NOW + 1);
    assert_eq!(again, Settled::default());
    assert_eq!(s.memory.sessions["s"].taken_back, Some(NOW));
}

#[test]
fn those_that_have_to_hear_something_take_turns() {
    let mut s = State::default();
    let ids = || ["a", "b", "c", "d", "e"].map(String::from).to_vec();
    assert_eq!(s.next_to_tell(ids(), 2, NOW), ["a", "b"]);
    assert_eq!(s.next_to_tell(ids(), 2, NOW + 1), ["c", "d"]);
    assert_eq!(s.next_to_tell(ids(), 2, NOW + 2), ["e", "a"]);
}

#[test]
fn a_look_at_an_older_finish_decides_nothing() {
    let mut s = finished();
    let older = Finish::Standing { at: FINISHED - 1 };
    assert!(s
        .judge("s", &facts(older, OwnWork::Saved), None, true)
        .is_none());
    let none = s.judge("other", &facts(STANDING, OwnWork::Saved), None, true);
    assert!(none.is_none());
}

#[test]
fn a_finish_that_does_not_stand_is_taken_back_in_the_memory() {
    let mut s = finished();
    let mut asked = facts(STANDING, OwnWork::Saved);
    asked.question_open = Read::Known(true);
    let (decision, _) = s.judge("s", &asked, None, true).unwrap();
    assert_eq!(decision.step, Step::NotFinished);
    let kept = &s.memory.sessions["s"];
    assert_eq!((kept.finish, kept.taken_back), (None, Some(NOW)));
    // The session itself asked the question.
    assert_eq!(kept.to_say, None);
    // Coord has not heard yet. That does not bring the finish back.
    let row = says(Word::Finished, FINISHED);
    let settled = s.settle("s", None, row, about(), true, NOW + 1);
    assert_eq!(settled, Settled::default());
    assert_eq!(s.memory.sessions["s"].taken_back, Some(NOW));
}

#[test]
fn a_session_is_told_once_why_its_finish_no_longer_counts() {
    let head = |sha: &str| Head {
        pull_request: "o/r#1".into(),
        sha: sha.into(),
    };
    let came_back = |sha: &str| {
        Some(Awaited {
            heads: vec![head(sha)],
            complete: false,
        })
    };
    let mut s = finished();
    let mut red = facts(STANDING, OwnWork::Saved);
    red.first_result = FirstResult::Red;
    s.judge("s", &red, came_back("aa"), true).unwrap();
    // It does not know yet. A new finish before it was told is looked at like
    // the first one.
    assert_eq!(s.memory.sessions["s"].red_to_say, [head("aa")]);
    let next = s.memory.finished("s", FINISHED).clone();
    assert_eq!((next.to_say, next.red_to_say), (None, vec![]));
    assert_eq!(next.told_red, []);
    s.judge("s", &red, came_back("aa"), true).unwrap();
    assert_eq!(
        s.take_to_say("s"),
        Some(ToSay::RedResult(vec!["o/r#1".into()]))
    );
    assert_eq!(s.take_to_say("s"), None);
    // Typing it may still fail.
    assert_eq!(s.memory.sessions["s"].told_red, []);
    s.heard("s");
    // It stays known through the next finish, and through a report of something
    // else in between.
    assert_eq!(s.memory.finished("s", NOW + 5).told_red, [head("aa")]);
    s.memory.let_go("s");
    assert_eq!(s.memory.finished("s", FINISHED).told_red, [head("aa")]);
    // The next head takes the place of the one before.
    s.judge("s", &red, came_back("bb"), true).unwrap();
    s.take_to_say("s");
    s.heard("s");
    assert_eq!(s.memory.sessions["s"].told_red, [head("bb")]);

    let mut s = finished();
    let mut later = facts(STANDING, OwnWork::Saved);
    later.transcript = Read::Known(Transcript {
        last_turn_opened: Some(FINISHED + 60_000),
        ..Transcript::default()
    });
    s.judge("s", &later, came_back("aa"), true).unwrap();
    assert_eq!(s.take_to_say("s"), Some(ToSay::WorkedOn));
    s.heard("s");
    assert_eq!(s.memory.sessions["s"].told_red, []);

    // The sentence about the red head gives way to another one.
    let mut s = finished();
    s.judge("s", &red, came_back("aa"), true).unwrap();
    s.worked_on("s", None, NOW + 1);
    assert_eq!(s.take_to_say("s"), Some(ToSay::WorkedOn));
    s.heard("s");
    assert_eq!(s.memory.sessions["s"].told_red, []);
}

#[test]
fn a_refused_report_after_which_the_session_worked_on_is_like_a_finish_taken_back() {
    let mut s = State::default();
    s.worked_on("s", about(), NOW);
    let kept = &s.memory.sessions["s"];
    assert_eq!(kept.the_finish(), Some(Finish::TakenBack { at: NOW }));
    assert_eq!(kept.coord, about());
    assert_eq!(s.take_to_say("s"), Some(ToSay::WorkedOn));
}

#[test]
fn what_was_open_at_the_report_is_kept_with_the_finish() {
    use session_lifecycle::closing::finish::{Kind, Turn};

    use super::super::open_things::Thing;
    use super::super::reports::Report;
    let things = [Thing::open(Kind::WakeUp, "9", "a wake-up".into(), "")];
    let mut s = State::default();
    let report = Report {
        at: FINISHED - 2_000,
        reason: None,
        turn: Turn {
            running: Read::Known(false),
            opened: None,
        },
        things: &things,
        keep: true,
        finish: None,
        taken_back: None,
    };
    s.reports.answer("s", &report);
    s.settle("s", MARK, Read::Unread, about(), true, NOW);
    assert_eq!(s.memory.sessions["s"].open_at_finish, ["a wake-up"]);
    // The next pass does not lose it.
    s.settle("s", MARK, Read::Unread, about(), true, NOW + 1);
    assert_eq!(s.memory.sessions["s"].open_at_finish, ["a wake-up"]);
}

#[test]
fn failures_count_for_their_own_finish_only() {
    let mut s = finished();
    s.close_failed("s", false, NOW);
    s.close_failed("s", true, NOW + HOUR);
    let failed = s.exit_failed("s", Some(FINISHED)).unwrap();
    assert_eq!((failed.times, failed.stuck), (2, true));
    assert_eq!((failed.first, failed.last), (NOW, NOW + HOUR));
    let later = Some(Mark {
        at: NOW,
        synced: true,
    });
    s.settle("s", later, Read::Unread, about(), true, NOW);
    assert_eq!(s.exit_failed("s", Some(NOW)), None);
    s.close_failed("s", true, NOW);
    assert_eq!(s.exit_failed("s", Some(NOW)).unwrap().times, 1);
    s.close_failed("nobody", true, NOW);
    assert_eq!(s.failed.len(), 1);
}

#[test]
fn a_close_is_told_and_waits_for_its_two_looks() {
    let mut s = finished();
    let facts = facts(STANDING, OwnWork::Saved);
    let (decision, near) = s.judge("s", &facts, None, true).unwrap();
    assert_eq!(decision.step, Step::Close);
    assert_eq!(near.unwrap().phase.word(), "close_eligible");
    let was = Before {
        process_started: Some(7),
        trees: vec!["D:/w".into()],
        nothing_ran: true,
    };
    s.left("s", leaving(&decision, &facts, was.clone(), NOW + 5));
    // Coord hears of it when the tab is gone.
    assert_eq!(said(&s), [""; 0]);
    let closed = s.left_tab_is_gone("s");
    assert_eq!(closed, Some((ClosedBy::Runner, NOW + 5)));
    assert_eq!(said(&s), ["closed runner"]);
    assert_eq!(s.memory.unsent[0].about, about().unwrap());
    assert!(s.memory.sessions.is_empty());
    let close = Closed {
        claude_session_id: "s".into(),
        coord: about(),
        at: NOW + 5,
        was,
        ..Closed::default()
    };
    assert_eq!(s.memory.closes, [close]);
    // Its record closes a moment later. That is no news.
    assert_eq!(s.ended("s", Ended::Exited, NOW + 6), None);
}

#[test]
fn what_a_person_ordered_is_not_a_close_of_the_closer() {
    let mut s = finished();
    let facts = facts(STANDING, OwnWork::Saved);
    // The closer had decided already when the order came.
    let (decision, _) = s.judge("s", &facts, None, true).unwrap();
    let order = |s: &mut State, id| s.ended_by_order(id, String::new(), NOW);
    assert_eq!(order(&mut s, "s"), ClosedBy::Person);
    s.left("s", leaving(&decision, &facts, Before::default(), NOW + 1));
    assert_eq!(s.left_tab_is_gone("s"), None);
    // So nobody looks at it again, and nothing is said twice.
    assert_eq!(s.memory.closes, []);
    assert_eq!(order(&mut s, "s"), ClosedBy::Person);
    assert_eq!(order(&mut s, "never finished"), ClosedBy::Person);
    assert_eq!(said(&s), ["gone person"]);
}

#[test]
fn an_order_about_the_tab_the_closer_has_emptied_does_not_hide_the_close() {
    let mut s = finished();
    let facts = facts(STANDING, OwnWork::Saved);
    let (decision, _) = s.judge("s", &facts, None, true).unwrap();
    s.left("s", leaving(&decision, &facts, Before::default(), NOW));
    let by = s.ended_by_order("s", String::new(), NOW + 1);
    assert_eq!(by, ClosedBy::Runner);
    assert_eq!(said(&s), ["closed runner"]);
    assert_eq!(s.memory.closes.len(), 1);
}

/// It may be another one, so its end is not the closer's.
#[test]
fn a_session_that_runs_again_in_the_tab_has_not_left() {
    let mut s = finished();
    let facts = facts(STANDING, OwnWork::Saved);
    let (decision, _) = s.judge("s", &facts, None, true).unwrap();
    s.left("s", leaving(&decision, &facts, Before::default(), NOW));
    // Remembered over a restart, and also when its finish no longer counts.
    s.memory.let_go("s");
    s.forget(NOW + 48 * HOUR, |_| false);
    assert!(s.has_left("s"));
    s.runs_again("s");
    assert_eq!(s.left_tab_is_gone("s"), None);
    assert_eq!(s.memory.closes, []);
}

#[test]
fn what_coord_has_to_hear_is_kept_with_what_it_was_told() {
    let mut s = finished();
    let message = |n: usize| Message {
        about: about(),
        event: tell::gone(Ended::Exited),
        inputs: String::new(),
        at: NOW + n as Ms,
    };
    s.say([message(0)]);
    let id = s.memory.unsent[0].journal_id;
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("finished-sessions.json");
    write(&path, &s.memory, false, NOW).unwrap();
    // The same message once more, which coord knows by its id.
    assert_eq!(load(&path, NOW).memory.unsent[0].journal_id, id);

    s.say((0..UNSENT).map(message));
    assert_eq!(s.memory.unsent.len(), UNSENT);
    assert!(s
        .memory
        .unsent
        .iter()
        .all(|waiting| waiting.journal_id != id));
}

#[test]
fn a_tab_that_ended_some_other_way_is_told_once() {
    let mut s = held();
    let (whose, event) = s.ended("s", Ended::ByAPerson, NOW).unwrap();
    assert_eq!(Some(whose), about());
    assert_eq!((event.phase.word(), event.action), ("gone", Some("person")));
    assert_eq!(s.ended("s", Ended::ByAPerson, NOW), None);
    // Its tab is still there: nothing more is said about it, and nothing is
    // forgotten yet.
    let still = facts(STANDING, OwnWork::OnlyHere);
    assert_eq!(s.judge("s", &still, None, false).unwrap().1, None);
    s.forget(NOW, |_| true);
    assert!(s.memory.sessions.contains_key("s"));
    s.forget(NOW, |_| false);
    assert!(s.memory.sessions.is_empty());
}

#[test]
fn a_session_taken_back_that_opens_again_can_end_again() {
    let mut s = held();
    s.memory.taken_back("s", NOW);
    assert!(s.ended("s", Ended::Exited, NOW).is_some());
    let row = says(Word::Other, NOW);
    s.settle("s", None, row, about(), false, NOW);
    assert!(s.memory.sessions["s"].ended);
    s.settle("s", None, row, about(), true, NOW);
    assert!(!s.memory.sessions["s"].ended);
}

#[test]
fn a_session_that_opens_again_can_end_again() {
    let mut s = held();
    assert!(s.ended("s", Ended::Exited, NOW).is_some());
    s.settle("s", MARK, Read::Unread, about(), true, NOW);
    assert!(s.ended("s", Ended::Exited, NOW + HOUR).is_some());
}

#[test]
fn a_hold_after_a_finish_that_was_taken_back_ends_as_well() {
    let mut s = finished();
    s.memory.taken_back("s", FINISHED);
    let back = Finish::TakenBack { at: FINISHED };
    let mut quiet = facts(back, OwnWork::Saved);
    quiet.now = FINISHED + 2 * HOUR;
    let (decision, event) = s.judge("s", &quiet, None, true).unwrap();
    assert_eq!(decision.step, Step::List);
    assert_eq!(event.unwrap().phase.word(), "held");
    let (_, event) = s.ended("s", Ended::Exited, quiet.now + HOUR).unwrap();
    assert_eq!(event.phase.word(), "waiting");
}

#[test]
fn what_never_finished_is_forgotten_with_its_tab() {
    let mut s = State::default();
    s.memory.person_used("typed-in", NOW);
    let tomorrow = NOW + 24 * HOUR;
    s.forget(tomorrow, |_| true);
    assert!(s.memory.sessions.contains_key("typed-in"));
    s.forget(tomorrow, |_| false);
    assert!(s.memory.sessions.is_empty());
    // A finished one stays until its end was told.
    let mut s = finished();
    s.forget(tomorrow, |_| false);
    assert!(s.memory.sessions.contains_key("s"));
}

/// Its record reads closed until the restart has brought its tab back.
#[test]
fn a_restart_does_not_forget_what_a_session_has_to_hear() {
    let mut s = State::default();
    s.worked_on("s", about(), NOW);
    s.memory.person_used("typed-in", NOW);
    s.ended("s", Ended::ByARestart, NOW);
    s.forget(NOW + HOUR, |_| false);
    assert_eq!(s.memory.sessions.len(), 2);
    assert_eq!(s.take_to_say("s"), Some(ToSay::WorkedOn));
    s.forget(NOW + 24 * HOUR, |_| false);
    assert!(s.memory.sessions.is_empty());
}

#[test]
fn the_memory_is_the_same_after_its_file() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("deeper").join("finished-sessions.json");
    let none = load(&path, NOW);
    assert_eq!((&none.memory, none.unread), (&Memory::default(), false));
    let memory = held().memory;
    write(&path, &memory, false, NOW).unwrap();
    let again = load(&path, NOW);
    assert_eq!((&again.memory, &again.saved), (&memory, &memory));
    assert!(!again.unread);
}

/// Closing may have been paused, and nobody would look at the closes.
#[test]
fn a_memory_that_cannot_be_read_pauses_closing_and_is_kept() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("finished-sessions.json");
    std::fs::write(&path, b"{ half a file").unwrap();
    let state = load(&path, NOW);
    let pause = Pause {
        since: NOW,
        closes: vec![],
        memory_unreadable: true,
    };
    assert_eq!(state.memory.pause, Some(pause));
    // To be written, and the old file goes out of the way for it.
    assert_ne!(state.memory, state.saved);
    assert!(state.unread);
    write(&path, &state.memory, state.unread, NOW).unwrap();
    assert_eq!(load(&path, NOW + 1).memory, state.memory);
    let aside = path.with_file_name(format!("finished-sessions.unread-{NOW}.json"));
    assert_eq!(std::fs::read(aside).unwrap(), b"{ half a file");
}

/// A folder in its place cannot be read as a file either.
#[test]
fn a_memory_that_cannot_be_moved_is_not_written_over() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("finished-sessions.json");
    std::fs::create_dir(&path).unwrap();
    let state = load(&path, NOW);
    assert!(state.unread && state.memory.pause.is_some());
    // What was set aside from it once is there already, and is not empty.
    let aside = path.with_file_name(format!("finished-sessions.unread-{NOW}.json"));
    std::fs::create_dir_all(aside.join("full")).unwrap();
    assert!(write(&path, &state.memory, true, NOW).is_err());
    assert!(path.is_dir());
}

#[test]
fn a_switched_off_computer_says_so_in_the_list() {
    let mut s = finished();
    let mut off = facts(STANDING, OwnWork::Saved);
    off.switch = Switch::Off(OffBy::MachineSwitch);
    let (decision, _) = s.judge("s", &off, None, true).unwrap();
    assert_eq!(decision.step, Step::List);
    assert_ne!(s.memory.sessions["s"].holds(), Holds::default());
}
