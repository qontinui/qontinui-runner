use session_lifecycle::closing::finish::Kind;
use session_lifecycle::closing::SECOND;

use super::super::standing::Status;
use super::*;

const AT: Ms = 1_800_000_000_000;

const IN_TURN: Turn = Turn {
    running: Read::Known(true),
    opened: Some(AT - 2 * MINUTE),
};

fn running() -> Vec<Thing> {
    vec![Thing::open(
        Kind::BackgroundWork,
        "b1",
        "a background command is still running: npm run dev".into(),
        "Stop it.",
    )]
}

fn report(at: Ms, things: &[Thing]) -> Report<'_> {
    Report {
        at,
        reason: Some("2 PRs open"),
        turn: IN_TURN,
        things,
        keep: true,
        finish: None,
        taken_back: None,
    }
}

fn refused(at: Ms) -> Refused {
    Refused {
        at,
        reason: Some("2 PRs open".into()),
    }
}

#[test]
fn a_refused_report_waits_until_something_else_is_reported() {
    let mut reports = Reports::default();
    let things = running();
    assert_eq!(reports.answer("s", &report(AT, &things)), Answer::Refused);
    assert_eq!(reports.refused(), [("s".to_string(), refused(AT))]);
    // The next one takes its place, and an older look at the list finds nothing.
    let later = AT + 3 * MINUTE;
    assert_eq!(
        reports.answer("s", &report(later, &things)),
        Answer::Refused
    );
    assert!(!reports.claim("s", &refused(AT)));
    assert!(reports.claim("s", &refused(later)));
    assert_eq!(reports.refused(), []);

    let mut reports = Reports::default();
    reports.answer("s", &report(AT, &things));
    reports.over("s");
    assert_eq!(reports.refused(), []);

    // One that counts ends it only when coord has it: until then it can fail.
    let mut reports = Reports::default();
    reports.answer("An-Id", &report(AT, &things));
    assert_eq!(reports.answer("An-Id", &report(later, &[])), Answer::Taken);
    assert!(reports.is_there("An-Id", &refused(AT)));
    // The caller may write the id another way.
    reports.over("an-iD");
    assert!(!reports.is_there("An-Id", &refused(AT)));
    assert_eq!(reports.refused(), []);
}

#[test]
fn nothing_new_is_asked_in_the_turn_of_a_report_that_was_taken() {
    let things = running();
    let mut reports = Reports::default();
    assert_eq!(reports.answer("s", &report(AT, &[])), Answer::Taken);
    // A message has arrived since, and the command tries the next door.
    let again = report(AT + 5 * SECOND, &things);
    assert_eq!(reports.answer("s", &again), Answer::Taken);
    assert_eq!(reports.open_at("s", AT), Some(vec![]));
    // The finish stands, whichever door it came through.
    let stands = Report {
        finish: Some(AT),
        ..report(AT + 5 * SECOND, &things)
    };
    assert_eq!(reports.answer("s", &stands), Answer::Taken);
    let taken_back = Report {
        taken_back: Some(AT + SECOND),
        ..stands
    };
    assert_eq!(reports.answer("s", &taken_back), Answer::Refused);
    // One of an earlier turn answers nothing.
    let earlier = Report {
        finish: Some(AT - 3 * MINUTE),
        ..report(AT + 5 * SECOND, &things)
    };
    assert_eq!(Reports::default().answer("s", &earlier), Answer::Refused);
}

#[test]
fn a_report_that_may_be_somebody_elses_is_refused_and_not_taken_later() {
    let mut reports = Reports::default();
    let things = running();
    let own = report(AT, &things);
    let agents = Report {
        keep: false,
        ..report(AT + MINUTE, &things)
    };
    assert_eq!(reports.answer("s", &agents), Answer::Refused);
    assert_eq!(reports.refused(), []);
    // It does not take the place of the session's own either.
    reports.answer("s", &own);
    reports.answer("s", &agents);
    assert_eq!(reports.refused(), [("s".to_string(), refused(AT))]);
}

