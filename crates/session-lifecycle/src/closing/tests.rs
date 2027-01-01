//! One test per row of D3, one per pair of neighbouring rows, and the cases that
//! kept finished tabs open in December 2026.

use super::schedule::Ahead;
use super::*;

pub(super) const NOW: Ms = 1_000 * HOUR;
/// How long ago the session of these tests finished.
pub(super) const AGO: Ms = QUIET;

/// A finished session nothing holds: quiet for ten minutes, no person, its work
/// saved.
pub(super) fn finished() -> Facts {
    let at = NOW - AGO;
    Facts {
        now: NOW,
        finish: Finish::Standing { at },
        elsewhere: None,
        exempt: Read::Known(false),
        opened_at: Some(at - 5 * HOUR),
        coord_reads_finished: Read::Known(true),
        question_open: Read::Known(false),
        first_result: FirstResult::Nothing,
        claude: Claude::Says(Status::Idle),
        transcript: Read::Known(Transcript {
            last_turn_opened: Some(at - HOUR),
            last_work: Some(at),
            turn_ended: true,
            background_open: false,
            schedule: Ahead::default(),
        }),
        prompt: Read::Known(Prompt::Clear),
        own_work: OwnWork::Saved,
        person: false,
        last_input: None,
        last_in_front: None,
        switch: Switch::On,
        exit_failed: None,
    }
}

/// The same facts, looked at later.
pub(super) fn at(mut f: Facts, now: Ms) -> Facts {
    f.now = now;
    f
}

fn with(change: impl FnOnce(&mut Facts)) -> Facts {
    let mut f = finished();
    change(&mut f);
    f
}

fn transcript(f: &mut Facts) -> &mut Transcript {
    match &mut f.transcript {
        Read::Known(t) => t,
        Read::Unread => unreachable!(),
    }
}

fn first(f: &Facts) -> Decision {
    decide(f, &Holds::default())
}

/// Judged on two passes this far apart.
fn after(f: &Facts, long: Ms) -> Decision {
    decide(&at(f.clone(), f.now + long), &first(f).holds)
}

fn says(d: &Decision) -> (Step, u8, Option<&'static str>) {
    (d.step, d.row, d.reason.map(Reason::word))
}

// ---- one test per row -------------------------------------------------------

#[test]
fn row_1_somebody_else_decides() {
    for elsewhere in [
        Elsewhere::Mirror,
        Elsewhere::AccountMoving,
        Elsewhere::KeptRunning,
        Elsewhere::OtherSession,
    ] {
        let f = with(|f| f.elsewhere = Some(elsewhere));
        assert_eq!(says(&first(&f)), (Step::Elsewhere, 1, None));
    }
}

#[test]
fn row_1_a_session_its_user_keeps_is_left_alone() {
    let kept = with(|f| f.exempt = Read::Known(true));
    let alone = (Step::Elsewhere, 1, Some("overlord_exempt"));
    assert_eq!(says(&first(&kept)), alone);
    let later = after(&kept, 100 * HOUR);
    assert_eq!(says(&later), alone);
    assert_eq!((later.since, later.closes_at), (Some(NOW), None));
    // Whatever else is so in the tab is nobody's business then.
    let mut busy = kept.clone();
    busy.claude = Claude::Says(Status::Busy);
    busy.own_work = OwnWork::OnlyHere;
    assert_eq!(first(&busy).reasons, [Reason::Exempt]);
    // Pressed again: it closes like any other.
    let mut free = at(kept, NOW + HOUR);
    free.exempt = Read::Known(false);
    assert_eq!(first(&free).step, Step::Close);
}

#[test]
fn row_1_whether_its_user_keeps_it_must_be_known() {
    let unread = with(|f| f.exempt = Read::Unread);
    let says_so = Some("overlord_exemption_unreadable");
    assert_eq!(says(&first(&unread)), (Step::Wait, 1, says_so));
    assert_eq!(after(&unread, LIST_AFTER - 1).step, Step::Wait);
    let later = after(&unread, 100 * HOUR);
    assert_eq!(says(&later), (Step::List, 1, says_so));
}

