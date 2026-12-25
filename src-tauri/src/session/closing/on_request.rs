//! `POST /terminals/{id}/graceful-exit`: judge one tab now, by the same nine
//! rows, and close it when nothing holds it. It works while closing by itself is
//! switched off or paused, because then these requests are what closes tabs. With
//! `{"anyway": true}` nothing is judged: a person ordered it.

use std::time::Duration;

use serde::Serialize;
use session_lifecycle::closing::{Decision, Ms, Reason, Step};
use tauri::AppHandle;
use tracing::info;

use super::anyway::{self, end_by_order, Answer, AsSeen, Named, Order, Refusal};
use super::closer::Ending;
use super::pass::{close, rows_of, seen, settle, By, Came, Undecided};
use super::Here;
use crate::session::wind_down_executor::acquire_close_pass;

/// How long a request waits for the pass that is under way.
const WAIT_FOR_THE_PASS: Duration = Duration::from_secs(30);

/// What came of the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CloseNowResult {
    /// The session has ended and its tab is gone.
    Closed,
    /// Something holds the tab (`reasons`), only its quiet time is left
    /// (`closesAt`), or `/exit` did not end it.
    NotClosed,
    /// The tab has no session that reported finished.
    NotACandidate,
    /// The runner has not started completely yet, or could not read its records.
    Skipped,
    /// A pass was under way all the time, or somebody else uses the tab, moves its
    /// session or ends it. Nothing was done.
    Busy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloseNowReply {
    pub terminal_id: String,
    pub result: CloseNowResult,
    /// What holds the tab, in the words of `GET /sessions/closing`.
    pub reason: Option<&'static str>,
    pub reasons: Vec<&'static str>,
    /// When it closes by itself if nothing changes.
    pub closes_at: Option<Ms>,
    pub claude_session_id: Option<String>,
    /// `clean`, `dirty` or `unknown`: the session's own worktrees.
    pub custody: Option<&'static str>,
    /// What the attempt to close came to, when there was one.
    pub wind_down_outcome: Option<&'static str>,
    /// The processes of its Claude Code that still run although the tab is gone.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub processes: Vec<u32>,
}

impl CloseNowReply {
    pub(crate) fn bare(
        terminal_id: &str,
        result: CloseNowResult,
        reason: Option<&'static str>,
    ) -> Self {
        CloseNowReply {
            terminal_id: terminal_id.to_string(),
            result,
            reason,
            reasons: reason.into_iter().collect(),
            closes_at: None,
            claude_session_id: None,
            custody: None,
            wind_down_outcome: None,
            processes: Vec::new(),
        }
    }

    fn of(terminal_id: &str, claude_session_id: &str, came: &Came) -> Self {
        let of_the_session = |result, reason| Self {
            claude_session_id: Some(claude_session_id.to_string()),
            ..Self::bare(terminal_id, result, reason)
        };
        use CloseNowResult::{Busy, NotACandidate, Skipped};
        let decision = match (&came.decision, came.ending) {
            (Ok(_), Some(Ending::LeftAlone)) => return of_the_session(Busy, None),
            (Ok(decision), _) => decision,
            (Err(why), _) => {
                return match why {
                    Undecided::NotFinished => of_the_session(NotACandidate, Some("not_finished")),
                    Undecided::RecordsUnreadable => {
                        of_the_session(Skipped, Some("records_unreadable"))
                    }
                    Undecided::Starting => of_the_session(Skipped, Some("starting")),
                };
            }
        };
        let (result, failed) = match came.ending {
            Some(Ending::Closed | Ending::Removed) => (CloseNowResult::Closed, None),
            Some(Ending::Failed { stuck: true }) => {
                (CloseNowResult::NotClosed, Some(Reason::ExitStuck))
            }
            Some(Ending::Failed { stuck: false }) => {
                (CloseNowResult::NotClosed, Some(Reason::ExitRefused))
            }
            None if left_to_another(decision) => (NotACandidate, None),
            Some(Ending::Emptied | Ending::LeftAlone) | None => (CloseNowResult::NotClosed, None),
        };
        let reasons: Vec<Reason> = match failed {
            Some(failed) => vec![failed],
            None => decision.reasons.clone(),
        };
        // Two answers that hold no tab, but say why this one did not close.
        let beside = match decision.step {
            _ if left_to_another(decision) => Some("elsewhere"),
            Step::NotFinished => Some(Reason::FinishTakenBack.word()),
            Step::Elsewhere | Step::Wait | Step::List | Step::Close => None,
        };
        let words = reasons.iter().map(|reason| reason.word());
        let words: Vec<&'static str> = words.chain(beside).collect();
        CloseNowReply {
            terminal_id: terminal_id.to_string(),
            result,
            reason: words.first().copied(),
            reasons: words,
            closes_at: decision.closes_at.filter(|_| came.ending.is_none()),
            claude_session_id: Some(claude_session_id.to_string()),
            custody: custody(decision),
            wind_down_outcome: came.ending.map(|ending| match ending {
                Ending::Closed | Ending::Removed => "closed",
                Ending::Emptied => "close_refused",
                Ending::Failed { stuck: true } => "exit_stuck",
                Ending::Failed { stuck: false } | Ending::LeftAlone => "not_attempted",
            }),
            processes: Vec::new(),
        }
    }

