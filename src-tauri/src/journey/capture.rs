//! Capture of journey edges at the runner's UI action choke points.
//!
//! Plan `2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time`
//! D3: every agent UI action already passes through the runner, so the edge
//! ledger is fed at the action handlers — all of them, or edges silently go
//! missing for whichever transport a skill happens to use. Modelled on
//! `state_discovery::capture::enqueue_observation`: fire-and-forget, a
//! once-per-process schema probe, and never an error to the caller.
//!
//! ## Shape
//!
//! Handlers call one of [`record_action`], [`record_snapshot`] or
//! [`record_diff`] AFTER their response is assembled. Each is a synchronous,
//! non-blocking `try_send` of a [`JourneyEvent`] onto one bounded channel;
//! ONE worker task (spawned on first use) owns all journey state and does all
//! node resolution and every database write. That single consumer is what
//! keeps an action and the snapshot that closes it in order — two independent
//! `tokio::spawn`s could run in either order and close an edge with the wrong
//! destination.
//!
//! - **Every action opens a PENDING edge** (see [`super::cursor`]) whose
//!   `from_node` is the last node this runner resolved for the cursor; the
//!   next control/SDK snapshot of that cursor closes it. Execute-with-diff is
//!   no exception: its `SemanticSnapshot`s are not a shape the spec evaluator
//!   reads, so they would be a SECOND node-identity source. A diff contributes
//!   only an outcome hint (`error` / `settle_timeout`).
//! - A second action arriving first, or a pending edge older than
//!   [`super::cursor::PENDING_TTL`], closes as `to_node_unobserved` (D3).
//!
//! Node resolution (Phase 0 decision 1) never fetches a snapshot and never
//! runs on a request path: it evaluates the ONE page spec matched to the
//! snapshot in hand, on the worker.
//!
//! ## Degrade loudly
//!
//! Unlike the co-occurrence precedent (which only `warn!`s), every outcome —
//! schema absent, a validation failure, a refused INSERT, a full queue — is
//! counted into [`super::health`], which `GET /apps/{app_id}/journey/health`
//! reports. A ledger that stopped growing must never read as a finished one.

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use qontinui_types::journey::{EdgeOutcome, JourneyEdgeObservation, JourneyNode, RunKind};
use qontinui_vision_core::ChangeTimeline;
use tokio::sync::mpsc;
use tracing::warn;

use crate::database::pg::PgDb;

use super::cursor::{
    failure_hint, ActionSpec, CursorKey, Cursors, EdgeDraft, HoldRule, Observed, Provenance,
};
use super::frontier;
use super::health;
use super::node::{
    affordance_digest, build_node, extract_affordances, page_identity, present_state_ids,
    AffordanceIndex, SpecLookup,
};

// ---------------------------------------------------------------------------
// Provenance
// ---------------------------------------------------------------------------

/// This binary's build id — the value `/health` reports as `buildId`.
pub(crate) const RUNNER_BUILD_ID: &str = env!("RUNNER_BUILD_ID");

/// The runner instance label, with the same meaning as
/// `co_occurrence_observations.runner_instance` — shared so the two ledgers
/// cannot label one runner differently. See [`resolve_runner_instance`] for
/// the order (plan
/// `2026-10-09-journey-ledger-stores-a-concrete-url-path-as-a-route-pattern`
/// D6): it derives from the instance identity the supervisor already gives
/// every secondary, instead of reading `primary` for a temp runner.
pub(crate) fn runner_instance() -> String {
    let env = |k: &str| std::env::var(k).ok();
    let name = crate::instance::instance_name();
    // `owns_shared_root_state` is false for ANY secondary signal; with no
    // instance name that is exactly the nameless secondary
    // `resolve_data_subdir` quarantines.
    let nameless_secondary = name.is_none() && !crate::instance::owns_shared_root_state();
    resolve_runner_instance(
        env("QONTINUI_RUNNER_ROLE").as_deref(),
        env("QONTINUI_RUNNER_ID").as_deref(),
        name.as_deref(),
        nameless_secondary,
    )
}

/// Pure core of [`runner_instance`], in order:
/// 1. `QONTINUI_RUNNER_ROLE` when set (non-blank);
/// 2. the kind of `QONTINUI_RUNNER_ID` by `RunnerKind::from_id` — `temp` for
///    `test-*`, `named` for `named-*`;
/// 3. the kind of `QONTINUI_INSTANCE_NAME` — `temp` when it is a `test-*` id
///    (the supervisor names a temp runner by its id), else `named` (any other
///    named secondary);
/// 4. `secondary` for a secondary with no name (`resolve_data_subdir`'s
///    quarantine case);
/// 5. `primary`.
pub(crate) fn resolve_runner_instance(
    role: Option<&str>,
    runner_id: Option<&str>,
    instance_name: Option<&str>,
    nameless_secondary: bool,
) -> String {
    use qontinui_types::wire::runner_kind::RunnerKind;
    fn present(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|s| !s.is_empty())
    }
    if let Some(role) = present(role) {
        return role.to_string();
    }
    if let Some(id) = present(runner_id) {
        match RunnerKind::from_id(id) {
            RunnerKind::Temp { .. } => return "temp".to_string(),
            RunnerKind::Named { .. } => return "named".to_string(),
            // `Primary`, `External`, and any kind a newer schemas crate adds
            // say nothing about which secondary this is: fall through.
            _ => {}
        }
    }
    if let Some(name) = present(instance_name) {
        return match RunnerKind::from_id(name) {
            RunnerKind::Temp { .. } => "temp",
            _ => "named",
        }
        .to_string();
    }
    if nameless_secondary {
        return "secondary".to_string();
    }
    "primary".to_string()
}

/// Did a control-route action act on the UI, and did it fail?
///
/// - `None` — the runner refused the request itself (a 4xx: malformed body,
///   unknown element, unknown action) — no UI action occurred, so no edge;
/// - `Some(true)` — the action was attempted and failed (a 5xx, or a 200 whose
///   envelope says `success: false`) — an `error` edge;
/// - `Some(false)` — the action succeeded.
pub(crate) fn control_action_verdict<T: serde::Serialize, E: serde::Serialize>(
    result: &Result<
        axum::Json<crate::mcp::types::ApiResponse<T>>,
        (
            axum::http::StatusCode,
            axum::Json<crate::mcp::types::ApiResponse<E>>,
        ),
    >,
) -> Option<bool> {
    match result {
        Ok(body) => Some(!body.success),
        Err((status, _)) if status.is_client_error() => None,
        Err(_) => Some(true),
    }
}

/// Record a CONTROL-surface action from its handler's result (M3). The
/// control routes drive the runner's own webview, so the cursor is the
/// runner app's main window. A 4xx the runner answered itself records
/// nothing ([`control_action_verdict`]).
pub(crate) fn record_control_result<T: serde::Serialize, E: serde::Serialize>(
    state: &Arc<crate::mcp::types::ApiState>,
    result: &Result<
        axum::Json<crate::mcp::types::ApiResponse<T>>,
        (
            axum::http::StatusCode,
            axum::Json<crate::mcp::types::ApiResponse<E>>,
        ),
    >,
    action: ActionSpec,
) {
    if let Some(failed) = control_action_verdict(result) {
        record_action(
            state.app_state.pg_db.clone(),
            CursorKey::new(crate::spec_api::storage::RUNNER_APP_ID, None),
            action,
            Provenance::default(),
            failed,
        );
    }
}

/// Where an SDK-route action landed (N2, C1), or `None` when it landed
/// nowhere.
///
/// - a refusal ([`sdk_refusal`]) reached no UI → `None`;
/// - an active SDK app was connected → that app, with its reported version
///   and the request's relay `scope` (`tabId`);
/// - no SDK app was connected:
///   - on a route WITH an IPC fallback (`ipc_fallback`), the route acted on
///     the runner's own webview instead, so the action is the runner app's,
///     in its main-window cursor;
///   - on a route WITHOUT one, the dispatch reached nothing → `None`.
pub(crate) fn sdk_action_target(
    active_app: Option<(String, Option<String>)>,
    scope: Option<&str>,
    ipc_fallback: bool,
    response: &serde_json::Value,
) -> Option<(CursorKey, Option<String>)> {
    if sdk_refusal(response) {
        return None;
    }
    match active_app {
        Some((app_id, version)) => Some((CursorKey::new(app_id, scope), version)),
        None if ipc_fallback => Some((
            CursorKey::new(crate::spec_api::storage::RUNNER_APP_ID, None),
            None,
        )),
        None => None,
    }
}

/// Record an SDK-route action from its JSON answer (M3). `active_app` is the
/// active SDK connection read BEFORE dispatch, `scope` the request's `tabId`,
/// and `ipc_fallback` whether this route falls back to the runner's own
/// webview when no SDK app is connected; [`sdk_action_target`] decides where
/// it landed. An explicit `success: false` is an `error` edge.
pub(crate) fn record_sdk_result(
    state: &Arc<crate::mcp::types::ApiState>,
    active_app: Option<(String, Option<String>)>,
    scope: Option<&str>,
    ipc_fallback: bool,
    response: &serde_json::Value,
    action: ActionSpec,
) {
    record_sdk_result_held(
        state,
        active_app,
        scope,
        ipc_fallback,
        response,
        action,
        None,
    );
}

/// [`record_sdk_result`] for a navigation that may answer before it has run
/// (D4): when the response says `executed: false`, the edge is HELD under
/// `rule` instead of closing on the next snapshot.
pub(crate) fn record_sdk_navigation_result(
    state: &Arc<crate::mcp::types::ApiState>,
    active_app: Option<(String, Option<String>)>,
    scope: Option<&str>,
    ipc_fallback: bool,
    response: &serde_json::Value,
    action: ActionSpec,
    rule: HoldRule,
) {
    let hold = delivered_unexecuted(response).then_some(rule);
    record_sdk_result_held(
        state,
        active_app,
        scope,
        ipc_fallback,
        response,
        action,
        hold,
    );
}

fn record_sdk_result_held(
    state: &Arc<crate::mcp::types::ApiState>,
    active_app: Option<(String, Option<String>)>,
    scope: Option<&str>,
    ipc_fallback: bool,
    response: &serde_json::Value,
    action: ActionSpec,
    hold: Option<HoldRule>,
) {
    let Some((key, app_version)) = sdk_action_target(active_app, scope, ipc_fallback, response)
    else {
        return;
    };
    let failed = response.get("success") == Some(&serde_json::Value::Bool(false));
    enqueue_edge_observation(
        state.app_state.pg_db.clone(),
        JourneyEvent::Action {
            key,
            provenance: Provenance {
                app_version,
                run_id: None,
                ..Default::default()
            },
            action,
            hint: failure_hint(failed),
            timeline: None,
            hold,
            at: Instant::now(),
        },
    );
}

/// Did the SDK relay answer a fire-and-forget command — `delivered` but
/// `executed: false` (`ui-bridge` `command-relay.ts`, `DEFAULT_FIRE_AND_FORGET`
/// = `pageNavigate`, `pageRefresh`)? Read at the top level or under `data`.
/// Only an explicit `false` counts: an absent field is a command that ran.
pub(crate) fn delivered_unexecuted(response: &serde_json::Value) -> bool {
    let unexecuted =
        |v: &serde_json::Value| v.get("executed") == Some(&serde_json::Value::Bool(false));
    unexecuted(response) || response.get("data").is_some_and(unexecuted)
}

/// `failure_origin` of a request the RUNNER rejected before touching any UI
/// on an SDK route's IPC fallback (e1).
pub(crate) const RUNNER_REJECTION_ORIGIN: &str = "runner";

