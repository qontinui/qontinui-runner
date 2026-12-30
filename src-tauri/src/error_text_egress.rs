//! The text of a window error or of a crash leaves this computer only while
//! the Telemetry switch is on (`Flow::Telemetry` of [`crate::egress`]).
//!
//! The `ui-error` and `recent-crash` events asked the switch from the start.
//! The same texts had three more ways out that did not (coord finding
//! `b8dc3224-2b75-4321-9cb9-24585661dddb`), and each now goes through here:
//!
//! - both heartbeats to the web backend (`heartbeat`, `mcp::backend_relay`),
//!   which hold them as [`ErrorTexts`];
//! - `GET /health` read through the relay, and
//! - a relayed read of the window that answers "not ready" and says why. The
//!   relay passes both through [`without_error_texts`].
//!
//! A fourth is every handler that answers `format!("… failed: {join_error}")`,
//! into which tokio writes the panic's message, and every task run stored as
//! `"Workflow panicked: …"`. [`without_error_texts`] and [`text_to_send`], the
//! relay's ways out for answers and for replies and events, cut both out of the
//! fields in which the runner itself says what went wrong ([`cut_panic`]). The
//! database report to coord asks the switch itself (`fleet::database_report`).
//!
//! THAT something is broken still leaves: `derived_status` is computed before
//! this module is asked. What stays on this computer keeps its texts: a local
//! `/health`, and the heartbeat of a second runner to the first one.

use serde::Serialize;
use serde_json::Value;

use crate::egress::{self, Flow};
use crate::ui_error::UiError;

/// Both texts for a payload that leaves this computer, or neither. The fields
/// are private, so a payload cannot be given a text any other way.
#[derive(Debug, Serialize)]
pub(crate) struct ErrorTexts<Crash> {
    ui_error: Option<UiError>,
    recent_crash: Option<Crash>,
}

impl<Crash> ErrorTexts<Crash> {
    /// The switch is asked only when there is a text, so that the counter on
    /// `/health` counts withheld texts and not heartbeats.
    pub(crate) fn if_permitted(ui_error: Option<UiError>, recent_crash: Option<Crash>) -> Self {
        let has_text = ui_error.is_some() || recent_crash.is_some();
        if has_text && !egress::permit_or_count(Flow::Telemetry) {
            return Self {
                ui_error: None,
                recent_crash: None,
            };
        }
        Self {
            ui_error,
            recent_crash,
        }
    }
}

/// The JSON fields that hold such a text in an answer the relay may carry.
const TEXT_FIELDS: [&str; 4] = [
    "ui_error",           // `/health`, twice
    "recent_crash",       // `/health`, twice
    "last_panic_message", // `/health`, per background worker
    "uiError",            // the "not ready" diagnostics of a window read
];

/// The body of a relayed answer with every such text set to `null`. `None`
/// when it may leave as it is: the switch is on, or there is no text.
pub(crate) fn without_error_texts(raw_path: &str, status: u16, body: &[u8]) -> Option<Vec<u8>> {
    if body.is_empty() || egress::permit(Flow::Telemetry).allowed {
        return None;
    }
    let route = crate::mcp::relay_path_policy::normalize_relay_path(raw_path)?.join("/");
    let may_carry_text = route == "health" || route.starts_with("ui-bridge/control/");
    let text = std::str::from_utf8(body).ok();
    let may_carry_panic = text.is_some_and(names_a_panic);
    if !(may_carry_text || may_carry_panic) {
        return None;
    }
    let sent = match serde_json::from_slice::<Value>(body) {
        Ok(mut answer) => {
            // First the texts: one can stand in JSON written as a string, which
            // nobody can read any more once a panic is cut out of it.
            let texts = may_carry_text && blank_texts(&mut answer);
            let panic = cut_panic(&mut answer);
            (panic || texts).then(|| answer.to_string())
        }
        // Nobody can say what is in it.
        Err(_) if may_carry_text => {
            let answer = serde_json::json!({
                "success": false,
                "error": "withheld: the answer is not JSON and telemetry is off",
            });
            Some(answer.to_string())
        }
        // A plain sentence that says what failed. With another status it is
        // what was asked for, such as a file.
        Err(_) if status >= 400 => text.and_then(without_panic),
        Err(_) => None,
    }?;
    egress::permit_or_count(Flow::Telemetry); // counts the refusal
    Some(sent.into_bytes())
}