    /// What came of a person's order.
    fn of_an_order(terminal_id: &str, came: anyway::Reply) -> Self {
        use CloseNowResult::{Busy, Closed, NotACandidate, NotClosed, Skipped};
        let mut processes = Vec::new();
        let (result, reason, wind_down_outcome) = match came.answer {
            Answer::Ended(_) => (Closed, None, Some("closed")),
            // The tab is gone, so no word for what holds a tab fits. An order from
            // the web page is answered with the same two.
            Answer::LivesOn(left) => {
                processes = left;
                (NotClosed, Some("lives_on"), None)
            }
            Answer::Unread(_) => (NotClosed, Some("process_unread"), None),
            Answer::StillThere(_) => (
                NotClosed,
                Some(Reason::ExitRefused.word()),
                Some("not_attempted"),
            ),
            Answer::Refused(refusal) => {
                let (result, reason) = match refusal {
                    Refusal::Starting => (Skipped, Some("starting")),
                    Refusal::RecordsUnreadable => (Skipped, Some("records_unreadable")),
                    Refusal::NoTab => (NotACandidate, Some("no_session")),
                    Refusal::SeveralTabs => (NotACandidate, Some("several_tabs")),
                    Refusal::OtherComputer => (NotACandidate, Some("other_computer")),
                    Refusal::BeingMoved => (NotACandidate, Some("elsewhere")),
                    Refusal::UnderWay => (Busy, None),
                    Refusal::SessionChanged => (NotACandidate, Some("session_changed")),
                };
                (result, reason, None)
            }
        };
        CloseNowReply {
            claude_session_id: came.claude_session_id,
            wind_down_outcome,
            processes,
            ..Self::bare(terminal_id, result, reason)
        }
    }
}

/// Row 1 without its user's wish: another computer, another part of the runner
/// or another session has this tab, so there is nothing to judge.
fn left_to_another(decision: &Decision) -> bool {
    decision.step == Step::Elsewhere && decision.reasons.is_empty()
}

/// The session's own worktrees, in the words this answer has always used.
pub(super) fn custody(decision: &Decision) -> Option<&'static str> {
    match decision.step {
        Step::Elsewhere | Step::NotFinished => None,
        _ if decision.reasons.contains(&Reason::OwnUnsavedWork) => Some("dirty"),
        // Once a finish was taken back, nobody looks at the worktrees.
        _ if decision.reasons.contains(&Reason::FinishTakenBack) => Some("unknown"),
        _ if decision.holds.since(Reason::OwnWorkUnread).is_some() => Some("unknown"),
        _ => Some("clean"),
    }
}

/// Close the tab because a person ordered it, whatever holds it. `as_seen`: what
/// they had before them.
pub(crate) async fn close_anyway(
    app: &AppHandle,
    terminal_id: &str,
    as_seen: AsSeen,
) -> CloseNowReply {
    let named = Named::Tab(terminal_id.to_string());
    let came = end_by_order(app, named, as_seen, Order::Anyway).await;
    CloseNowReply::of_an_order(terminal_id, came)
}