#[test]
fn a_session_its_user_keeps_loses_a_finish_that_does_not_stand_like_any_other() {
    let mut worked_on = with(|f| f.exempt = Read::Known(true));
    transcript(&mut worked_on).last_turn_opened = Some(NOW - MINUTE);
    assert_eq!(first(&worked_on).take_back, Some(Why::TurnAfterIt));
    // Then it is an unfinished session, and nobody takes it up.
    let mut taken_back = with(|f| f.finish = Finish::TakenBack { at: NOW });
    taken_back.now = NOW + 100 * HOUR;
    assert_eq!(first(&taken_back).step, Step::List);
    taken_back.exempt = Read::Known(true);
    assert_eq!(says(&first(&taken_back)), (Step::NotFinished, 2, None));
}

#[test]
fn row_2_a_finish_that_does_not_stand_is_taken_back() {
    let finish = NOW - AGO;
    let cases: [(Facts, Why); 5] = [
        (
            with(|f| f.opened_at = Some(finish + 2 * SECOND)),
            Why::OlderThanTheSession,
        ),
        (
            with(|f| transcript(f).last_turn_opened = Some(finish + 2 * SECOND)),
            Why::TurnAfterIt,
        ),
        (
            with(|f| {
                f.now = NOW + HOUR;
                transcript(f).last_work = Some(finish + SAME_TURN + 1);
            }),
            Why::KeptWorking,
        ),
        (
            with(|f| f.question_open = Read::Known(true)),
            Why::QuestionOpen,
        ),
        (with(|f| f.first_result = FirstResult::Red), Why::RedResult),
    ];
    for (f, why) in cases {
        let d = first(&f);
        assert_eq!(says(&d), (Step::NotFinished, 2, None), "{why:?}");
        assert_eq!(d.take_back, Some(why));
    }
    assert_eq!(Why::QuestionOpen.status(), "waiting_human");
    assert_eq!(Why::TurnAfterIt.status(), "working");
}

#[test]
fn row_2_leaves_a_finish_alone_that_its_own_turn_outlived_by_a_little() {
    let finish = NOW - AGO;
    // Two clocks that differ by a second, and the rest of the turn that reported
    // the finish.
    let f = with(|f| {
        f.now = NOW + HOUR;
        f.opened_at = Some(finish + SECOND);
        transcript(f).last_turn_opened = Some(finish + SECOND);
        transcript(f).last_work = Some(finish + SAME_TURN);
    });
    assert_eq!(first(&f).step, Step::Close);
}

#[test]
fn row_2_a_red_result_takes_the_finish_back_whatever_else_holds_the_tab() {
    for n in 3..9 {
        let red = with(|f| {
            row(n)(f);
            f.first_result = FirstResult::Red;
        });
        assert_eq!(first(&red).take_back, Some(Why::RedResult), "row {n}");
    }
}

#[test]
fn row_2_a_red_result_counts_for_two_hours() {
    let red = with(|f| f.first_result = FirstResult::Red);
    let late = at(red, NOW - AGO + FIRST_RESULT_WAIT);
    assert_eq!(first(&late).step, Step::Close);
}

#[test]
fn row_2_a_taken_back_finish_is_listed_when_nobody_renews_it() {
    let f = with(|f| f.finish = Finish::TakenBack { at: NOW });
    assert_eq!(says(&first(&f)), (Step::NotFinished, 2, None));
    let quiet = at(f.clone(), NOW + LIST_AFTER);
    let d = first(&quiet);
    assert_eq!(says(&d), (Step::List, 2, Some("finish_taken_back")));
    assert_eq!(d.since, Some(NOW));

    // At work, or waiting for the operator: not listed.
    let mut busy = quiet.clone();
    busy.claude = Claude::Says(Status::Busy);
    assert_eq!(first(&busy).step, Step::NotFinished);
    let mut asks = quiet.clone();
    asks.question_open = Read::Known(true);
    assert_eq!(first(&asks).step, Step::NotFinished);
    let mut worked = quiet.clone();
    transcript(&mut worked).last_work = Some(NOW + HOUR);
    assert_eq!(first(&worked).step, Step::NotFinished);
    // A command left running and an open dialog do not keep it off the list.
    for status in [Status::Shell, Status::Waiting] {
        let mut left = quiet.clone();
        left.claude = Claude::Says(status);
        assert_eq!(first(&left).step, Step::List, "{status:?}");
    }
}

