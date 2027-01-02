use serde_json::{json, Value};
use session_lifecycle::closing::schedule::Ahead;
use session_lifecycle::closing::{OwnWork, Transcript, HOUR};

use super::super::activity::Running;
use super::super::ci::Checks;
use super::super::gates::Unwatched;
use super::super::trees::Tree;
use super::*;

const NOW: Ms = 1_798_106_520_000;

static ALL_WATCHED: Gates = Gates {
    unwatched: Vec::new(),
    partly: false,
};

fn saved() -> Own {
    Own {
        answer: OwnWork::Saved,
        trees: Vec::new(),
        all_known: true,
        only_here: Vec::new(),
        unread: Vec::new(),
    }
}

static NOT_EDITED: Edited = Edited {
    still_modified: Vec::new(),
    unread: Vec::new(),
};

/// Everything read, nothing open.
fn nothing<'a>(activity: &'a Activity, own: &'a Own) -> Readings<'a> {
    Readings {
        now: NOW,
        activity: Ok(activity),
        own,
        elsewhere: &NOT_EDITED,
        pull_requests: Ok(&[]),
        gates: Ok(&ALL_WATCHED),
        question: Read::Known(None),
        messages: Read::Known(None),
    }
}

fn pull_request(owed: Vec<Owed>, known: bool) -> PullRequest {
    PullRequest {
        name: "qontinui/qontinui-coord#1".into(),
        open: true,
        head: "aa".into(),
        checks: Checks::Red,
        known,
        owed,
    }
}

fn kinds(things: &[Thing]) -> Vec<&'static str> {
    positively_open(things)
        .iter()
        .map(|open| open.kind.word())
        .collect()
}

#[test]
fn a_session_with_nothing_open_has_no_entry() {
    assert_eq!(of(&nothing(&Activity::default(), &saved())), []);
}

#[test]
fn what_runs_is_named_with_its_own_identity() {
    let running = |id: &str, what: &str, kind| Running {
        id: id.into(),
        what: what.into(),
        kind,
    };
    let activity = Activity {
        running: vec![
            running("b1", "npm run dev", activity::Kind::Command),
            running("m1", "", activity::Kind::Monitor),
            running("agent:a1", "", activity::Kind::Agent),
        ],
        unread: vec!["agent-a2.meta.json is not JSON".into()],
        ..Activity::default()
    };
    let things = of(&nothing(&activity, &saved()));
    let open = positively_open(&things);
    let which: Vec<&str> = open.iter().map(|o| o.which.as_str()).collect();
    assert_eq!(which, ["b1", "m1", "agent:a1"]);
    let said = refusal(&things, true);
    assert!(said.starts_with("refused:finish_work_open"), "{said}");
    assert!(
        said.contains(
            "\n- A background command is still running: npm run dev. Stop it (TaskStop), or wait \
             for it.\n"
        ),
        "{said}"
    );
    assert!(said.contains("\nNot read, so not counted: agent-a2.meta.json is not JSON.\n"));
}

#[test]
fn a_wake_up_is_open_until_its_time() {
    let armed = |wake_up, repeating| Activity {
        transcript: Transcript {
            schedule: Ahead { wake_up, repeating },
            ..Transcript::default()
        },
        ..Activity::default()
    };
    let open = |activity: Activity| kinds(&of(&nothing(&activity, &saved())));
    assert_eq!(open(armed(Some(NOW + HOUR), false)), ["wake_up"]);
    // Its time has come: it opened the turn that reports now.
    assert_eq!(open(armed(Some(NOW), false)), Vec::<&str>::new());
    assert_eq!(open(armed(None, true)), ["repeating_schedule"]);
}

