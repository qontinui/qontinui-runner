//! What the backend relay's outbound forwarder puts on the wire for an
//! `event_broadcast` event.
//!
//! `mcp::backend_relay`'s `handle_outbound` decides whether an event may leave
//! (egress switches, terminal flood control); this module only maps one that
//! may.

use qontinui_runner_lib::relay_envelopes::RunnerRelayMessage;
use serde_json::Value;

/// Map one `event_broadcast` event (`{"channel", "payload"}`) to its typed
/// relay frame, or `None` for a channel the relay does not carry.
///
/// Wire shapes are defined in `qontinui_runner_lib::relay_envelopes` (lib-side
/// so the schema_export aggregator can register them). See that module's docs
/// for the discriminated-union contract shared with web + mobile consumers via
/// `@qontinui/shared-types/tauri-events`.
pub(super) fn relay_message_for_event(channel: &str, event: &Value) -> Option<RunnerRelayMessage> {
    let payload = || event.get("payload").cloned().unwrap_or(Value::Null);
    let payload_field = |name: &str| {
        event
            .get("payload")
            .and_then(|p| p.get(name))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let message = match channel {
        // payload = { execution_id, result }
        "phase-result" => RunnerRelayMessage::PhaseCompleted { data: payload() },
        "ui-error" => RunnerRelayMessage::UiError { data: payload() },
        "recent-crash" => RunnerRelayMessage::RecentCrash { data: payload() },
        "ai-output" => RunnerRelayMessage::ChatResponse { data: payload() },
        "session-state" => RunnerRelayMessage::ChatSessionState { data: payload() },
        "terminal-output" => RunnerRelayMessage::TerminalOutput {
            terminal_id: payload_field("terminal_id"),
            data: payload_field("data"),
        },
        "terminal-exit" => RunnerRelayMessage::TerminalExit {
            terminal_id: payload_field("terminal_id"),
            exit_code: payload_field("exit_code"),
        },
        _ => return None,
    };
    Some(message)
}

#[cfg(test)]
mod tests {
    use super::relay_message_for_event;
    use crate::commands::ai_session::{
        session_state_ws_payload, SessionStateEvent, SESSION_STATE_WS_CHANNEL,
    };
    use serde_json::{json, Value};

    fn frame(channel: &str, payload: Value) -> Option<Value> {
        let event = json!({ "channel": channel, "payload": payload });
        relay_message_for_event(channel, &event).map(|m| serde_json::to_value(m).unwrap())
    }

    /// Driven from the payload `emit_session_state_ex` publishes, so a drift in
    /// either half fails here instead of leaving a web chat busy forever.
    #[test]
    fn a_published_session_state_reaches_the_relay_as_chat_session_state() {
        let event = SessionStateEvent {
            task_run_id: "run-1".to_string(),
            session_id: "sess-1".to_string(),
            state: "ready".to_string(),
            resumed: false,
        };
        assert_eq!(
            frame(
                SESSION_STATE_WS_CHANNEL,
                session_state_ws_payload(&event).unwrap()
            ),
            Some(json!({
                "type": "chat_session_state",
                "data": { "taskRunId": "run-1", "sessionId": "sess-1", "state": "ready" }
            }))
        );
    }

    #[test]
    fn a_resumed_session_state_says_so() {
        let event = SessionStateEvent {
            task_run_id: "run-2".to_string(),
            session_id: "sess-2".to_string(),
            state: "processing".to_string(),
            resumed: true,
        };
        let sent = frame(
            SESSION_STATE_WS_CHANNEL,
            session_state_ws_payload(&event).unwrap(),
        )
        .unwrap();
        assert_eq!(sent["data"]["resumed"], true);
    }

    #[test]
    fn every_other_relayed_channel_keeps_its_wire_shape() {
        for (channel, kind) in [
            ("phase-result", "phase_completed"),
            ("ui-error", "ui_error"),
            ("recent-crash", "recent_crash"),
            ("ai-output", "chat_response"),
        ] {
            assert_eq!(
                frame(channel, json!({ "k": 1 })),
                Some(json!({ "type": kind, "data": { "k": 1 } })),
                "{channel}"
            );
        }
        assert_eq!(
            frame(
                "terminal-output",
                json!({ "terminal_id": "t", "data": "eA==" })
            ),
            Some(json!({ "type": "terminal_output", "terminal_id": "t", "data": "eA==" }))
        );
        assert_eq!(
            frame(
                "terminal-exit",
                json!({ "terminal_id": "t", "exit_code": 3 })
            ),
            Some(json!({ "type": "terminal_exit", "terminal_id": "t", "exit_code": 3 }))
        );
    }

    #[test]
    fn a_channel_the_relay_does_not_carry_maps_to_nothing() {
        assert_eq!(frame("workflow-progress", json!({})), None);
    }
}