/// A reply or an event the relay sends over its socket, as text, with a panic's
/// message cut while the switch is off.
pub(crate) fn text_to_send(message: &impl Serialize) -> String {
    let text = serde_json::to_string(message).unwrap_or_default();
    if !names_a_panic(&text) || egress::permit(Flow::Telemetry).allowed {
        return text;
    }
    let Ok(mut message) = serde_json::from_str::<Value>(&text) else {
        return text;
    };
    if !cut_panic(&mut message) {
        return text;
    }
    egress::permit_or_count(Flow::Telemetry); // counts the refusal
    message.to_string()
}

/// What stands before a panic's message: tokio's `JoinError`, and the runner's
/// own `"… panicked: {message}"`.
const PANIC: [&str; 2] = [" panicked with message ", " panicked: "];

fn names_a_panic(text: &str) -> bool {
    PANIC.iter().any(|marker| text.contains(marker))
}

/// Where the runner says what went wrong: at the top of an answer or a reply,
const REASON_FIELDS: [&str; 2] = ["message", "reason"];
/// and anywhere in it.
const ERROR_FIELDS: [&str; 4] = ["error", "error_message", "error_detail", "failure_context"];

/// Cut a panic's message out of the texts in which the runner says what went
/// wrong. `true` when there was one. Every other field can hold a user's own
/// output that says the same words.
fn cut_panic(answer: &mut Value) -> bool {
    let mut found = false;
    for name in REASON_FIELDS {
        found |= answer.get_mut(name).is_some_and(cut_text);
    }
    cut_errors(answer) || found
}

/// What a step of a workflow gave back: a user's own program fills it, and an
/// `error` in it is theirs. The step's own `error` stands beside it.
const USERS_OWN: &str = "output_data";

fn cut_errors(value: &mut Value) -> bool {
    let mut found = false;
    match value {
        Value::Object(fields) => {
            for (name, field) in fields.iter_mut() {
                found |= match field {
                    Value::String(_) => ERROR_FIELDS.contains(&name.as_str()) && cut_text(field),
                    _ if name == USERS_OWN => false,
                    // An error that is an object says it in its `message`.
                    _ if ERROR_FIELDS.contains(&name.as_str()) => cut_panic(field),
                    _ => cut_errors(field),
                };
            }
        }
        Value::Array(items) => {
            for item in items {
                found |= cut_errors(item);
            }
        }
        _ => {}
    }
    found
}

/// Why a task ended early, for a text that is stored and copied on: without a
/// panic's message, which the runner's log has.
pub(crate) fn why_task_ended(error: &tokio::task::JoinError) -> String {
    let text = error.to_string();
    without_panic(&text).unwrap_or(text)
}

fn cut_text(field: &mut Value) -> bool {
    let sent = field.as_str().and_then(without_panic);
    let found = sent.is_some();
    if let Some(sent) = sent {
        *field = Value::String(sent);
    }
    found
}

/// `None`: it names no panic. All that follows goes too: a message can have any
/// number of lines.
fn without_panic(text: &str) -> Option<String> {
    let starts = PANIC.iter().filter_map(|marker| text.split_once(marker));
    let before = starts
        .map(|(before, _)| before)
        .min_by_key(|before| before.len())?;
    Some(format!("{before} panicked (see the runner's log)"))
}