#[test]
fn work_that_exists_only_here_names_its_files_and_commits() {
    let own = Own {
        answer: OwnWork::OnlyHere,
        only_here: vec![Tree {
            path: "D:/trees/a/qontinui-coord".into(),
            files: (1..=8).map(|n| format!("f{n}.rs")).collect(),
            commits: vec!["0c1d2e3f4a5b6c7d".into()],
            since: 0,
        }],
        unread: vec!["D:/trees/b: git did not answer".into()],
        ..saved()
    };
    let things = of(&nothing(&Activity::default(), &own));
    assert_eq!(kinds(&things), ["own_unsaved_work"]);
    let said = refusal(&things, true);
    assert!(
        said.contains(
            "- 8 changed files and 1 commit exist only in D:/trees/a/qontinui-coord (0c1d2e3f4a, \
             f1.rs, f2.rs, f3.rs, f4.rs, f5.rs and 3 more). Commit and push it,"
        ),
        "{said}"
    );
    assert!(said.contains("Not read, so not counted: D:/trees/b: git did not answer.\n"));
}

#[test]
fn a_pull_request_refuses_only_for_what_is_owed() {
    let activity = Activity::default();
    let own = saved();
    let mut landed = pull_request(vec![Owed::Gate], true);
    landed.open = false;
    let all = [
        pull_request(vec![Owed::Repair, Owed::Gate], true),
        pull_request(vec![], false),
        landed,
    ];
    let mut readings = nothing(&activity, &own);
    readings.pull_requests = Ok(&all);
    let things = of(&readings);
    assert_eq!(kinds(&things), ["pull_request", "pull_request"]);
    let open = positively_open(&things);
    // Repaired but still without a gate is another thing than before.
    assert_ne!(open[0], open[1]);
    let said = refusal(&things, true);
    assert!(
        said.contains("- Your pull request qontinui/qontinui-coord#1 has failed a check at aa. ")
    );
    assert!(said.contains("coord's picture of qontinui/qontinui-coord#1 is old or incomplete"));
}

#[test]
fn a_gate_nobody_watches_refuses_with_what_coord_says() {
    let (activity, own) = (Activity::default(), saved());
    let gates = Gates {
        unwatched: vec![Unwatched {
            gate: "g-1".into(),
            why: "it is muted".into(),
        }],
        partly: true,
    };
    let mut readings = nothing(&activity, &own);
    readings.gates = Ok(&gates);
    let things = of(&readings);
    assert_eq!(kinds(&things), ["unwatched_gate"]);
    let said = refusal(&things, true);
    assert!(said.contains("\n- Nobody watches your gate g-1: it is muted. Withdraw it"));
    assert!(said.contains("Not read, so not counted: coord could not read all of its gates."));
}

#[test]
fn a_refusal_says_what_becomes_of_the_report() {
    let message = Thing::open(
        Kind::WaitingMessages,
        "m",
        "a message waits".into(),
        "Read it.",
    );
    let question = Thing::open(
        Kind::OperatorQuestion,
        "q",
        "no answer".into(),
        "Withdraw it.",
    );
    let taken = "the runner takes this one";
    let waits = "records you as waiting for the operator";
    let both = [message.clone(), question.clone()];
    for (things, kept, says, not) in [
        (&both[..1], true, taken, waits),
        (&both, true, waits, taken),
        (&both, false, "when that is done", waits),
    ] {
        let said = refusal(things, kept);
        assert!(said.contains(says) && !said.contains(not), "{said}");
        assert!(said.contains("Nothing else this report said was recorded either"));
    }
    // A question that could not be read is none.
    let unread = Thing::unread(Kind::OperatorQuestion, "its question".into());
    assert!(refusal(&[message, unread], true).contains(taken));
    let said = waiting_unrecorded(&[question]);
    assert!(
        said.starts_with("refused:waiting_human_not_recorded") && !said.contains("recorded as")
    );
}