/// Tag an IPC-fallback answer the runner produced with a 4xx as a runner
/// rejection (`failure_origin: "runner"`), so [`sdk_refusal`] records nothing
/// for it — exactly the control routes' 4xx rule. A 5xx (the action was
/// attempted and failed) and any 2xx are returned unchanged.
pub(crate) fn tag_runner_rejection(
    mut response: serde_json::Value,
    status: axum::http::StatusCode,
) -> serde_json::Value {
    if status.is_client_error() {
        if let Some(obj) = response.as_object_mut() {
            obj.insert(
                "failure_origin".to_string(),
                serde_json::Value::String(RUNNER_REJECTION_ORIGIN.to_string()),
            );
        }
    }
    response
}

/// The relay tab an SDK request is pinned to: `?tabId=` / `?targetTabId=`,
/// else the body's `tabId` / `targetTabId`.
pub(crate) fn sdk_request_scope(
    query: &std::collections::HashMap<String, String>,
    body: Option<&serde_json::Value>,
) -> Option<String> {
    query
        .get("tabId")
        .or_else(|| query.get("targetTabId"))
        .cloned()
        .or_else(|| {
            body.and_then(|b| b.get("tabId").or_else(|| b.get("targetTabId")))
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .filter(|s| !s.trim().is_empty())
}

/// Is a snapshot request FILTERED (M2)? `visibleOnly`, `currentRouteOnly`,
/// `withDisabledOnly` (either spelling) set truthy, or any `recency`. A
/// filtered snapshot is a view of the page, not its configuration, so it
/// neither resolves a node nor closes a pending edge.
pub(crate) fn snapshot_query_is_filtered(
    query: &std::collections::HashMap<String, String>,
) -> bool {
    let truthy = |k: &str| {
        query.get(k).is_some_and(|v| {
            let s = v.trim();
            s == "1" || s.eq_ignore_ascii_case("true")
        })
    };
    [
        "visibleOnly",
        "currentRouteOnly",
        "withDisabledOnly",
        "with_disabled_only",
    ]
    .into_iter()
    .any(truthy)
        || query.contains_key("recency")
}

/// Relay/tab refusal codes: the SDK relay answered without reaching any UI.
pub(crate) const SDK_REFUSAL_CODES: [&str; 2] = ["TAB_NOT_FOUND", "TAB_STALE"];

/// Did an SDK route's answer come from a REFUSAL rather than an attempted
/// action (m3, N3)? Either the relay's `TAB_NOT_FOUND` / `TAB_STALE`
/// envelope — `code` or `errorCode` at the top level, under `error`, or under
/// `data` — or a TRANSPORT-origin dispatch refusal (`failure_origin:
/// "transport"`, from `ipc_fallback_refusal`): neither reached any UI, so,
/// like the control surface's 4xx rule, neither records. An APP-origin
/// failure (`failure_origin: "app"`) did reach the app and is an `error` edge;
/// so is an UNKNOWN-origin one (`"unknown"`: the request may have reached the
/// app but its answer could not be read) — recorded as a failed attempt, which
/// keeps its frontier row open (`activation_failed`) rather than claiming
/// either that nothing was touched or that the affordance was explored.
/// A RUNNER-side request rejection on an IPC-fallback route
/// (`failure_origin: "runner"`, see [`tag_runner_rejection`]) never touched
/// the UI either and records nothing — the control routes' 4xx rule (e1).
pub(crate) fn sdk_refusal(response: &serde_json::Value) -> bool {
    let code_in = |v: Option<&serde_json::Value>| {
        v.into_iter().any(|v| {
            ["code", "errorCode"].iter().any(|k| {
                v.get(*k)
                    .and_then(|c| c.as_str())
                    .is_some_and(|c| SDK_REFUSAL_CODES.contains(&c))
            })
        })
    };
    let refused_before_ui = matches!(
        response.get("failure_origin").and_then(|v| v.as_str()),
        Some(RUNNER_REJECTION_ORIGIN | "transport")
    );
    refused_before_ui
        || code_in(Some(response))
        || code_in(response.get("error"))
        || code_in(response.get("data"))
}

/// `task_run_id` (the run the action routes already attribute events to) as
/// the ledger's `run_id`.
pub(crate) fn run_id_from_task_run(task_run_id: Option<i64>) -> Option<String> {
    task_run_id.map(|id| id.to_string())
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

/// Turn a draft into the contract row: a fresh id, the close time, and this
/// runner's own provenance.
pub(crate) fn finalize(draft: EdgeDraft) -> JourneyEdgeObservation {
    JourneyEdgeObservation {
        id: uuid::Uuid::new_v4().to_string(),
        observed_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        app_id: draft.key.app_id,
        app_version: draft.provenance.app_version,
        runner_build_id: RUNNER_BUILD_ID.to_string(),
        runner_instance: draft.key.runner_instance,
        run_id: draft.provenance.run_id,
        run_kind: draft.provenance.run_kind,
        from_node: draft.from_node,
        to_node: draft.to_node,
        trigger: draft.trigger,
        outcome: draft.outcome,
        invalidated_at: None,
        invalidated_reason: None,
        invalidated_by: None,
        invalidation_token: None,
    }
}

/// The edge INSERT and, in the same statement, the frontier change its
/// OUTCOME implies (M4) — one statement, so the two cannot disagree:
///
/// - `changed` / `no_change` / `settle_timeout`: the affordance was activated
///   from this node and something was observed after it, so it leaves the
///   frontier there (DELETE);
/// - `error`: the activation was attempted and failed — the row stays on the
///   frontier with `reason = activation_failed` (upserted if absent), never
///   deleted: a failed click has not explored anything. The upsert also
///   REFRESHES `node` (as the frontier observation upsert does): the stored
///   node is this build's, so a pre-D1 body carrying a leaked template is
///   replaced when the row's `last_seen_at` moves past the template scrub's
///   cutoff, which would otherwise never reach it;
/// - `to_node_unobserved`: where it led is unknown, so the frontier row is left
///   exactly as it is.
///
/// Casts: `$1::text::uuid` and `$2::text::timestamptz` so the row carries
/// exactly the id / close time the validated struct carries; the three JSONB
/// columns bind `serde_json::Value`s. `$10` (`to_node`) binds
/// `Option<serde_json::Value>`, and `None` is SQL NULL — NEVER a JSON `null`,
/// which the migration's `jsonb_typeof` CHECK rejects and which would satisfy
/// `NOT NULL`-style reasoning while naming nothing (see [`EdgeInsert`]).
/// Select-list binds carry explicit casts so Postgres never has to infer a
/// parameter type from an `INSERT … SELECT` target list.
///
/// Neither frontier branch matches anything when `$14` (the trigger's
/// fingerprint) is NULL.
///
/// `$17` (`timeline`, plan Phase 4) binds `Option<serde_json::Value>` with the
/// same SQL-NULL rule as `to_node`, and only ever a
/// `ChangeTimeline::for_ledger()` projection ([`edge_insert`]).
pub(crate) const EDGE_WRITE_SQL: &str = r#"WITH inserted AS (
    INSERT INTO project.journey_edge_observations
        (id, observed_at, app_id, app_version, runner_build_id, runner_instance,
         run_id, run_kind, from_node, to_node, trigger, outcome, timeline)
    VALUES ($1::text::uuid, $2::text::timestamptz, $3, $4, $5, $6,
            $7, $8, $9::jsonb, $10::jsonb, $11::jsonb, $12, $17::jsonb)
    RETURNING id
), cleared AS (
    DELETE FROM project.journey_frontier f
     WHERE f.app_id = $3
       AND f.node_key = $13
       AND f.affordance_fingerprint = $14
       AND $12 IN ('changed', 'no_change', 'settle_timeout')
       AND EXISTS (SELECT 1 FROM inserted)
    RETURNING 1
), failed AS (
    INSERT INTO project.journey_frontier
        (app_id, node_key, node, affordance_fingerprint, affordance_role,
         declared_effect, reason, last_seen_run_id)
    SELECT $3::text, $13::text, $9::jsonb, $14::text, $15::text,
           $16::text, 'activation_failed', $7::text
     WHERE $12 = 'error'
       AND $14 IS NOT NULL
       AND EXISTS (SELECT 1 FROM inserted)
    ON CONFLICT (app_id, node_key, affordance_fingerprint) DO UPDATE
       SET node = EXCLUDED.node,
           reason = 'activation_failed',
           last_seen_at = now(),
           last_seen_run_id = EXCLUDED.last_seen_run_id
    RETURNING 1
)
SELECT (SELECT count(*) FROM inserted) AS inserted,
       (SELECT count(*) FROM cleared) AS cleared,
       (SELECT count(*) FROM failed) AS failed"#;

/// Number of parameters [`EDGE_WRITE_SQL`] binds; sizes the call site's
/// params array so SQL/param arity drift is a compile error plus a test.
pub(crate) const EDGE_WRITE_BINDS: usize = 17;

/// The bind values of [`EDGE_WRITE_SQL`], built by a pure function so the
/// null-handling of `to_node` is testable without a database.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EdgeInsert {
    pub id: String,
    pub observed_at: String,
    pub app_id: String,
    pub app_version: Option<String>,
    pub runner_build_id: String,
    pub runner_instance: String,
    pub run_id: Option<String>,
    pub run_kind: String,
    pub from_node: serde_json::Value,
    /// `None` binds SQL NULL. Never `Some(Value::Null)` — see [`edge_insert`].
    pub to_node: Option<serde_json::Value>,
    pub trigger: serde_json::Value,
    pub outcome: String,
    pub from_node_key: String,
    pub target_fingerprint: Option<String>,
    /// For the `error` branch's frontier upsert.
    pub target_role: Option<String>,
    /// For the `error` branch's frontier upsert (`read` / `write` /
    /// `destructive`; `None` = undeclared).
    pub declared_effect: Option<String>,
    /// The `timeline` column: `None` binds SQL NULL ("this action recorded no
    /// timeline"); `Some` is ALWAYS the [`ChangeTimeline::for_ledger`]
    /// projection, serialized through its typed mirror.
    pub timeline: Option<serde_json::Value>,
}

/// Validate a row against the contract and produce its binds.
///
/// Validation runs here, before every write: a failure is returned as the
/// contract error's text and counted as a write failure by the caller —
/// never a silent drop.
///
/// `timeline` is projected through [`ChangeTimeline::for_ledger`] HERE, at the
/// last step before the bind, whatever the caller passed — the projection is
/// idempotent, so the column can never receive a URL path, an event's prose
/// summary, or a source key outside `LEDGER_SOURCE_KEYS`.
pub(crate) fn edge_insert(
    obs: &JourneyEdgeObservation,
    timeline: Option<&ChangeTimeline>,
) -> Result<EdgeInsert, String> {
    obs.validate()
        .map_err(|e| format!("contract validation: {e}"))?;
    let to_json = |n: &JourneyNode| serde_json::to_value(n).map_err(|e| e.to_string());
    let to_node = match &obs.to_node {
        // SQL NULL. `serde_json::to_value(&None::<JourneyNode>)` would be a
        // JSON `null`, which is exactly what must never reach the column.
        None => None,
        Some(n) => Some(to_json(n)?),
    };
    Ok(EdgeInsert {
        id: obs.id.clone(),
        observed_at: obs.observed_at.clone(),
        app_id: obs.app_id.clone(),
        app_version: obs.app_version.clone(),
        runner_build_id: obs.runner_build_id.clone(),
        runner_instance: obs.runner_instance.clone(),
        run_id: obs.run_id.clone(),
        run_kind: obs.run_kind.as_str().to_string(),
        from_node: to_json(&obs.from_node)?,
        to_node,
        trigger: serde_json::to_value(&obs.trigger).map_err(|e| e.to_string())?,
        outcome: obs.outcome.as_str().to_string(),
        from_node_key: obs.from_node.key(),
        target_fingerprint: obs.trigger.target_fingerprint.clone(),
        target_role: obs.trigger.target_role.clone(),
        declared_effect: obs
            .trigger
            .declared_effect
            .map(|e| frontier::effect_str(e).to_string()),
        timeline: timeline
            .map(|t| serde_json::to_value(t.for_ledger()).map_err(|e| e.to_string()))
            .transpose()?,
    })
}

// ---------------------------------------------------------------------------
// Schema probe
// ---------------------------------------------------------------------------

/// Do both journey tables exist? Schema-qualified `to_regclass`, so the answer
/// does not depend on the pool's `search_path`; `pg_catalog`-backed, so a
/// grant quirk cannot read as "absent" (same reasoning as
/// `state_discovery::capture::OBSERVATION_SCHEMA_PROBE_SQL`).
pub(crate) const JOURNEY_SCHEMA_PROBE_SQL: &str = r#"SELECT to_regclass('project.journey_edge_observations') IS NOT NULL,
                      to_regclass('project.journey_frontier') IS NOT NULL"#;

/// "Exists" is not "readable": read at most one row from each table so a
/// privilege failure surfaces as a probe error instead of every write failing.
pub(crate) const JOURNEY_READ_PROBE_SQL: &str = r#"SELECT (SELECT e.id FROM project.journey_edge_observations e LIMIT 1),
                      (SELECT f.node_key FROM project.journey_frontier f LIMIT 1)"#;

/// Bound on the once-per-process probe — the same 5 s the pool uses for
/// itself, for the same stall reason as the co-occurrence probe.
pub(crate) const JOURNEY_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The answer to "can the journey ledger be written here?".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SchemaProbe {
    /// Both tables exist and are readable.
    Present,
    /// At least one table does not exist. The names are the missing ones.
    Absent { missing: Vec<&'static str> },
    /// The probe itself failed (error or timeout). Writes are not attempted;
    /// health reports it as a failure, never as "absent" and never as
    /// "writing". NOT cached: the next call after [`PROBE_RETRY_BACKOFF`]
    /// probes again, so a transient database fault heals by itself.
    Failed { error: String },
}

/// How long a failed probe is reused before the next call probes again.
pub(crate) const PROBE_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_secs(60);

/// What the process knows about the schema.
///
/// `Settled` holds only `Present` / `Absent` — the schema's shape, which does
/// not change under a running process without a migration. A probe FAILURE is
/// a fact about the database's health at one moment, so it is held only with
/// its time and expires after [`PROBE_RETRY_BACKOFF`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProbeCache {
    Unprobed,
    Settled(SchemaProbe),
    FailedAt {
        error: String,
        at: std::time::Instant,
    },
}

/// The answer the cache can give without probing, if any. Pure.
pub(crate) fn cached_answer(cache: &ProbeCache, now: std::time::Instant) -> Option<SchemaProbe> {
    match cache {
        ProbeCache::Unprobed => None,
        ProbeCache::Settled(answer) => Some(answer.clone()),
        ProbeCache::FailedAt { error, at } => (now.saturating_duration_since(*at)
            < PROBE_RETRY_BACKOFF)
            .then(|| SchemaProbe::Failed {
                error: error.clone(),
            }),
    }
}

/// What to remember after a probe answered `answer` at `now`. Pure.
pub(crate) fn cache_after(answer: &SchemaProbe, now: std::time::Instant) -> ProbeCache {
    match answer {
        SchemaProbe::Failed { error } => ProbeCache::FailedAt {
            error: error.clone(),
            at: now,
        },
        settled => ProbeCache::Settled(settled.clone()),
    }
}

/// Process-wide probe cache. Keyed on nothing, like
/// `OBSERVATION_APP_ID_SUPPORTED`: the runner constructs exactly one `PgDb`.
static JOURNEY_SCHEMA: std::sync::Mutex<ProbeCache> = std::sync::Mutex::new(ProbeCache::Unprobed);

/// Serializes probing, so concurrent callers wait for one probe instead of
/// each running their own.
static PROBE_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn probe_cache() -> std::sync::MutexGuard<'static, ProbeCache> {
    JOURNEY_SCHEMA.lock().unwrap_or_else(|p| p.into_inner())
}

