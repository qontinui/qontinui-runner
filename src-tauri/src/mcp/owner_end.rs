//! An end that a session's owner ordered on the web page: the relay frame
//! `terminal_end` stamped `origin: user_session`.
//!
//! qontinui-web builds that frame itself when a signed-in user asks for the end of
//! a session on a computer of theirs, so neither a page nor another device can
//! write the stamp into it. A frame with a grant block comes from another device,
//! and its grant decides, whatever stamp somebody wrote beside it.

use serde_json::Value;
use tauri::AppHandle;
use uuid::Uuid;

use super::remote_terminal::{
    graceful_end_step, parse_remote_block, terminal_ended_frame, EndOutcome, EndVerdict,
    GracefulEndStep, END_ALREADY_RUNNING,
};
use crate::session::closing::anyway::{end_by_order, Answer, AsSeen, Named, Order, Refusal, Way};
use crate::terminal::input_funnel::RelayInputProvenance;

/// Carry out the end that the session's owner ordered with this frame, and answer
/// it. `None`: the owner did not order it, so only a grant can admit it.
pub(crate) async fn end_for_its_owner(app: &AppHandle, data: &Value) -> Option<Value> {
    let order = order_in(data)?;
    let Some(session) = session_in(data) else {
        let why = "session_id_required: the order names no session";
        return Some(terminal_ended_frame(data, None, None, &refused(why)));
    };
    // A tab named beside the session is not read: the session says which one it is.
    // The page names no finish, so the order means the session as it is now.
    let named = Named::Session(session);
    let reply = end_by_order(app, named, AsSeen::default(), order).await;
    Some(terminal_ended_frame(
        data,
        Some(session),
        reply.terminal_id.as_deref(),
        &verdict_of(&reply.answer),
    ))
}

/// The order this frame gives, if its owner gave it. Without `force` the session
/// goes on when it cannot take `/exit`.
fn order_in(data: &Value) -> Option<Order> {
    // A block that cannot be read is a block as well.
    let has_grant = parse_remote_block(data).is_some();
    if !RelayInputProvenance::from_frame(data, has_grant).user_session_stamped() {
        return None;
    }
    match data.get("force").and_then(Value::as_bool) {
        Some(true) => Some(Order::Anyway),
        Some(false) | None => Some(Order::Exit),
    }
}

fn session_in(data: &Value) -> Option<Uuid> {
    Uuid::parse_str(data.get("session_id")?.as_str()?.trim()).ok()
}

/// A reason is `code: sentence`. The web page quotes the sentence.
fn refused(why: &str) -> EndVerdict {
    EndVerdict {
        outcome: EndOutcome::Refused,
        via: None,
        reason: Some(why.to_string()),
    }
}

