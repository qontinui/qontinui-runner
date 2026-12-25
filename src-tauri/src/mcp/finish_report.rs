//! A finish report on its way to coord (plan
//! `2026-12-23-finished-sessions-close-themselves`, Phase 5). A call of
//! `coord_report_status` that says that a session of this runner has finished is
//! judged here before it goes on ([`crate::session::closing::finish_check`]).
//!
//! The session is the one the call names. That may be another one than the one
//! that calls: then a report that is refused is not kept for the end of the turn.
//! Every other call goes on byte for byte.

use axum::body::Bytes;
use serde_json::{json, Value};
use tauri::AppHandle;

use crate::mcp_api::coord_mcp_tool_result;
use crate::session::closing::finish_check::{on_another_report, on_report, Answered, Caller};

const TOOL: &str = "coord_report_status";

/// What becomes of a call.
#[derive(Debug, PartialEq)]
pub(crate) enum Passed {
    /// It goes on to coord.
    On(Bytes),
    /// The same for a report. What becomes of it goes to [`Reported::answered`].
    Report(Bytes, Reported),
    /// Coord is not asked: this is the answer.
    Answered(Value),
}

/// A report on its way to coord. As long as coord has not taken it, nothing has
/// changed.
#[derive(Debug, PartialEq)]
pub(crate) struct Reported {
    session: String,
    /// What the caller hears instead of coord's answer once coord has taken it.
    instead: Option<Value>,
}

impl Reported {
    /// Coord has answered. What the caller gets: when coord refused the report,
    /// it has to know what coord said.
    pub(crate) fn answered(&self, status: u16, coords: Bytes) -> Bytes {
        if !(200..300).contains(&status) || !was_taken(&coords) {
            return coords;
        }
        on_another_report(&self.session);
        match &self.instead {
            Some(answer) => answer.to_string().into(),
            None => coords,
        }
    }
}

/// `key`: the one the call came with. It says which tab calls.
pub(crate) async fn judge(app: &AppHandle, key: Option<&str>, body: Bytes) -> Passed {
    let Some(report) = Report::of(&body) else {
        return Passed::On(body);
    };
    if !report.says_finished() {
        return report.answered(body, Answered::NotJudged);
    }
    let caller = Caller::Tab(key.and_then(crate::coord_mcp::terminal_id_for_nonce));
    let answered = on_report(app, report.session(), report.reason(), &caller).await;
    report.answered(body, answered)
}

/// One call that reports the status of a session it names.
struct Report(Value);

impl Report {
    fn of(body: &[u8]) -> Option<Self> {
        // This runs on every proxied call.
        if !body.windows(TOOL.len()).any(|w| w == TOOL.as_bytes()) {
            return None;
        }
        let call: Value = serde_json::from_slice(body).ok()?;
        // A batch is an array, and has no method of its own.
        let is_it = call["method"] == "tools/call" && call["params"]["name"] == TOOL;
        let report = Report(call);
        (is_it && !report.session().is_empty() && !report.text("session_status").is_empty())
            .then_some(report)
    }

    fn text(&self, argument: &str) -> &str {
        let text = self.0["params"]["arguments"][argument].as_str();
        text.unwrap_or_default().trim()
    }

    fn session(&self) -> &str {
        self.text("claude_code_session_id")
    }

    fn says_finished(&self) -> bool {
        // Coord takes the older word too.
        matches!(self.text("session_status"), "finished" | "done")
    }

    fn reason(&self) -> Option<&str> {
        Some(self.text("status_text")).filter(|text| !text.is_empty())
    }

    fn answered(mut self, body: Bytes, answered: Answered) -> Passed {
        let id = self.0["id"].clone();
        let reported = |instead| Reported {
            session: self.session().to_string(),
            instead,
        };
        match answered {
            Answered::NotJudged | Answered::Taken => Passed::Report(body, reported(None)),
            Answered::Refused(told) => Passed::Answered(coord_mcp_tool_result(id, told.text, true)),
            Answered::WaitsForTheOperator(told) => {
                let instead = coord_mcp_tool_result(id, told.text, true);
                let reported = reported(Some(instead));
                self.0["params"]["arguments"]["session_status"] = json!("waiting_human");
                Passed::Report(self.0.to_string().into(), reported)
            }
        }
    }
}

