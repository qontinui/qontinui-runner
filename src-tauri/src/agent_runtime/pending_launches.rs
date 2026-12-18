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
//! `GET {coord}/coord/agents/pending-launches` ([`fetch_pending_launches`]),
//! merges the rows with the pass's other two pulls by coord's precedence rank
//! (plan `2026-12-12-merge-train-sessions-take-precedence-over-other-spawns`
//! Phase 4), and hands each, in that order, to the SAME
//! seam a live frame reaches from `handle_message`: [`super::spawn_run_task`],
//! which dedupes by `agent_id` ([`super::deliver_launch`]), authorizes, admits
//! under machine load and runs the launch through `run_agent_subprocess` and its
//! [`super::LaunchSeam`]. There is no second launch path.
//!
//! The ledger is closed from both ends of that seam, whichever delivery carried
//! the launch: a launch that STARTED POSTs
//! `{coord}/coord/agents/launches/:agent_id/consumed`
//! ([`post_launch_consumed`]), and one that did not posts the existing
//! `/agents/:agent_id/spawn-failed` — a refusal at admission (registry, machine
//! load) from the launch task, a failure after admission (worktree
//! materialisation, the `claude` spawn) from `run_agent_subprocess`, both as
//! they did before the ledger existed.
//!
//! "Started" is the first successful spawn of the agent process, after its
//! worktrees are materialised: the point the `spawn-complete` report marks.
//! Admission is NOT a start. Most launch failures happen between the two (a
//! worktree `add` refused with `invalid reference` was 12 of 21 in the plan's
//! Phase 0 — coord finding `cb6af09b-4c16-4e75-85b5-aff1474b9e77`, from coord
//! CloudWatch 2026-11-16..30), and because coord ignores a `spawn-failed` that
//! arrives after `consumed`, an ack sent at admission would swallow exactly
//! those.
//!
//! Once started, the ack is settled durably: retried a bounded number of times,
//! then spooled to the session outbox
//! ([`crate::session::launch_consumed_spool`]), which the `CoordSync` drain
//! delivers across restarts. While a spooled ack is undelivered, EVERY delivery
//! of that agent — this replay and the live frame alike — is refused at the
//! shared seam ([`super::deliver_launch`]). Within the process the launch's
//! registration bars a second delivery from the moment it arrives until its
//! run task has settled everything it owes coord (a refusal's `spawn-failed`,
//! or a started launch's `consumed`); a delivery of one whose agent is running
//! re-sends `consumed` instead of launching. Admission also withdraws any
//! `spawn-failed` report for the same agent still waiting in the spool
//! ([`crate::session::spawn_report_spool::withdraw_spawn_failed`]): it is
//! superseded.
//!
//! ## Ledger contract assumed of coord (Phase 1.2 — not yet landed)
//!
//! - `consumed` closes the row: `GET pending-launches` stops listing it.
//! - `spawn-failed` — any reason, `deferred_load:` included — also closes the
//!   row (coord stamps `refused_at`).
//! - **`consumed` wins over a later `spawn-failed`**: coord stamps `refused_at`
//!   only `WHERE consumed_at IS NULL`. That protects a launch whose `consumed`
//!   coord has ALREADY recorded from a stale refusal arriving after it. It
//!   does nothing for a launch not yet acked: a refusal that lands first closes
//!   the row, and a later `consumed` for it does not reopen it.
//! - A `consumed` answer of 404, 409, 422, or 403 naming `not_target_device`
//!   is coord's verdict on that ack; every other failure is retried and then
//!   spooled
//!   ([`crate::session::launch_consumed_spool::classify_consumed_response`]).
//! - coord SUPERSEDES a launch it read as not started and revokes its tokens.
//!   A launch this runner starts after that is told so twice: `spawn-complete`
//!   answers `409 {"error":"superseded"}`, and `consumed` answers
//!   `200 {"consumed":false,"reason":"already_refused"}`. On either the runner
//!   stops the agent through the same path as a coord stop, removes its trees
//!   as for a refused launch, and logs why; the ack is never counted as
//!   delivered ([`super::note_launch_superseded`]).
//! - Both stamps are idempotent, so a replayed duplicate from the spool is
//!   harmless.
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

use std::collections::HashSet;
use std::time::Duration;

use serde::Deserialize;
use tracing::{debug, info, warn};

use super::{ConsumedAnswer, LaunchDelivery, LaunchPayload, PendingListFetchError};

/// The replay route, relative to the coord HTTP base.
const PENDING_LAUNCHES_PATH: &str = "/coord/agents/pending-launches";

/// One `consumed` POST's deadline. The started launch's settle retries it a
/// bounded number of times and then spools it (`settle_launch_consumed`).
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
    /// coord's spawn precedence stamped on the row ([`super::precedence`]);
    /// wins over the payload's own block in the pass's merge.
    #[serde(default, deserialize_with = "super::deserialize_lenient_precedence")]
    pub(super) precedence: Option<super::Precedence>,
}

impl PendingLaunchRow {
    /// The rank this row launches in within a pass (row block, else payload).
    pub(super) fn rank(&self) -> Option<u32> {
        super::precedence::effective_rank(
            self.precedence.as_ref(),
            self.payload.precedence.as_ref(),
        )
    }

    /// The class beside that rank, for the pass's log line.
    pub(super) fn class(&self) -> Option<&str> {
        super::precedence::effective_class(
            self.precedence.as_ref(),
            self.payload.precedence.as_ref(),
        )
    }
}

