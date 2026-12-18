//! Durable spool for the launch-ledger `consumed` ack — plan
//! `2026-11-30-an-escalate-review-dispatch-that-never-starts-leaves-an-author-finished-pr-unlanded`
//! Phase 1.3 (runner half), review finding A1.
//!
//! When a coord-dispatched agent launch has STARTED on this runner (its
//! worktrees materialised and its agent process spawned) the runner owes coord
//! one `POST /coord/agents/launches/:agent_id/consumed`, which closes the
//! launch's ledger row so `GET /coord/agents/pending-launches` stops listing
//! it. The in-process launch registry bars a second launch only while the run
//! is alive. If the ack never reached coord and the runner then restarts, the
//! next pending-launches pass would list the row again and the fresh process
//! would launch the same agent a second time.
//!
//! So once started the ack is settled durably: a bounded live retry, and,
//! when every attempt is undelivered, a row in the session outbox that the
//! `CoordSync` drain replays under the device credential, across restarts.
//! While that row is undelivered every delivery of the agent — the replay and
//! the live frame alike — reads it ([`spooled_ack_agents`]) and does not launch,
//! so a restart re-lists only launches that never started.
//!
//! Same shape as [`super::spawn_report_spool`]: only the retryable class is
//! spooled ([`classify_consumed_response`] — a 404/409/422, or a 403 naming
//! `not_target_device`, is coord's verdict, and a 2xx `already_refused` is a
//! supersession; neither is spooled), one deterministic synthetic lane per agent because a
//! launch ack has no coord session, and a replayed duplicate is harmless
//! (coord's `consumed` stamp is idempotent; assumed of the coord half, which
//! has not landed yet).

use std::collections::HashSet;

use serde_json::Value as JsonValue;
use uuid::Uuid;

use super::closeout_spool::{CloseoutSpool, Spooled};
use super::SessionEventKind;

/// The payload key the agent id rides under. The drain builds the URL from it;
/// the POST body is `{}`.
pub const AGENT_ID_KEY: &str = "agent_id";

/// The synthetic outbox lane for one agent's `consumed` ack. Deterministic, so
/// a restarted process looks in (and replays from) the same lane.
pub fn launch_consumed_lane(agent_id: Uuid) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("launch-consumed-ack:{agent_id}").as_bytes(),
    )
}

/// Spool one undelivered `consumed` ack.
pub fn spool_launch_consumed(spool: &CloseoutSpool, agent_id: Uuid) -> std::io::Result<Spooled> {
    let rec = spool.outbox().record(
        spool.machine_id(),
        launch_consumed_lane(agent_id),
        SessionEventKind::LaunchConsumedAck,
        serde_json::json!({ AGENT_ID_KEY: agent_id.to_string() }),
    )?;
    Ok(Spooled {
        kind: SessionEventKind::LaunchConsumedAck.as_str(),
        session_id: rec.session_id,
        seq: rec.seq,
    })
}

/// Every agent with an undelivered `consumed` ack in the outbox: each one
/// STARTED on this device (in this process or an earlier one) and coord has not
/// yet been told, so none may launch again. One outbox read, so a replay pass
/// reads the spool once rather than once per row.
pub fn spooled_ack_agents(spool: &CloseoutSpool) -> std::io::Result<HashSet<Uuid>> {
    let kind = SessionEventKind::LaunchConsumedAck.as_str();
    Ok(spool
        .outbox()
        .pending()?
        .iter()
        .filter(|r| r.event_kind == kind)
        .filter_map(|r| {
            replay_agent(&r.payload).filter(|a| launch_consumed_lane(*a) == r.session_id)
        })
        .collect())
}

/// How one `consumed` response is classed, live or replayed from the spool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumedClass {
    /// 2xx: the ledger row is closed.
    Delivered,
    /// 2xx carrying `{"consumed": false, "reason": "already_refused"}`: coord
    /// had already read this launch as not started, SUPERSEDED it and revoked
    /// its tokens. The ack did not land and never will — not a delivery, and
    /// not retried. The runner must stop the agent it started late.
    Superseded,
    /// coord's verdict on this ack — `404` (a coord predating the ledger, or no
    /// row for this agent), `409` (the row is in a state that refuses it),
    /// `422` (the request itself is refused), or a `403` naming
    /// `not_target_device` (this device is not the launch's target). Re-sending
    /// cannot change it, so it is neither retried nor spooled.
    Verdict,
    /// Anything else — `401`, a `403` not naming `not_target_device` (a
    /// credential that may refresh), `408`, `429`, any 5xx, or no answer at
    /// all: retried, then spooled.
    Retry,
}

/// Class a `consumed` response from its status and body. `None` is a request
/// that got no HTTP answer (a transport failure). A 2xx is a delivery unless
/// its body says coord refused the ack because it had already superseded the
/// launch ([`ConsumedClass::Superseded`]); an unreadable 2xx body is read as a
/// delivery, the pre-supersession answer.
pub fn classify_consumed_response(status: Option<u16>, body: &str) -> ConsumedClass {
    match status {
        Some(s) if (200..300).contains(&s) => {
            let refused = serde_json::from_str::<JsonValue>(body)
                .ok()
                .is_some_and(|v| {
                    v.get("consumed").and_then(JsonValue::as_bool) == Some(false)
                        && v.get("reason").and_then(JsonValue::as_str) == Some("already_refused")
                });
            if refused {
                ConsumedClass::Superseded
            } else {
                ConsumedClass::Delivered
            }
        }
        Some(404 | 409 | 422) => ConsumedClass::Verdict,
        // coord's answer that this device is not the launch's target: a
        // verdict about the ack, not a credential that may refresh.
        Some(403) if body.contains("not_target_device") => ConsumedClass::Verdict,
        _ => ConsumedClass::Retry,
    }
}