fn was_taken(coords: &[u8]) -> bool {
    serde_json::from_slice::<Value>(coords)
        .is_ok_and(|said| said["result"].is_object() && said["result"]["isError"] != true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::closing::finish_check::Told;

    fn call(arguments: Value) -> Value {
        json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {"name": TOOL, "arguments": arguments},
        })
    }

    fn finished() -> Value {
        call(json!({
            "claude_code_session_id": "s", "session_status": "finished",
            "status_text": " 2 PRs open", "progress_detail": {"summary": "an object"},
        }))
    }

    fn bytes(value: &Value) -> Bytes {
        value.to_string().into()
    }

    fn reported(instead: Option<Value>) -> Reported {
        Reported {
            session: "s".into(),
            instead,
        }
    }

    fn told() -> Told {
        Told {
            text: "what is open".into(),
            open: Vec::new(),
        }
    }

    #[test]
    fn only_a_status_of_a_named_session_is_a_report() {
        let report = Report::of(&bytes(&finished())).unwrap();
        assert_eq!(
            (report.session(), report.reason()),
            ("s", Some("2 PRs open"))
        );
        assert!(report.says_finished());
        for (status, is_finished) in [("done", true), ("working", false)] {
            let arguments = json!({"claude_code_session_id": "s", "session_status": status});
            let report = Report::of(&bytes(&call(arguments))).unwrap();
            assert_eq!(report.says_finished(), is_finished, "{status}");
            assert_eq!(report.reason(), None);
            // It goes on, and its refused report is over only once coord has it.
            let body = bytes(&report.0);
            let on = report.answered(body.clone(), Answered::NotJudged);
            assert_eq!(on, Passed::Report(body, reported(None)));
        }
        let mut other_tool = finished();
        other_tool["params"]["name"] = json!("coord_inbox");
        let mut other_method = finished();
        other_method["method"] = json!("tools/list");
        for none in [
            other_tool,
            other_method,
            json!([finished()]),
            call(json!({"session_status": "finished"})),
            call(json!({"claude_code_session_id": "s", "status_text": "half way"})),
            json!({"text": TOOL}),
        ] {
            assert!(Report::of(&bytes(&none)).is_none(), "{none}");
        }
        assert!(Report::of(b"coord_report_status, not JSON").is_none());
    }

    #[test]
    fn a_report_that_counts_goes_on_byte_for_byte() {
        // Not what serde_json would write.
        let body = Bytes::from(finished().to_string().replace("\"id\":7", "\"id\" :  7"));
        for answered in [Answered::Taken, Answered::NotJudged] {
            let passed = Report::of(&body).unwrap().answered(body.clone(), answered);
            assert_eq!(passed, Passed::Report(body.clone(), reported(None)));
        }
    }

    #[test]
    fn a_refusal_is_a_tool_result_and_coord_is_not_asked() {
        let body = bytes(&finished());
        let refused = Answered::Refused(told());
        let passed = Report::of(&body).unwrap().answered(body, refused);
        let answer = json!({
            "jsonrpc": "2.0", "id": 7,
            "result": {"content": [{"type": "text", "text": "what is open"}], "isError": true},
        });
        assert_eq!(passed, Passed::Answered(answer));
    }

    #[test]
    fn a_session_that_waits_for_the_operator_is_reported_as_waiting() {
        let body = bytes(&finished());
        let waits = Answered::WaitsForTheOperator(told());
        let Passed::Report(body, reported) = Report::of(&body).unwrap().answered(body, waits)
        else {
            panic!("it goes on");
        };
        let mut expected = finished();
        expected["params"]["arguments"]["session_status"] = json!("waiting_human");
        let sent: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(sent, expected);

        // Coord took it, so the session hears why it is not finished.
        let taken = bytes(&json!({"id": 7, "result": {"content": []}}));
        let heard: Value = serde_json::from_slice(&reported.answered(200, taken.clone())).unwrap();
        assert_eq!(heard["result"]["content"][0]["text"], "what is open");
        // Coord refused it: that is what the session has to know.
        for refused in [
            bytes(&json!({"id": 7, "result": {"isError": true, "content": []}})),
            bytes(&json!({"id": 7, "error": {"code": -32000}})),
            Bytes::from_static(b"data: not JSON"),
        ] {
            assert_eq!(reported.answered(200, refused.clone()), refused);
        }
        assert_eq!(reported.answered(503, taken.clone()), taken);
    }
}