/// The probe's most recent answer, without probing. `None` until a probe has
/// answered; a failure older than the backoff still reads as `Failed` here
/// (health reports it until a probe replaces it).
pub(crate) fn journey_schema_state() -> Option<SchemaProbe> {
    match &*probe_cache() {
        ProbeCache::Unprobed => None,
        ProbeCache::Settled(answer) => Some(answer.clone()),
        ProbeCache::FailedAt { error, .. } => Some(SchemaProbe::Failed {
            error: error.clone(),
        }),
    }
}

/// Resolve whether the journey tables are present: `Present` / `Absent` are
/// probed once per process; a `Failed` probe is retried after
/// [`PROBE_RETRY_BACKOFF`]. Warns on every probe that does not find the
/// tables — at most once per backoff window, since answers are cached.
pub(crate) async fn journey_schema_supported(client: &tokio_postgres::Client) -> SchemaProbe {
    // Each guard is a temporary of its own `let`, dropped before any await.
    let cached = cached_answer(&probe_cache(), std::time::Instant::now());
    if let Some(answer) = cached {
        return answer;
    }
    let _gate = PROBE_GATE.lock().await;
    let cached = cached_answer(&probe_cache(), std::time::Instant::now());
    if let Some(answer) = cached {
        return answer;
    }
    let probed = tokio::time::timeout(JOURNEY_PROBE_TIMEOUT, async {
        let row = client.query_one(JOURNEY_SCHEMA_PROBE_SQL, &[]).await?;
        let has_edges = row.try_get::<_, bool>(0).unwrap_or(false);
        let has_frontier = row.try_get::<_, bool>(1).unwrap_or(false);
        if has_edges && has_frontier {
            client.query_one(JOURNEY_READ_PROBE_SQL, &[]).await?;
        }
        Ok::<_, tokio_postgres::Error>((has_edges, has_frontier))
    })
    .await;
    let answer = match probed {
        Ok(Ok((true, true))) => SchemaProbe::Present,
        Ok(Ok((has_edges, has_frontier))) => {
            let mut missing = Vec::new();
            if !has_edges {
                missing.push("project.journey_edge_observations");
            }
            if !has_frontier {
                missing.push("project.journey_frontier");
            }
            SchemaProbe::Absent { missing }
        }
        Ok(Err(e)) => SchemaProbe::Failed {
            error: crate::database::pg::pg_err("journey schema probe", &e),
        },
        Err(_) => SchemaProbe::Failed {
            error: format!("journey schema probe did not answer within {JOURNEY_PROBE_TIMEOUT:?}"),
        },
    };
    *probe_cache() = cache_after(&answer, std::time::Instant::now());
    if answer != SchemaProbe::Present {
        warn!(
            "journey::capture: the journey ledger is NOT being written ({:?}). \
             GET /apps/<app_id>/journey/health reports the cause. A missing table needs \
             qontinui-web migration journey_01_edge_ledger (an existing embedded database never \
             receives new tables — plan Phase 0 decision 4); a failed probe is retried \
             automatically after {:?}.",
            answer, PROBE_RETRY_BACKOFF
        );
    }
    answer
}

// ---------------------------------------------------------------------------
// Events and the worker
// ---------------------------------------------------------------------------

/// One thing a handler saw. Carries only what the worker needs; a snapshot
/// is shared (`Arc`), never deep-copied, with the response and the
/// co-occurrence capture.
#[derive(Debug)]
pub(crate) enum JourneyEvent {
    /// An action (opens a pending edge). `hint` is the outcome it forces
    /// (`error` / `settle_timeout`), if any.
    Action {
        key: CursorKey,
        provenance: Provenance,
        action: ActionSpec,
        hint: Option<EdgeOutcome>,
        /// The action response's interaction timeline, already projected
        /// through [`ChangeTimeline::for_ledger`]; `None` = none recorded.
        timeline: Option<Box<ChangeTimeline>>,
        /// Hold the edge until a snapshot satisfies this rule (D4); `None`
        /// closes it on the next snapshot.
        hold: Option<HoldRule>,
        /// When the handler saw the action complete.
        at: Instant,
    },
    /// A successful, UNFILTERED snapshot of the cursor's page (closes a
    /// pending edge). May be the SDK's `{success, data}` envelope; the worker
    /// reads through it ([`snapshot_view`]).
    Snapshot {
        key: CursorKey,
        app_version: Option<String>,
        snapshot: Arc<serde_json::Value>,
        /// When the snapshot's request began: a snapshot requested before a
        /// held action completed is not evidence of where it led (D4).
        taken_at: Instant,
    },
    /// Close every pending edge older than the TTL, or past its hold window
    /// (the retention tick, and the worker's own hold-deadline timer).
    Sweep,
    /// Answer once every event queued before this one has been processed —
    /// its edges and frontier written — with the node the cursor last
    /// resolved (plan Phase 3: the explorer learns where it is from the
    /// producer itself, and reads the ledger only after its own edges are in).
    Barrier {
        key: CursorKey,
        reply: tokio::sync::oneshot::Sender<NodeReading>,
    },
    /// The cursor's position is no longer known (the explorer, starting a
    /// run): forget its last node and affordances, close any pending edge as
    /// unobserved, and answer once done. Its snapshot count is kept.
    Forget {
        key: CursorKey,
        reply: tokio::sync::oneshot::Sender<()>,
    },
}

/// The worker's answer to a [`JourneyEvent::Barrier`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NodeReading {
    /// The node the cursor last resolved; `None` = none yet.
    pub node: Option<JourneyNode>,
    /// Snapshots resolved for the cursor so far (monotonic): a reader that
    /// just sent a snapshot and sees no increase knows that snapshot was
    /// dropped, and that `node` is a STALE answer.
    pub snapshots: u64,
}

/// Events buffered between the handlers and the worker. A snapshot can be
/// megabytes, so the queue is bounded; an event that does not fit is COUNTED
/// as a failed write (never dropped silently).
const EVENT_QUEUE_CAPACITY: usize = 64;

static EVENT_TX: OnceLock<mpsc::Sender<JourneyEvent>> = OnceLock::new();

fn event_tx(pg_db: Arc<PgDb>) -> &'static mpsc::Sender<JourneyEvent> {
    EVENT_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        tokio::spawn(run_worker(pg_db, rx));
        tx
    })
}

/// One explorer run's identity and its enqueue accounting (plan Phase 3).
/// Cloning shares the counters.
#[derive(Debug, Clone, Default)]
pub(crate) struct ExplorerRun {
    pub run_id: String,
    /// Action events attributed to the run that reached the worker's queue —
    /// each closes into exactly one ledger row with this `run_id` (unless
    /// that row's write fails, which `/journey/health` counts).
    pub enqueued: Arc<std::sync::atomic::AtomicU64>,
    /// Action events attributed to the run that the queue could not hold.
    pub dropped: Arc<std::sync::atomic::AtomicU64>,
}

impl ExplorerRun {
    pub(crate) fn new(run_id: impl Into<String>) -> Self {
        Self {
            run_id: run_id.into(),
            ..Default::default()
        }
    }

    pub(crate) fn enqueued(&self) -> u64 {
        self.enqueued.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(std::sync::atomic::Ordering::Relaxed)
    }
}

tokio::task_local! {
    /// The explorer run the current task acts for (plan Phase 3). Set only by
    /// [`as_explorer`]; read by [`attribute_action`].
    static EXPLORER_RUN: ExplorerRun;
}

/// Run `fut` as part of explorer `run`: every action a choke point records
/// inside it is attributed `run_kind = explorer`, `run_id = run.run_id`, and
/// counted on the run.
///
/// This is how the explorer has NO private write path — it calls the same
/// handlers agents call, and the attribution travels with the task, not
/// through a parameter a handler could forget to pass.
pub(crate) async fn as_explorer<F: std::future::Future>(run: ExplorerRun, fut: F) -> F::Output {
    EXPLORER_RUN.scope(run, fut).await
}