/// Close the tab when nothing holds it.
pub(crate) async fn close_now(app: &AppHandle, terminal_id: &str) -> CloseNowReply {
    let reply = judge_and_close(app, terminal_id).await;
    info!(
        tab = %terminal_id,
        result = ?reply.result,
        reasons = ?reply.reasons,
        session = reply.claude_session_id.as_deref().unwrap_or("-"),
        "closing: one tab, on request"
    );
    reply
}

async fn judge_and_close(app: &AppHandle, terminal_id: &str) -> CloseNowReply {
    let bare = |result, reason| CloseNowReply::bare(terminal_id, result, reason);
    let Some(here) = Here::of(app) else {
        return bare(CloseNowResult::Skipped, Some("starting"));
    };
    let Some(_pass) = acquire_close_pass(WAIT_FOR_THE_PASS).await else {
        return bare(CloseNowResult::Busy, None);
    };
    let Some(mut seen) = seen(&here).await else {
        return bare(CloseNowResult::Skipped, Some("records_unreadable"));
    };
    seen.tabs.retain(|tab| tab.id == terminal_id);
    let Some(tab) = seen.tabs.first() else {
        return bare(CloseNowResult::NotACandidate, Some("no_session"));
    };
    if tab.mirror {
        return bare(CloseNowResult::NotACandidate, Some("other_computer"));
    }
    let rows = rows_of(&seen.tabs).await;
    settle(&here, &seen.tabs, &rows).await;
    let came = close(&here, tab, By::ARequest).await;
    CloseNowReply::of(terminal_id, tab.claude_session_id(), &came)
}

#[cfg(test)]
mod tests {
    use super::anyway::Way;
    use super::*;
    use session_lifecycle::closing::Holds;

    fn came(step: Step, reasons: Vec<Reason>, ending: Option<Ending>) -> Came {
        Came {
            decision: Ok(Decision {
                step,
                row: 7,
                reason: reasons.first().copied(),
                holds: Holds::of(reasons.iter().map(|r| (*r, 5))),
                reasons,
                since: None,
                closes_at: Some(9),
                take_back: None,
            }),
            ending,
        }
    }

    #[test]
    fn a_request_hears_what_holds_the_tab() {
        let held = came(
            Step::List,
            vec![Reason::OwnUnsavedWork, Reason::BackgroundWork],
            None,
        );
        let reply = CloseNowReply::of("t", "s", &held);
        assert_eq!(reply.result, CloseNowResult::NotClosed);
        assert_eq!(reply.reason, Some("own_unsaved_work"));
        assert_eq!(reply.reasons, ["own_unsaved_work", "background_work"]);
        assert_eq!((reply.custody, reply.closes_at), (Some("dirty"), Some(9)));
        assert_eq!(reply.wind_down_outcome, None);
    }

    #[test]
    fn a_failed_exit_is_named_and_a_close_names_nothing() {
        let stuck = came(Step::Close, vec![], Some(Ending::Failed { stuck: true }));
        let reply = CloseNowReply::of("t", "s", &stuck);
        assert_eq!(reply.result, CloseNowResult::NotClosed);
        assert_eq!(reply.reasons, ["exit_stuck"]);
        assert_eq!(reply.wind_down_outcome, Some("exit_stuck"));

        let closed = came(Step::Close, vec![], Some(Ending::Closed));
        let reply = CloseNowReply::of("t", "s", &closed);
        assert_eq!(reply.result, CloseNowResult::Closed);
        assert_eq!((reply.reason, reply.custody), (None, Some("clean")));
    }

