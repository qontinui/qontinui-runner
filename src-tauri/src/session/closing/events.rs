//! What coord is told about a finished session. Coord counts the sessions left
//! open from these messages, so one that is lost makes the count wrong until
//! the tab is gone. A message is kept in the closer's own file, together with what
//! it says was told, until the session outbox has it on the disk. From there it
//! survives a restart on either side.

use std::sync::{Mutex, PoisonError};

use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use serde_json::{json, Value};
use session_lifecycle::closing::tell::Event;
use sha2::{Digest, Sha256};
use tracing::warn;
use uuid::Uuid;

use super::memory::{Subject, Unsent};
use super::{state, Here, Ms};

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

/// `message` as it waits for the outbox. `None`: nobody can be told.
pub(super) fn to_send(message: &Message) -> Option<Unsent> {
    let journal_id = Uuid::new_v4();
    Some(Unsent {
        journal_id,
        about: message.about?,
        body: body(message, journal_id),
    })
}

/// Save the memory, and queue for coord what [`state::State::say`] put in it.
pub(super) async fn deliver(here: &Here) {
    let registrar = here.registrar.clone();
    let delivered = spawn_blocking_tracked(move || {
        static IN_TURN: Mutex<()> = Mutex::new(());
        let _in_turn = IN_TURN.lock().unwrap_or_else(PoisonError::into_inner);
        // First, so that a runner that stops in between says it once more and not
        // never.
        state::save();
        let Some(registrar) = registrar else {
            return;
        };
        let unsent = state::with(|s| s.memory.unsent.clone());
        let queued = hand_over(&unsent, |message| {
            let Unsent { about, body, .. } = message;
            registrar.record_lifecycle_event(about.session_id, about.tenant_id, body.clone())
        });
        if !queued.is_empty() {
            let waits = |message: &Unsent| !queued.contains(&message.journal_id);
            state::with(|s| s.memory.unsent.retain(waits));
            state::save();
        }
    });
    if let Err(e) = delivered.await {
        warn!(error = %e, "closing: messages to coord were not queued");
    }
}

/// Give each message to the outbox (`queue`), in their order. The first that it
/// does not take holds the rest back until the next time. Answers those it has.
fn hand_over(
    unsent: &[Unsent],
    mut queue: impl FnMut(&Unsent) -> std::io::Result<()>,
) -> Vec<Uuid> {
    let mut queued = Vec::new();
    for message in unsent {
        if let Err(e) = queue(message) {
            warn!(session = %message.about.session_id, error = %e, "closing: a message to coord waits, because it could not be queued");
            break;
        }
        queued.push(message.journal_id);
    }
    queued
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
    fn what_the_outbox_does_not_take_waits_with_all_that_came_after_it() {
        let unsent = [1, 2, 3].map(|n| Unsent {
            journal_id: Uuid::from_u128(n),
            about: Subject {
                session_id: Uuid::nil(),
                tenant_id: None,
            },
            body: json!({}),
        });
        let full = std::io::Error::other("the disk is full");
        let mut answers = vec![Ok(()), Err(full), Ok(())].into_iter();
        let queued = hand_over(&unsent, |_| answers.next().unwrap());
        assert_eq!(queued, [Uuid::from_u128(1)]);
        assert_eq!(hand_over(&unsent, |_| Ok(())).len(), 3);
    }

    #[test]
    fn a_message_keeps_its_id_and_goes_to_somebody() {
        let mut message = message(tell::gone(tell::Ended::Exited));
        assert_eq!(to_send(&message), None);
        message.about = Some(Subject {
            session_id: Uuid::nil(),
            tenant_id: None,
        });
        let waiting = to_send(&message).unwrap();
        assert_eq!(waiting.body["journal_id"], json!(waiting.journal_id));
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