#[test]
fn a_taken_back_finish_is_spoken_of_only_to_a_session_that_waits_for_nothing() {
    let taken_back = |change: fn(&mut Facts)| {
        with(|f| {
            f.finish = Finish::TakenBack { at: NOW - HOUR };
            change(f);
        })
    };
    let stopped = taken_back(|_| ());
    assert!(may_be_told(&stopped));
    // The turn has only just ended.
    assert!(!may_be_told(&at(stopped, NOW - AGO + SECOND)));
    // A person who used the tab has it to themselves for an hour.
    let mut persons = taken_back(|f| f.person = true);
    persons.last_input = Some(NOW);
    let last = NOW + QUIET_AFTER_A_PERSON;
    assert!(!may_be_told(&at(persons.clone(), last - 1)));
    assert!(may_be_told(&at(persons, last)));
    for change in [
        (|f| f.finish = Finish::Standing { at: NOW - HOUR }) as fn(&mut Facts),
        |f| f.elsewhere = Some(Elsewhere::KeptRunning),
        |f| f.exempt = Read::Known(true),
        |f| f.exempt = Read::Unread,
        |f| f.claude = Claude::Says(Status::Shell),
        |f| f.claude = Claude::Unread,
        |f| f.claude = Claude::Gone,
        |f| f.prompt = Read::Known(Prompt::UnsentText),
        |f| f.prompt = Read::Unread,
        |f| f.question_open = Read::Known(true),
        |f| f.question_open = Read::Unread,
        |f| f.transcript = Read::Unread,
        |f| transcript(f).turn_ended = false,
        |f| transcript(f).background_open = true,
        |f| transcript(f).schedule.repeating = true,
        |f| transcript(f).schedule.wake_up = Some(NOW + HOUR),
        |f| f.switch = Switch::Shadow,
        |f| f.switch = Switch::Paused(PausedBy::FalseClose),
    ] {
        let facts = taken_back(change);
        assert!(!may_be_told(&facts), "{facts:?}");
    }
}

/// Coord refuses a finish while a gate of the session is watched by nobody, and
/// a message to coord can be stuck.
#[test]
fn row_2_a_finish_coord_does_not_have_closes_nothing() {
    let refused = with(|f| f.coord_reads_finished = Read::Known(false));
    let word = Some("coord_not_finished");
    assert_eq!(says(&first(&refused)), (Step::Wait, 2, word));
    assert_eq!(first(&refused).closes_at, None);
    assert_eq!(first(&refused).take_back, None);
    assert_eq!(after(&refused, LIST_AFTER - 1).step, Step::Wait);
    assert_eq!(says(&after(&refused, LIST_AFTER)), (Step::List, 2, word));
    // Also where Claude Code has left the tab.
    let mut gone = refused;
    gone.claude = Claude::Gone;
    assert_eq!(first(&gone).step, Step::Wait);
    let unread = with(|f| f.coord_reads_finished = Read::Unread);
    let unreadable = (Step::Wait, 2, Some("coord_unreadable"));
    assert_eq!(says(&first(&unread)), unreadable);
}

