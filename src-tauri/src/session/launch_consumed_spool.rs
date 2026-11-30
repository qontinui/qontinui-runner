//! Durable spool for the launch-ledger `consumed` ack — plan
//! `2026-11-30-an-escalate-review-dispatch-that-never-starts-leaves-an-author-finished-pr-unlanded`
//! Phase 1.3 (runner half), review finding A1.
//!
//! When this runner ADMITS a coord-dispatched agent launch it owes coord one
//! `POST /coord/agents/launches/:agent_id/consumed`, which closes the launch's
//! ledger row so `GET /coord/agents/pending-launches` stops listing it. The
//! in-process admitted set (`agent_runtime::admitted_launches`) bars a second
//! launch only for the life of the process. If the ack never reached coord and
//! the runner then restarts, the next pending-launches pass would list the row
//! again and the fresh process would launch the same agent a second time.
//!
//! So the ack is settled BEFORE the run starts: a bounded live retry, and,
//! when every attempt is undelivered, a row in the session outbox that the
//! `CoordSync` drain replays under the device credential, across restarts.
//! While that row is undelivered the replay path reads it
//! ([`consumed_ack_is_spooled`]) and treats the agent as already launched, so
//! a restart re-lists only launches that were never admitted.
//!
//! Same shape as [`super::spawn_report_spool`]: transport-class failures only
//! (a 4xx is coord's verdict — e.g. a 404 from a coord that predates the
//! ledger — and is never spooled), one deterministic synthetic lane per agent
//! because a launch ack has no coord session, and a replayed duplicate is
//! harmless (coord's `consumed` stamp is idempotent).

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

/// Does the outbox still hold an undelivered `consumed` ack for `agent_id`?
/// `true` means this device admitted the launch (in this process or an earlier
/// one) and coord has not yet been told, so the launch must not start again.
pub fn consumed_ack_is_spooled(spool: &CloseoutSpool, agent_id: Uuid) -> std::io::Result<bool> {
    let lane = launch_consumed_lane(agent_id);
    let kind = SessionEventKind::LaunchConsumedAck.as_str();
    Ok(spool
        .outbox()
        .pending()?
        .iter()
        .any(|r| r.session_id == lane && r.event_kind == kind))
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
    /// scan another lane in `consumed_ack_is_spooled`.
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
        assert!(consumed_ack_is_spooled(&reopened, agent).unwrap());
        assert!(!consumed_ack_is_spooled(&reopened, other).unwrap());
        let pending = reopened.outbox().pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(replay_agent(&pending[0].payload), Some(agent));

        // Delivered (acked) → no longer spooled.
        reopened
            .outbox()
            .ack(&[(pending[0].session_id, pending[0].seq)])
            .unwrap();
        assert!(!consumed_ack_is_spooled(&reopened, agent).unwrap());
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
