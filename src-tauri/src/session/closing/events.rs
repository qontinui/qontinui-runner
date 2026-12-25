//! What coord is told about a finished session. Coord counts the sessions left
//! open from these messages, so one that is lost makes the count wrong until
//! the tab is gone. They go through the session outbox and survive a restart on
//! either side.

use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use serde_json::{json, Value};
use session_lifecycle::closing::tell::Event;
use sha2::{Digest, Sha256};
use tracing::warn;
use uuid::Uuid;

use super::memory::Subject;
use super::{Here, Ms};

/// The version of the rule. A change that decides differently raises it.
const FN_VERSION: &str = "closing/1";

/// One message about one session.
#[derive(Debug, Clone)]
pub(super) struct Message {
    /// `None` when coord has no row for the session. Then there is nobody to
    /// tell it about.
    pub about: Option<Subject>,
    pub event: Event,
    /// What was looked at, in any words. Coord keeps its digest only.
    pub inputs: String,
    pub at: Ms,
}

/// Queue `messages` for coord, in their order.
pub(super) async fn send(here: &Here, messages: Vec<Message>) {
    let Some(registrar) = here.registrar.clone().filter(|_| !messages.is_empty()) else {
        return;
    };
    // Each is on the disk before the call returns.
    let written = spawn_blocking_tracked(move || {
        for message in messages {
            let Some(about) = message.about else {
                continue;
            };
            let body = body(&message, Uuid::new_v4());
            if let Err(e) =
                registrar.record_lifecycle_event(about.session_id, about.tenant_id, body)
            {
                warn!(session = %about.session_id, error = %e, "closing: a message to coord was not queued");
            }
        }
    });
    if let Err(e) = written.await {
        warn!(error = %e, "closing: messages to coord were not queued");
    }
}

/// `journal_id` is what makes a second delivery of the same message harmless.
fn body(message: &Message, journal_id: Uuid) -> Value {
    let event = &message.event;
    let mut body = json!({
        "journal_id": journal_id,
        "phase": event.phase.word(),
        "reasons": event.reasons,
        "inputs_digest": hex::encode(Sha256::digest(&message.inputs)),
        "fn_version": FN_VERSION,
        "build_sha": env!("QONTINUI_GIT_SHA"),
        "evaluated_at": chrono::DateTime::from_timestamp_millis(message.at)
            .unwrap_or_default()
            .to_rfc3339(),
    });
    // A coord from before this field refuses every message that has it, and
    // "lifecycle" is what a message without it is taken for.
    if event.false_close {
        body["event_kind"] = json!("false_close");
    }
    if let Some(rule) = &event.rule {
        body["rule"] = json!(rule);
    }
    if let Some(action) = event.action {
        body["action"] = json!(action);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use session_lifecycle::closing::audit::Look;
    use session_lifecycle::closing::tell;

    fn message(event: Event) -> Message {
        Message {
            about: None,
            event,
            inputs: "what was seen".into(),
            at: 1_798_106_520_123,
        }
    }

    /// Coord refuses a message with a field it does not know, and one without a
    /// field it needs.
    #[test]
    fn a_message_has_exactly_the_agreed_fields() {
        let id = Uuid::nil();
        let gone = body(&message(tell::gone(tell::Ended::ByAPerson)), id);
        let digest = hex::encode(Sha256::digest("what was seen"));
        assert_eq!(
            gone,
            json!({
                "journal_id": id, "phase": "gone",
                "action": "person", "reasons": [], "inputs_digest": digest,
                "fn_version": "closing/1", "build_sha": env!("QONTINUI_GIT_SHA"),
                "evaluated_at": "2026-12-24T10:02:00.123+00:00",
            })
        );
        assert!(!env!("QONTINUI_GIT_SHA").is_empty());
    }

    #[test]
    fn a_close_that_ended_something_is_told_as_one() {
        let looked = tell::looked(Look::AfterOneHour, vec!["background_work"]);
        let body = body(&message(looked), Uuid::nil());
        assert_eq!(body["event_kind"], "false_close");
        assert_eq!(body["action"], "look_1h");
        assert_eq!(body["reasons"], json!(["background_work"]));
        let fine = super::body(
            &message(tell::looked(Look::AfterTwentyHours, vec![])),
            Uuid::nil(),
        );
        assert_eq!(fine.get("event_kind"), None);
    }
}