    #[test]
    fn an_order_is_closed_only_when_claude_code_and_the_tab_are_gone() {
        let said = |answer| {
            let came = anyway::Reply {
                terminal_id: Some("t".into()),
                claude_session_id: Some("s".into()),
                answer,
            };
            let reply = CloseNowReply::of_an_order("t", came);
            assert_eq!(reply.claude_session_id.as_deref(), Some("s"));
            assert_eq!(reply.reasons, Vec::from_iter(reply.reason));
            // The number of the process that lives on, and nothing else ever.
            let lives_on = reply.reason == Some("lives_on");
            assert_eq!(reply.processes, if lives_on { vec![7] } else { vec![] });
            (reply.result, reply.reason, reply.wind_down_outcome)
        };
        use CloseNowResult::{Busy, Closed, NotACandidate, NotClosed, Skipped};
        for way in [Way::Exit, Way::Empty, Way::Killed] {
            assert_eq!(said(Answer::Ended(way)), (Closed, None, Some("closed")));
        }
        assert_eq!(
            said(Answer::LivesOn(vec![7])),
            (NotClosed, Some("lives_on"), None)
        );
        assert_eq!(
            said(Answer::Unread("no table".into())),
            (NotClosed, Some("process_unread"), None)
        );
        assert_eq!(
            said(Answer::StillThere(Err("still there".into()))),
            (NotClosed, Some("exit_refused"), Some("not_attempted"))
        );
        for (refusal, result, reason) in [
            (Refusal::Starting, Skipped, Some("starting")),
            (
                Refusal::RecordsUnreadable,
                Skipped,
                Some("records_unreadable"),
            ),
            (Refusal::NoTab, NotACandidate, Some("no_session")),
            (Refusal::SeveralTabs, NotACandidate, Some("several_tabs")),
            (
                Refusal::OtherComputer,
                NotACandidate,
                Some("other_computer"),
            ),
            (Refusal::BeingMoved, NotACandidate, Some("elsewhere")),
            (Refusal::UnderWay, Busy, None),
            (
                Refusal::SessionChanged,
                NotACandidate,
                Some("session_changed"),
            ),
        ] {
            assert_eq!(said(Answer::Refused(refusal)), (result, reason, None));
        }
    }

    #[test]
    fn a_session_that_did_not_finish_is_no_candidate() {
        use CloseNowResult::{Busy, NotACandidate, Skipped};
        for (why, result, word) in [
            (Undecided::NotFinished, NotACandidate, "not_finished"),
            (Undecided::RecordsUnreadable, Skipped, "records_unreadable"),
            (Undecided::Starting, Skipped, "starting"),
        ] {
            let none = Came {
                decision: Err(why),
                ending: None,
            };
            let reply = CloseNowReply::of("t", "s", &none);
            assert_eq!((reply.result, reply.reason), (result, Some(word)));
        }
        // Somebody came to the tab in the last moment. Nothing failed.
        let left_alone = came(Step::Close, vec![], Some(Ending::LeftAlone));
        let reply = CloseNowReply::of("t", "s", &left_alone);
        assert_eq!((reply.result, reply.reason), (Busy, None));
        let elsewhere = CloseNowReply::of("t", "s", &came(Step::Elsewhere, vec![], None));
        assert_eq!(elsewhere.result, CloseNowResult::NotACandidate);
        assert_eq!(elsewhere.reason, Some("elsewhere"));
        assert_eq!(elsewhere.custody, None);
    }

    #[test]
    fn a_session_its_user_keeps_is_said_to_be_kept() {
        let kept = came(Step::Elsewhere, vec![Reason::Exempt], None);
        let reply = CloseNowReply::of("t", "s", &kept);
        assert_eq!(reply.result, CloseNowResult::NotClosed);
        assert_eq!(reply.reasons, ["overlord_exempt"]);
        assert_eq!(reply.custody, None);
    }

    #[test]
    fn worktrees_nobody_read_are_never_called_clean() {
        for reason in [Reason::OwnWorkUnread, Reason::FinishTakenBack] {
            let reply = CloseNowReply::of("t", "s", &came(Step::List, vec![reason], None));
            assert_eq!(reply.custody, Some("unknown"), "{reason:?}");
        }
    }

    /// Commands and the web page read these words.
    #[test]
    fn the_answer_keeps_its_words() {
        for (result, word) in [
            (CloseNowResult::Closed, "closed"),
            (CloseNowResult::NotClosed, "not_closed"),
            (CloseNowResult::NotACandidate, "not_a_candidate"),
            (CloseNowResult::Skipped, "skipped"),
            (CloseNowResult::Busy, "busy"),
        ] {
            let reply = CloseNowReply::bare("t", result, None);
            assert_eq!(
                serde_json::to_value(reply).unwrap(),
                serde_json::json!({
                    "terminalId": "t", "result": word, "reason": null, "reasons": [],
                    "closesAt": null, "claudeSessionId": null, "custody": null,
                    "windDownOutcome": null,
                })
            );
        }
    }
}
