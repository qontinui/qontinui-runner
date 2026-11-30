//! The at-least-once replay backstop for coord-dispatched AGENT launches.
//!
//! Plan
//! `2026-11-30-an-escalate-review-dispatch-that-never-starts-leaves-an-author-finished-pr-unlanded`
//! Phase 1.3 (decision D1, option C). coord publishes every agent launch
//! (`agents_spawn::publish_agent_launch`: pr-fix, red-main-fix, the shepherd
//! tiers, onboarding, the escalate-review lane) as a fire-and-forget Redis
//! frame on `events.agent.spawn_requested.<device_id>`. A frame published while
//! this runner's `/ws` subscription is down, or lost while it is up, used to be
//! lost for good: gate continuations and work-unit dispatches had a replay
//! route, agent launches had none. Phase 1.2 gives coord a launch ledger that
//! stamps each launch BEFORE it publishes; this module is the runner half.
//!
//! On every pending-list pass (a WS connect, the periodic backstop tick, the
//! runtime-ready catch-up and a freed continuation slot — every trigger of
//! [`super::request_pending_replay`]) the runner pulls
//! `GET {coord}/coord/agents/pending-launches` and hands each row to the SAME
//! seam a live frame reaches from `handle_message`: [`super::spawn_run_task`],
//! which dedupes by `agent_id` ([`super::deliver_launch`]), authorizes, admits
//! under machine load and runs the launch through `run_agent_subprocess` and its
//! [`super::LaunchSeam`]. There is no second launch path.
//!
//! The ledger is closed from both ends of that seam, whichever delivery carried
//! the launch: an ADMITTED launch POSTs
//! `{coord}/coord/agents/launches/:agent_id/consumed`
//! ([`post_launch_consumed`]), and a refused one posts the existing
//! `/agents/:agent_id/spawn-failed` through the refusal arms already in
//! `spawn_run_task`. A delivery of an `agent_id` this process already admitted
//! re-sends `consumed` instead of launching again, so a lost `consumed` POST is
//! healed by the next pass rather than re-listed forever.
//!
//! ## Wire shape (assumed; coord's routes land in parallel, Phase 1.2)
//!
//! ```json
//! { "pending": [ { "agent_id": "<uuid>", "payload": { <LaunchPayload> } } ],
//!   "total": 1 }
//! ```
//!
//! `payload` is coord's `agents_spawn::LaunchPayload` exactly as the live frame
//! carries it, with `jwt` / `jwt_exp` freshly minted at read time (D2: the
//! ledger never stores them). The envelope mirrors the two sibling replay
//! routes (`pending-continuations`, `pending-unit-dispatches`). Parsing is
//! tolerant: unknown fields are ignored at every level, a missing `pending` is
//! an empty list, and a row that does not parse is skipped with a warning
//! rather than failing the rows beside it.
//!
//! ## Credential
//!
//! Unlike the sibling replay routes this one is device-AUTHENTICATED (D2: it
//! serves an agent token), so the GET carries the device JWT — the same
//! default-binding bearer every other device-authed coord call in
//! `agent_runtime` presents. coord answers from the bearer's own device; the
//! request names none.
//!
//! ## An older coord
//!
//! A coord that predates Phase 1.2 answers `404`. That is "no backstop
//! available here", not a fault: it is logged at debug and the pass moves on.
//! Nothing retries it outside the pass's own cadence (one pull per trigger,
//! coalesced), so it cannot become a retry storm.

use std::time::Duration;

use serde::Deserialize;
use tracing::{debug, info, warn};

use super::{LaunchDelivery, LaunchPayload, PendingListFetchError, PENDING_REPLAY};

/// The replay route, relative to the coord HTTP base.
const PENDING_LAUNCHES_PATH: &str = "/coord/agents/pending-launches";

/// The `consumed` POST's deadline. A lost ack is healed by the next pass
/// (see the module docs), so one bounded attempt is enough.
const CONSUMED_POST_TIMEOUT: Duration = Duration::from_secs(5);

/// The `pending-launches` envelope. Rows are kept as raw JSON so one row coord
/// shapes differently cannot fail its neighbours (see [`parse_pending_launches`]).
#[derive(Debug, Default, Deserialize)]
struct PendingLaunchesWire {
    #[serde(default)]
    pending: Vec<serde_json::Value>,
}

/// One replayable launch: the ledger's `agent_id` and the launch payload.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct PendingLaunchRow {
    pub(super) agent_id: uuid::Uuid,
    pub(super) payload: LaunchPayload,
}