#[test]
fn what_holds_a_tab_goes_on_counting_while_somebody_else_decides_about_it() {
    let running = with(|f| f.claude = Claude::Says(Status::Shell));
    let mut moving = at(running.clone(), NOW + HOUR);
    moving.elsewhere = Some(Elsewhere::AccountMoving);
    let between = decide(&moving, &first(&running).holds);
    assert_eq!(says(&between), (Step::Elsewhere, 1, None));
    let then = decide(&at(running, NOW + LIST_AFTER), &between.holds);
    assert_eq!((then.step, then.since), (Step::List, Some(NOW)));
}

/// The table "The numbers" of the plan, written out.
#[test]
fn the_numbers() {
    let minute = 60_000;
    assert_eq!(CLOSES_PER_PASS, 4);
    assert_eq!(QUIET, 10 * minute);
    assert_eq!(QUIET_AFTER_A_PERSON, 60 * minute);
    assert_eq!(LIST_AFTER, 120 * minute);
    assert_eq!(FIRST_RESULT_WAIT, 120 * minute);
    assert_eq!(AFTER_A_WAKE_UP, 10 * minute);
    assert_eq!(SAME_TURN, 10 * minute);
    assert_eq!(CLOCK_BAND, 1_000);
    assert_eq!(EXIT_TRIES, 2);
    assert_eq!(EXIT_AGAIN, 60 * minute);
    assert_eq!(LEFT_OPEN, 180 * minute);
    assert_eq!(OVER_A_DAY, 24 * 60 * minute);
}

#[test]
fn row_2_what_cannot_be_read_closes_nothing() {
    let coord = with(|f| f.question_open = Read::Unread);
    assert_eq!(
        says(&first(&coord)),
        (Step::Wait, 2, Some("coord_unreadable"))
    );
    assert_eq!(
        says(&after(&coord, LIST_AFTER)),
        (Step::List, 2, Some("coord_unreadable"))
    );
    let transcript = with(|f| f.transcript = Read::Unread);
    assert_eq!(
        says(&first(&transcript)),
        (Step::Wait, 2, Some("activity_unreadable"))
    );
    assert_eq!(after(&transcript, LIST_AFTER).step, Step::List);
}

#[test]
fn row_3_what_runs_holds_and_is_listed_after_two_hours() {
    for (status, reason) in [
        (Status::Busy, "background_work"),
        (Status::Shell, "background_work"),
        (Status::Waiting, "dialog_open"),
    ] {
        let f = with(|f| f.claude = Claude::Says(status));
        assert_eq!(says(&first(&f)), (Step::Wait, 3, Some(reason)));
        assert_eq!(first(&f).closes_at, None);
        assert_eq!(after(&f, LIST_AFTER - 1).step, Step::Wait);
        let listed = after(&f, LIST_AFTER);
        assert_eq!(says(&listed), (Step::List, 3, Some(reason)));
        assert_eq!(listed.since, Some(NOW));
    }
}

#[test]
fn row_3_the_transcript_decides_when_the_record_cannot_be_read() {
    let unread = with(|f| f.claude = Claude::Unread);
    assert_eq!(first(&unread).step, Step::Close);
    let mut in_a_turn = unread.clone();
    transcript(&mut in_a_turn).turn_ended = false;
    let mut background = unread.clone();
    transcript(&mut background).background_open = true;
    for f in [in_a_turn, background] {
        assert_eq!(says(&first(&f)), (Step::Wait, 3, Some("background_work")));
    }
    // The record says idle: a task the transcript never saw end is over.
    let idle = with(|f| transcript(f).background_open = true);
    assert_eq!(first(&idle).step, Step::Close);
}

#[test]
fn row_3_a_session_of_another_program_is_listed_at_once_and_never_closed() {
    let f = with(|f| {
        f.claude = Claude::NotItsSession;
        f.transcript = Read::Unread;
        f.prompt = Read::Unread;
        f.own_work = OwnWork::OnlyHere;
    });
    let listed = (Step::List, 3, Some("not_claude_code"));
    assert_eq!(says(&first(&f)), listed);
    // What was not looked at is not called unreadable. What can be read of such a
    // session is named.
    let reasons = [Reason::NotClaudeCode, Reason::OwnUnsavedWork];
    assert_eq!(first(&f).reasons, reasons);
    let later = after(&f, 100 * HOUR);
    assert_eq!(says(&later), listed);
    assert_eq!((later.since, later.closes_at), (Some(NOW), None));
}