/// Decode the `pending-launches` envelope into its rows, skipping (and
/// returning the reason for) every row that does not parse. Pure, so the
/// tolerance is tested as the poll runs it.
pub(super) fn parse_pending_launches(
    wire: serde_json::Value,
) -> Result<(Vec<PendingLaunchRow>, Vec<String>), String> {
    let wire: PendingLaunchesWire =
        serde_json::from_value(wire).map_err(|e| format!("envelope does not parse: {e:#}"))?;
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

/// Pull coord's pending agent launches for this device. Best-effort and
/// warn-and-continue: no coord base, no client, a failed or non-2xx pull, or an
/// unparseable envelope all answer an empty list, and the next pass retries. A
/// `404` (coord predates the route) is logged at debug only.
///
/// Fetch only: [`super::pending_list_pass`] merges these rows with the other
/// two pulls by coord's rank and hands each to [`replay_launch_row`] in that
/// order.
pub(super) async fn fetch_pending_launches(device_id: uuid::Uuid) -> Vec<PendingLaunchRow> {
    let Some(base) = super::connected_coord_base() else {
        return Vec::new();
    };
    let url = format!("{base}{PENDING_LAUNCHES_PATH}");
    let Some(client) = crate::coord_http::coord_client() else {
        warn!("agent_runtime: pending-launches: no shared coord client");
        return Vec::new();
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
                return Vec::new();
            }
            Err(why) => {
                warn!("agent_runtime: pending-launches {why} (continuing)");
                return Vec::new();
            }
        };
    let (rows, skipped) = match parse_pending_launches(wire) {
        Ok(parsed) => parsed,
        Err(why) => {
            warn!("agent_runtime: pending-launches {why} (continuing)");
            return Vec::new();
        }
    };
    for why in &skipped {
        warn!("agent_runtime: pending-launches: {why}; skipped");
    }
    if rows.is_empty() {
        debug!("agent_runtime: pending-launches poll: none pending for device_id={device_id}");
    } else {
        info!(
            "agent_runtime: pending-launches poll: {} pending for device_id={device_id} — replaying",
            rows.len()
        );
    }
    rows
}

/// Replay one pulled launch row through the live frame's seam
/// ([`super::spawn_run_task`]), which registers it and takes its machine-load
/// admission synchronously, before returning. `spooled` is the pass's one read
/// of the outbox ([`spooled_ack_agents_now`]).
pub(super) fn replay_launch_row(
    row: PendingLaunchRow,
    device_id: uuid::Uuid,
    spooled: &HashSet<uuid::Uuid>,
) {
    match replayable_payload(row, device_id) {
        Ok(payload) => {
            let ack_spooled = spooled.contains(&payload.agent_id);
            super::spawn_run_task(payload, LaunchDelivery::PendingReplay, ack_spooled);
        }
        Err(why) => warn!("agent_runtime: pending-launches: {why}; not launched"),
    }
}

/// Every agent whose `consumed` ack is waiting in the installed spool
/// ([`spooled_ack_agents_in`] over [`crate::session::closeout_spool::global`]).
pub(super) fn spooled_ack_agents_now() -> HashSet<uuid::Uuid> {
    spooled_ack_agents_in(crate::session::closeout_spool::global().as_deref())
}

/// Every agent whose `consumed` ack is waiting in `spool`: each started on this
/// device — in this process or one before a restart — and coord has not heard
/// yet, so none may launch again. No spool, or one that cannot be read, is an
/// empty set: the in-process registration still bars a running launch, and
/// refusing every delivery on a disk error would turn the backstop off.
pub(super) fn spooled_ack_agents_in(
    spool: Option<&crate::session::closeout_spool::CloseoutSpool>,
) -> HashSet<uuid::Uuid> {
    let Some(spool) = spool else {
        return HashSet::new();
    };
    match crate::session::launch_consumed_spool::spooled_ack_agents(spool) {
        Ok(agents) => agents,
        Err(e) => {
            warn!(
                "agent_runtime: could not read the outbox for spooled consumed acks ({e}); relying on the in-process registration"
            );
            HashSet::new()
        }
    }
}