/// Is the current task acting for an explorer run? The SDK action routes
/// refuse their runner-webview fallback when it is.
pub(crate) fn in_explorer_run() -> bool {
    EXPLORER_RUN.try_with(|_| ()).is_ok()
}

/// An action's provenance as recorded: an action taken inside [`as_explorer`]
/// is the explorer's, whatever the handler passed; every other action keeps
/// its own provenance.
pub(crate) fn attribute_action(mut provenance: Provenance) -> Provenance {
    if let Ok(run_id) = EXPLORER_RUN.try_with(|r| r.run_id.clone()) {
        provenance.run_kind = RunKind::Explorer;
        provenance.run_id = Some(run_id);
    }
    provenance
}

/// Count one explorer-attributed action event as enqueued or dropped.
fn count_explorer_event(enqueued: bool) {
    let _ = EXPLORER_RUN.try_with(|r| {
        let c = if enqueued { &r.enqueued } else { &r.dropped };
        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
}

/// The cursor an event recorded inside [`as_explorer`] belongs to: the
/// explorer's own ([`CursorKey::for_explorer`]), whatever scope the handler
/// derived. Outside an explorer run the key is unchanged.
pub(crate) fn explorer_cursor(key: CursorKey) -> CursorKey {
    if in_explorer_run() {
        CursorKey::for_explorer(key.app_id)
    } else {
        key
    }
}

/// Why an event did not reach the worker's queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotQueued {
    /// The queue had no slot.
    Full,
    /// The worker is gone.
    Closed,
    /// A passive event would have taken one of the last
    /// [`PASSIVE_QUEUE_RESERVE`] slots (or none was free at all).
    Reserve,
}

/// Put one event on the queue. A `passive` event goes through
/// [`reserve_passive_slot`] and never takes the reserve; every other event
/// takes any free slot.
fn try_enqueue(
    tx: &'static mpsc::Sender<JourneyEvent>,
    event: JourneyEvent,
    passive: bool,
) -> Result<(), NotQueued> {
    if passive {
        let permit = reserve_passive_slot(tx)?;
        permit.send(event);
        return Ok(());
    }
    tx.try_send(event).map_err(|e| match e {
        mpsc::error::TrySendError::Full(_) => NotQueued::Full,
        mpsc::error::TrySendError::Closed(_) => NotQueued::Closed,
    })
}

/// Rewrite an event for the scope it was recorded in: an action inside
/// [`as_explorer`] is attributed to the run, and an action or snapshot there
/// lands on the explorer's cursor.
fn scoped(event: JourneyEvent) -> JourneyEvent {
    match event {
        JourneyEvent::Action {
            key,
            provenance,
            action,
            hint,
            timeline,
            hold,
            at,
        } => JourneyEvent::Action {
            key: explorer_cursor(key),
            provenance: attribute_action(provenance),
            action,
            hint,
            timeline,
            hold,
            at,
        },
        JourneyEvent::Snapshot {
            key,
            app_version,
            snapshot,
            taken_at,
        } => JourneyEvent::Snapshot {
            key: explorer_cursor(key),
            app_version,
            snapshot,
            taken_at,
        },
        other => other,
    }
}

/// Hand one event to the journey worker, spawning it on first use.
/// Fire-and-forget: never blocks, never fails the caller. Inside
/// [`as_passive`] it is a passive event: it never takes the queue's reserve,
/// and a refusal is counted against passive capture for the app — as a
/// refused CLOSING SNAPSHOT (`closingSnapshotsRefusedTotal`), not a refused
/// relay: `as_passive` wraps only the snapshot an observe relay takes after
/// the route ACCEPTED the relay (the relay itself is queued by
/// [`record_passive`], whose refusal the route counts).
pub(crate) fn enqueue_edge_observation(pg_db: Arc<PgDb>, event: JourneyEvent) {
    let tx = event_tx(pg_db);
    let is_action = matches!(event, JourneyEvent::Action { .. });
    let app_id = match &event {
        JourneyEvent::Action { key, .. } | JourneyEvent::Snapshot { key, .. } => {
            Some(key.app_id.clone())
        }
        _ => None,
    };
    let sent = try_enqueue(tx, scoped(event), in_passive_scope());
    if is_action {
        count_explorer_event(sent.is_ok());
    }
    match sent {
        Ok(()) => {}
        Err(NotQueued::Reserve) => match app_id.as_deref() {
            Some(app) => health::record_passive_snapshot_refused(
                app,
                "the journey queue was down to its reserve for agent and explorer events, so \
                 this closing snapshot was not queued; its relay's edge closes \
                 to_node_unobserved",
            ),
            // DELIBERATELY not `record_passive_refused` with no app: that is
            // `unattributedRefusals`, relays the ROUTE refused for a bad app
            // id, and this is no relay. No app-less event reaches
            // `as_passive` today; should one, it is a dropped journey event,
            // counted as a write failure (see `PassiveCaptureHealth::unattributed_refusals`).
            None => health::record_write_failure(
                "a passive journey event with no app was not queued (reserve)".to_string(),
            ),
        },
        Err(NotQueued::Full) => {
            health::record_write_failure("journey event queue full — event dropped".to_string())
        }
        Err(NotQueued::Closed) => health::record_write_failure(
            "journey worker is not running — event dropped".to_string(),
        ),
    }
}

/// An action through a choke point. `failed` becomes the `error` hint.
pub(crate) fn record_action(
    pg_db: Arc<PgDb>,
    key: CursorKey,
    action: ActionSpec,
    provenance: Provenance,
    failed: bool,
) {
    enqueue_edge_observation(
        pg_db,
        JourneyEvent::Action {
            key,
            provenance,
            action,
            hint: failure_hint(failed),
            timeline: None,
            hold: None,
            at: Instant::now(),
        },
    );
}

/// The longest [`barrier`] ever waits for the worker; callers pass a
/// shorter deadline when they have less time left.
pub(crate) const BARRIER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Why a [`barrier`] got no answer. Either way where the cursor is is NOT
/// KNOWN; the caller decides what the miss means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BarrierMiss {
    /// No answer within the deadline (capped at [`BARRIER_TIMEOUT`]). A
    /// caller that shortened the deadline to the time it had left can tell
    /// "my time ran out" from "the worker is stuck".
    TimedOut,
    /// The worker is not running, or dropped the request.
    WorkerGone,
}

/// Wait until the worker has processed every event queued so far, then
/// return what it last resolved for `key`.
///
/// - `Ok(reading)` — the worker answered (`reading.node` may be `None`: no
///   node resolved yet; compare `reading.snapshots` to detect a stale one);
/// - `Err(miss)` — the worker could not be asked ([`BarrierMiss`]).
///
/// Unlike [`enqueue_edge_observation`] this WAITS for queue capacity: a
/// barrier dropped on a full queue would read as "no node".
pub(crate) async fn barrier(
    pg_db: Arc<PgDb>,
    key: CursorKey,
    deadline: std::time::Duration,
) -> Result<NodeReading, BarrierMiss> {
    let (reply, rx) = tokio::sync::oneshot::channel();
    let tx = event_tx(pg_db);
    tokio::time::timeout(deadline.min(BARRIER_TIMEOUT), async {
        tx.send(JourneyEvent::Barrier { key, reply })
            .await
            .map_err(|_| BarrierMiss::WorkerGone)?;
        rx.await.map_err(|_| BarrierMiss::WorkerGone)
    })
    .await
    .map_err(|_| BarrierMiss::TimedOut)?
}

/// Make the producer forget where `key`'s cursor is ([`JourneyEvent::Forget`])
/// and wait until it has — so an action enqueued after this opens its edge
/// from the unknown node. Waits for queue capacity, like [`barrier`].
pub(crate) async fn forget_position(
    pg_db: Arc<PgDb>,
    key: CursorKey,
    deadline: std::time::Duration,
) -> Result<(), BarrierMiss> {
    let (reply, rx) = tokio::sync::oneshot::channel();
    let tx = event_tx(pg_db);
    tokio::time::timeout(deadline.min(BARRIER_TIMEOUT), async {
        tx.send(JourneyEvent::Forget { key, reply })
            .await
            .map_err(|_| BarrierMiss::WorkerGone)?;
        rx.await.map_err(|_| BarrierMiss::WorkerGone)
    })
    .await
    .map_err(|_| BarrierMiss::TimedOut)?
}

/// Queue slots passive capture never takes: when no more than this many are
/// free, a relayed interaction — and the snapshot taken to close it — is
/// refused rather than queued, so a busy page cannot starve agent and
/// explorer events of the shared queue.
pub(crate) const PASSIVE_QUEUE_RESERVE: usize = EVENT_QUEUE_CAPACITY / 4;

/// Take one queue slot for a passive event, never one of the last
/// [`PASSIVE_QUEUE_RESERVE`]. Race-safe: the slot is RESERVED first and the
/// free count read after, so concurrent senders (each holding its permit)
/// are all counted. A permit whose taking left fewer than the reserve free is
/// dropped — its slot goes back — and the event is refused. Two passive
/// senders racing may both refuse when one could have gone; neither can take
/// the reserve.
pub(crate) fn reserve_passive_slot<T>(
    tx: &mpsc::Sender<T>,
) -> Result<mpsc::Permit<'_, T>, NotQueued> {
    let permit = tx.try_reserve().map_err(|e| match e {
        mpsc::error::TrySendError::Full(()) => NotQueued::Reserve,
        mpsc::error::TrySendError::Closed(()) => NotQueued::Closed,
    })?;
    if tx.capacity() < PASSIVE_QUEUE_RESERVE {
        drop(permit);
        return Err(NotQueued::Reserve);
    }
    Ok(permit)
}

tokio::task_local! {
    /// Set by [`as_passive`]: events recorded inside are passive capture's.
    static PASSIVE: ();
}

/// Run `fut` as passive capture: every event it records (the closing
/// snapshot of a relayed interaction) is held off the queue's reserve, as
/// the relayed action itself is ([`record_passive`]).
pub(crate) async fn as_passive<F: std::future::Future>(fut: F) -> F::Output {
    PASSIVE.scope((), fut).await
}

/// Is the current task recording passive capture's events?
pub(crate) fn in_passive_scope() -> bool {
    PASSIVE.try_with(|_| ()).is_ok()
}

/// An action a HUMAN took in a connected app, relayed by the page (plan
/// Phase 3 passive capture): a pending edge like every other action,
/// attributed `run_kind = passive_session`, closed by the next snapshot of
/// its cursor. `Err` = nothing was queued: [`NotQueued::Reserve`] when the
/// queue is down to its reserve ([`PASSIVE_QUEUE_RESERVE`]),
/// [`NotQueued::Closed`] when the worker is gone. The caller counts the
/// refusal and answers each differently.
pub(crate) fn record_passive(
    pg_db: Arc<PgDb>,
    key: CursorKey,
    action: ActionSpec,
    app_version: Option<String>,
    run_id: Option<String>,
) -> Result<(), NotQueued> {
    let event = JourneyEvent::Action {
        key,
        provenance: Provenance {
            app_version,
            run_id,
            run_kind: RunKind::PassiveSession,
        },
        action,
        hint: None,
        timeline: None,
        hold: None,
        at: Instant::now(),
    };
    try_enqueue(event_tx(pg_db), event, true)
}

/// A successful, unfiltered snapshot whose request began at `taken_at`.
pub(crate) fn record_snapshot(
    pg_db: Arc<PgDb>,
    key: CursorKey,
    app_version: Option<String>,
    snapshot: Arc<serde_json::Value>,
    taken_at: Instant,
) {
    enqueue_edge_observation(
        pg_db,
        JourneyEvent::Snapshot {
            key,
            app_version,
            snapshot,
            taken_at,
        },
    );
}