#[test]
fn what_was_open_goes_with_the_finish_it_belongs_to() {
    let mut reports = Reports::default();
    let things = running();
    let mut last = report(AT, &things);
    last.turn.running = Read::Known(false);
    assert_eq!(reports.answer("s", &last), Answer::Taken);
    assert_eq!(reports.open_at("s", AT + 10 * MINUTE), None);
    assert_eq!(
        reports.open_at("s", AT + 20 * SECOND),
        Some(vec![
            "a background command is still running: npm run dev".into()
        ])
    );
    assert_eq!(reports.open_at("s", AT + 20 * SECOND), None);
}

#[test]
fn asking_what_a_report_would_get_leaves_nothing_behind() {
    let mut reports = Reports::default();
    let things = running();
    let would = |reports: &Reports, now| reports.would("s", IN_TURN, &things, now);
    assert_eq!(would(&reports, AT), Answer::Refused);
    assert_eq!(reports.refused(), []);
    reports.answer("s", &report(AT, &things));
    reports.answer("s", &report(AT + 3 * MINUTE, &things));
    assert_eq!(would(&reports, AT + 6 * MINUTE), Answer::Taken);
}

/// The turn of the report has ended, and nothing was reported since.
fn ended() -> Since {
    Since {
        now: AT + MINUTE,
        finish: None,
        taken_back: None,
        row: Some(Row {
            status: Status::Other,
            since: Some(AT - 5 * MINUTE),
        }),
        question_open: Read::Known(false),
        in_a_turn: Read::Known(false),
        last_turn_opened: Read::Known(Some(AT - 2 * MINUTE)),
    }
}

fn next(change: impl FnOnce(&mut Since)) -> Next {
    let mut since = ended();
    change(&mut since);
    refused(AT).next(&since)
}

#[test]
fn a_refused_report_is_taken_when_its_turn_has_ended() {
    assert_eq!(next(|_| ()), Next::Take);
    assert_eq!(next(|s| s.in_a_turn = Read::Known(true)), Next::Wait);
    // An earlier finish does not answer it.
    assert_eq!(next(|s| s.finish = Some(AT - MINUTE)), Next::Take);
}

#[test]
fn it_is_over_once_the_session_has_reported_again() {
    assert_eq!(next(|s| s.finish = Some(AT + SECOND)), Next::Over);
    let row = |status| {
        Some(Row {
            status,
            since: Some(AT + 90 * SECOND),
        })
    };
    // Coord's clock is ahead: that was the status before the report.
    let just_before = |s: &mut Since| {
        s.row = row(Status::Other);
        s.row.as_mut().unwrap().since = Some(AT + 30 * SECOND);
    };
    assert_eq!(next(just_before), Next::Take);
    assert_eq!(next(|s| s.row = row(Status::Other)), Next::Over);
    assert_eq!(next(|s| s.row = row(Status::WaitingHuman)), Next::Over);
    // The closer itself has just told coord that an earlier finish is gone.
    let by_the_closer = |s: &mut Since| {
        s.row = row(Status::Other);
        s.taken_back = Some(AT + 89 * SECOND);
    };
    assert_eq!(next(by_the_closer), Next::Take);
}

#[test]
fn a_later_turn_takes_it_back_and_a_question_keeps_it_open() {
    let opened = |s: &mut Since| s.last_turn_opened = Read::Known(Some(AT + 30 * SECOND));
    assert_eq!(next(opened), Next::TakenBack);
    let asked = |s: &mut Since| s.question_open = Read::Known(true);
    assert_eq!(next(asked), Next::WaitsForTheOperator);
}

#[test]
fn what_stays_unreadable_is_taken_after_two_hours() {
    let unread: [fn(&mut Since); 3] = [
        |s| s.in_a_turn = Read::Unread,
        |s| s.last_turn_opened = Read::Unread,
        |s| s.question_open = Read::Unread,
    ];
    for unread in unread {
        assert_eq!(next(unread), Next::Wait);
        let later = |s: &mut Since| {
            unread(s);
            s.now = AT + LIST_AFTER;
        };
        assert_eq!(next(later), Next::Take);
    }
}