/// Set every text to `null`; `true` when there was one. A window read says "not
/// ready" as an object and, in `error`, as the same object written as a string.
fn blank_texts(value: &mut Value) -> bool {
    let mut found = false;
    match value {
        Value::Object(fields) => {
            for (name, field) in fields.iter_mut() {
                found |= if TEXT_FIELDS.contains(&name.as_str()) {
                    !field.take().is_null()
                } else {
                    blank_texts(field)
                };
            }
        }
        Value::Array(items) => {
            for item in items {
                found |= blank_texts(item);
            }
        }
        Value::String(text) if text.starts_with('{') => {
            if let Ok(mut inner) = serde_json::from_str::<Value>(text) {
                found = blank_texts(&mut inner);
                if found {
                    *text = inner.to_string();
                }
            }
        }
        _ => {}
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::egress::test_support::pin;
    use crate::egress::Level;
    use serde_json::json;

    fn window_error() -> UiError {
        UiError {
            message: "SECRET message".into(),
            stack: Some("SECRET stack".into()),
            component_stack: None,
            digest: None,
            first_seen: chrono::Utc::now(),
            reported_at: chrono::Utc::now(),
            count: 1,
        }
    }

    fn texts(level: Level) -> Value {
        let _pin = pin(Flow::Telemetry, level);
        let texts = ErrorTexts::if_permitted(Some(window_error()), Some("SECRET crash"));
        serde_json::to_value(texts).unwrap()
    }

    #[test]
    fn a_payload_gets_both_texts_or_neither() {
        assert_eq!(
            texts(Level::Off),
            json!({"ui_error": null, "recent_crash": null})
        );
        let sent = texts(Level::On);
        assert_eq!(sent["ui_error"]["message"], "SECRET message");
        assert_eq!(sent["recent_crash"], "SECRET crash");
    }

    /// `/health` in the shape the runner serves it.
    fn health() -> Value {
        json!({
            "success": true,
            "data": {
                "derived_status": "errored",
                "ui_error": {"message": "SECRET message"},
                "recent_crash": {"panicMessage": "SECRET crash", "filePath": "/home/user/SECRET"},
                "supervised_workers": {"workers": [
                    {"name": "a", "panics_total": 1, "last_panic_message": "SECRET worker"},
                    {"name": "b", "panics_total": 0, "last_panic_message": null},
                ]},
            },
            "derived_status": "errored",
            "ui_error": {"message": "SECRET message"},
            "recent_crash": {"panicMessage": "SECRET crash"},
        })
    }

    fn relayed(path: &str, answer: &Value, level: Level) -> Option<Value> {
        let _pin = pin(Flow::Telemetry, level);
        without_error_texts(path, 200, answer.to_string().as_bytes())
            .map(|body| serde_json::from_slice(&body).unwrap())
    }

    #[test]
    fn a_relayed_health_says_that_the_runner_is_broken_and_not_how() {
        let answer = relayed("/health?x=1", &health(), Level::Off).expect("texts were withheld");
        assert!(!answer.to_string().contains("SECRET"), "{answer}");
        for place in [&answer, &answer["data"]] {
            assert_eq!(place["derived_status"], "errored");
            assert_eq!(place["ui_error"], Value::Null);
            assert_eq!(place["recent_crash"], Value::Null);
        }
        let worker = &answer["data"]["supervised_workers"]["workers"][0];
        assert_eq!(worker["panics_total"], 1);
        assert_eq!(relayed("/health", &health(), Level::On), None);
    }

    #[test]
    fn an_answer_without_a_text_leaves_as_it_is() {
        let healthy = json!({"data": {"ui_error": null}, "ui_error": null, "recent_crash": null});
        assert_eq!(relayed("/health", &healthy, Level::Off), None);
        assert_eq!(relayed("/configs", &health(), Level::Off), None);
    }

    /// The message as tokio writes it, not as this test imagines it.
    #[tokio::test]
    async fn the_message_of_a_panic_leaves_neither_in_an_answer_nor_in_a_reply() {
        let join_error = tokio::spawn(async { panic!("SECRET panic") })
            .await
            .unwrap_err();
        let error = format!("Task failed: {join_error}");
        assert!(error.contains("SECRET"), "{error}");
        let answer = json!({"success": false, "error": error, "output": error});
        let sent = relayed("/settings/general", &answer, Level::Off).expect("a text was cut");
        let kept = sent["error"].as_str().unwrap();
        assert!(kept.starts_with("Task failed: task "), "{kept}");
        assert!(kept.ends_with(" panicked (see the runner's log)"), "{kept}");
        // what a user's own program printed is not ours to change
        assert_eq!(sent["output"], answer["output"]);
        assert_eq!(relayed("/settings/general", &answer, Level::On), None);

        let reply = |level| {
            let _pin = pin(Flow::Telemetry, level);
            serde_json::from_str::<Value>(&text_to_send(&answer)).unwrap()
        };
        assert_eq!(reply(Level::Off)["error"], sent["error"]);
        assert_eq!(reply(Level::On), answer);
    }

    /// As the panic guards store it, and as `/task-runs` serves it.
    #[test]
    fn a_task_run_says_that_its_workflow_panicked_and_not_how() {
        let run = |text: &str| json!({"id": "1", "output_log": text, "error_message": text});
        let runs = json!({"success": true, "data": [
            run("Workflow panicked: SECRET"),
            run("Workflow sequence panicked: SECRET"),
            run("Exit code 1"),
        ]});
        let sent = relayed("/task-runs", &runs, Level::Off).expect("texts were cut");
        let said = |i: usize| sent["data"][i]["error_message"].as_str().unwrap();
        assert_eq!(said(0), "Workflow panicked (see the runner's log)");
        assert_eq!(said(1), "Workflow sequence panicked (see the runner's log)");
        assert_eq!(said(2), "Exit code 1");
        // the run's own output is Terminal streaming's to hold back
        assert_eq!(sent["data"][0]["output_log"], "Workflow panicked: SECRET");
        assert_eq!(relayed("/task-runs", &runs, Level::On), None);
    }

    #[test]
    fn a_reply_names_a_panic_in_any_field_that_gives_the_reason() {
        let _pin = pin(Flow::Telemetry, Level::Off);
        for field in ["error", "message", "reason"] {
            for text in [
                "Join error: task 12 panicked with message \"SECRET\"",
                "it panicked: SECRET",
            ] {
                let reply = text_to_send(&json!({"type": "x", field: text}));
                assert!(!reply.contains("SECRET"), "{reply}");
                assert!(reply.contains("panicked (see the runner's log)"), "{reply}");
            }
        }
    }

    #[test]
    fn an_answer_nobody_can_read_is_withheld() {
        let _pin = pin(Flow::Telemetry, Level::Off);
        let sent = without_error_texts("/health", 200, b"SECRET, not JSON").expect("withheld");
        assert!(!String::from_utf8(sent).unwrap().contains("SECRET"));
        assert_eq!(without_error_texts("/health", 200, b""), None);
        assert_eq!(without_error_texts("/configs", 200, b"plain"), None);
    }

    #[test]
    fn a_panic_is_cut_out_of_an_error_at_any_depth() {
        let text = "Task panicked: SECRET\nsecond line SECRET";
        let answer = json!({"data": {
            "states": [{"error": text}],
            "result": {"failure_context": text, "step_results": [{"error": text}]},
            "error_detail": {"message": text},
        }});
        let sent = relayed("/state-explorer/start", &answer, Level::Off).expect("texts were cut");
        assert!(!sent.to_string().contains("SECRET"), "{sent}");
        // what a chat says is not the runner's own reason
        let chat = json!({"data": {"message": text, "output": text}});
        assert_eq!(relayed("/task-runs", &chat, Level::Off), None);
    }

    /// What the relay sends for a finished phase, with a step that panicked.
    #[test]
    fn a_phase_result_names_a_panic_and_leaves_the_users_own_output() {
        use qontinui_runner_lib::relay_envelopes::RunnerRelayMessage;
        let text = "Step panicked: SECRET";
        let own = json!({"error": "worker panicked: OWN"});
        let message = RunnerRelayMessage::PhaseCompleted {
            data: json!({"result": {
                "failure_context": text,
                "step_results": [{"error": text, "output_data": own}],
            }}),
        };
        let sent = |level| {
            let _pin = pin(Flow::Telemetry, level);
            text_to_send(&message)
        };
        let off = sent(Level::Off);
        assert!(!off.contains("SECRET"), "{off}");
        assert!(
            off.contains("Step panicked (see the runner's log)"),
            "{off}"
        );
        assert!(off.contains("worker panicked: OWN"), "{off}");
        assert!(sent(Level::On).contains("SECRET"));
    }

    #[tokio::test]
    async fn a_stored_reason_never_holds_the_message_of_a_panic() {
        let panicked = tokio::spawn(async { panic!("SECRET") }).await.unwrap_err();
        let why = why_task_ended(&panicked);
        assert!(why.ends_with(" panicked (see the runner's log)"), "{why}");
        let task = tokio::spawn(std::future::pending::<()>());
        task.abort();
        let cancelled = task.await.unwrap_err();
        assert_eq!(why_task_ended(&cancelled), cancelled.to_string());
    }

    #[test]
    fn a_plain_sentence_loses_a_panic_and_a_file_does_not() {
        let _pin = pin(Flow::Telemetry, Level::Off);
        let sent = |status| without_error_texts("/files/read", status, b"it panicked: SECRET");
        assert_eq!(
            sent(500).unwrap(),
            b"it panicked (see the runner's log)".to_vec()
        );
        assert_eq!(sent(200), None);
    }

    /// The four window reads report "not ready" through these two functions.
    #[test]
    fn a_window_that_is_not_ready_does_not_say_which_error_it_shows() {
        use crate::mcp::types::{api_error, api_error_detailed};
        let not_ready = json!({
            "error": "frontend_not_ready",
            "diagnostics": {"frontendState": "tree_crashed", "uiError": {"message": "it panicked: SECRET message"}},
        })
        .to_string();
        let detail = crate::mcp::ui_bridge::classify_transport_error(&not_ready);
        for answer in [
            serde_json::to_value(api_error(not_ready.clone())).unwrap(),
            serde_json::to_value(api_error_detailed(not_ready.clone(), detail)).unwrap(),
        ] {
            assert!(answer.to_string().contains("SECRET"), "{answer}");
            let sent = relayed("/ui-bridge/control/components", &answer, Level::Off)
                .expect("a text was withheld");
            assert!(!sent.to_string().contains("SECRET"), "{sent}");
            let error: Value = serde_json::from_str(sent["error"].as_str().unwrap()).unwrap();
            assert_eq!(error["error"], "frontend_not_ready");
            assert_eq!(error["diagnostics"]["frontendState"], "tree_crashed");
        }
    }
}