/// Decode the `pending-launches` envelope into its rows, skipping (and
/// returning the reason for) every row that does not parse. Pure, so the
/// tolerance is tested as the poll runs it.
pub(super) fn parse_pending_launches(
    wire: serde_json::Value,
) -> Result<(Vec<PendingLaunchRow>, Vec<String>), String> {
    let wire: PendingLaunchesWire = serde_json::from_value(wire)
        .map_err(|e| format!("envelope does not parse: {e:#}"))?;
    let mut rows = Vec::with_capacity(wire.pending.len());
    let mut skipped = Vec::new();
    for (i, raw) in wire.pending.into_iter().enumerate() {
        match serde_json::from_value::<PendingLaunchRow>(raw) {
            Ok(row) => rows.push(row),
            Err(e) => skipped.push(format!("row {i} does not parse: {e:#}")),
        }
    }
    Ok((rows, skipped))
}

/// The payload to launch for `row`, or why it must not be launched here.
///
/// The row's `agent_id` must agree with its payload's (the ledger key and the
/// launch it names are one agent, or the dedupe and the `consumed` ack would
/// address different rows), and the payload must target THIS device — the
/// same check the bare-payload arm of `handle_message` applies. coord answers
/// for the bearer's device only, so a mismatch is a contract break, logged
/// rather than acted on.
pub(super) fn replayable_payload(
    row: PendingLaunchRow,
    device_id: uuid::Uuid,
) -> Result<LaunchPayload, String> {
    if row.payload.agent_id != row.agent_id {
        return Err(format!(
            "row agent_id={} carries a payload for agent_id={}",
            row.agent_id, row.payload.agent_id
        ));
    }
    if row.payload.target_device_id != device_id {
        return Err(format!(
            "row agent_id={} targets device {} (this runner is {device_id})",
            row.agent_id, row.payload.target_device_id
        ));
    }
    Ok(row.payload)
}

/// Pull coord's pending agent launches for this device and replay each one
/// through the live frame's seam. Best-effort and warn-and-continue: no coord
/// base, no client, a failed or non-2xx pull, or an unparseable envelope all
/// return, and the next pass retries. A `404` (coord predates the route) is
/// logged at debug only.
pub(super) async fn poll_pending_launches(device_id: uuid::Uuid) {
    let Some(base) = super::connected_coord_base() else {
        return;
    };
    let url = format!("{base}{PENDING_LAUNCHES_PATH}");
    let Some(client) = crate::coord_http::coord_client() else {
        warn!("agent_runtime: pending-launches: no shared coord client");
        return;
    };
    // coord-tenant-scope(device): the ledger rows are keyed by target_device_id and coord answers this route from the bearer's OWN device (the paired-device principal), with no tenant or device named in the request; the default binding's device JWT names that device by construction.
    let request = crate::auth::attach_device_auth(client.get(&url));
    let wire: serde_json::Value =
        match super::fetch_pending_request(request, super::PENDING_LIST_FETCH_TIMEOUT).await {
            Ok(w) => w,
            Err(PendingListFetchError::Status(reqwest::StatusCode::NOT_FOUND)) => {
                debug!(
                    "agent_runtime: pending-launches GET 404 (coord predates the launch \
                     ledger; no agent-launch backstop available, continuing)"
                );
                return;
            }
            Err(why) => {
                warn!("agent_runtime: pending-launches {why} (continuing)");
                return;
            }
        };
    let (rows, skipped) = match parse_pending_launches(wire) {
        Ok(parsed) => parsed,
        Err(why) => {
            warn!("agent_runtime: pending-launches {why} (continuing)");
            return;
        }
    };
    for why in &skipped {
        warn!("agent_runtime: pending-launches: {why}; skipped");
    }
    if rows.is_empty() {
        debug!("agent_runtime: pending-launches poll: none pending for device_id={device_id}");
        return;
    }
    info!(
        "agent_runtime: pending-launches poll: {} pending for device_id={device_id} — replaying",
        rows.len()
    );
    for row in rows {
        match replayable_payload(row, device_id) {
            Ok(payload) => super::spawn_run_task(payload, LaunchDelivery::PendingReplay),
            Err(why) => warn!("agent_runtime: pending-launches: {why}; not launched"),
        }
        PENDING_REPLAY.note_progress();
    }
}