/// The agent a spooled row acks, or `None` when the payload names none (the
/// drain then fails the row permanently instead of retrying a URL it cannot
/// build).
pub fn replay_agent(payload: &JsonValue) -> Option<Uuid> {
    payload
        .get(AGENT_ID_KEY)
        .and_then(JsonValue::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::local_store::OutboxWriter;
    use serde_json::json;
    use std::sync::Arc;

    fn spool_in(dir: &std::path::Path) -> CloseoutSpool {
        let outbox = Arc::new(OutboxWriter::open(dir.join("outbox.jsonl")).unwrap());
        CloseoutSpool::new(outbox, Uuid::new_v4())
    }

    /// A spooled ack survives a reopen of the outbox (a runner restart): a
    /// FRESH writer over the same file still sees it, in this agent's lane,
    /// under the `launch_consumed_ack` wire kind, naming this agent — and only
    /// this agent reads as spooled.
    ///
    /// Mutation: give the variant a different `as_str` than its serde form, or
    /// drop the lane check in `spooled_ack_agents`.
    #[test]
    fn a_spooled_ack_survives_a_restart_and_names_its_agent() {
        let dir = tempfile::tempdir().unwrap();
        let agent = Uuid::new_v4();
        let other = Uuid::new_v4();
        let spooled = spool_launch_consumed(&spool_in(dir.path()), agent).expect("spools");
        assert_eq!(spooled.kind, "launch_consumed_ack");
        assert_eq!(spooled.session_id, launch_consumed_lane(agent));
        assert_eq!(
            serde_json::to_value(SessionEventKind::LaunchConsumedAck).unwrap(),
            json!("launch_consumed_ack"),
            "serde wire form and as_str must agree"
        );

        let reopened = spool_in(dir.path());
        let spooled = spooled_ack_agents(&reopened).unwrap();
        assert!(spooled.contains(&agent));
        assert!(!spooled.contains(&other));
        let pending = reopened.outbox().pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(replay_agent(&pending[0].payload), Some(agent));

        // Delivered (acked) → no longer spooled.
        reopened
            .outbox()
            .ack(&[(pending[0].session_id, pending[0].seq)])
            .unwrap();
        assert!(spooled_ack_agents(&reopened).unwrap().is_empty());
    }

    /// Only 404/409/422 are verdicts; credential, pacing, timeout, server and
    /// transport failures are retried and then spooled.
    ///
    /// Mutant killed: class every 4xx as a verdict (401/403/408/429 would then
    /// read `Verdict`).
    #[test]
    fn only_404_409_422_are_verdicts() {
        for s in [200, 201, 204] {
            assert_eq!(
                classify_consumed_response(Some(s), ""),
                ConsumedClass::Delivered
            );
        }
        for s in [404, 409, 422] {
            assert_eq!(
                classify_consumed_response(Some(s), ""),
                ConsumedClass::Verdict,
                "{s}"
            );
        }
        for s in [400, 401, 403, 408, 429, 500, 502, 503, 504] {
            assert_eq!(
                classify_consumed_response(Some(s), ""),
                ConsumedClass::Retry,
                "{s}"
            );
        }
        assert_eq!(classify_consumed_response(None, ""), ConsumedClass::Retry);
    }

    /// A `403` is a verdict only when coord says this device is not the
    /// launch's target; any other `403` is a credential that may refresh.
    ///
    /// Mutant killed: drop the `not_target_device` arm (it would read `Retry`).
    #[test]
    fn a_403_not_target_device_is_a_verdict() {
        assert_eq!(
            classify_consumed_response(Some(403), r#"{"error":"not_target_device"}"#),
            ConsumedClass::Verdict
        );
        assert_eq!(
            classify_consumed_response(Some(403), r#"{"error":"forbidden"}"#),
            ConsumedClass::Retry
        );
    }

    /// coord's 200 `{"consumed":false,"reason":"already_refused"}` is a
    /// SUPERSESSION, never a delivery; every other 2xx body is a delivery.
    ///
    /// Mutant killed: ignore the signal (read every 2xx as `Delivered`).
    #[test]
    fn an_already_refused_ack_is_a_supersession_not_a_delivery() {
        assert_eq!(
            classify_consumed_response(
                Some(200),
                r#"{"consumed":false,"reason":"already_refused"}"#
            ),
            ConsumedClass::Superseded
        );
        for body in [
            r#"{"consumed":true}"#,
            r#"{"consumed":false,"reason":"something_else"}"#,
            "{}",
            "",
            "not json",
        ] {
            assert_eq!(
                classify_consumed_response(Some(200), body),
                ConsumedClass::Delivered,
                "{body}"
            );
        }
    }

    #[test]
    fn a_payload_without_an_agent_id_is_not_replayable() {
        assert_eq!(replay_agent(&json!({})), None);
        assert_eq!(replay_agent(&json!({"agent_id": "nope"})), None);
        let a = Uuid::new_v4();
        assert_ne!(launch_consumed_lane(a), a);
        assert_eq!(launch_consumed_lane(a), launch_consumed_lane(a));
    }
}