fn verdict_of(answer: &Answer) -> EndVerdict {
    let not_ended = |outcome, why: String| EndVerdict {
        outcome,
        via: None,
        reason: Some(why),
    };
    match answer {
        Answer::Ended(way) => EndVerdict {
            outcome: EndOutcome::Ended,
            via: Some(
                match way {
                    Way::Exit => "graceful",
                    Way::Empty => "no_live_claude",
                    Way::Killed => "force",
                }
                .to_string(),
            ),
            reason: None,
        },
        Answer::StillThere(Err(why)) => not_ended(
            EndOutcome::StillRunning,
            format!("tab_not_closed: the tab is still there: {why}"),
        ),
        Answer::StillThere(exit) => match graceful_end_step(exit) {
            GracefulEndStep::Verdict(verdict) => verdict,
            GracefulEndStep::CloseBareShell => not_ended(
                EndOutcome::Unknown,
                "tab_not_closed: no Claude Code runs in the tab, and the tab stayed".to_string(),
            ),
        },
        Answer::LivesOn(pids) => not_ended(
            EndOutcome::StillRunning,
            format!("lives_on: the tab is gone, and its Claude Code still runs ({pids:?})"),
        ),
        Answer::Unread(why) => not_ended(
            EndOutcome::Unknown,
            format!("process_unread: the tab is gone, and its Claude Code perhaps not: {why}"),
        ),
        Answer::Refused(refusal) => match refusal {
            Refusal::NoTab => not_ended(
                EndOutcome::NotFound,
                "session_not_local: no local terminal hosts that coord session".to_string(),
            ),
            Refusal::SeveralTabs => {
                refused("several_tabs: the session is open in more than one tab there")
            }
            Refusal::UnderWay => refused(&format!(
                "{END_ALREADY_RUNNING}: the tab is being closed already"
            )),
            Refusal::Starting => {
                refused("starting: the runner there is still starting, or is stopping already")
            }
            Refusal::RecordsUnreadable => {
                refused("records_unreadable: the runner there could not read its sessions")
            }
            Refusal::OtherComputer => {
                refused("other_computer: the tab shows a session that runs on another computer")
            }
            Refusal::BeingMoved => {
                refused("being_moved: the session is being moved to another account or tab")
            }
            Refusal::SessionChanged => {
                refused("session_changed: another session runs in its tab there now")
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::closing::anyway::tests::{exit_typed, OneTab};
    use crate::terminal::graceful_exit::GracefulExitOutcome;
    use crate::terminal::session::tests::live_claude_pane;
    use serde_json::json;

    /// What the web backend sends for "Close anyway".
    fn from_the_page() -> Value {
        json!({
            "type": "terminal_end",
            "request_id": "r1",
            "session_id": Uuid::from_u128(7).to_string(),
            "terminal_id": null,
            "force": true,
            "origin": "user_session",
        })
    }

    fn with(key: &str, value: Value) -> Value {
        let mut frame = from_the_page();
        frame[key] = value;
        frame
    }

    #[test]
    fn a_frame_stamped_as_the_owners_own_is_an_order() {
        assert_eq!(order_in(&from_the_page()), Some(Order::Anyway));
        assert_eq!(session_in(&from_the_page()), Some(Uuid::from_u128(7)));
        // An absent block spelled out is an absent block.
        assert_eq!(order_in(&with("remote", Value::Null)), Some(Order::Anyway));
        for unforced in [json!(false), Value::Null, json!("true"), json!(1)] {
            assert_eq!(order_in(&with("force", unforced)), Some(Order::Exit));
        }
    }

    #[test]
    fn without_the_stamp_it_is_nobodys_order() {
        for origin in [Value::Null, json!(""), json!("device"), json!(true)] {
            let frame = with("origin", origin);
            assert_eq!(order_in(&frame), None, "{frame}");
        }
    }

    /// Another device can write any field into what it sends. What comes with a
    /// grant block, a broken one included, is judged by the grant.
    #[test]
    fn a_stamp_beside_a_grant_block_is_worth_nothing() {
        for block in [
            json!({"grant_jti": "g1", "source_device_id": "d1"}),
            json!({"grant_jti": "g1", "kind": "create"}),
            json!({"grant_jti": ""}),
            json!({}),
            json!("g1"),
            json!(false),
        ] {
            let frame = with("remote", block);
            assert_eq!(order_in(&frame), None, "{frame}");
        }
    }

    /// The whole way from the frame to the tab, but for finding the tab.
    #[tokio::test(start_paused = true)]
    async fn only_the_owners_frame_ends_a_tab() {
        let tab = OneTab::with(live_claude_pane());
        for nobodys in [
            with("origin", Value::Null),
            with("remote", json!({"grant_jti": "g1"})),
        ] {
            if let Some(order) = order_in(&nobodys) {
                tab.order(order).await;
            }
            assert!(tab.was_left_alone(), "{nobodys}");
        }
        let order = order_in(&from_the_page()).unwrap();
        let (answer, ()) = tokio::join!(tab.order(order), tab.leaves_when(exit_typed));
        assert!(!tab.is_there());
        let verdict = verdict_of(&answer);
        assert_eq!(verdict.outcome, EndOutcome::Ended);
        assert_eq!(verdict.via.as_deref(), Some("graceful"));
    }

    #[test]
    fn an_order_without_a_session_names_nothing() {
        for session in [Value::Null, json!(""), json!("tab-3"), json!(7)] {
            assert_eq!(session_in(&with("session_id", session)), None);
        }
    }

    #[test]
    fn only_what_was_seen_gone_is_reported_as_ended() {
        let said = |answer: Answer| {
            let EndVerdict {
                outcome,
                via,
                reason,
            } = verdict_of(&answer);
            let code = reason.map(|why| why.split(':').next().unwrap_or_default().to_string());
            (outcome, via.or(code).unwrap_or_default())
        };
        let is = |outcome, word: &str| (outcome, word.to_string());

        let ended = |way| said(Answer::Ended(way));
        assert_eq!(ended(Way::Exit), is(EndOutcome::Ended, "graceful"));
        assert_eq!(ended(Way::Empty), is(EndOutcome::Ended, "no_live_claude"));
        assert_eq!(ended(Way::Killed), is(EndOutcome::Ended, "force"));

        assert_eq!(
            said(Answer::LivesOn(vec![7])),
            is(EndOutcome::StillRunning, "lives_on")
        );
        assert_eq!(
            said(Answer::Unread("no table".into())),
            is(EndOutcome::Unknown, "process_unread")
        );
        let there = |exit| said(Answer::StillThere(exit));
        assert_eq!(
            there(Ok(GracefulExitOutcome::Refused {
                reason: "a draft".into(),
                claude_pids: vec![7],
            })),
            is(EndOutcome::Refused, "refused")
        );
        assert_eq!(
            there(Ok(GracefulExitOutcome::NoLiveClaude)),
            is(EndOutcome::Unknown, "tab_not_closed")
        );
        assert_eq!(
            there(Err("the list of tabs is poisoned".into())),
            is(EndOutcome::StillRunning, "tab_not_closed")
        );

        for (refusal, outcome, code) in [
            (Refusal::NoTab, EndOutcome::NotFound, "session_not_local"),
            (Refusal::SeveralTabs, EndOutcome::Refused, "several_tabs"),
            (Refusal::UnderWay, EndOutcome::Refused, END_ALREADY_RUNNING),
            (Refusal::Starting, EndOutcome::Refused, "starting"),
            (
                Refusal::RecordsUnreadable,
                EndOutcome::Refused,
                "records_unreadable",
            ),
            (
                Refusal::OtherComputer,
                EndOutcome::Refused,
                "other_computer",
            ),
            (Refusal::BeingMoved, EndOutcome::Refused, "being_moved"),
            (
                Refusal::SessionChanged,
                EndOutcome::Refused,
                "session_changed",
            ),
        ] {
            assert_eq!(said(Answer::Refused(refusal)), is(outcome, code));
        }
    }
}
