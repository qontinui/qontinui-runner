//! The registry-gated paste: `POST /terminals/{id}/submit-prompt` (lane L-c).
//!
//! The door itself checks nothing about the pane, so everything that makes the
//! paste safe is decided here BEFORE the call, and the call cannot be made
//! without proof that it was: [`submit`] takes an [`Admitted`], which only
//! [`admit`] builds, and `admit` refuses unless all five conjuncts hold on an
//! undropped decision AND the I1 allow-list admits `paste` for this build and
//! cell. E-PT1 measured every refusal cell's harm (80/80 trials): a paste
//! into a draft merges with it, into a dialog approves it, into a busy or
//! delegating session is enqueued mid-turn or starts a turn under a running
//! task.

use serde::Serialize;
use serde_json::{json, Value};

use crate::build_id::Admission;
use crate::paste::Check;
use crate::runner::{check_terminal_id, DoorError, Runner};

/// The frame every automated message carries. Delivered records carry
/// `origin.kind: "human"` (E-PT1, 10/10), so this text is the only thing that
/// tells the recipient the message is not its user's; it is load-bearing and
/// is never left to the caller.
pub const FRAME: &str =
    "[qontinui lifecycle] automated message from the qontinui runner, not typed by your user.";

const MAX_TEXT_BYTES: usize = 4096;

/// Proof that a paste to one terminal was admitted. Only [`admit`] builds one.
#[derive(Debug)]
pub struct Admitted {
    terminal_id: String,
}

impl Admitted {
    pub fn terminal_id(&self) -> &str {
        &self.terminal_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refusal {
    /// `conjunct:<name>`, `i1`, `selftest_drop` or `input`.
    pub by: String,
    pub reason: String,
}

fn refuse<T>(by: impl Into<String>, reason: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal {
        by: by.into(),
        reason: reason.into(),
    })
}

/// Admit a paste, or say which gate refused it.
pub fn admit(check: &Check, i1: &Admission) -> Result<Admitted, Refusal> {
    if let Some(d) = check.decision.dropped {
        return refuse(
            "selftest_drop",
            format!("a decision with `{d}` removed is a measurement, never an admission"),
        );
    }
    // Recomputed from the conjuncts: `Decision`'s fields are public, so the
    // stored `admit` bool is not trusted on its own.
    let recomputed = check.decision.conjuncts.iter().all(|(_, c)| c.ok);
    if !check.decision.admit || !recomputed {
        let first = check.decision.conjunct.unwrap_or("unknown");
        let why = check
            .decision
            .conjuncts
            .iter()
            .find(|(n, _)| *n == first)
            .map(|(_, c)| c.why.clone())
            .unwrap_or_default();
        return refuse(format!("conjunct:{first}"), why);
    }
    if !i1.admitted {
        return refuse("i1", i1.reason.clone());
    }
    if check_terminal_id(&check.facts.terminal_id).is_err() {
        return refuse("input", "not a terminal id");
    }
    Ok(Admitted {
        terminal_id: check.facts.terminal_id.clone(),
    })
}

/// The text the door receives: the frame, a space, the caller's text.
pub fn framed(text: &str) -> Result<String, Refusal> {
    if text.trim().is_empty() {
        return refuse("input", "empty text");
    }
    if text.len() > MAX_TEXT_BYTES {
        return refuse("input", format!("text over {MAX_TEXT_BYTES} bytes"));
    }
    Ok(format!("{FRAME} {text}"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Receipt {
    pub bytes: u64,
    pub sanitized: bool,
}

/// The door's answer: `data.submitted == true` or it is an error. A 2xx that
/// does not say it submitted is never read as delivered.
pub fn parse_receipt(body: &Value) -> Result<Receipt, DoorError> {
    let data = body
        .get("data")
        .filter(|_| body.get("success").and_then(Value::as_bool) == Some(true))
        .ok_or_else(|| DoorError::Shape("envelope success is not true".into()))?;
    if data.get("submitted").and_then(Value::as_bool) != Some(true) {
        return Err(DoorError::Shape("data.submitted is not true".into()));
    }
    Ok(Receipt {
        bytes: data.get("bytes").and_then(Value::as_u64).unwrap_or(0),
        sanitized: data
            .get("sanitized")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// Call the door for an admitted paste.
/// Consumes the proof: one admission authorises one post.
pub fn submit(runner: &Runner, admitted: Admitted, text: &str) -> Result<Receipt, DoorError> {
    let message = framed(text).map_err(|r| DoorError::Refused(r.reason))?;
    let body = runner.post_json(
        &format!("/terminals/{}/submit-prompt", admitted.terminal_id),
        &json!({ "message": message }),
    )?;
    parse_receipt(&body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paste::conjuncts::{decide, Conj};
    use crate::paste::PaneFacts;

    fn check(oks: [bool; 5], drop: Option<&str>) -> Check {
        Check {
            decision: decide(
                oks.map(|ok| Conj {
                    ok,
                    why: "w".into(),
                }),
                drop,
            )
            .expect("decide"),
            facts: PaneFacts {
                terminal_id: "e5ca254f-4f70-41f2-be1a-e4c5184f749a".into(),
                claude_pid: Some(1),
                launch: None,
                hosting: None,
                pane_shape: String::new(),
                session_id: None,
                cc_version: None,
                registry_status: None,
                transcript: None,
                proc_start_ms: None,
                now_ms: 0,
            },
        }
    }

    fn i1(admitted: bool) -> Admission {
        Admission {
            admitted,
            reason: "r".into(),
            evidence: None,
        }
    }

    #[test]
    fn admits_only_when_every_conjunct_and_i1_hold() {
        assert!(admit(&check([true; 5], None), &i1(true)).is_ok());
        for i in 0..5 {
            let mut oks = [true; 5];
            oks[i] = false;
            let r = admit(&check(oks, None), &i1(true)).expect_err("refused");
            assert!(r.by.starts_with("conjunct:"), "{r:?}");
        }
        assert_eq!(
            admit(&check([true; 5], None), &i1(false))
                .expect_err("i1")
                .by,
            "i1"
        );
    }

    #[test]
    fn a_decision_with_a_conjunct_dropped_never_admits() {
        // the draft cell: composer alone fails; dropping it would admit
        let c = check([true, false, true, true, true], Some("composer"));
        assert!(c.decision.admit, "the measurement admits");
        assert_eq!(admit(&c, &i1(true)).expect_err("no").by, "selftest_drop");
    }

    #[test]
    fn the_frame_is_never_left_to_the_caller() {
        let m = framed("Reply with the word ack-1.").expect("ok");
        assert!(m.starts_with(FRAME));
        assert!(framed("   ").is_err());
        assert!(framed(&"x".repeat(MAX_TEXT_BYTES + 1)).is_err());
    }

    #[test]
    fn a_receipt_must_say_submitted() {
        let ok =
            json!({"success": true, "data": {"bytes": 137, "sanitized": false, "submitted": true}});
        assert_eq!(
            parse_receipt(&ok).expect("ok"),
            Receipt {
                bytes: 137,
                sanitized: false
            }
        );
        for bad in [
            json!({"success": true, "data": {"submitted": false}}),
            json!({"success": true, "data": {}}),
            json!({"success": false, "data": {"submitted": true}}),
            json!({"data": {"submitted": true}}),
        ] {
            assert!(parse_receipt(&bad).is_err(), "{bad}");
        }
    }
}