#[test]
fn row_4_what_is_typed_holds() {
    for (prompt, reason) in [
        (Read::Known(Prompt::UnsentText), "unsent_text"),
        (Read::Known(Prompt::Dialog), "dialog_open"),
        (Read::Unread, "activity_unreadable"),
    ] {
        let f = with(|f| f.prompt = prompt);
        assert_eq!(says(&first(&f)), (Step::Wait, 4, Some(reason)));
        assert_eq!(after(&f, LIST_AFTER).step, Step::List);
    }
}

#[test]
fn row_5_a_wake_up_holds_until_ten_minutes_after_its_time() {
    let due = NOW + 5 * HOUR;
    let f = with(|f| transcript(f).schedule.wake_up = Some(due));
    // However long that is, it ends by itself and is not listed.
    assert_eq!(
        says(&after(&f, 4 * HOUR)),
        (Step::Wait, 5, Some("wake_up_pending"))
    );
    let last = at(f.clone(), due + AFTER_A_WAKE_UP - 1);
    assert_eq!(first(&last).step, Step::Wait);
    let over = at(f, due + AFTER_A_WAKE_UP);
    assert_eq!(first(&over).step, Step::Close);
}

#[test]
fn row_5_a_repeating_job_is_listed_at_once() {
    let f = with(|f| transcript(f).schedule.repeating = true);
    assert_eq!(
        says(&first(&f)),
        (Step::List, 5, Some("repeating_schedule"))
    );
}

#[test]
fn row_6_the_first_ci_result_holds_for_two_hours_after_the_finish() {
    let f = with(|f| f.first_result = FirstResult::Waiting);
    let limit = NOW - AGO + FIRST_RESULT_WAIT;
    let d = first(&f);
    assert_eq!(says(&d), (Step::Wait, 6, Some("first_ci_result")));
    assert_eq!(d.closes_at, Some(limit));
    assert_eq!(first(&at(f.clone(), limit - 1)).step, Step::Wait);
    assert_eq!(first(&at(f, limit)).step, Step::Close);
}

#[test]
fn row_7_work_that_exists_only_here_is_listed_at_once() {
    let f = with(|f| f.own_work = OwnWork::OnlyHere);
    assert_eq!(says(&first(&f)), (Step::List, 7, Some("own_unsaved_work")));
    assert_eq!(after(&f, 100 * HOUR).step, Step::List);
}

#[test]
fn row_7_a_tree_that_cannot_be_read_holds_for_two_hours() {
    let f = with(|f| f.own_work = OwnWork::Unread);
    let d = first(&f);
    assert_eq!(says(&d), (Step::Wait, 7, Some("own_unsaved_work")));
    assert_eq!(d.closes_at, Some(NOW + LIST_AFTER));
    assert_eq!(after(&f, LIST_AFTER - 1).step, Step::Wait);
    assert_eq!(after(&f, LIST_AFTER).step, Step::Close);
}

/// A pass closes four tabs at most, and everything is read once more right
/// before a close. Neither may begin the two hours again.
#[test]
fn row_7_a_tree_that_stays_unread_does_not_hold_anew() {
    let f = with(|f| f.own_work = OwnWork::Unread);
    let later = |pass: Ms| NOW + LIST_AFTER + pass * 30 * SECOND;
    let mut holds = first(&f).holds;
    for pass in 0..5 {
        let d = decide(&at(f.clone(), later(pass)), &holds);
        assert_eq!((d.step, d.reasons.len()), (Step::Close, 0));
        holds = d.holds;
    }
    // Read in between: the next failure counts from its own start.
    let holds = decide(&at(finished(), later(5)), &holds).holds;
    assert_eq!(decide(&at(f, later(6)), &holds).step, Step::Wait);
}