/// One `consumed` POST for a launch that has STARTED on this runner (never one
/// merely admitted), classed by
/// [`crate::session::launch_consumed_spool::classify_consumed_response`]: 2xx
/// `Delivered`, unless its body is coord's `already_refused` (`Superseded`:
/// coord superseded the launch, and the caller stops the agent); 404/409/422
/// or a 403 naming `not_target_device` `Rejected` (coord's verdict — a 404 from a coord that predates the route is
/// logged at debug only); every other status and any transport failure
/// `Undelivered`, which the started launch's settle retries and then spools.
pub(super) async fn post_launch_consumed(agent_id: uuid::Uuid) -> ConsumedAnswer {
    use crate::session::launch_consumed_spool::{classify_consumed_response, ConsumedClass};
    let Some(base) = super::connected_coord_base() else {
        warn!("agent_runtime: launch consumed agent_id={agent_id}: no connected coord base");
        return ConsumedAnswer::Undelivered;
    };
    let url = format!("{base}/coord/agents/launches/{agent_id}/consumed");
    let Some(client) = crate::coord_http::coord_client() else {
        warn!("agent_runtime: launch consumed agent_id={agent_id}: no shared coord client");
        return ConsumedAnswer::Undelivered;
    };
    // coord-tenant-scope(session-noop): the path agent_id is the whole key — coord stamps consumed_at on that agent's ledger row after checking the bearer's device against the row's target_device_id, and takes no tenant from the request. Nothing to thread. Terminal.
    let sent = crate::auth::attach_device_auth(client.post(&url))
        .timeout(CONSUMED_POST_TIMEOUT)
        .json(&serde_json::json!({}))
        .send()
        .await;
    let (status, body) = match sent {
        Ok(resp) => {
            let status = resp.status();
            (status, resp.text().await.unwrap_or_default())
        }
        Err(e) => {
            warn!("agent_runtime: launch consumed POST agent_id={agent_id} failed: {e:#}");
            return ConsumedAnswer::Undelivered;
        }
    };
    match classify_consumed_response(Some(status.as_u16()), &body) {
        ConsumedClass::Delivered => {
            debug!("agent_runtime: launch consumed posted agent_id={agent_id}");
            ConsumedAnswer::Delivered
        }
        ConsumedClass::Superseded => {
            warn!(
                "agent_runtime: launch consumed agent_id={agent_id} answered already_refused — coord superseded this launch and revoked its tokens"
            );
            ConsumedAnswer::Superseded
        }
        ConsumedClass::Verdict if status == reqwest::StatusCode::NOT_FOUND => {
            debug!(
                "agent_runtime: launch consumed agent_id={agent_id} returned 404 (coord predates the launch ledger, or holds no row for this launch)"
            );
            ConsumedAnswer::Rejected
        }
        ConsumedClass::Verdict => {
            warn!("agent_runtime: launch consumed POST agent_id={agent_id} refused: {status}");
            ConsumedAnswer::Rejected
        }
        ConsumedClass::Retry => {
            warn!("agent_runtime: launch consumed POST agent_id={agent_id} returned {status} (retried, then spooled)");
            ConsumedAnswer::Undelivered
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        await_launch_ack_settled, deliver_launch, launch_ack_pending, launch_was_admitted,
        launch_was_superseded, note_launch_ack_settled, note_launch_admitted,
        note_launch_recently_ended, note_launch_run_ended, note_launch_started,
        note_launch_superseded, on_ack_settled, on_spooled_ack_superseded, parse_envelope_payload,
        recent_end_bars, request_agent_stop, settle_launch_consumed, spawn_complete_superseded,
        ConsumedAnswer, LaunchAckSettlement, LaunchDelivery, LaunchDeliveryOutcome, LaunchPayload,
        LaunchStop, RECENT_END_BAR,
    };
    use super::{parse_pending_launches, replayable_payload, spooled_ack_agents_in};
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

    fn spool_in(dir: &std::path::Path) -> crate::session::closeout_spool::CloseoutSpool {
        let outbox = std::sync::Arc::new(
            crate::session::local_store::OutboxWriter::open(dir.join("outbox.jsonl")).unwrap(),
        );
        crate::session::closeout_spool::CloseoutSpool::new(outbox, uuid::Uuid::new_v4())
    }

    fn no_delay(_: u32) -> std::time::Duration {
        std::time::Duration::ZERO
    }

    type Started = Vec<(uuid::Uuid, LaunchStop)>;

    fn deliver(
        started: &mut Started,
        payload: LaunchPayload,
        via: LaunchDelivery,
        ack_spooled: bool,
    ) -> LaunchDeliveryOutcome {
        deliver_launch(payload, via, ack_spooled, |p, reg| {
            started.push((p.agent_id, reg))
        })
    }

    /// Plan 2026-11-30 Phase 1.3 Tests (runner): replay of a pending row
    /// launches ONCE even when the live frame for the same agent arrives too —
    /// in either order, while the first is still being admitted, once its
    /// agent is running, and after its run has ended with the ack spooled. Both
    /// deliveries go through the one seam `spawn_run_task` uses,
    /// `deliver_launch`; the closure stands in for the run task and keeps the
    /// registration alive as a live launch does.
    ///
    /// Mutant killed: drop the agent_id dedupe in `register_launch_stop` — the
    /// second delivery then starts, `started` reaches 2, and the literal `1`
    /// below fails.
    #[test]
    fn a_replayed_row_and_the_live_frame_launch_one_agent_once() {
        let device = uuid::Uuid::now_v7();
        for replay_first in [true, false] {
            let agent = uuid::Uuid::now_v7();
            let mut started: Started = Vec::new();
            let replay = || replayed_payload(agent, device);
            let frame = || live_frame_payload(agent, device);
            let (first, second) = if replay_first {
                (
                    deliver(&mut started, replay(), LaunchDelivery::PendingReplay, false),
                    deliver(&mut started, frame(), LaunchDelivery::LiveFrame, false),
                )
            } else {
                (
                    deliver(&mut started, frame(), LaunchDelivery::LiveFrame, false),
                    deliver(&mut started, replay(), LaunchDelivery::PendingReplay, false),
                )
            };
            assert_eq!(first, LaunchDeliveryOutcome::Started);
            assert_eq!(second, LaunchDeliveryOutcome::InFlight);
            assert_eq!(started.len(), 1, "replay_first={replay_first}");
            assert_eq!(started[0].0, agent);

            // Admitted and running: a further delivery is `Running` (re-ack).
            note_launch_admitted(agent);
            note_launch_started(agent);
            assert_eq!(
                deliver(&mut started, replay(), LaunchDelivery::PendingReplay, false),
                LaunchDeliveryOutcome::Running
            );
            assert_eq!(started.len(), 1);

            // The run ends with its ack spooled: the entry and the
            // registration go, and the spooled ack bars both deliveries.
            note_launch_ack_settled(agent);
            note_launch_run_ended(agent);
            started.clear();
            for (payload, via) in [
                (replay(), LaunchDelivery::PendingReplay),
                (frame(), LaunchDelivery::LiveFrame),
            ] {
                assert_eq!(
                    deliver(&mut started, payload, via, true),
                    LaunchDeliveryOutcome::AckSpooled
                );
            }
            assert_eq!(started.len(), 0, "an ended launch is never started again");
        }
    }

    /// Review finding A3: the spooled-ack bar is at the shared seam, so the
    /// LIVE frame is refused too, and the spool is read into one set that a
    /// whole pass consults. An agent whose ack is spooled (after a restart: a
    /// fresh writer over the same outbox) never starts by either delivery.
    ///
    /// Mutant killed: ignore `ack_spooled` in `deliver_launch` (the live frame
    /// would then start).
    #[tokio::test]
    async fn a_spooled_ack_bars_the_live_frame_as_well_as_the_replay() {
        let dir = tempfile::tempdir().unwrap();
        let device = uuid::Uuid::now_v7();
        let agent = uuid::Uuid::now_v7();
        let fresh = uuid::Uuid::now_v7();
        let settled = settle_launch_consumed(
            agent,
            1,
            no_delay,
            || async { ConsumedAnswer::Undelivered },
            Some(&spool_in(dir.path())),
        )
        .await;
        assert_eq!(settled, LaunchAckSettlement::Spooled);

        let restarted = spool_in(dir.path());
        let spooled = spooled_ack_agents_in(Some(&restarted));
        assert!(spooled.contains(&agent));
        assert!(!spooled.contains(&fresh));
        assert!(spooled_ack_agents_in(None).is_empty());

        let mut started: Started = Vec::new();
        let live = deliver(
            &mut started,
            live_frame_payload(agent, device),
            LaunchDelivery::LiveFrame,
            spooled.contains(&agent),
        );
        let replay = deliver(
            &mut started,
            replayed_payload(agent, device),
            LaunchDelivery::PendingReplay,
            spooled.contains(&agent),
        );
        assert_eq!(live, LaunchDeliveryOutcome::AckSpooled);
        assert_eq!(replay, LaunchDeliveryOutcome::AckSpooled);
        assert!(started.is_empty());
        // An agent with no spooled ack is unaffected.
        assert_eq!(
            deliver(
                &mut started,
                live_frame_payload(fresh, device),
                LaunchDelivery::LiveFrame,
                spooled.contains(&fresh),
            ),
            LaunchDeliveryOutcome::Started
        );
    }

    /// A delivery whose twin is registered but has not STARTED its agent reads
    /// `InFlight` and owes no ack; only a running one reads `Running`, the one
    /// outcome that re-sends `consumed`.
    ///
    /// Mutant killed: re-ack an admitted launch that has not started (match
    /// `Running` on admission instead of on start).
    #[test]
    fn only_a_started_launch_is_re_acked() {
        let device = uuid::Uuid::now_v7();
        let agent = uuid::Uuid::now_v7();
        let mut started: Started = Vec::new();
        let first = deliver(
            &mut started,
            replayed_payload(agent, device),
            LaunchDelivery::PendingReplay,
            false,
        );
        assert_eq!(first, LaunchDeliveryOutcome::Started);
        note_launch_admitted(agent);
        assert_eq!(
            deliver(
                &mut started,
                live_frame_payload(agent, device),
                LaunchDelivery::LiveFrame,
                false
            ),
            LaunchDeliveryOutcome::InFlight
        );
        note_launch_started(agent);
        assert_eq!(
            deliver(
                &mut started,
                live_frame_payload(agent, device),
                LaunchDelivery::LiveFrame,
                false
            ),
            LaunchDeliveryOutcome::Running
        );
        note_launch_run_ended(agent);
    }

    /// A refused launch released its registration without being admitted, and
    /// a later delivery of it is judged afresh — the pre-replay behaviour.
    #[test]
    fn a_refused_launch_can_be_delivered_again() {
        let device = uuid::Uuid::now_v7();
        let agent = uuid::Uuid::now_v7();
        let first = deliver_launch(
            replayed_payload(agent, device),
            LaunchDelivery::PendingReplay,
            false,
            |_, reg| drop(reg),
        );
        assert_eq!(first, LaunchDeliveryOutcome::Started);
        let mut kept = None;
        let again = deliver_launch(
            live_frame_payload(agent, device),
            LaunchDelivery::LiveFrame,
            false,
            |_, reg| kept = Some(reg),
        );
        assert_eq!(again, LaunchDeliveryOutcome::Started);
        assert!(kept.is_some());
    }

    /// Review findings A2/A5/A7: an admitted entry is removed in one place —
    /// the run's end — whatever became of the ack, and whether or not the
    /// launch ever started; and nothing after that recreates it.
    ///
    /// Mutants killed: keep the entry when the ack was not delivered (the
    /// started-and-settled case stays), skip removal for a launch that never
    /// started, or let a late update re-insert the entry.
    #[test]
    fn an_admitted_entry_is_removed_at_run_end_whatever_the_ack() {
        // Started, ack settled (any outcome): removed at run end.
        let started = uuid::Uuid::now_v7();
        note_launch_admitted(started);
        note_launch_started(started);
        assert!(launch_ack_pending(started));
        note_launch_ack_settled(started);
        assert!(!launch_ack_pending(started));
        assert!(launch_was_admitted(started));
        note_launch_run_ended(started);
        assert!(!launch_was_admitted(started));
        // A late answer after the run's end does not reopen anything.
        note_launch_started(started);
        note_launch_ack_settled(started);
        assert!(!launch_was_admitted(started));

        // Never started (failed while materialising): removed at run end, and
        // it never owed an ack.
        let never = uuid::Uuid::now_v7();
        note_launch_admitted(never);
        assert!(!launch_ack_pending(never));
        note_launch_run_ended(never);
        assert!(!launch_was_admitted(never));
    }

    /// The run task's end waits for a started launch's ack to settle, so the
    /// registration is never released while the ack is still in flight — and
    /// the wait is bounded.
    ///
    /// Mutant killed: return without waiting (the first assert finds the ack
    /// still pending).
    #[tokio::test]
    async fn the_run_end_waits_for_an_in_flight_ack_and_is_bounded() {
        let agent = uuid::Uuid::now_v7();
        note_launch_admitted(agent);
        note_launch_started(agent);
        let settler = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            note_launch_ack_settled(agent);
        });
        await_launch_ack_settled(agent, std::time::Duration::from_secs(10)).await;
        assert!(
            !launch_ack_pending(agent),
            "returned only once the ack settled"
        );
        settler.await.unwrap();
        note_launch_run_ended(agent);

        let stuck = uuid::Uuid::now_v7();
        note_launch_admitted(stuck);
        note_launch_started(stuck);
        let t0 = std::time::Instant::now();
        await_launch_ack_settled(stuck, std::time::Duration::from_millis(300)).await;
        assert!(t0.elapsed() < std::time::Duration::from_secs(5), "bounded");
        assert!(launch_ack_pending(stuck));
        note_launch_run_ended(stuck);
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
        assert!(
            skipped[0].starts_with("row 0 does not parse"),
            "{}",
            skipped[0]
        );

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

    /// A started launch's `consumed` ack that coord never receives is SPOOLED
    /// after its bounded attempts and survives a restart; a delivered ack
    /// spools nothing; a verdict is neither retried nor spooled; with no spool
    /// it is reported lost, never as spooled.
    #[tokio::test]
    async fn an_undelivered_consumed_ack_is_spooled_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let agent = uuid::Uuid::now_v7();
        let calls = std::cell::Cell::new(0u32);
        let settled = {
            let spool = spool_in(dir.path());
            settle_launch_consumed(
                agent,
                3,
                no_delay,
                || {
                    calls.set(calls.get() + 1);
                    async { ConsumedAnswer::Undelivered }
                },
                Some(&spool),
            )
            .await
        };
        assert_eq!(settled, LaunchAckSettlement::Spooled);
        assert_eq!(
            calls.get(),
            3,
            "every live attempt is spent before spooling"
        );
        let restarted = spool_in(dir.path());
        assert!(spooled_ack_agents_in(Some(&restarted)).contains(&agent));

        let delivered_agent = uuid::Uuid::now_v7();
        let n = std::cell::Cell::new(0u32);
        let delivered = settle_launch_consumed(
            delivered_agent,
            3,
            no_delay,
            || {
                n.set(n.get() + 1);
                let out = if n.get() == 1 {
                    ConsumedAnswer::Undelivered
                } else {
                    ConsumedAnswer::Delivered
                };
                async move { out }
            },
            Some(&restarted),
        )
        .await;
        assert_eq!(delivered, LaunchAckSettlement::Delivered);
        assert_eq!(n.get(), 2);
        assert!(!spooled_ack_agents_in(Some(&restarted)).contains(&delivered_agent));

        let rejected_agent = uuid::Uuid::now_v7();
        let r = std::cell::Cell::new(0u32);
        let rejected = settle_launch_consumed(
            rejected_agent,
            3,
            no_delay,
            || {
                r.set(r.get() + 1);
                async { ConsumedAnswer::Rejected }
            },
            Some(&restarted),
        )
        .await;
        assert_eq!(rejected, LaunchAckSettlement::Rejected);
        assert_eq!(r.get(), 1);
        assert!(!spooled_ack_agents_in(Some(&restarted)).contains(&rejected_agent));

        let lost = settle_launch_consumed(
            uuid::Uuid::now_v7(),
            1,
            no_delay,
            || async { ConsumedAnswer::Undelivered },
            None,
        )
        .await;
        assert_eq!(lost, LaunchAckSettlement::Lost);
    }

    /// The production body of the first fn in `agent_runtime.rs` whose text
    /// starts with `signature`, up to its column-0 closing brace.
    fn prod_fn_body(signature: &str) -> &'static str {
        let source = include_str!("../agent_runtime.rs");
        let (prod, _) = source
            .split_once("#[cfg(test)]\nmod tests")
            .expect("the test module marker");
        let (_, rest) = prod
            .split_once(signature)
            .unwrap_or_else(|| panic!("{signature} exists"));
        rest.split_once("\n}\n").expect("its body ends").0
    }

    /// Review finding A1: each refusal report is SETTLED (delivered or
    /// spooled) before the launch's registration is released, so a second
    /// delivery reads `InFlight` until the report is safe; and a finished run
    /// waits for its ack before releasing it. Pinned in the source because the
    /// refusal arms sit behind the live agent registry and machine-load reads.
    ///
    /// Mutant killed: drop the registration before the settle (the original
    /// order) in either refusal arm, or release before the ack wait.
    #[test]
    fn refusal_reports_and_the_ack_settle_before_the_registration_is_released() {
        let task = prod_fn_body("fn start_launch_task(");
        for report in [
            "report_spawn_failed(agent_id, &reason, None, 0, None).await;",
            "report_launch_deferral(agent_id, &reason).await;",
        ] {
            let at = task
                .find(report)
                .unwrap_or_else(|| panic!("{report} is in the launch task"));
            let after = task
                .get(at + report.len()..)
                .expect("the report ends on a char boundary")
                .trim_start();
            assert!(
                after.starts_with("drop(stop_registration);"),
                "the registration is released right after {report}"
            );
            // Nothing between the refusal arm's start and its report releases it.
            let arm_start = task
                .get(..at)
                .and_then(|head| head.rfind("{\n"))
                .expect("the arm opens");
            assert!(
                !task
                    .get(arm_start..at)
                    .expect("the arm is on char boundaries")
                    .contains("drop(stop_registration)"),
                "the registration is released before {report} settles"
            );
        }
        let wait = task
            .find("await_launch_ack_settled(agent_id, LAUNCH_ACK_SETTLE_WAIT).await;")
            .expect("the run end waits for the ack");
        let ended = task
            .find("note_launch_run_ended(agent_id);")
            .expect("the run end removes the entry");
        let released = task
            .rfind("drop(stop_registration);")
            .expect("released last");
        assert!(wait < ended && ended < released);
    }

    /// The `consumed` ack is sent only once the launch has STARTED; a failure
    /// before that start reaches coord as `spawn-failed` with no `consumed`
    /// ahead of it (coord ignores a `spawn-failed` that follows a `consumed`).
    /// Pinned in the source because the start point is deep inside
    /// `run_agent_subprocess`, which no unit test can drive without a real git
    /// checkout.
    ///
    /// Mutants killed: ack at admission (a settle or a `consumed` POST in
    /// `start_launch_task`); ack before the spawn; drop the withdraw.
    #[test]
    fn consumed_is_acked_only_after_the_launch_starts() {
        let admission = prod_fn_body("fn start_launch_task(");
        let run = admission
            .find("run_agent_subprocess(")
            .expect("the task runs the launch");
        let withdraw = admission
            .find("withdraw_spooled_refusals(agent_id, spool.as_deref());")
            .expect("admission withdraws spooled refusals");
        assert!(withdraw < run);
        for ack in [
            "settle_launch_consumed(",
            "post_launch_consumed(",
            "ack_launch_started(",
        ] {
            assert!(
                !admission.contains(ack),
                "admission must not ack consumed ({ack})"
            );
        }

        let subprocess = prod_fn_body("async fn run_agent_subprocess(");
        assert_eq!(
            subprocess.matches("ack_launch_started(").count(),
            1,
            "run_agent_subprocess acks exactly once"
        );
        let spawned = subprocess
            .find("Ok((mut child, preconditions)) =>")
            .expect("the claude spawn's success arm");
        let ack = subprocess
            .find("tokio::spawn(ack_launch_started(payload.agent_id));")
            .expect("the started ack");
        assert!(spawned < ack, "the ack follows the spawn");
        assert!(
            subprocess
                .get(spawned..ack)
                .expect("spawn..ack is on char boundaries")
                .contains("if !child_ever_started {"),
            "only the first successful spawn acks"
        );

        let source = include_str!("../agent_runtime.rs");
        let prod = source
            .split_once("#[cfg(test)]\nmod tests")
            .expect("the test module marker")
            .0;
        let calls = |name: &str| {
            prod.matches(&format!("{name}(")).count() - prod.matches(&format!("fn {name}(")).count()
        };
        assert_eq!(calls("ack_launch_started"), 1);
        assert_eq!(
            calls("post_launch_consumed"),
            2,
            "consumed is posted only by ack_launch_started's settle and the re-ack of a running launch"
        );
        let started_ack = prod_fn_body("async fn ack_launch_started(");
        assert!(started_ack.contains("settle_launch_consumed("));
        assert!(started_ack.contains("on_ack_settled(agent_id, ack);"));
        assert!(prod_fn_body("fn on_ack_settled(").contains("note_launch_ack_settled(agent_id);"));
    }

    /// coord's supersession signal on `spawn-complete` is exactly `409` with
    /// `{"error":"superseded"}`; nothing else stops a launch.
    ///
    /// Mutant killed: ignore the signal (`spawn_complete_superseded` always
    /// `false`).
    #[test]
    fn spawn_complete_409_superseded_is_the_supersession_signal() {
        assert!(spawn_complete_superseded(409, r#"{"error":"superseded"}"#));
        assert!(spawn_complete_superseded(
            409,
            r#"{"error":"superseded","winner":"x"}"#
        ));
        assert!(!spawn_complete_superseded(
            409,
            r#"{"error":"already_consumed"}"#
        ));
        assert!(!spawn_complete_superseded(409, "not json"));
        assert!(!spawn_complete_superseded(200, r#"{"error":"superseded"}"#));
        assert!(!spawn_complete_superseded(500, r#"{"error":"superseded"}"#));
    }

    /// A supersession stops the agent through the coord-stop path — its stop
    /// token is cancelled, which the run loop reads as a stop (kill, no
    /// restart) — and is remembered for the run's stop reason and tree cleanup
    /// until the run task ends.
    ///
    /// Mutant killed: mark the supersession without requesting the stop.
    #[test]
    fn a_supersession_stops_the_agent_through_the_coord_stop_path() {
        let device = uuid::Uuid::now_v7();
        let agent = uuid::Uuid::now_v7();
        let mut started: Started = Vec::new();
        deliver(
            &mut started,
            replayed_payload(agent, device),
            LaunchDelivery::PendingReplay,
            false,
        );
        note_launch_admitted(agent);
        note_launch_started(agent);
        note_launch_superseded(agent, "spawn-complete answered 409 superseded");
        assert!(started[0].1.cancel.is_cancelled(), "the agent is stopped");
        assert!(launch_was_superseded(agent));
        note_launch_run_ended(agent);
        assert!(!launch_was_superseded(agent), "cleared with the run");
    }

    /// The `consumed` signal: an ack answered `already_refused` settles as
    /// `Superseded` — one attempt, never retried, never spooled, never counted
    /// as delivered — and settling it stops the agent. A delivered ack stops
    /// nothing.
    ///
    /// Mutant killed: ignore the signal (treat `Superseded` as `Delivered` in
    /// the settle, or skip the stop in `on_ack_settled`).
    #[tokio::test]
    async fn an_already_refused_ack_stops_the_agent_and_is_never_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool_in(dir.path());
        let device = uuid::Uuid::now_v7();
        let agent = uuid::Uuid::now_v7();
        let calls = std::cell::Cell::new(0u32);
        let ack = settle_launch_consumed(
            agent,
            3,
            no_delay,
            || {
                calls.set(calls.get() + 1);
                async { ConsumedAnswer::Superseded }
            },
            Some(&spool),
        )
        .await;
        assert_eq!(ack, LaunchAckSettlement::Superseded);
        assert_eq!(calls.get(), 1, "a supersession is not retried");
        assert!(!spooled_ack_agents_in(Some(&spool)).contains(&agent));

        let mut started: Started = Vec::new();
        deliver(
            &mut started,
            replayed_payload(agent, device),
            LaunchDelivery::PendingReplay,
            false,
        );
        note_launch_admitted(agent);
        note_launch_started(agent);
        on_ack_settled(agent, ack);
        assert!(started[0].1.cancel.is_cancelled(), "the agent is stopped");
        assert!(launch_was_superseded(agent));
        assert!(!launch_ack_pending(agent));
        note_launch_run_ended(agent);

        let delivered = uuid::Uuid::now_v7();
        deliver(
            &mut started,
            replayed_payload(delivered, device),
            LaunchDelivery::PendingReplay,
            false,
        );
        note_launch_admitted(delivered);
        note_launch_started(delivered);
        on_ack_settled(delivered, LaunchAckSettlement::Delivered);
        assert!(!started[1].1.cancel.is_cancelled());
        assert!(!launch_was_superseded(delivered));
        note_launch_run_ended(delivered);
    }

    /// Where the `spawn-complete` signal acts: the coord-launch call site in
    /// `run_agent_subprocess` stops a superseded launch, its stop branch names
    /// the supersession, and its trees go to the remover as a refused
    /// launch's would. Pinned in the source because that path needs a real
    /// spawn.
    ///
    /// Mutant killed: ignore the `spawn-complete` signal at the call site, or
    /// keep the superseded launch's trees.
    #[test]
    fn a_superseded_spawn_complete_stops_the_run_and_frees_its_trees() {
        let run = prod_fn_body("async fn run_agent_subprocess(");
        let report = run
            .find("let superseded = report_spawn_complete(")
            .expect("the launch reads spawn-complete's answer");
        let stop = run
            .get(report..)
            .and_then(|tail| tail.find("if superseded {"))
            .map(|i| report + i)
            .expect("and acts on it");
        let next = run
            .get(stop..)
            .and_then(|tail| tail.find("note_launch_superseded("))
            .expect("stops")
            + stop;
        let select = run
            .get(report..)
            .and_then(|tail| tail.find("tokio::select!"))
            .expect("the pump select")
            + report;
        assert!(next < select, "the stop is requested before the pump runs");
        assert!(run.contains("final_reason = Some(if launch_was_superseded(payload.agent_id) {"));
        assert!(run.contains("child_ever_started && !launch_was_superseded(payload.agent_id),"));
    }

    /// Review round 3 A1: a SPOOLED ack the drain finds answered
    /// `already_refused` stops the agent only when this process holds a live
    /// registration for it; otherwise it is dropped with nothing marked. And
    /// the drain's arm calls that hook.
    ///
    /// Mutant killed: drop the hook from the drain's `Superseded` arm (the
    /// source pin fails), or let the hook act without a registration (the
    /// unregistered agent would read as stopped).
    #[test]
    fn a_superseded_spooled_ack_stops_only_a_live_registration() {
        let device = uuid::Uuid::now_v7();
        let live = uuid::Uuid::now_v7();
        let mut started: Started = Vec::new();
        deliver(
            &mut started,
            replayed_payload(live, device),
            LaunchDelivery::PendingReplay,
            false,
        );
        note_launch_admitted(live);
        note_launch_started(live);
        assert!(on_spooled_ack_superseded(live));
        assert!(started[0].1.cancel.is_cancelled());
        assert!(launch_was_superseded(live));
        note_launch_run_ended(live);

        let gone = uuid::Uuid::now_v7();
        assert!(!on_spooled_ack_superseded(gone));
        assert!(!launch_was_superseded(gone));

        let drain = include_str!("../session/coord_sync.rs");
        let arm = drain
            .split_once("ConsumedClass::Superseded => {")
            .expect("the drain's Superseded arm")
            .1;
        let arm = arm
            .split_once("PushOutcome::Acked")
            .expect("the arm acks")
            .0;
        assert!(
            arm.contains("crate::agent_runtime::on_spooled_ack_superseded(agent_id)"),
            "the drain hands a superseded spooled ack to agent_runtime: {arm}"
        );
    }

    /// Review round 3 A2: a supersession acts only while the launch is
    /// admitted. After its run ends nothing is marked, and a later
    /// registration of the same id is not cancelled.
    ///
    /// Mutant killed: drop the admitted check (the later registration would be
    /// cancelled and the id marked).
    #[test]
    fn a_supersession_after_the_run_ended_marks_and_stops_nothing() {
        let device = uuid::Uuid::now_v7();
        let agent = uuid::Uuid::now_v7();
        let mut first: Started = Vec::new();
        deliver(
            &mut first,
            replayed_payload(agent, device),
            LaunchDelivery::PendingReplay,
            false,
        );
        note_launch_admitted(agent);
        // Refused before starting: the run ends, the registration goes.
        note_launch_run_ended(agent);
        first.clear();

        let mut later: Started = Vec::new();
        assert_eq!(
            deliver(
                &mut later,
                live_frame_payload(agent, device),
                LaunchDelivery::LiveFrame,
                false
            ),
            LaunchDeliveryOutcome::Started
        );
        assert!(!note_launch_superseded(agent, "late already_refused"));
        assert!(
            !later[0].1.cancel.is_cancelled(),
            "the later registration runs on"
        );
        assert!(!launch_was_superseded(agent), "no permanent mark");
    }

    /// Review round 3 A5: a launch that STARTED and whose run ended is refused
    /// by every delivery for `RECENT_END_BAR` (600 s); one that never started
    /// is not; the bar expires.
    ///
    /// Mutant killed: do not record the end (the late delivery would start).
    #[test]
    fn a_recently_ended_started_launch_is_refused_for_the_bar() {
        assert_eq!(RECENT_END_BAR, std::time::Duration::from_secs(600));
        let device = uuid::Uuid::now_v7();
        let agent = uuid::Uuid::now_v7();
        let mut started: Started = Vec::new();
        deliver(
            &mut started,
            replayed_payload(agent, device),
            LaunchDelivery::PendingReplay,
            false,
        );
        note_launch_admitted(agent);
        note_launch_started(agent);
        note_launch_ack_settled(agent);
        note_launch_run_ended(agent);
        started.clear();
        for (payload, via) in [
            (
                replayed_payload(agent, device),
                LaunchDelivery::PendingReplay,
            ),
            (live_frame_payload(agent, device), LaunchDelivery::LiveFrame),
        ] {
            assert_eq!(
                deliver(&mut started, payload, via, false),
                LaunchDeliveryOutcome::RecentlyEnded
            );
        }
        assert!(started.is_empty());

        let t0 = std::time::Instant::now();
        assert!(recent_end_bars(
            t0,
            t0 + std::time::Duration::from_secs(599)
        ));
        assert!(!recent_end_bars(
            t0,
            t0 + std::time::Duration::from_secs(600)
        ));
    }

    /// Review round 4 A1: both bars (a spooled ack, a recent end) are read
    /// only AFTER this delivery's registration succeeds. While the original
    /// delivery still holds the registration, a barred agent therefore reads as
    /// `Running` — the registration is tried first — and once the original
    /// releases it, the bar applies and the barred delivery leaves no
    /// registration behind.
    ///
    /// Mutant killed: check either bar before `register_launch_stop` (the
    /// deliveries made while the original is registered would read
    /// `RecentlyEnded` / `AckSpooled` instead of `Running`).
    #[test]
    fn the_bars_are_read_after_the_registration() {
        let device = uuid::Uuid::now_v7();
        let agent = uuid::Uuid::now_v7();
        let mut started: Started = Vec::new();
        deliver(
            &mut started,
            replayed_payload(agent, device),
            LaunchDelivery::PendingReplay,
            false,
        );
        note_launch_admitted(agent);
        note_launch_started(agent);
        // The run task records its end while still holding its registration.
        note_launch_recently_ended(agent, std::time::Instant::now());
        for spooled in [false, true] {
            assert_eq!(
                deliver(
                    &mut started,
                    live_frame_payload(agent, device),
                    LaunchDelivery::LiveFrame,
                    spooled
                ),
                LaunchDeliveryOutcome::Running,
                "registration is tried before the bars (spooled={spooled})"
            );
        }
        // The run releases its registration: now the bars apply, and a barred
        // delivery drops the registration it took.
        note_launch_run_ended(agent);
        started.clear();
        assert_eq!(
            deliver(
                &mut started,
                replayed_payload(agent, device),
                LaunchDelivery::PendingReplay,
                true
            ),
            LaunchDeliveryOutcome::AckSpooled
        );
        assert!(
            !request_agent_stop(agent),
            "the barred delivery left no registration"
        );
        assert_eq!(
            deliver(
                &mut started,
                replayed_payload(agent, device),
                LaunchDelivery::PendingReplay,
                false
            ),
            LaunchDeliveryOutcome::RecentlyEnded
        );
        assert!(
            !request_agent_stop(agent),
            "the barred delivery left no registration"
        );
        assert!(started.is_empty());
    }

    /// The launch pull runs only inside `pending_list_pass` (asserted from
    /// `agent_runtime.rs`, whose own pin checks the per-row step), and this
    /// module only fetches: it neither loops over rows nor dispatches one, so
    /// every pulled launch reaches the seam in the pass's merged order.
    ///
    /// Mutant killed: dispatch the rows here again (`spawn_run_task` inside
    /// the fetch).
    #[test]
    fn the_launch_pull_only_fetches_and_the_pass_replays_it() {
        let runtime = include_str!("../agent_runtime.rs");
        let prod = runtime
            .split_once("#[cfg(test)]\nmod tests")
            .expect("the test module marker")
            .0;
        let pass = prod
            .split_once("async fn pending_list_pass(")
            .expect("the pass")
            .1
            .split_once("\n}\n")
            .expect("its body ends")
            .0;
        assert!(pass.contains("pending_launches::fetch_pending_launches(device_id).await"));
        assert!(pass.contains("pending_launches::replay_launch_row(row, device_id, &spooled)"));
        let own = include_str!("pending_launches.rs");
        let own = own
            .split_once("#[cfg(test)]\nmod tests")
            .expect("this module's test marker")
            .0;
        assert_eq!(
            own.matches("fetch_pending_launches(").count(),
            1,
            "only the definition names the pull here"
        );
        let fetch = own
            .split_once("pub(super) async fn fetch_pending_launches(")
            .expect("the pull")
            .1
            .split_once("\n}\n")
            .expect("its body ends")
            .0;
        assert!(
            !fetch.contains("spawn_run_task(") && !fetch.contains("for row in"),
            "the pull dispatches nothing: {fetch}"
        );
    }
}