/// The outcome hint of an execute-with-diff response: `error` when the route
/// failed (`failed`) or the diff result's `actionSuccess` is present and not
/// `true` (top level or under `data`); else `settle_timeout` when
/// `settleTimedOut` is true; else none (the closing snapshot decides).
pub(crate) fn diff_outcome_hint(response: &serde_json::Value, failed: bool) -> Option<EdgeOutcome> {
    let field = |name: &str| {
        response
            .get(name)
            .or_else(|| response.get("data").and_then(|d| d.get(name)))
            .filter(|v| !v.is_null())
    };
    let action_failed = field("actionSuccess").is_some_and(|v| v != &serde_json::Value::Bool(true));
    if failed || action_failed {
        return Some(EdgeOutcome::Error);
    }
    (field("settleTimedOut").and_then(|v| v.as_bool()) == Some(true))
        .then_some(EdgeOutcome::SettleTimeout)
}

/// What an execute-with-diff response says about its interaction timeline.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DiffTimeline {
    /// No `timeline` key (the request sent `timeline: false`, or the producer
    /// predates the default-on timeline).
    Absent,
    /// A timeline, parsed and projected through
    /// [`ChangeTimeline::for_ledger`].
    Parsed(Box<ChangeTimeline>),
    /// A `timeline` key whose value is not a `ChangeTimeline` — counted on
    /// `/journey/health`, never stored.
    Unparseable(String),
}

/// The timeline of an execute-with-diff response, at the top level (the
/// relay body, an `ActionDiffResult`) or under `data` (the in-process
/// server's `success(result)` envelope, and the guarded failure shape). A
/// JSON `null` is [`DiffTimeline::Absent`].
pub(crate) fn diff_timeline(response: &serde_json::Value) -> DiffTimeline {
    let raw = response
        .get("timeline")
        .or_else(|| response.get("data").and_then(|d| d.get("timeline")))
        .filter(|v| !v.is_null());
    match raw {
        None => DiffTimeline::Absent,
        Some(v) => match serde_json::from_value::<ChangeTimeline>(v.clone()) {
            Ok(t) => DiffTimeline::Parsed(Box::new(t.for_ledger())),
            Err(e) => DiffTimeline::Unparseable(e.to_string()),
        },
    }
}

/// An execute-with-diff: a pending edge like every other action, carrying
/// the diff's outcome hint and its interaction timeline (plan Phase 4 — the
/// row this edge closes into stores `timeline.for_ledger()`).
pub(crate) fn record_diff(
    pg_db: Arc<PgDb>,
    key: CursorKey,
    request_body: &serde_json::Value,
    response: &serde_json::Value,
    provenance: Provenance,
    failed: bool,
) {
    let timeline = match diff_timeline(response) {
        DiffTimeline::Absent => None,
        DiffTimeline::Parsed(t) => Some(t),
        DiffTimeline::Unparseable(e) => {
            health::record_timeline_unparseable(e);
            None
        }
    };
    enqueue_edge_observation(
        pg_db,
        JourneyEvent::Action {
            key,
            provenance,
            action: ActionSpec::with_diff(request_body),
            hint: diff_outcome_hint(response, failed),
            timeline,
            hold: None,
            at: Instant::now(),
        },
    );
}

/// The snapshot inside a body: the SDK `{success, data}` envelope's `data`
/// when it is an object, else the body itself.
pub(crate) fn snapshot_view(body: &serde_json::Value) -> &serde_json::Value {
    match body.get("data") {
        Some(inner) if inner.is_object() => inner,
        _ => body,
    }
}

async fn run_worker(pg_db: Arc<PgDb>, mut rx: mpsc::Receiver<JourneyEvent>) {
    let mut cursors = Cursors::default();
    loop {
        let Some(event) = next_event(&mut rx, &cursors).await else {
            break;
        };
        process_event(&pg_db, &mut cursors, event).await;
        health::set_pending_open(cursors.pending_count() as u64);
    }
}

/// The worker's next event. A held edge (D4) must close even when no further
/// event arrives for its cursor, so the worker also wakes at
/// [`Cursors::next_hold_deadline`] (a hold's deadline plus `HOLD_GRACE`) and
/// sweeps. `biased`: an event already queued — typically the snapshot taken
/// inside the window — is always processed before the timer's sweep.
pub(crate) async fn next_event(
    rx: &mut mpsc::Receiver<JourneyEvent>,
    cursors: &Cursors,
) -> Option<JourneyEvent> {
    match cursors.next_hold_deadline() {
        Some(wake) => tokio::select! {
            biased;
            ev = rx.recv() => ev,
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(wake)) => {
                Some(JourneyEvent::Sweep)
            }
        },
        None => rx.recv().await,
    }
}

async fn process_event(pg: &PgDb, cursors: &mut Cursors, event: JourneyEvent) {
    match event {
        JourneyEvent::Action {
            key,
            provenance,
            action,
            hint,
            timeline,
            hold,
            at,
        } => {
            if let Some(displaced) =
                cursors.open_held_with_timeline(&key, &action, provenance, hint, at, hold, timeline)
            {
                write_edge(pg, displaced).await;
            }
        }
        JourneyEvent::Snapshot {
            key,
            app_version,
            snapshot,
            taken_at,
        } => {
            let node = resolve_node(pg, &key.app_id, app_version, Arc::clone(&snapshot)).await;
            let affordances = extract_affordances(snapshot_view(&snapshot));
            let observed = Observed {
                node: node.clone(),
                digest: affordance_digest(&affordances),
            };
            let closed = cursors.observe_taken(
                &key,
                observed,
                affordances.clone(),
                taken_at,
                Instant::now(),
            );
            let run_id = closed.as_ref().and_then(|d| d.provenance.run_id.clone());
            if let Some(draft) = closed {
                write_edge(pg, draft).await;
            }
            write_frontier(pg, &key.app_id, &node, &affordances, run_id).await;
        }
        JourneyEvent::Sweep => {
            for draft in cursors.sweep(Instant::now()) {
                write_edge(pg, draft).await;
            }
        }
        JourneyEvent::Forget { key, reply } => {
            if let Some(draft) = cursors.forget(&key) {
                write_edge(pg, draft).await;
            }
            let _ = reply.send(());
        }
        JourneyEvent::Barrier { key, reply } => {
            // Every earlier event has been fully processed (writes awaited)
            // by the time this one is dequeued. A dropped receiver is fine.
            let _ = reply.send(NodeReading {
                node: cursors.last_node(&key),
                snapshots: cursors.snapshots_seen(&key),
            });
        }
    }
    for draft in cursors.evict_over_cap() {
        write_edge(pg, draft).await;
    }
}

/// One-shot gate for the spec-lookup warning (a configuration fact that would
/// otherwise repeat on every snapshot).
fn should_warn_spec_lookup_once() -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    WARNED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

/// Resolve a snapshot to its node (Phase 0 decision 1): evaluate the ONE page
/// spec matched to the snapshot's page against the snapshot in hand. Never
/// fetches a snapshot; runs only on the worker, and the CPU-bound parse and
/// evaluation run on a blocking thread over the shared snapshot (no copy).
async fn resolve_node(
    pg: &PgDb,
    app_id: &str,
    app_version: Option<String>,
    snapshot: Arc<serde_json::Value>,
) -> JourneyNode {
    let identity = page_identity(snapshot_view(&snapshot));
    if identity.template_untrusted {
        health::record_template_untrusted();
    }
    let lookup = match identity.spec_lookup_label.clone() {
        None => SpecLookup::NoSpec,
        Some(page_id) => {
            match crate::spec_api::spec_check::load_page_spec(pg, app_id, &page_id).await {
                Ok(None) => SpecLookup::NoSpec,
                Err(_) => {
                    // Neither the looked-up id nor the error is logged: the id
                    // can be the slugged URL path, and the error can name the
                    // spec file made from it.
                    if should_warn_spec_lookup_once() {
                        warn!(
                            "journey::capture: spec lookup for app {} page {} failed; \
                             the node is recorded unmodelled. Warned once per process.",
                            app_id,
                            identity.page_label.as_deref().unwrap_or("(undeclared)")
                        );
                    }
                    SpecLookup::NoSpec
                }
                Ok(Some(loaded)) => {
                    let app_id = app_id.to_string();
                    let snap = Arc::clone(&snapshot);
                    let evaluated = tokio::task::spawn_blocking(move || {
                        evaluate_present_states(snapshot_view(&snap), &loaded, app_id, app_version)
                    })
                    .await;
                    match evaluated {
                        Ok(Some(present_state_ids)) => SpecLookup::Evaluated {
                            spec_id: page_id,
                            present_state_ids,
                        },
                        // Not a canonical control snapshot, or the blocking
                        // task failed: a spec exists but was not evaluated.
                        Ok(None) | Err(_) => SpecLookup::NotEvaluable { spec_id: page_id },
                    }
                }
            }
        }
    };
    build_node(&identity, &lookup)
}

/// Parse the snapshot (borrowing, not copying) and evaluate the loaded spec
/// against it. `None` when the snapshot is not the canonical control shape.
fn evaluate_present_states(
    snapshot: &serde_json::Value,
    loaded: &crate::spec_api::spec_check::LoadedPageSpec,
    app_id: String,
    app_version: Option<String>,
) -> Option<Vec<String>> {
    use serde::Deserialize;
    let parsed = qontinui_types::ui_bridge::UIBridgeSnapshot::deserialize(snapshot).ok()?;
    let fingerprint = qontinui_types::spec_check::BridgeFingerprint {
        app_id,
        app_version,
        route: None,
        bridge_version: None,
        snapshot_timestamp: String::new(),
        element_count: parsed.elements.len() as u32,
    };
    let result = crate::spec_api::spec_check::evaluate_loaded(&parsed, loaded, fingerprint);
    Some(present_state_ids(&result))
}

/// Get a pooled connection and the probe's answer, or record why not.
async fn writable_connection(pg: &PgDb) -> Option<deadpool_postgres::Object> {
    let conn = match pg.pool().get().await {
        Ok(c) => c,
        Err(e) => {
            health::record_write_failure(format!("PG pool error: {e}"));
            return None;
        }
    };
    let probe = journey_schema_supported(&conn).await;
    match probe {
        SchemaProbe::Present => Some(conn),
        SchemaProbe::Absent { .. } | SchemaProbe::Failed { .. } => {
            health::record_not_written();
            None
        }
    }
}

async fn write_edge(pg: &PgDb, mut draft: EdgeDraft) {
    let timeline = draft.timeline.take();
    let obs = finalize(draft);
    let binds = match edge_insert(&obs, timeline.as_deref()) {
        Ok(b) => b,
        Err(e) => {
            health::record_write_failure(e);
            return;
        }
    };
    let Some(conn) = writable_connection(pg).await else {
        return;
    };
    let params: [&(dyn tokio_postgres::types::ToSql + Sync); EDGE_WRITE_BINDS] = [
        &binds.id,
        &binds.observed_at,
        &binds.app_id,
        &binds.app_version,
        &binds.runner_build_id,
        &binds.runner_instance,
        &binds.run_id,
        &binds.run_kind,
        &binds.from_node,
        &binds.to_node,
        &binds.trigger,
        &binds.outcome,
        &binds.from_node_key,
        &binds.target_fingerprint,
        &binds.target_role,
        &binds.declared_effect,
        &binds.timeline,
    ];
    match conn.query_one(EDGE_WRITE_SQL, &params).await {
        Ok(row) => {
            let cleared = row.try_get::<_, i64>(1).unwrap_or(0);
            health::record_edge_written(cleared.max(0) as u64, binds.timeline.is_some());
        }
        Err(e) => {
            health::record_write_failure(crate::database::pg::pg_err("journey edge insert", &e));
        }
    }
}