#[test]
fn an_unanswered_question_is_told_with_its_id_and_the_way_out() {
    let (activity, own) = (Activity::default(), saved());
    let mut readings = nothing(&activity, &own);
    readings.question = Read::Known(Some("q-1"));
    readings.messages = Read::Known(Some((3, "m-1")));
    let things = of(&readings);
    assert_eq!(kinds(&things), ["operator_question", "waiting_messages"]);
    let said = waiting(&things);
    assert!(said.starts_with("recorded:waiting_human"), "{said}");
    assert!(said.contains("\n- Your question q-1 to the operator has no answer"));
    assert!(said.contains("question_answered") && said.contains("withdraw the question"));
    assert!(said.contains("\n- 3 messages to you are waiting. Read and acknowledge them "));
}

#[test]
fn what_cannot_be_read_is_named_and_refuses_nothing() {
    let own = Own {
        unread: vec!["its own worktrees".into()],
        ..saved()
    };
    let things = of(&Readings {
        now: NOW,
        activity: Err("its transcript was not found"),
        own: &own,
        elsewhere: &Edited::unread("git did not answer".into()),
        pull_requests: Err("coord did not answer"),
        gates: Err("coord did not answer"),
        question: Read::Unread,
        messages: Read::Unread,
    });
    assert_eq!(positively_open(&things), []);
    assert_eq!(things.len(), 7);
    let kept = to_keep(&things);
    assert!(kept.iter().all(|k| k.starts_with("not read: ")), "{kept:?}");
    let said = refusal(&things, false);
    assert_eq!(said.matches("\n- ").count(), 0);
}

/// The shape the commands read (`GET /sessions/{id}/finish-check`).
#[test]
fn an_entry_has_exactly_the_agreed_fields() {
    let read = |readings: &Readings<'_>| -> Value { serde_json::to_value(of(readings)).unwrap() };
    let activity = Activity::default();
    let own = Own {
        answer: OwnWork::OnlyHere,
        only_here: vec![Tree {
            path: "D:/w".into(),
            files: vec!["a.rs".into()],
            commits: vec!["0c1d".into()],
            since: 0,
        }],
        ..saved()
    };
    let mut readings = nothing(&activity, &own);
    let edited = Edited {
        still_modified: vec![Elsewhere {
            root: "D:/shared".into(),
            files: vec!["b.rs".into(), "c.rs".into()],
        }],
        unread: Vec::new(),
    };
    readings.elsewhere = &edited;
    readings.question = Read::Known(Some("q-1"));
    readings.messages = Read::Unread;
    let things = read(&readings);
    let list = things.as_array().unwrap();
    assert_eq!(list.len(), 4);
    let mut first = list[0].clone();
    assert!(first["do"].as_str().unwrap().starts_with("Commit and push"));
    first["do"] = Value::Null;
    assert_eq!(
        first,
        json!({
            "kind": "own_unsaved_work", "state": "open", "do": null,
            "what": "1 changed file and 1 commit exist only in D:/w",
            "tree": "D:/w", "files": ["a.rs"], "commits": ["0c1d"],
        })
    );
    assert_eq!(
        list[1]["what"],
        "2 files you or an agent of yours edited are still modified in the shared checkout D:/shared"
    );
    assert_eq!(list[2]["questionId"], "q-1");
    assert_eq!(
        list[3],
        json!({
            "kind": "waiting_messages", "state": "unread",
            "what": "whether messages wait for it",
        })
    );
}

#[test]
fn what_could_not_be_read_of_shared_checkouts_is_named_beside_what_was_found() {
    let (activity, own) = (Activity::default(), saved());
    let edited = Edited {
        still_modified: vec![Elsewhere {
            root: "D:/shared".into(),
            files: vec!["b.rs".into()],
        }],
        unread: vec!["D:/other: git did not answer".into()],
    };
    let things = of(&Readings {
        elsewhere: &edited,
        ..nothing(&activity, &own)
    });
    assert_eq!(things.len(), 2);
    assert_eq!(positively_open(&things).len(), 1);
    assert!(to_keep(&things)
        .iter()
        .any(|kept| kept.starts_with("not read: ") && kept.contains("D:/other")));
}