#[test]
fn row_8_quiet_for_ten_minutes_or_an_hour_after_a_person() {
    let f = at(finished(), NOW - 1);
    let d = first(&f);
    assert_eq!(says(&d), (Step::Wait, 8, None));
    assert_eq!(d.closes_at, Some(NOW));

    let person = with(|f| f.person = true);
    let d = first(&person);
    assert_eq!(says(&d), (Step::Wait, 8, Some("person_present")));
    let until = NOW - AGO + QUIET_AFTER_A_PERSON;
    assert_eq!(d.closes_at, Some(until));
    assert_eq!(first(&at(person, until)).step, Step::Close);
}

#[test]
fn row_8_counts_from_the_last_sign_of_anyone() {
    let last = NOW - MINUTE;
    let signs: [fn(&mut Facts, Ms); 3] = [
        |f, at| f.last_input = Some(at),
        |f, at| f.last_in_front = Some(at),
        |f, at| transcript(f).last_work = Some(at),
    ];
    for sign in signs {
        let f = with(|f| sign(f, last));
        assert_eq!(first(&f).closes_at, Some(last + QUIET));
    }
}

#[test]
fn row_9_closes_when_nothing_holds_it() {
    let d = first(&finished());
    assert_eq!(says(&d), (Step::Close, 9, None));
    assert_eq!(d.rule(), "row_9");
    assert!(d.reasons.is_empty());
}

#[test]
fn row_9_what_is_wrong_with_the_computer_puts_it_on_the_list() {
    for (switch, reason) in [
        (Switch::Shadow, "closing_off:setting"),
        (Switch::Off(OffBy::Setting), "closing_off:setting"),
        (
            Switch::Off(OffBy::MachineSwitch),
            "closing_off:machine_switch",
        ),
        (
            Switch::Off(OffBy::SettingsUnreadable),
            "closing_off:settings_unreadable",
        ),
        (
            Switch::Paused(PausedBy::FalseClose),
            "closing_paused:false_close",
        ),
        (
            Switch::Paused(PausedBy::MemoryUnreadable),
            "closing_paused:memory_unreadable",
        ),
    ] {
        let f = with(|f| f.switch = switch);
        assert_eq!(says(&first(&f)), (Step::List, 9, Some(reason)));
    }
}

#[test]
fn row_9_an_exit_that_failed_twice_is_listed_and_tried_again_later() {
    let mut failed = ExitFailed {
        stuck: false,
        times: 1,
        first: NOW - MINUTE,
        last: NOW - MINUTE,
    };
    assert_eq!(
        first(&with(|f| f.exit_failed = Some(failed))).step,
        Step::Close
    );
    failed.times = EXIT_TRIES;
    failed.last = NOW;
    let f = with(|f| f.exit_failed = Some(failed));
    let d = first(&f);
    assert_eq!(says(&d), (Step::List, 9, Some("exit_refused")));
    assert_eq!(d.since, Some(NOW - MINUTE));
    assert_eq!(first(&at(f.clone(), NOW + EXIT_AGAIN)).step, Step::Close);
    failed.stuck = true;
    let f = with(|f| f.exit_failed = Some(failed));
    assert_eq!(first(&f).reason, Some(Reason::ExitStuck));
}

// ---- one test per pair of neighbouring rows ---------------------------------

/// Makes one row match, and nothing else.
fn row(n: u8) -> fn(&mut Facts) {
    match n {
        1 => |f| f.elsewhere = Some(Elsewhere::Mirror),
        2 => |f| f.question_open = Read::Known(true),
        3 => |f| f.claude = Claude::Says(Status::Shell),
        4 => |f| f.prompt = Read::Known(Prompt::UnsentText),
        5 => |f| transcript(f).schedule.wake_up = Some(NOW + HOUR),
        6 => |f| f.first_result = FirstResult::Waiting,
        7 => |f| f.own_work = OwnWork::OnlyHere,
        8 => |f| f.last_input = Some(NOW),
        _ => |f| f.switch = Switch::Paused(PausedBy::FalseClose),
    }
}