/// POST `consumed` for a launch this runner ADMITTED, closing its ledger row.
/// One bounded attempt: a lost ack leaves the row listed, and the next pass's
/// delivery of it reads as already admitted and re-sends this instead of
/// launching ([`super::deliver_launch`]). A `404` (coord predates the route) is
/// logged at debug only.
pub(super) async fn post_launch_consumed(agent_id: uuid::Uuid) {
    let Some(base) = super::connected_coord_base() else {
        return;
    };
    let url = format!("{base}/coord/agents/launches/{agent_id}/consumed");
    let Some(client) = crate::coord_http::coord_client() else {
        warn!("agent_runtime: launch consumed agent_id={agent_id}: no shared coord client");
        return;
    };
    // coord-tenant-scope(session-noop): the path agent_id is the whole key — coord stamps consumed_at on that agent's ledger row after checking the bearer's device against the row's target_device_id, and takes no tenant from the request. Nothing to thread. Terminal.
    match crate::auth::attach_device_auth(client.post(&url))
        .timeout(CONSUMED_POST_TIMEOUT)
        .json(&serde_json::json!({}))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            debug!("agent_runtime: launch consumed posted agent_id={agent_id}");
        }
        Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
            debug!(
                "agent_runtime: launch consumed agent_id={agent_id} returned 404 (coord \
                 predates the launch ledger, or holds no row for this launch)"
            );
        }
        Ok(resp) => warn!(
            "agent_runtime: launch consumed POST agent_id={agent_id} returned {} (the next \
             pending-launches pass re-sends it)",
            resp.status()
        ),
        Err(e) => warn!(
            "agent_runtime: launch consumed POST agent_id={agent_id} failed: {e:#} (the next \
             pending-launches pass re-sends it)"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        deliver_launch, note_launch_admitted, parse_envelope_payload, LaunchDelivery,
        LaunchDeliveryOutcome, LaunchPayload, LaunchStop,
    };
    use super::{parse_pending_launches, replayable_payload};
    use serde_json::json;

    /// A launch payload as coord's `LaunchPayload` serializes it.
    fn launch_json(agent: uuid::Uuid, device: uuid::Uuid, jwt: &str) -> serde_json::Value {
        json!({
            "agent_id": agent,
            "agent_session_id": null,
            "target_device_id": device,
            "worktrees": [],
            "jwt": jwt,
            "jwt_exp": 1_900_000_000_i64,
            "initial_prompt": "review the escalate hold",
            "claim_token": format!("agent:{agent}"),
            "work_unit_slug": "unit-a",
            "plan_slug": "unit-a",
        })
    }

    /// The live frame exactly as coord's `/ws` fanout delivers it: the payload
    /// serialized as a STRING inside the envelope.
    fn live_frame_payload(agent: uuid::Uuid, device: uuid::Uuid) -> LaunchPayload {
        let envelope = json!({
            "channel": format!("events.agent.spawn_requested.{device}"),
            "payload": launch_json(agent, device, "frame-jwt").to_string(),
        });
        parse_envelope_payload(&envelope).expect("the live frame parses")
    }

    /// The same launch as one `pending-launches` row, through the replay's own
    /// parse and device check.
    fn replayed_payload(agent: uuid::Uuid, device: uuid::Uuid) -> LaunchPayload {
        let mut payload = launch_json(agent, device, "replay-minted-jwt");
        payload["a_field_this_runner_does_not_know"] = json!({"nested": true});
        let body = json!({
            "pending": [{
                "agent_id": agent,
                "payload": payload,
                "published_at": "2026-11-30T12:52:07Z",
            }],
            "total": 1,
        });
        let (mut rows, skipped) = parse_pending_launches(body).expect("the envelope parses");
        assert!(skipped.is_empty(), "no row skipped: {skipped:?}");
        assert_eq!(rows.len(), 1);
        replayable_payload(rows.remove(0), device).expect("the row targets this device")
    }

    /// Plan 2026-11-30 Phase 1.3 Tests (runner): replay of a pending row
    /// launches ONCE even when the live frame for the same agent arrives too —
    /// in either order, and after the run has ended (a row re-listed because
    /// its `consumed` ack was lost). Both deliveries go through the one seam
    /// `spawn_run_task` uses, `deliver_launch`; the closure stands in for the
    /// run task and keeps the registration alive as a running launch does.
    ///
    /// Mutant killed: drop the agent_id dedupe in `register_launch_stop` (the
    /// `contains_key` / `launch_was_admitted` check) — the second delivery then
    /// starts, `started` reaches 2, and the literal `1` below fails.
    #[test]
    fn a_replayed_row_and_the_live_frame_launch_one_agent_once() {
        let device = uuid::Uuid::now_v7();
        for replay_first in [true, false] {
            let agent = uuid::Uuid::now_v7();
            let mut started: Vec<(uuid::Uuid, LaunchStop)> = Vec::new();
            let deliver = |started: &mut Vec<(uuid::Uuid, LaunchStop)>,
                           payload: LaunchPayload,
                           via: LaunchDelivery| {
                deliver_launch(payload, via, |p, reg| started.push((p.agent_id, reg)))
            };
            let replay = || replayed_payload(agent, device);
            let frame = || live_frame_payload(agent, device);
            let (first, second) = if replay_first {
                (
                    deliver(&mut started, replay(), LaunchDelivery::PendingReplay),
                    deliver(&mut started, frame(), LaunchDelivery::LiveFrame),
                )
            } else {
                (
                    deliver(&mut started, frame(), LaunchDelivery::LiveFrame),
                    deliver(&mut started, replay(), LaunchDelivery::PendingReplay),
                )
            };
            assert_eq!(first, LaunchDeliveryOutcome::Started);
            assert_eq!(second, LaunchDeliveryOutcome::InFlight);
            assert_eq!(started.len(), 1, "replay_first={replay_first}");
            assert_eq!(started[0].0, agent);

            // The run was admitted and has now ended: its stop entry is gone.
            note_launch_admitted(agent);
            started.clear();
            let late_replay = deliver(&mut started, replay(), LaunchDelivery::PendingReplay);
            let late_frame = deliver(&mut started, frame(), LaunchDelivery::LiveFrame);
            assert_eq!(late_replay, LaunchDeliveryOutcome::AlreadyAdmitted);
            assert_eq!(late_frame, LaunchDeliveryOutcome::AlreadyAdmitted);
            assert_eq!(started.len(), 0, "an ended launch is never started again");
        }
    }

    /// Only an ADMITTED launch is barred after its run ends. One that was
    /// refused (registry, load, drain stop) released its registration without
    /// being admitted, and a later delivery of it is judged afresh — the
    /// pre-replay behaviour.
    ///
    /// Mutant killed: record the agent_id at DELIVERY instead of at admission
    /// — the re-delivery below then reads `AlreadyAdmitted`, not `Started`.
    #[test]
    fn a_refused_launch_is_not_recorded_as_launched() {
        let device = uuid::Uuid::now_v7();
        let agent = uuid::Uuid::now_v7();
        // Refused: the run task drops its registration without admitting.
        let first = deliver_launch(
            replayed_payload(agent, device),
            LaunchDelivery::PendingReplay,
            |_, reg| drop(reg),
        );
        assert_eq!(first, LaunchDeliveryOutcome::Started);
        let mut kept = None;
        let again = deliver_launch(
            live_frame_payload(agent, device),
            LaunchDelivery::LiveFrame,
            |_, reg| kept = Some(reg),
        );
        assert_eq!(again, LaunchDeliveryOutcome::Started);
        assert!(kept.is_some());
    }

    /// The envelope parse is tolerant: unknown keys at every level are
    /// ignored, a row that does not parse is skipped with its index while its
    /// neighbours survive, and a body with no `pending` is an empty list.
    ///
    /// Mutant killed: decode `pending` as `Vec<PendingLaunchRow>` in one go —
    /// the bad row then fails the whole envelope and `rows.len()` is not 1.
    #[test]
    fn a_malformed_row_is_skipped_and_its_neighbours_survive() {
        let device = uuid::Uuid::now_v7();
        let good = uuid::Uuid::now_v7();
        let body = json!({
            "pending": [
                { "agent_id": "not-a-uuid", "payload": {} },
                { "agent_id": good, "payload": launch_json(good, device, "j"), "replay_count": 2 },
            ],
            "total": 2,
            "served_by": "coord",
        });
        let (rows, skipped) = parse_pending_launches(body).expect("the envelope parses");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].agent_id, good);
        assert_eq!(rows[0].payload.jwt, "j");
        assert_eq!(skipped.len(), 1);
        assert!(skipped[0].starts_with("row 0 does not parse"), "{}", skipped[0]);

        let (rows, skipped) = parse_pending_launches(json!({})).expect("no `pending` key");
        assert!(rows.is_empty() && skipped.is_empty());
        assert!(parse_pending_launches(json!({"pending": 7})).is_err());
    }

    /// A row is launched only when its ledger `agent_id` names its payload's
    /// agent and the payload targets this device.
    ///
    /// Mutants killed: drop the device check (the foreign row would be `Ok`),
    /// drop the agent_id agreement check (the mismatched row would be `Ok`).
    #[test]
    fn a_row_for_another_device_or_another_agent_is_not_replayable() {
        let device = uuid::Uuid::now_v7();
        let other_device = uuid::Uuid::now_v7();
        let agent = uuid::Uuid::now_v7();
        let row = |row_agent: uuid::Uuid, target: uuid::Uuid| {
            let body = json!({
                "pending": [{ "agent_id": row_agent, "payload": launch_json(agent, target, "j") }],
            });
            parse_pending_launches(body).expect("parses").0.remove(0)
        };

        let foreign = replayable_payload(row(agent, other_device), device).unwrap_err();
        assert_eq!(
            foreign,
            format!("row agent_id={agent} targets device {other_device} (this runner is {device})")
        );
        let other_agent = uuid::Uuid::now_v7();
        let mismatched = replayable_payload(row(other_agent, device), device).unwrap_err();
        assert_eq!(
            mismatched,
            format!("row agent_id={other_agent} carries a payload for agent_id={agent}")
        );
        let ok = replayable_payload(row(agent, device), device).expect("ours");
        assert_eq!(ok.agent_id, agent);
        assert_eq!(ok.claim_token, format!("agent:{agent}"));
    }
}