async fn write_frontier(
    pg: &PgDb,
    app_id: &str,
    node: &JourneyNode,
    affordances: &AffordanceIndex,
    run_id: Option<String>,
) {
    let batch = match frontier::frontier_batch(app_id, node, affordances, run_id) {
        Ok(Some(b)) => b,
        Ok(None) => return,
        Err(e) => {
            health::record_write_failure(e);
            return;
        }
    };
    let Some(conn) = writable_connection(pg).await else {
        return;
    };
    let params: [&(dyn tokio_postgres::types::ToSql + Sync); frontier::FRONTIER_UPSERT_BINDS] = [
        &batch.app_id,
        &batch.node_key,
        &batch.node,
        &batch.run_id,
        &batch.fingerprints,
        &batch.roles,
        &batch.effects,
        &batch.reasons,
    ];
    match conn.execute(frontier::FRONTIER_UPSERT_SQL, &params).await {
        Ok(n) => health::record_frontier_upserted(n),
        Err(e) => {
            health::record_write_failure(crate::database::pg::pg_err("journey frontier upsert", &e))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journey::cursor::resolve_trigger;

    #[test]
    fn a_passive_event_refused_at_the_reserve_is_a_closing_snapshot_never_a_refused_relay() {
        // `refusedTotal` counts relays the observe ROUTE refused. A passive
        // event refused here is the closing snapshot of a relay the route
        // already ACCEPTED, so it is counted on its own counter.
        let src = include_str!("capture.rs");
        let body = src
            .split("pub(crate) fn enqueue_edge_observation(")
            .nth(1)
            .and_then(|b| b.split("\n}\n").next())
            .expect("enqueue_edge_observation's body");
        let reserve = body
            .split("Err(NotQueued::Reserve)")
            .nth(1)
            .and_then(|b| b.split("Err(NotQueued::Full)").next())
            .expect("the reserve arm");
        assert!(
            reserve.contains("health::record_passive_snapshot_refused("),
            "{reserve}"
        );
        assert!(
            !reserve.contains("record_passive_refused("),
            "a refused closing snapshot must not count as a refused relay: {reserve}"
        );
    }
    use crate::journey::node::{Affordance, ElementAffordance};
    use qontinui_types::ir::IrEffect;
    use qontinui_types::journey::ChokePoint;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn key() -> CursorKey {
        CursorKey {
            app_id: "qontinui-web".into(),
            runner_instance: "primary".into(),
            scope: None,
            explorer: false,
        }
    }

    fn node(spec: &str, states: &[&str]) -> JourneyNode {
        JourneyNode::new(
            Some(spec.to_string()),
            states.iter().map(|s| s.to_string()),
            None,
            None,
        )
    }

    fn seen(spec: &str, states: &[&str]) -> Observed {
        Observed {
            node: node(spec, states),
            digest: "d".into(),
        }
    }

    fn click(id: &str) -> ActionSpec {
        ActionSpec::element(id, "click", ChokePoint::ElementAction)
    }

    fn affordances_with(id: &str, fp: &str) -> AffordanceIndex {
        let mut idx = AffordanceIndex::default();
        idx.elements.insert(
            id.to_string(),
            ElementAffordance {
                affordance: Affordance {
                    fingerprint: fp.to_string(),
                    role: Some("button".into()),
                    declared_effect: Some(IrEffect::Write),
                    navigation: false,
                },
                action_effects: BTreeMap::new(),
                offers_click: true,
                menu_item: false,
            },
        );
        idx
    }

    // ---- row construction -------------------------------------------------

    #[test]
    fn an_unobserved_edge_binds_sql_null_never_json_null() {
        let now = Instant::now();
        let mut c = Cursors::default();
        c.observe(&key(), seen("a", &["1"]), AffordanceIndex::default(), now);
        c.open(&key(), &click("x"), Provenance::default(), None, now);
        let displaced = c
            .open(&key(), &click("y"), Provenance::default(), None, now)
            .unwrap();
        let binds = edge_insert(&finalize(displaced), None).expect("a valid row");
        assert_eq!(binds.to_node, None, "to_node must bind SQL NULL");
        assert_ne!(binds.to_node, Some(serde_json::Value::Null));
        assert_eq!(binds.outcome, "to_node_unobserved");
    }

    #[test]
    fn an_observed_edge_binds_its_nodes_as_objects() {
        let now = Instant::now();
        let mut c = Cursors::default();
        c.observe(
            &key(),
            seen("a", &["1"]),
            affordances_with("x", "fp-x"),
            now,
        );
        c.open(&key(), &click("x"), Provenance::default(), None, now);
        let edge = c
            .observe(&key(), seen("b", &["2"]), AffordanceIndex::default(), now)
            .unwrap();
        let binds = edge_insert(&finalize(edge), None).unwrap();
        assert!(binds.from_node.is_object());
        assert!(binds.to_node.as_ref().is_some_and(|v| v.is_object()));
        assert!(binds.trigger.is_object());
        assert_eq!(binds.from_node_key, "a#1");
        assert_eq!(binds.target_fingerprint.as_deref(), Some("fp-x"));
        assert_eq!(binds.run_kind, "agent_action");
        assert_eq!(binds.runner_build_id, RUNNER_BUILD_ID);
        assert!(chrono::DateTime::parse_from_rfc3339(&binds.observed_at).is_ok());
        assert!(uuid::Uuid::parse_str(&binds.id).is_ok());
    }

    #[test]
    fn the_rows_run_kind_is_the_provenances() {
        // Phase 3: an explorer or passive edge is not an agent action.
        for (kind, wire) in [
            (RunKind::AgentAction, "agent_action"),
            (RunKind::Explorer, "explorer"),
            (RunKind::PassiveSession, "passive_session"),
        ] {
            let now = Instant::now();
            let mut c = Cursors::default();
            c.observe(&key(), seen("a", &["1"]), AffordanceIndex::default(), now);
            let provenance = Provenance {
                run_id: Some("run-9".into()),
                run_kind: kind,
                ..Default::default()
            };
            c.open(&key(), &click("x"), provenance, None, now);
            let edge = c
                .observe(&key(), seen("b", &["2"]), AffordanceIndex::default(), now)
                .unwrap();
            let binds = edge_insert(&finalize(edge), None).unwrap();
            assert_eq!(binds.run_kind, wire);
            assert_eq!(binds.run_id.as_deref(), Some("run-9"));
        }
    }

    #[test]
    fn a_contract_violation_is_an_error_not_a_row() {
        // A pageLabel carrying a '/' is the schemas crate's tripwire for a
        // leaked path; the producer must refuse the row, and the caller
        // counts the refusal.
        let bad = JourneyNode::new(
            None,
            Vec::<String>::new(),
            None,
            Some("search/secret".into()),
        );
        let draft = EdgeDraft {
            key: key(),
            provenance: Provenance::default(),
            from_node: bad,
            to_node: Some(node("a", &["1"])),
            trigger: resolve_trigger(&click("x"), &AffordanceIndex::default()),
            outcome: EdgeOutcome::Changed,
            timeline: None,
        };
        let err = edge_insert(&finalize(draft), None).expect_err("validation must refuse it");
        assert!(err.contains("contract validation"), "{err}");
    }

    #[test]
    fn edge_write_binds_match_the_sql() {
        let max = (1..=40)
            .rev()
            .find(|n| EDGE_WRITE_SQL.contains(&format!("${n}")))
            .unwrap_or(0);
        assert_eq!(max, EDGE_WRITE_BINDS);
        for n in 1..=EDGE_WRITE_BINDS {
            assert!(EDGE_WRITE_SQL.contains(&format!("${n}")), "${n} unused");
        }
    }

    #[test]
    fn edge_write_sql_names_the_contract_columns_and_casts() {
        for needle in [
            "INSERT INTO project.journey_edge_observations",
            "(id, observed_at, app_id, app_version, runner_build_id, runner_instance,",
            "run_id, run_kind, from_node, to_node, trigger, outcome, timeline)",
            "$1::text::uuid",
            "$2::text::timestamptz",
            "$9::jsonb, $10::jsonb, $11::jsonb",
            "DELETE FROM project.journey_frontier",
            "f.affordance_fingerprint = $14",
            "$12 IN ('changed', 'no_change', 'settle_timeout')",
            "WHERE $12 = 'error'",
            "SET node = EXCLUDED.node,\n           reason = 'activation_failed'",
        ] {
            assert!(EDGE_WRITE_SQL.contains(needle), "missing {needle:?}");
        }
        assert!(
            EDGE_WRITE_SQL.contains("$12, $17::jsonb)"),
            "the timeline column binds $17 as jsonb"
        );
    }

    #[test]
    fn schema_probe_is_schema_qualified_and_reads() {
        assert!(
            JOURNEY_SCHEMA_PROBE_SQL.contains("to_regclass('project.journey_edge_observations')")
        );
        assert!(JOURNEY_SCHEMA_PROBE_SQL.contains("to_regclass('project.journey_frontier')"));
        assert!(!JOURNEY_SCHEMA_PROBE_SQL.contains("information_schema"));
        assert_eq!(JOURNEY_READ_PROBE_SQL.matches("LIMIT 1").count(), 2);
    }

    #[test]
    fn a_client_error_opens_no_edge() {
        use crate::mcp::types::ApiResponse;
        use axum::http::StatusCode;
        use axum::Json;
        let refused: Result<Json<ApiResponse<serde_json::Value>>, _> = Err((
            StatusCode::NOT_FOUND,
            Json(ApiResponse::<()>::error("nope".to_string())),
        ));
        assert_eq!(control_action_verdict(&refused), None);
        let failed: Result<Json<ApiResponse<serde_json::Value>>, _> = Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiResponse::<()>::error("boom".to_string())),
        ));
        assert_eq!(control_action_verdict(&failed), Some(true));
        let ok: Result<_, (StatusCode, Json<ApiResponse<()>>)> =
            Ok(Json(ApiResponse::success(serde_json::json!({}))));
        assert_eq!(control_action_verdict(&ok), Some(false));
    }

    // ---- N2 / N3: where an SDK action landed ---------------------------------

    #[test]
    fn with_no_app_connected_only_a_fallback_route_lands_on_the_runner() {
        let ok = json!({"success": true});
        let (key, version) = sdk_action_target(None, Some("t1"), true, &ok)
            .expect("the IPC fallback acted on the runner webview");
        assert_eq!(key.app_id, crate::spec_api::storage::RUNNER_APP_ID);
        assert_eq!(
            key.scope, None,
            "the runner's main window, not the relay tab"
        );
        assert_eq!(version, None);
        let failed = json!({"success": false, "error": "No active SDK app connection"});
        assert!(
            sdk_action_target(None, Some("t1"), false, &failed).is_none(),
            "a route with no fallback reached nothing: no edge"
        );
        assert!(sdk_action_target(None, None, false, &ok).is_none());
    }

    #[test]
    fn with_an_app_connected_the_fallback_flag_is_irrelevant() {
        for ipc_fallback in [true, false] {
            let (key, version) = sdk_action_target(
                Some(("qontinui-web".into(), Some("1.0".into()))),
                Some("t1"),
                ipc_fallback,
                &json!({"success": false, "error": "boom"}),
            )
            .unwrap();
            assert_eq!(
                (key.app_id.as_str(), key.scope.as_deref()),
                ("qontinui-web", Some("t1"))
            );
            assert_eq!(version.as_deref(), Some("1.0"));
        }
    }

    #[test]
    fn only_transport_and_tab_refusals_record_nothing() {
        let transport =
            json!({"success": false, "code": "SDK_DISPATCH_FAILED", "failure_origin": "transport"});
        let app = json!({"success": false, "code": "ELEMENT_DISABLED", "failure_origin": "app"});
        assert!(sdk_action_target(None, None, true, &transport).is_none());
        assert!(sdk_action_target(Some(("a".into(), None)), None, false, &transport).is_none());
        assert!(
            sdk_action_target(Some(("a".into(), None)), None, false, &app).is_some(),
            "an app-origin failure reached the app: an error edge"
        );
    }

    #[test]
    fn a_runner_rejection_on_a_fallback_route_records_nothing() {
        use axum::http::StatusCode;
        // e1, send-keys fallback: the keyboard handler's 4xx is a rejection…
        let rejected = tag_runner_rejection(
            json!({"success": false, "error": "unknown target"}),
            StatusCode::BAD_REQUEST,
        );
        assert!(sdk_refusal(&rejected));
        assert!(sdk_action_target(None, None, true, &rejected).is_none());
        // …while a 5xx was an attempt that failed: an error edge.
        let failed = tag_runner_rejection(
            json!({"success": false, "error": "ipc timeout"}),
            StatusCode::INTERNAL_SERVER_ERROR,
        );
        assert!(!sdk_refusal(&failed));
        assert!(sdk_action_target(None, None, true, &failed).is_some());
        // e1, navigate fallback: a NotNavigable / UnroutedPage rejection
        // carries the runner origin, so it records nothing either.
        let not_navigable = json!({
            "success": false,
            "error": "not navigable",
            "failure_origin": RUNNER_REJECTION_ORIGIN,
            "error_detail": {"code": "INVALID_REQUEST"}
        });
        assert!(sdk_action_target(None, None, true, &not_navigable).is_none());
    }

    #[test]
    fn the_sdk_scope_comes_from_the_query_then_the_body() {
        let mut q = std::collections::HashMap::new();
        assert_eq!(
            sdk_request_scope(&q, Some(&json!({"targetTabId": "b"}))).as_deref(),
            Some("b")
        );
        q.insert("tabId".to_string(), "a".to_string());
        assert_eq!(
            sdk_request_scope(&q, Some(&json!({"tabId": "b"}))).as_deref(),
            Some("a")
        );
        assert_eq!(
            sdk_request_scope(&std::collections::HashMap::new(), None),
            None
        );
    }

    // ---- M2: filtered snapshots ----------------------------------------------

    #[test]
    fn a_filtered_snapshot_is_never_recorded() {
        let q = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<std::collections::HashMap<_, _>>()
        };
        assert!(!snapshot_query_is_filtered(&q(&[])));
        assert!(!snapshot_query_is_filtered(&q(&[
            ("visibleOnly", "false"),
            ("tabId", "t1")
        ])));
        assert!(snapshot_query_is_filtered(&q(&[("visibleOnly", "1")])));
        assert!(snapshot_query_is_filtered(&q(&[(
            "currentRouteOnly",
            "TRUE"
        )])));
        assert!(snapshot_query_is_filtered(&q(&[(
            "with_disabled_only",
            "true"
        )])));
        assert!(snapshot_query_is_filtered(&q(&[("recency", "5000")])));
    }

    // ---- m3: SDK refusals record nothing ------------------------------------

    #[test]
    fn a_relay_tab_refusal_is_not_an_action() {
        assert!(sdk_refusal(
            &json!({"success": false, "code": "TAB_NOT_FOUND"})
        ));
        assert!(sdk_refusal(
            &json!({"success": false, "error": {"code": "TAB_STALE"}})
        ));
        assert!(sdk_refusal(&json!({"data": {"errorCode": "TAB_STALE"}})));
        assert!(!sdk_refusal(
            &json!({"success": false, "error": "click missed"})
        ));
        assert!(!sdk_refusal(&json!({"success": true})));
    }

    // ---- diff outcome hint (M5, m4) -----------------------------------------

    #[test]
    fn diff_hint_follows_the_route_failure_rule() {
        let ok = json!({"actionSuccess": true, "settleTimedOut": false});
        assert_eq!(diff_outcome_hint(&ok, false), None);
        assert_eq!(
            diff_outcome_hint(&ok, true),
            Some(EdgeOutcome::Error),
            "success:false"
        );
        let action_failed = json!({"success": true, "data": {"actionSuccess": false}});
        assert_eq!(
            diff_outcome_hint(&action_failed, false),
            Some(EdgeOutcome::Error)
        );
        let settle = json!({"data": {"actionSuccess": true, "settleTimedOut": true}});
        assert_eq!(
            diff_outcome_hint(&settle, false),
            Some(EdgeOutcome::SettleTimeout)
        );
        let relay = json!({"actionResult": {}, "diff": {}});
        assert_eq!(
            diff_outcome_hint(&relay, false),
            None,
            "absent means undecided"
        );
    }

    /// M5: ONE node-identity source. The same page, seen through the control
    /// snapshot route and through the SDK's `{success, data}` envelope,
    /// resolves to one key — and a diff-path action closes onto that key.
    #[test]
    fn the_same_page_resolves_to_one_key_regardless_of_path() {
        let page = json!({
            "activeTab": "settings",
            "page": {"pathname": "/", "route": {"pattern": "/settings"}},
            "elements": [{"id": "b", "label": "Save", "actions": ["click"]}]
        });
        let enveloped = json!({"success": true, "data": page.clone()});
        let control = build_node(&page_identity(snapshot_view(&page)), &SpecLookup::NoSpec);
        let sdk = build_node(
            &page_identity(snapshot_view(&enveloped)),
            &SpecLookup::NoSpec,
        );
        assert_eq!(control.key(), sdk.key());
        assert_eq!(
            affordance_digest(&extract_affordances(snapshot_view(&page))),
            affordance_digest(&extract_affordances(snapshot_view(&enveloped)))
        );

        let now = Instant::now();
        let mut c = Cursors::default();
        let observed = |n: &JourneyNode, v: &serde_json::Value| Observed {
            node: n.clone(),
            digest: affordance_digest(&extract_affordances(snapshot_view(v))),
        };
        c.observe(
            &key(),
            observed(&control, &page),
            extract_affordances(&page),
            now,
        );
        c.open(
            &key(),
            &ActionSpec::with_diff(&json!({"elementId": "b", "action": "click"})),
            Provenance::default(),
            diff_outcome_hint(&json!({"actionSuccess": true}), false),
            now,
        );
        let edge = c
            .observe(
                &key(),
                observed(&sdk, &enveloped),
                extract_affordances(snapshot_view(&enveloped)),
                now,
            )
            .unwrap();
        assert_eq!(edge.from_node.key(), edge.to_node.unwrap().key());
        assert_eq!(edge.outcome, EdgeOutcome::NoChange);
    }

    // ---- schema probe cache (M1) --------------------------------------------

    #[test]
    fn a_failed_probe_is_not_cached_past_the_backoff() {
        let t0 = std::time::Instant::now();
        let failed = SchemaProbe::Failed {
            error: "connection reset".into(),
        };
        let cache = cache_after(&failed, t0);
        assert_eq!(
            cached_answer(&cache, t0 + std::time::Duration::from_secs(1)),
            Some(failed.clone()),
            "inside the backoff the failure is reused (no probe storm)"
        );
        assert_eq!(
            cached_answer(&cache, t0 + PROBE_RETRY_BACKOFF),
            None,
            "after the backoff the next call probes again"
        );
    }

    #[test]
    fn present_and_absent_are_settled() {
        let t0 = std::time::Instant::now();
        let later = t0 + std::time::Duration::from_secs(86_400);
        for answer in [
            SchemaProbe::Present,
            SchemaProbe::Absent {
                missing: vec!["project.journey_frontier"],
            },
        ] {
            assert_eq!(
                cached_answer(&cache_after(&answer, t0), later),
                Some(answer)
            );
        }
        assert_eq!(cached_answer(&ProbeCache::Unprobed, t0), None);
    }

    // ---- D4: the worker's hold timer -----------------------------------------

    /// The review's race: a snapshot requested inside the window (4.8 s) that
    /// answers after the deadline (5.3 s) must close the edge as `changed`.
    /// Drives the worker's own event source: with the timer ALREADY due, the
    /// queued snapshot still comes first (`biased`), and only with nothing
    /// queued does the timer's sweep close the hold as unobserved.
    #[tokio::test(start_paused = true)]
    async fn the_hold_timer_never_beats_an_in_window_snapshot() {
        use crate::journey::cursor::{HoldRule, HOLD_GRACE, HOLD_WINDOW};
        use std::time::Duration;
        // A hold that began long enough ago that its timer is already due.
        let began = Instant::now() - (HOLD_WINDOW + HOLD_GRACE + Duration::from_secs(1));
        let navigate = ActionSpec::navigation(
            "navigate",
            qontinui_types::journey::NavigationTriggerKind::Push,
        );
        let mut c = Cursors::default();
        c.observe(
            &key(),
            seen("home", &["idle"]),
            AffordanceIndex::default(),
            began,
        );
        c.open_held(
            &key(),
            &navigate,
            Provenance::default(),
            None,
            began,
            Some(HoldRule::UntilChanged),
        );
        assert!(
            c.next_hold_deadline().is_some_and(|w| w <= Instant::now()),
            "timer due"
        );

        let (tx, mut rx) = mpsc::channel(4);
        let taken_at = began + Duration::from_millis(4800);
        // `tokio::select!` without `biased;` polls its branches in a RANDOM
        // order, so one draw catches a revert only half the time. 32 draws
        // with a re-queued snapshot each make a revert fail with probability
        // 1 - 2^-32.
        for draw in 0..32 {
            tx.send(JourneyEvent::Snapshot {
                key: key(),
                app_version: None,
                snapshot: Arc::new(json!({})),
                taken_at,
            })
            .await
            .unwrap();
            assert!(
                matches!(
                    next_event(&mut rx, &c).await,
                    Some(JourneyEvent::Snapshot { .. })
                ),
                "draw {draw}: the queued snapshot must be served before the due timer"
            );
        }
        tx.send(JourneyEvent::Snapshot {
            key: key(),
            app_version: None,
            snapshot: Arc::new(json!({})),
            taken_at,
        })
        .await
        .unwrap();
        let Some(JourneyEvent::Snapshot { taken_at: t, .. }) = next_event(&mut rx, &c).await else {
            panic!("the queued snapshot must be served before the due timer");
        };
        let edge = c
            .observe_taken(
                &key(),
                Observed {
                    node: node("detail", &["open"]),
                    digest: "d2".into(),
                },
                AffordanceIndex::default(),
                t,
                began + Duration::from_millis(5300),
            )
            .expect("an in-window change closes the held edge");
        assert_eq!(edge.outcome, EdgeOutcome::Changed);

        // Nothing queued: the due timer yields a Sweep, which closes a hold
        // past its deadline plus the grace as unobserved.
        c.open_held(
            &key(),
            &navigate,
            Provenance::default(),
            None,
            began,
            Some(HoldRule::UntilChanged),
        );
        assert!(matches!(
            next_event(&mut rx, &c).await,
            Some(JourneyEvent::Sweep)
        ));
        let swept = c.sweep(Instant::now());
        assert_eq!(swept.len(), 1);
        assert_eq!(swept[0].outcome, EdgeOutcome::ToNodeUnobserved);
    }

    // ---- D6: runner_instance ------------------------------------------------

    #[test]
    fn runner_instance_reads_temp_for_a_test_id() {
        let id = "test-6f1c2a9e-0d4b-4f6e-9a51-3c2b7d8e9f00";
        assert_eq!(resolve_runner_instance(None, Some(id), None, false), "temp");
        // The supervisor names a temp runner by its id, so the instance name
        // alone classifies it too.
        assert_eq!(resolve_runner_instance(None, None, Some(id), true), "temp");
    }

    #[test]
    fn runner_instance_order() {
        assert_eq!(
            resolve_runner_instance(Some("canary"), Some("test-1"), Some("x"), true),
            "canary",
            "an explicit role wins"
        );
        assert_eq!(
            resolve_runner_instance(Some("  "), Some("named-blue"), None, true),
            "named",
            "a blank role is no role"
        );
        assert_eq!(
            resolve_runner_instance(None, Some("some-external"), Some("Blue Theme"), true),
            "named",
            "an unclassifiable id falls through to the instance name"
        );
        assert_eq!(resolve_runner_instance(None, None, None, true), "secondary");
        assert_eq!(resolve_runner_instance(None, None, None, false), "primary");
        assert_eq!(
            resolve_runner_instance(None, Some("primary"), None, false),
            "primary"
        );
    }

    // ---- D4: fire-and-forget detection ---------------------------------------

    /// The explorer's rewrite of an event must carry what the cursor decides
    /// by: a dropped `hold` would close a navigate on the page it left.
    #[tokio::test]
    async fn an_event_rescoped_to_the_explorer_keeps_its_hold_and_its_times() {
        let at = Instant::now();
        let action = || JourneyEvent::Action {
            key: key(),
            provenance: Provenance::default(),
            action: click("x"),
            hint: None,
            timeline: None,
            hold: Some(HoldRule::UntilChanged),
            at,
        };
        let snapshot = || JourneyEvent::Snapshot {
            key: key(),
            app_version: None,
            snapshot: Arc::new(json!({})),
            taken_at: at,
        };
        let inside = as_explorer(ExplorerRun::new("r"), async {
            [scoped(action()), scoped(snapshot())]
        })
        .await;
        for (events, explorer) in [
            (inside, true),
            ([scoped(action()), scoped(snapshot())], false),
        ] {
            let [a, s] = events;
            let JourneyEvent::Action {
                key, hold, at: t, ..
            } = a
            else {
                panic!("an action stays an action");
            };
            assert_eq!(
                (key.explorer, hold, t),
                (explorer, Some(HoldRule::UntilChanged), at)
            );
            let JourneyEvent::Snapshot { key, taken_at, .. } = s else {
                panic!("a snapshot stays a snapshot");
            };
            assert_eq!((key.explorer, taken_at), (explorer, at));
        }
    }

    #[test]
    fn only_an_explicit_executed_false_is_fire_and_forget() {
        assert!(delivered_unexecuted(&json!({
            "success": true, "fireAndForget": true, "delivered": true, "executed": false
        })));
        assert!(delivered_unexecuted(
            &json!({"success": true, "data": {"delivered": true, "executed": false}})
        ));
        assert!(!delivered_unexecuted(&json!({"success": true})));
        assert!(!delivered_unexecuted(
            &json!({"success": true, "data": {"executed": true}})
        ));
    }

    // ---- privacy -----------------------------------------------------------

    /// Typed text never reaches a row: the sentinel is typed through an action
    /// request, sits in an input's value in both snapshots, AND is the URL
    /// path's last segment — and appears in no serialized edge or frontier
    /// row.
    #[test]
    fn a_typed_sentinel_appears_in_no_row() {
        const SENTINEL: &str = "zz-sentinel-8f3a91";
        let request = json!({"action": "type", "params": {"text": SENTINEL}});
        let action_name = request["action"].as_str().unwrap();
        let spec = ActionSpec::element("search-box", action_name, ChokePoint::ElementAction);

        let snapshot = |value: &str| {
            json!({
                "page": {
                    "pathname": format!("/search/{SENTINEL}"),
                    "url": format!("http://app.local/search/{SENTINEL}")
                },
                "elements": [{
                    "id": "search-box", "type": "input", "role": "searchbox",
                    "label": "Search", "value": value, "text": value,
                    "actions": ["type", "click"]
                }]
            })
        };
        let before = snapshot("");
        let after = snapshot(SENTINEL);

        let now = Instant::now();
        let mut c = Cursors::default();
        let from = build_node(&page_identity(&before), &SpecLookup::NoSpec);
        let from_aff = extract_affordances(&before);
        c.observe(
            &key(),
            Observed {
                node: from.clone(),
                digest: affordance_digest(&from_aff),
            },
            from_aff.clone(),
            now,
        );
        c.open(&key(), &spec, Provenance::default(), None, now);
        let to = build_node(&page_identity(&after), &SpecLookup::NoSpec);
        let to_aff = extract_affordances(&after);
        let edge = c
            .observe(
                &key(),
                Observed {
                    node: to.clone(),
                    digest: affordance_digest(&to_aff),
                },
                to_aff.clone(),
                now,
            )
            .unwrap();

        let row = serde_json::to_string(&finalize(edge.clone())).unwrap();
        let binds = edge_insert(&finalize(edge), None).unwrap();
        let frontier_after = frontier::frontier_batch("qontinui-web", &to, &to_aff, None)
            .unwrap()
            .unwrap();
        let frontier_before = frontier::frontier_batch("qontinui-web", &from, &from_aff, None)
            .unwrap()
            .unwrap();

        for (what, text) in [
            ("edge row", row),
            ("edge binds", format!("{binds:?}")),
            ("frontier (after)", format!("{frontier_after:?}")),
            ("frontier (before)", format!("{frontier_before:?}")),
        ] {
            assert!(
                !text.contains(SENTINEL),
                "{what} leaked the sentinel: {text}"
            );
        }
        assert_eq!(
            from.page_label, None,
            "a pathname-only page has no pageLabel"
        );
    }

    // -- Phase 4: the stored timeline is the ledger projection --------------

    #[test]
    fn a_stored_timeline_is_the_ledger_projection_with_no_url_path_or_text() {
        use crate::journey::test_fixtures::{page_changed, timeline_json};
        let raw = timeline_json(
            vec![page_changed(
                40,
                "https://app.example/search/sentinel-7f3a?q=sentinel-7f3a",
            )],
            120,
        );
        // Both producers' shapes: the relay's top-level ActionDiffResult and
        // the in-process `{success, data}` envelope.
        for response in [
            serde_json::json!({ "actionSuccess": true, "timeline": raw.clone() }),
            serde_json::json!({ "success": true, "data": { "actionSuccess": true, "timeline": raw.clone() } }),
        ] {
            let DiffTimeline::Parsed(t) = diff_timeline(&response) else {
                panic!("a timeline must parse: {response}");
            };
            let mut c = Cursors::default();
            let now = Instant::now();
            c.open_held_with_timeline(
                &key(),
                &click("x"),
                Provenance::default(),
                None,
                now,
                None,
                Some(t),
            );
            let edge = c
                .observe(&key(), seen("b", &["2"]), AffordanceIndex::default(), now)
                .expect("closed");
            let timeline = edge.timeline.clone();
            let binds = edge_insert(&finalize(edge), timeline.as_deref()).unwrap();
            let stored = binds.timeline.expect("the column is written");
            let text = stored.to_string();
            assert!(
                !text.contains("sentinel-7f3a"),
                "a URL path or query leaked: {text}"
            );
            assert!(!text.contains("clicked Save"), "event prose leaked: {text}");
            assert!(!text.contains("/search"), "{text}");
            // It IS the projection, byte for byte.
            let parsed: qontinui_vision_core::ChangeTimeline =
                serde_json::from_value(raw.clone()).unwrap();
            assert_eq!(stored, serde_json::to_value(parsed.for_ledger()).unwrap());
        }
    }

    #[test]
    fn an_absent_or_garbage_timeline_stores_null() {
        assert_eq!(
            diff_timeline(&serde_json::json!({"actionSuccess": true})),
            DiffTimeline::Absent
        );
        assert_eq!(
            diff_timeline(&serde_json::json!({"timeline": null})),
            DiffTimeline::Absent
        );
        assert!(matches!(
            diff_timeline(&serde_json::json!({"timeline": {"events": "nope"}})),
            DiffTimeline::Unparseable(_)
        ));
        let mut c = Cursors::default();
        let now = Instant::now();
        c.open(&key(), &click("x"), Provenance::default(), None, now);
        let edge = c
            .observe(&key(), seen("b", &["2"]), AffordanceIndex::default(), now)
            .expect("closed");
        assert!(edge.timeline.is_none());
        let binds = edge_insert(&finalize(edge), None).unwrap();
        assert!(binds.timeline.is_none(), "SQL NULL, never a JSON null");
    }

    /// The worker enforces the cursor cap itself, whatever the event: a stream
    /// of made-up `tabId`s cannot grow its map for the life of the process.
    #[tokio::test]
    async fn the_worker_holds_the_cursor_map_to_its_cap() {
        use crate::journey::cursor::{Cursors, Observed, MAX_CURSORS};
        let pg = crate::database::pg::PgDb::new_noop_for_test();
        let mut cursors = Cursors::default();
        let now = std::time::Instant::now();
        let tab = |i: usize| CursorKey::new("worker-cap-app", Some(&format!("tab-{i}")));
        for i in 0..=MAX_CURSORS {
            cursors.observe(
                &tab(i),
                Observed {
                    node: crate::journey::test_fixtures::node("home"),
                    digest: "d".into(),
                },
                crate::journey::node::AffordanceIndex::default(),
                now + std::time::Duration::from_millis(i as u64),
            );
        }
        assert!(cursors.last_node(&tab(0)).is_some(), "one over the cap");
        let (reply, rx) = tokio::sync::oneshot::channel();
        process_event(
            &pg,
            &mut cursors,
            JourneyEvent::Barrier {
                key: tab(MAX_CURSORS),
                reply,
            },
        )
        .await;
        rx.await.expect("the Barrier arm answers");
        assert!(cursors.last_node(&tab(0)).is_none(), "the oldest went");
        assert!(cursors.last_node(&tab(1)).is_some());
    }

    /// The worker's REAL Forget and Barrier arms: after a Forget, a Barrier
    /// reports no node and the unchanged snapshot count; a Forget of a cursor
    /// it never saw answers too.
    #[tokio::test]
    async fn the_workers_forget_and_barrier_arms_forget_the_position() {
        use crate::journey::cursor::{Cursors, Observed};
        let pg = crate::database::pg::PgDb::new_noop_for_test();
        let mut cursors = Cursors::default();
        cursors.observe(
            &key(),
            Observed {
                node: crate::journey::test_fixtures::node("home"),
                digest: "d".into(),
            },
            crate::journey::node::AffordanceIndex::default(),
            std::time::Instant::now(),
        );
        let barrier = |c: &mut Cursors| {
            let (reply, rx) = tokio::sync::oneshot::channel();
            (
                JourneyEvent::Barrier { key: key(), reply },
                rx,
                c.pending_count(),
            )
        };
        let (ev, rx, _) = barrier(&mut cursors);
        process_event(&pg, &mut cursors, ev).await;
        let before = rx.await.unwrap();
        assert!(before.node.is_some());
        assert_eq!(before.snapshots, 1);

        let (reply, done) = tokio::sync::oneshot::channel();
        process_event(
            &pg,
            &mut cursors,
            JourneyEvent::Forget { key: key(), reply },
        )
        .await;
        done.await.expect("the Forget arm answers");

        let (ev, rx, _) = barrier(&mut cursors);
        process_event(&pg, &mut cursors, ev).await;
        let after = rx.await.unwrap();
        assert_eq!(after.node, None, "the position is forgotten");
        assert_eq!(after.snapshots, 1, "the count is monotonic");

        let other = CursorKey::new("never-seen", None);
        let (reply, done) = tokio::sync::oneshot::channel();
        process_event(
            &pg,
            &mut cursors,
            JourneyEvent::Forget { key: other, reply },
        )
        .await;
        done.await.expect("answers for an unknown cursor too");
    }
}
