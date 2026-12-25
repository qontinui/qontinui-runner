use serde_json::json;
use session_lifecycle::closing::OwnWork;

use super::super::state::tests::{facts, finished, leaving, said, NOW, STANDING};
use super::*;

fn ends(s: &mut State, ending: Ending, on_request: bool, at: Ms) -> Option<(ClosedBy, Ms)> {
    let facts = facts(STANDING, OwnWork::Saved);
    let decision = decide(&facts, &Default::default());
    let leaving = Leaving {
        on_request,
        ..leaving(&decision, &facts, Before::default(), at)
    };
    note_the_ending(s, "s", ending, leaving)
}

/// The record of the session, closed for `reason`.
fn closed_for(reason: &str) -> Option<TerminalSessionRecord> {
    let record = json!({
        "claudeSessionId": "s", "configDir": "", "workingDir": "", "pageId": "p",
        "zoneIndex": 0, "terminalId": "t", "openedAt": 1, "lastSeenAt": 1,
        "state": "closed", "closeReason": reason, "closedAt": NOW,
    });
    Some(serde_json::from_value(record).unwrap())
}

/// One pass over what is remembered. Answers who closed the sessions whose end
/// from here is only known now.
fn look(
    s: &mut State,
    record: Option<TerminalSessionRecord>,
    has_a_tab: bool,
) -> Vec<Option<ClosedBy>> {
    let remembered = [("s".to_string(), record)];
    let closed = note_what_ended(s, &remembered, |_| has_a_tab, None, NOW + 9);
    closed.into_iter().map(|gone| gone.by).collect()
}

#[test]
fn a_tab_that_goes_with_its_session_was_closed_by_whoever_wanted_it() {
    let mut s = finished();
    let by_the_runner = ends(&mut s, Ending::Closed, false, NOW);
    assert_eq!(by_the_runner, Some((ClosedBy::Runner, NOW)));
    assert_eq!(said(&s), ["close_eligible -", "closed runner"]);
    assert_eq!(s.memory.closes.len(), 1);

    let mut s = finished();
    let on_request = ends(&mut s, Ending::Closed, true, NOW);
    assert_eq!(on_request, Some((ClosedBy::Person, NOW)));
    assert_eq!(said(&s), ["gone person"]);
    // What a person asks for is not looked at again.
    assert_eq!(s.memory.closes, []);
}

/// Claude Code left on the closer's `/exit`. Its tab goes one pass later.
#[test]
fn a_tab_that_outlives_its_session_by_a_pass_is_the_same_close() {
    for (on_request, by, coord_hears, looks) in [
        (false, ClosedBy::Runner, "closed runner", 1),
        (true, ClosedBy::Person, "gone person", 0),
    ] {
        let mut s = finished();
        assert_eq!(ends(&mut s, Ending::Emptied, on_request, NOW), None);
        assert_eq!(said(&s), [""; 0]);
        // Its record closes before the tab does. That is no news yet.
        assert_eq!(look(&mut s, closed_for("poll-dead"), true), []);
        assert_eq!(said(&s), [""; 0]);

        let removed = ends(&mut s, Ending::Removed, false, NOW + 5);
        assert_eq!(removed, Some((by, NOW)));
        assert_eq!(said(&s).last().unwrap(), coord_hears);
        assert_eq!(s.memory.closes.len(), looks);
        assert_eq!(look(&mut s, closed_for("poll-dead"), false), []);
        assert!(!said(&s).contains(&"gone exited".into()));
    }
}

/// A person closes the shell that is left, or the runner is restarted.
#[test]
fn it_is_the_same_close_whatever_takes_the_tab() {
    for record in [closed_for("explicit"), closed_for("no-terminal"), None] {
        let mut s = finished();
        ends(&mut s, Ending::Emptied, false, NOW);
        let listed = record.is_some();
        let closed = look(&mut s, record, false);
        assert_eq!(closed, vec![Some(ClosedBy::Runner); usize::from(listed)]);
        assert_eq!(said(&s), ["close_eligible -", "closed runner"]);
        assert_eq!(s.memory.closes[0].at, NOW);
    }
}

#[test]
fn what_was_left_over_of_another_end_was_not_closed_by_the_closer() {
    let mut s = finished();
    let removed = ends(&mut s, Ending::Removed, false, NOW);
    assert_eq!(removed, Some((ClosedBy::Exited, NOW)));
    assert_eq!((said(&s).len(), s.memory.closes.len()), (0, 0));
}

/// Somebody came to it, moves it or ends it already.
#[test]
fn a_tab_that_was_left_alone_is_as_it_was() {
    let mut s = finished();
    assert_eq!(ends(&mut s, Ending::LeftAlone, false, NOW), None);
    assert_eq!(said(&s), [""; 0]);
    let kept = &s.memory.sessions["s"];
    assert!(kept.left.is_none() && !kept.ended);
    assert!(s.exit_failed("s", kept.finish).is_none());
}

#[test]
fn a_close_that_failed_is_remembered() {
    let mut s = finished();
    assert_eq!(
        ends(&mut s, Ending::Failed { stuck: true }, false, NOW),
        None
    );
    let finish = s.memory.sessions["s"].finish;
    assert!(s.exit_failed("s", finish).unwrap().stuck);
}

/// The X of the tab, a restart, and a session that left by itself.
#[test]
fn coord_hears_once_how_a_tab_went_that_nobody_here_closed() {
    for (reason, seen_here, action) in [
        ("explicit", true, "gone person"),
        ("no-terminal", false, "gone restart"),
        ("pty-exit", true, "gone exited"),
    ] {
        let mut s = finished();
        if seen_here {
            s.saw(["t".to_string()]);
        }
        for _ in 0..2 {
            assert_eq!(look(&mut s, closed_for(reason), false), []);
            assert_eq!(said(&s), [action]);
        }
    }
    // One whose record is gone as well says nothing any more.
    let mut s = finished();
    look(&mut s, None, false);
    assert!(s.memory.sessions.is_empty() && said(&s).is_empty());
}