#[test]
fn of_two_neighbouring_rows_the_first_decides() {
    for n in 1..9 {
        let f = with(|f| {
            row(n)(f);
            row(n + 1)(f);
        });
        assert_eq!(first(&f).row, n, "rows {n} and {}", n + 1);
        assert_eq!(first(&with(row(n))).row, n);
    }
}

#[test]
fn every_row_that_matches_is_named_the_deciding_one_first() {
    let f = with(|f| {
        for n in [3, 5, 7] {
            row(n)(f);
        }
    });
    let d = first(&f);
    let words: Vec<_> = d.reasons.iter().map(|r| r.word()).collect();
    assert_eq!(
        words,
        ["background_work", "wake_up_pending", "own_unsaved_work"]
    );
    assert_eq!((d.step, d.closes_at), (Step::Wait, None));
}

#[test]
fn a_reason_counts_from_when_it_began_not_from_when_it_became_the_first() {
    let own = with(row(7));
    let mut and_running = at(own.clone(), NOW + HOUR);
    row(3)(&mut and_running);
    let d = decide(&and_running, &first(&own).holds);
    assert_eq!(d.holds.since(Reason::BackgroundWork), Some(NOW + HOUR));
    assert_eq!(d.holds.since(Reason::OwnUnsavedWork), Some(NOW));
    // A reason that stopped and came back begins anew.
    let clear = decide(&at(finished(), NOW + 2 * HOUR), &d.holds);
    let again = decide(&at(own, NOW + 3 * HOUR), &clear.holds);
    assert_eq!(again.since, Some(NOW + 3 * HOUR));
}

// ---- December 2026 ----------------------------------------------------------

/// On 20 December a release of Claude Code began to start a search helper, and a
/// new way of launching put a second process in every tab: 721 finished sessions
/// stayed open. Neither is a fact here, so a record that says idle closes the
/// tab, and one that cannot be read does so on the transcript's word.
#[test]
fn a_helper_process_holds_nothing() {
    for claude in [Claude::Says(Status::Idle), Claude::Unread] {
        assert_eq!(first(&with(|f| f.claude = claude)).step, Step::Close);
    }
}

/// Claude Code has left the tab. Nothing runs, waits or is typed there; its work
/// and the wait for the first result go on counting.
#[test]
fn a_tab_claude_code_has_left_is_removed() {
    let gone = with(|f| {
        f.claude = Claude::Gone;
        f.prompt = Read::Unread;
        transcript(f).schedule.repeating = true;
    });
    assert_eq!(first(&gone).step, Step::Close);
    let mut with_work = gone;
    with_work.own_work = OwnWork::OnlyHere;
    assert_eq!(first(&with_work).row, 7);
}

#[test]
fn a_stored_reason_reads_back() {
    for word in [
        "background_work",
        "own_unsaved_work",
        "closing_off:machine_switch",
        "finish_taken_back",
    ] {
        assert_eq!(Reason::from_word(word).map(Reason::word), Some(word));
    }
    assert_eq!(
        Reason::from_word("own_unsaved_work"),
        Some(Reason::OwnUnsavedWork)
    );
    assert_eq!(Reason::from_word("a_word_of_a_later_build"), None);
    let coords = Reason::from_word("coord_not_finished");
    assert_eq!(coords, Some(Reason::CoordNotFinished));
}

#[test]
fn a_stored_hold_reads_back_as_the_same_reason() {
    for reason in [
        Reason::OwnUnsavedWork,
        Reason::OwnWorkUnread,
        Reason::ClosingOff(OffBy::MachineSwitch),
        Reason::ExitStuck,
    ] {
        assert_eq!(Reason::from_key(reason.key()), Some(reason));
    }
    assert_eq!(Reason::from_key("a_word_of_a_later_build"), None);
}
