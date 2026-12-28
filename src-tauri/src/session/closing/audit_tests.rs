use session_lifecycle::closing::{OwnWork, HOUR, MINUTE};
use uuid::Uuid;

use super::super::as_it_was::tests::{answer, prompt, wake_up, Session, BEGAN, CLOSED};
use super::super::memory::{Before, Subject};
use super::super::trees::Tree;
use super::*;
use crate::mcp::session_work_status::{ObservedRow, OperatorQuestion};

fn close() -> Closed {
    Closed {
        claude_session_id: "s".into(),
        coord: Some(Subject {
            session_id: Uuid::from_u128(7),
            tenant_id: None,
        }),
        at: CLOSED,
        was: Before {
            process_started: Some(BEGAN),
            ..Before::default()
        },
        ..Closed::default()
    }
}

fn row(question: OperatorQuestion) -> SessionRow {
    Read::Known(Some(ObservedRow {
        open_operator_question: question,
        ..ObservedRow::default()
    }))
}

fn asked(at: Ms) -> SessionRow {
    let at = chrono::DateTime::from_timestamp_millis(at).unwrap();
    row(OperatorQuestion::Open {
        question_id: "q".into(),
        asked_at: Some(at.to_rfc3339()),
    })
}

async fn no_trees() -> Own {
    Own {
        answer: OwnWork::Saved,
        trees: Vec::new(),
        all_known: true,
        only_here: Vec::new(),
        unread: Vec::new(),
    }
}

/// The look after one hour, and what the closer remembers afterwards.
async fn look(session: &Session, row: &SessionRow) -> (Message, Memory) {
    let close = close();
    let mut memory = Memory {
        closes: vec![close.clone()],
        ..Memory::default()
    };
    let found = look_at(&close, session.copies(), Some(row), no_trees())
        .await
        .unwrap();
    let now = CLOSED + HOUR;
    let message = keep(&mut memory, &close, Look::AfterOneHour, &found, now);
    (message, memory)
}

#[tokio::test]
async fn a_wake_up_pending_at_the_close_makes_it_a_false_one_and_pauses_closing() {
    let session = Session::that_wrote(&[prompt(1)]);
    session.writes(&wake_up(2, 90));
    session.writes(&[answer(3)]);
    let (message, memory) = look(&session, &row(OperatorQuestion::None)).await;
    assert!(message.event.false_close);
    assert_eq!(message.event.reasons, ["wake_up_pending"]);
    assert_eq!(message.event.action, Some("look_1h"));
    assert_eq!(message.about, close().coord);
    let pause = memory.pause.unwrap();
    assert_eq!(pause.closes.len(), 1);
    assert_eq!(pause.closes[0].claude_session_id, "s");
    assert_eq!(pause.closes[0].reasons, ["wake_up_pending"]);
}

/// The rule goes by Claude Code's record, and by the transcript only without one.
#[tokio::test]
async fn a_task_the_record_called_over_makes_no_false_close() {
    let session = Session::that_wrote(&[prompt(1)]);
    let found = |nothing_ran| {
        let mut close = close();
        close.was.nothing_ran = nothing_ran;
        let (copies, none) = (session.copies(), row(OperatorQuestion::None));
        async move { look_at(&close, copies, Some(&none), no_trees()).await }
    };
    assert!(found(false).await.unwrap().turn_open);
    assert!(!found(true).await.unwrap().turn_open);
}

#[tokio::test]
async fn what_came_after_the_close_makes_no_false_one() {
    // Opened again: a message, a wake-up and a question came later.
    let session = Session::that_wrote(&[prompt(1), answer(2), prompt(31)]);
    session.writes(&wake_up(32, 90));
    let (message, memory) = look(&session, &asked(CLOSED + MINUTE)).await;
    assert!(!message.event.false_close);
    assert_eq!(message.event.reasons, [""; 0]);
    assert_eq!(memory.pause, None);
    assert!(memory.closes[0].looked_1h && !memory.closes[0].looked_20h);
}

#[tokio::test]
async fn a_question_from_before_the_close_counts() {
    let session = Session::that_wrote(&[prompt(1), answer(2)]);
    let (message, _) = look(&session, &asked(CLOSED - MINUTE)).await;
    assert_eq!(message.event.reasons, ["operator_question_open"]);
}

#[tokio::test]
async fn a_look_that_cannot_read_everything_is_not_made() {
    let session = Session::that_wrote(&[prompt(1), answer(2)]);
    let (close, none) = (close(), row(OperatorQuestion::None));
    assert!(look_at(&close, session.copies(), Some(&none), no_trees())
        .await
        .is_ok());

    assert!(look_at(&close, Vec::new(), Some(&none), no_trees())
        .await
        .is_err());
    let unread = [
        Read::Unread,
        Read::Known(None),
        row(OperatorQuestion::Unread),
    ];
    for row in unread.iter().map(Some).chain([None]) {
        assert!(look_at(&close, session.copies(), row, no_trees())
            .await
            .is_err());
    }
}

#[test]
fn a_tree_that_cannot_be_read_leaves_the_look_open() {
    let own = |since: &[Ms], unread: &[&str]| {
        let tree = |since: &Ms| Tree {
            path: "D:/w".into(),
            files: vec!["a".into()],
            commits: Vec::new(),
            since: *since,
        };
        let own = Own {
            answer: OwnWork::Unread,
            trees: Vec::new(),
            all_known: true,
            only_here: since.iter().map(tree).collect(),
            unread: unread.iter().map(|why| (*why).to_string()).collect(),
        };
        only_here_since(CLOSED, &own)
    };
    assert_eq!(own(&[], &[]), Ok(None));
    assert_eq!(own(&[CLOSED + 9, CLOSED + 5], &[]), Ok(Some(CLOSED + 5)));
    assert_eq!(own(&[], &["git is away"]), Err("git is away".into()));
    assert!(own(&[CLOSED + 5], &["git is away"]).is_err());
    // What one of them had at the close is lost, whatever the other says.
    assert_eq!(own(&[CLOSED], &["git is away"]), Ok(Some(CLOSED)));
}
