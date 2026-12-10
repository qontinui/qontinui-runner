//! HTTP adapter for `qontinui_spec_check::evaluate`/`evaluate_batch`.
//!
//! Pure shim layer. No matching logic; no policy logic. Loads specs via
//! `spec_api::storage`, fetches snapshots via `mcp::sdk_client`, then forwards
//! to the crate. Maps `SnapshotFetchError` to HTTP status per §5.9 and
//! un-spec'd pages to `404 SpecError { reason: "spec-not-found" }` per §5.13.
//!
//! Plan: `qontinui-dev-notes/spec-check-v1/03-adapters.md` Steps 1-3.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::stream;
use serde::Deserialize;
use serde_json::json;
use tokio::task::JoinSet;
use tracing::{info, warn};

use crate::mcp::types::ApiState;
use crate::spec_api::events;
use crate::spec_api::responses::SpecError;
use crate::spec_api::storage::{self, RUNNER_APP_ID};
use qontinui_spec_check as spec_check; // crate name = "qontinui-spec-check"
use qontinui_types::spec_api_events::SpecApiEvent;
use qontinui_types::spec_check::{
    ClassificationStatus, MatchOutcome, PolicyEvaluation, SpecCheckPolicy, SpecCheckResult,
    ThresholdConfig,
};
use qontinui_types::ui_bridge::UIBridgeSnapshot; // capital UI; lives in ui_bridge

/// Wall-clock at evaluator entry → end. Carried into `SpecCheckCompleted`'s
/// `total_duration_ms` field. Sync-only — the evaluator itself is sync.
///
/// Stream D threads the request-body `app_id` here, replacing the earlier
/// hardcoded `RUNNER_APP_ID` placeholder. Per-app channel routing inside
/// `events::emit` derives from the variant's `app_id` field.
fn invoke_emit(app_id: &str, snapshot_id: &str, page_ids: Vec<String>, invoked_via: &str) {
    events::emit(SpecApiEvent::SpecCheckInvoked {
        app_id: app_id.to_string(),
        snapshot_id: snapshot_id.to_string(),
        page_ids,
        invoked_via: invoked_via.to_string(),
        at_ms: events::now_ms(),
    });
}

/// Strict-parse a caller-supplied snapshot as the canonical
/// [`UIBridgeSnapshot`].
///
/// ui-bridge >= 0.22.0 emits a canonical SUPERSET on every control-mode
/// path (elements/components carry `identifier`/`state`/`registeredAt`/
/// `mounted`, component actions are `ComponentActionInfo` objects, undoRedo
/// uses `canUndo`/`canRedo`), and serde tolerates the SDK's extra wire
/// fields, so no boundary adapter sits between the wire and the type any
/// more (plan 2026-05-17-sdk-canonical-shape-unification deleted
/// `adapt_supplied_snapshot` + its three shape-patching helpers). A
/// malformed or pre-0.22.0 payload fails loudly with the serde path in the
/// existing 422/502 error surface.
pub(crate) fn parse_supplied_snapshot(
    value: serde_json::Value,
) -> Result<UIBridgeSnapshot, String> {
    serde_json::from_value::<UIBridgeSnapshot>(value)
        .map_err(|e| format!("strict canonical parse: {e}"))
}

/// Roll up a single `SpecCheckResult` (or many) into the `SpecCheckCompleted`
/// counts. `page_count` is the input count — `eval_error_count` is the
/// difference between input and successfully-evaluated results (only meaningful
/// for the batch path).
fn completion_counts(
    results: &[&SpecCheckResult],
    input_page_count: usize,
) -> (usize, usize, usize, usize, f32) {
    let mut perfect = 0;
    let mut partial = 0;
    let mut no_match = 0;
    let mut rate_sum = 0f32;
    for r in results {
        match r.summary.match_outcome {
            MatchOutcome::FullMatch => perfect += 1,
            MatchOutcome::PartialMatch => partial += 1,
            MatchOutcome::NoMatch => no_match += 1,
        }
        rate_sum += r.summary.overall_match_rate;
    }
    let eval_error = input_page_count.saturating_sub(results.len());
    let overall = if results.is_empty() {
        0.0
    } else {
        rate_sum / results.len() as f32
    };
    (perfect, partial, no_match, eval_error, overall)
}

/// Apply app-specific threshold configuration to a spec-check result.
///
/// Updates the result's `classification` and `thresholds_used` fields based on
/// the app's configured thresholds. Also updates per-state classifications in
/// `state_results`.
///
/// If the app is not found or thresholds fail validation, logs a warning and
/// leaves the result unchanged (defaults remain: 0.5/0.8).
fn apply_thresholds_to_result(
    result: &mut SpecCheckResult,
    app_option: Option<&qontinui_types::apps::App>,
) {
    let thresholds = match app_option {
        Some(app) => {
            // Extract thresholds from app; validate they're sensible
            match ThresholdConfig::new(app.red_threshold, app.yellow_threshold) {
                Ok(tc) => tc,
                Err(e) => {
                    warn!("app thresholds validation failed; using defaults: {}", e);
                    ThresholdConfig::default()
                }
            }
        }
        None => {
            // App not found; use defaults (evaluator already set them)
            ThresholdConfig::default()
        }
    };

    // Update overall result classification
    result.classification = thresholds.classify_match_rate(result.summary.overall_match_rate);
    result.thresholds_used = thresholds;

    // Update per-state classifications
    for state in &mut result.state_results {
        state.classification = thresholds.classify_match_rate(state.match_rate);
    }
}

/// The evaluator core every entry point shares: the pure crate evaluation,
/// then the app's configured thresholds applied to the overall and per-state
/// classifications. `post_spec_check`, the batch [`evaluate_one`] and the
/// in-process [`evaluate_loaded`] all go through here, so the three
/// cannot disagree on what a classification means.
fn evaluate_ir_classified(
    snapshot: &UIBridgeSnapshot,
    ir: &qontinui_types::ir::IrPageSpec,
    fingerprint: qontinui_types::spec_check::BridgeFingerprint,
    snapshot_id: String,
    content_sha256: Option<String>,
    app_option: Option<&qontinui_types::apps::App>,
) -> SpecCheckResult {
    let mut result =
        spec_check::evaluate_with_identity(snapshot, ir, fingerprint, snapshot_id, content_sha256);
    apply_thresholds_to_result(&mut result, app_option);
    result
}

/// The app row whose thresholds classify a result; `None` (defaults apply)
/// when the app is unknown or the lookup fails — the failure is logged.
async fn fetch_app_for_thresholds(
    pg: &crate::database::pg::PgDb,
    app_id: &str,
) -> Option<qontinui_types::apps::App> {
    match pg.get_app(app_id).await {
        Ok(app) => app,
        Err(e) => {
            warn!(
                "failed to fetch app {} for threshold application: {}",
                app_id, e
            );
            None
        }
    }
}

/// A page spec loaded for in-process evaluation, with the app row whose
/// thresholds classify its result.
pub(crate) struct LoadedPageSpec {
    pub ir: qontinui_types::ir::IrPageSpec,
    pub app: Option<qontinui_types::apps::App>,
}

/// Load ONE page spec for in-process evaluation — the async half (registry
/// and filesystem reads). Pair with [`evaluate_loaded`], which is sync and
/// CPU-bound, so a caller can run it on a blocking thread.
///
/// `Ok(None)` means there is no spec to evaluate: the app is not registered,
/// the page id is not a valid spec id, or no IR document exists for it.
/// `Err` means the question could not be answered (the specs root could not be
/// resolved for a registered app, or the IR document is malformed) — distinct
/// from "no spec", so a caller does not read a failure as an absence.
pub(crate) async fn load_page_spec(
    pg: &crate::database::pg::PgDb,
    app_id: &str,
    page_id: &str,
) -> Result<Option<LoadedPageSpec>, String> {
    if invalid_page_id(page_id) {
        return Ok(None);
    }
    let root = match storage::resolve_specs_root(pg, app_id).await {
        Ok(root) => root,
        Err(qontinui_types::apps::AppError::NotRegistered { .. }) => return Ok(None),
        Err(e) => return Err(format!("specs root for app {app_id}: {e}")),
    };
    let Some(ir) = storage::read_ir(&root, app_id, page_id)? else {
        return Ok(None);
    };
    let app = fetch_app_for_thresholds(pg, app_id).await;
    Ok(Some(LoadedPageSpec { ir, app }))
}

/// Evaluate a loaded page spec against a snapshot the caller already holds —
/// no HTTP route, no snapshot fetch, no `spec.*` events, no helper
/// spot-check. For callers that need the classification as an input rather
/// than as a published check (the journey ledger resolves a node from it on
/// a blocking thread, never on a request path).
pub(crate) fn evaluate_loaded(
    snapshot: &UIBridgeSnapshot,
    loaded: &LoadedPageSpec,
    fingerprint: qontinui_types::spec_check::BridgeFingerprint,
) -> SpecCheckResult {
    evaluate_ir_classified(
        snapshot,
        &loaded.ir,
        fingerprint,
        format!("scs_inproc_{}", uuid::Uuid::now_v7()),
        None,
        loaded.app.as_ref(),
    )
}

// ===========================================================================
// Shared snapshot fetch + error mapping
// ===========================================================================

/// Fetch a fresh UI Bridge snapshot via the active SDK connection.
///
/// Resolves app identity from the active SDK connection (`SdkAppInfo`) before
/// dispatch; if nothing is connected we return `NotConnected` before touching
/// the dispatcher. Calls `dispatch_app_request("getControlSnapshot", …)` and
/// wraps the returned `Value` into a `UIBridgeSnapshot` via
/// `spec_check::wrap_snapshot` (which mints `snapshot_id = "scs_" + UUIDv7()`
/// plus a content sha256 and a `BridgeFingerprint`).
///
/// Return: `(snapshot, fingerprint, snapshot_id, content_sha256)`, where
/// `content_sha256` is `None` when the canonical hasher refused the body
/// (non-fatal: telemetry only) or the path hashes nothing.
pub(crate) async fn fetch_fresh_snapshot(
    state: &Arc<ApiState>,
) -> Result<
    (
        UIBridgeSnapshot,
        qontinui_types::spec_check::BridgeFingerprint,
        String,
        Option<String>,
    ),
    spec_check::SnapshotFetchError,
> {
    // Resolve app identity from the active SDK connection before dispatch.
    //
    // `SdkAppInfo` carries `app_id` + optional `version` + optional
    // `framework`. There is no explicit `route` on the connection, and the
    // bridge version is surfaced via `framework` when present. Map what we
    // have; the rest is `None` (all optional on `BridgeFingerprint`).
    let (app_id, app_version, route, bridge_version) = {
        let guard = state.sdk_connection.lock().await;
        match guard.active_connection() {
            Some(c) => (
                c.app_info.app_id.clone(),
                c.app_info.version.clone(),
                None,
                c.app_info.framework.clone(),
            ),
            // Self-snapshot fallback (Issue 4 / 2026-05-17 remediation).
            // No external SDK is connected, but the runner's OWN React
            // webview is auto-instrumented and serves `/control/snapshot`
            // directly via its own handlers. Loop back over HTTP to that
            // local endpoint so callers can spec-check the runner UI
            // without having to spin up an external SDK client.
            None => return fetch_self_snapshot().await,
        }
    };
    match crate::mcp::sdk_client::dispatch_app_request(
        state,
        "getControlSnapshot",
        json!({}),
        reqwest::Method::GET,
        "/control/snapshot",
        None,
    )
    .await
    {
        Ok(value) => wrap_sdk_snapshot(
            value,
            app_id,
            app_version,
            route,
            bridge_version,
            qontinui_types::canonical_hash::canonical_hash::<serde_json::Value>,
        ),
        Err(e) => Err(classify_sdk_error(&e)),
    }
}

/// The SDK branch of [`fetch_fresh_snapshot`] after dispatch, with the
/// canonical hasher injected — the seam that lets a test prove a hasher
/// refusal costs only `content_sha256` (None) and never the fetch. Today's
/// `canonical_hash` cannot refuse a `serde_json::Value`, so a refusal can
/// only be injected.
fn wrap_sdk_snapshot<H>(
    value: serde_json::Value,
    app_id: String,
    app_version: Option<String>,
    route: Option<String>,
    bridge_version: Option<String>,
    hasher: H,
) -> Result<
    (
        UIBridgeSnapshot,
        qontinui_types::spec_check::BridgeFingerprint,
        String,
        Option<String>,
    ),
    spec_check::SnapshotFetchError,
>
where
    H: FnOnce(
        &serde_json::Value,
    ) -> Result<String, qontinui_types::canonical_hash::CanonicalHashError>,
{
    // dispatch_app_request returns the `{success: true, data:
    // {...snapshot...}}` envelope on both transports — wrap_snapshot's
    // strict `serde_json::from_value::<UIBridgeSnapshot>` would parse
    // the envelope as a default zero-element snapshot, silently
    // producing matchRate=0 on every downstream evaluate(). Unwrap
    // `data` (mirroring fetch_self_snapshot below) and strict-parse:
    // ui-bridge >= 0.22.0 emits the canonical superset directly.
    // Then synthesize the fingerprint directly — avoids a serde
    // round-trip through wrap_snapshot.
    let inner = value.get("data").cloned().unwrap_or(value.clone());
    let snapshot = parse_supplied_snapshot(inner).map_err(|e| {
        spec_check::SnapshotFetchError::Malformed(format!("sdk-snapshot parse: {e}"))
    })?;
    // Mint the id BEFORE hashing so a refusal's warn! line carries it.
    let snapshot_id = format!("scs_{}", uuid::Uuid::now_v7());
    // Telemetry only: a canonicalisation refusal yields `None` (and a
    // warn!), never a failed fetch.
    let content_sha256 = spec_check::snapshot_telemetry_hash_with(&value, &snapshot_id, hasher);
    let snapshot_timestamp =
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(snapshot.timestamp)
            .ok_or_else(|| {
                spec_check::SnapshotFetchError::Malformed("timestamp out of range".to_string())
            })?
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let fingerprint = qontinui_types::spec_check::BridgeFingerprint {
        app_id,
        app_version,
        route,
        bridge_version,
        snapshot_timestamp,
        element_count: snapshot.elements.len() as u32,
    };
    Ok((snapshot, fingerprint, snapshot_id, content_sha256))
}

/// Loop back to the runner's own `/ui-bridge/control/snapshot` when no
/// external SDK client is connected. Issue 4 / 2026-05-17 remediation —
/// previously, `fetch_fresh_snapshot` returned `NotConnected` unconditionally
/// in this case, leaving the runner unable to spec-check its own UI.
///
/// ui-bridge >= 0.22.0 emits the canonical [`UIBridgeSnapshot`] superset on
/// the control-mode wire, so the response strict-parses via
/// [`parse_supplied_snapshot`]. App identity is synthesized — `app_id = "self"`.
async fn fetch_self_snapshot() -> Result<
    (
        UIBridgeSnapshot,
        qontinui_types::spec_check::BridgeFingerprint,
        String,
        Option<String>,
    ),
    spec_check::SnapshotFetchError,
> {
    use spec_check::SnapshotFetchError as E;

    let port = crate::mcp::types::get_mcp_api_port();
    let url = format!("http://127.0.0.1:{port}/ui-bridge/control/snapshot");

    let client = qontinui_runner_lib::outbound_net::client_builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|e| E::Network(format!("reqwest client init: {e}")))?;

    let resp = client.get(&url).send().await.map_err(|e| {
        if e.is_timeout() {
            E::Timeout { elapsed_ms: 5000 }
        } else {
            E::Network(format!("self-snapshot fetch: {e}"))
        }
    })?;

    let status = resp.status();
    if !status.is_success() {
        return Err(E::Network(format!(
            "self-snapshot fetch returned HTTP {status}"
        )));
    }

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| E::Malformed(format!("self-snapshot body parse: {e}")))?;

    // The `/ui-bridge/control/snapshot` endpoint wraps payloads in
    // `{success, data}`. The inner `data` is the snapshot shape.
    let inner = body.get("data").cloned().unwrap_or(body);

    let snapshot = parse_supplied_snapshot(inner)
        .map_err(|e| E::Malformed(format!("self-snapshot parse: {e}")))?;

    let fingerprint = qontinui_types::spec_check::BridgeFingerprint {
        app_id: "self".to_string(),
        app_version: None,
        route: None,
        bridge_version: None,
        snapshot_timestamp: chrono::DateTime::<chrono::Utc>::from_timestamp_millis(
            snapshot.timestamp,
        )
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_default(),
        element_count: snapshot.elements.len() as u32,
    };
    Ok((
        snapshot,
        fingerprint,
        format!("scs_self_{}", uuid::Uuid::now_v7()),
        None,
    ))
}

/// Classify the stringly-typed error from `dispatch_app_request` into a
/// `SnapshotFetchError`. `dispatch_app_request` returns `Err(String)` with no
/// structured shape; we prefix-match the canonical phrasings emitted by
/// `mcp::app_dispatch`.
fn classify_sdk_error(msg: &str) -> spec_check::SnapshotFetchError {
    use spec_check::SnapshotFetchError as E;
    let lower = msg.to_ascii_lowercase();
    if lower.contains("not connected")
        || lower.contains("not-connected")
        || lower.contains("no sdk")
    {
        E::NotConnected
    } else if lower.contains("timed out") || lower.contains("timeout") {
        E::Timeout { elapsed_ms: 5000 }
    } else if lower.contains("forbidden") || lower.contains("403") {
        E::Forbidden { status: 403 }
    } else {
        E::Network(msg.to_string())
    }
}

/// Map a `SnapshotFetchError` to the canonical HTTP `SpecError` envelope per
/// the §5.9 table. `Stale` is never mapped here — it is folded into success
/// warnings, never an error response.
fn snapshot_error_to_response(err: spec_check::SnapshotFetchError) -> Response {
    use spec_check::SnapshotFetchError as E;
    let (status, detail) = match &err {
        E::NotConnected => (
            StatusCode::FAILED_DEPENDENCY,
            json!({ "cause": "not-connected" }),
        ),
        E::Timeout { elapsed_ms } => (
            StatusCode::GATEWAY_TIMEOUT,
            json!({ "cause": "timeout", "elapsedMs": elapsed_ms }),
        ),
        E::Partial { from, to } => (
            StatusCode::CONFLICT,
            json!({ "cause": "partial-fetch", "from": from, "to": to }),
        ),
        E::Stale { .. } => {
            unreachable!("Stale is folded into success warnings, never mapped to a response")
        }
        E::Network(_) => (StatusCode::BAD_GATEWAY, json!({ "cause": "network" })),
        E::Forbidden { .. } => (
            StatusCode::BAD_GATEWAY,
            json!({ "cause": "upstream-forbidden" }),
        ),
        // Forward the inner String so debugging doesn't require server-side
        // logs (it does carry the underlying adapter / parse error from
        // `fetch_self_snapshot`). Bug C / 2026-05-17 remediation.
        E::Malformed(inner) => (
            StatusCode::BAD_GATEWAY,
            json!({ "cause": "malformed", "detail": inner }),
        ),
    };
    (
        status,
        Json(SpecError::with_detail("snapshot-unavailable", detail)),
    )
        .into_response()
}

/// Reject a `page_id` that is empty or contains path-traversal characters.
fn invalid_page_id(page_id: &str) -> bool {
    page_id.is_empty() || page_id.contains("..") || page_id.contains('/') || page_id.contains('\\')
}

// ===========================================================================
// Step 2 — POST /spec-check
// ===========================================================================

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpecCheckRequest {
    /// Stream D: the app id whose specs root should resolve `page_id`.
    /// Required. `serde` keeps it `String` (not `Option`) so a missing field
    /// yields a 400 deserialize error rather than a silent default.
    pub app_id: String,
    pub page_id: String,
    /// Optional caller-supplied snapshot in the canonical
    /// [`UIBridgeSnapshot`] shape — which ui-bridge >= 0.22.0 emits directly
    /// on `GET /ui-bridge/control/snapshot`; strict-parsed via
    /// [`parse_supplied_snapshot`] before evaluation.
    #[serde(default)]
    pub snapshot: Option<serde_json::Value>,
}

/// `POST /spec-check` — evaluate one page spec against a fresh (or supplied)
/// UI Bridge snapshot. Returns the full `SpecCheckResult` on success, or the
/// canonical `SpecError` envelope on failure (§5.13 / §5.9 tables).
pub async fn post_spec_check(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<SpecCheckRequest>,
) -> Response {
    if invalid_page_id(&req.page_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(SpecError::with_detail(
                "invalid-page-id",
                json!({ "pageId": req.page_id }),
            )),
        )
            .into_response();
    }

    // Load IR via the existing helper — adapters do not re-implement
    // spec-loading. The IR doc is directly consumable by `evaluate`
    // (Plan 01 unified the top-level on `IrPageSpec`; no projection).
    // Stream D: `app_id` is threaded from the request body. `NotRegistered`
    // maps to 404 with cause `app-not-found` so the workflow handler can
    // distinguish a registry miss from a page miss.
    let root = match storage::resolve_specs_root(&state.app_state.pg_db, &req.app_id).await {
        Ok(p) => p,
        Err(qontinui_types::apps::AppError::NotRegistered { app_id }) => {
            return (
                StatusCode::NOT_FOUND,
                Json(SpecError::with_detail(
                    "app-not-found",
                    json!({ "cause": "app-not-found", "appId": app_id }),
                )),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(SpecError::with_detail(
                    "specs-root-unresolved",
                    json!({ "appId": req.app_id, "error": e.to_string() }),
                )),
            )
                .into_response();
        }
    };
    let ir = match storage::read_ir(&root, &req.app_id, &req.page_id) {
        Ok(Some(doc)) => doc,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(SpecError::with_detail(
                    "spec-not-found",
                    json!({ "pageId": req.page_id }),
                )),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(SpecError::with_detail(
                    "spec-malformed",
                    json!({ "pageId": req.page_id, "error": e }),
                )),
            )
                .into_response();
        }
    };

    // Fetch snapshot (fresh or supplied).
    let (snapshot, fingerprint, snapshot_id, content_hash) = match req.snapshot {
        Some(raw) => {
            // Caller-supplied path: strict canonical parse — ui-bridge >=
            // 0.22.0 emits the canonical superset on
            // GET /ui-bridge/control/snapshot. Skip wrap_snapshot;
            // synthesize the fingerprint locally. Snapshot identity for
            // replay is the caller's responsibility.
            let s = match parse_supplied_snapshot(raw) {
                Ok(s) => s,
                Err(detail) => {
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(SpecError::with_detail(
                            "snapshot-malformed",
                            json!({ "pageId": req.page_id, "detail": detail }),
                        )),
                    )
                        .into_response();
                }
            };
            let fp = qontinui_types::spec_check::BridgeFingerprint {
                // Stream D: bind the fingerprint to the requested app so
                // downstream observability can group supplied-snapshot
                // results per app (was hardcoded "supplied" in v1).
                app_id: req.app_id.clone(),
                app_version: None,
                route: None,
                bridge_version: None,
                snapshot_timestamp: String::new(),
                element_count: s.elements.len() as u32,
            };
            (
                s,
                fp,
                format!("scs_supplied_{}", uuid::Uuid::now_v7()),
                None,
            )
        }
        None => match fetch_fresh_snapshot(&state).await {
            Ok(tuple) => tuple,
            Err(err) => return snapshot_error_to_response(err),
        },
    };

    // Plan 06: emit Invoked before the (potentially slow) evaluator runs so
    // subscribers can correlate `snapshot_id` against tracing spans.
    // Stream D: emit on the request's `app_id` channel so per-app subscribers
    // see only events for the app they registered for.
    invoke_emit(&req.app_id, &snapshot_id, vec![req.page_id.clone()], "http");
    let started_ms = events::now_ms();

    // Evaluate — pure crate call plus the app's thresholds, through the one
    // core every evaluator entry point shares. Thread the real fingerprint
    // + snapshot identity (minted by fetch_fresh_snapshot or synthesized on
    // the supplied path) into the result instead of the in-process sentinels.
    let app_option = fetch_app_for_thresholds(&state.app_state.pg_db, &req.app_id).await;
    let result = evaluate_ir_classified(
        &snapshot,
        &ir,
        fingerprint,
        snapshot_id.clone(),
        content_hash,
        app_option.as_ref(),
    );

    info!(
        "spec_check page_id={} snapshot_id={} match_outcome={:?} match_rate={:.3} classification={}",
        req.page_id, snapshot_id, result.summary.match_outcome, result.summary.overall_match_rate, result.classification
    );

    // Helper Task Queue (plan 2026-06-29, Phase 1.3 Part B) — see
    // maybe_emit_yellow_spot_check (shared with both batch paths via
    // evaluate_one).
    maybe_emit_yellow_spot_check(
        crate::helper_tasks::registrar_from_app(&state.app_handle).as_ref(),
        &req.app_id,
        &req.page_id,
        &result,
    );

    // Plan 06: emit Completed after the evaluator returns. The full result
    // body stays out of the broadcast (subscribers join by snapshot_id).
    // Stream D: emit on the request's `app_id` channel.
    let (perfect, partial, no_match, eval_error, overall_rate) = completion_counts(&[&result], 1);
    let completed_ms = events::now_ms();
    events::emit(SpecApiEvent::SpecCheckCompleted {
        app_id: req.app_id.clone(),
        snapshot_id: snapshot_id.clone(),
        page_count: 1,
        overall_match_rate: overall_rate,
        perfect_match_count: perfect,
        partial_match_count: partial,
        no_match_count: no_match,
        eval_error_count: eval_error,
        total_duration_ms: completed_ms.saturating_sub(started_ms),
        at_ms: completed_ms,
    });

    (StatusCode::OK, Json(result)).into_response()
}

// ===========================================================================
// Step 3 — POST /spec-check/batch
// ===========================================================================

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchRequest {
    /// Stream D: single-app per batch. Cross-app batching is rejected —
    /// callers must split into N requests, one per `app_id`. Required.
    pub app_id: String,
    pub snapshot: BatchSnapshot,
    pub pages: Vec<BatchPageEntry>,
    #[serde(default)]
    pub shared_policy: Option<SpecCheckPolicy>,
    #[serde(default)]
    pub stream: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchSnapshot {
    pub source: String, // "fresh" | "supplied"
    /// Optional supplied snapshot. Same wire shape as
    /// [`SpecCheckRequest::snapshot`] — the canonical [`UIBridgeSnapshot`]
    /// superset; strict-parsed via [`parse_supplied_snapshot`].
    #[serde(default)]
    pub blob: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchPageEntry {
    pub page_id: String,
    #[serde(default)]
    pub policy_override: Option<SpecCheckPolicy>,
}

const MAX_BATCH_SIZE: usize = 256;

/// `POST /spec-check/batch` — evaluate ≤ 256 pages against a single snapshot.
/// Partial-success per element; non-stream returns one JSON document, stream
/// returns NDJSON (`application/x-ndjson`).
pub async fn post_spec_check_batch(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<BatchRequest>,
) -> Response {
    if req.pages.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(SpecError::new("empty-batch"))).into_response();
    }
    if req.pages.len() > MAX_BATCH_SIZE {
        return (
            StatusCode::BAD_REQUEST,
            Json(SpecError::with_detail(
                "batch-too-large",
                json!({ "max": MAX_BATCH_SIZE, "supplied": req.pages.len() }),
            )),
        )
            .into_response();
    }

    // Resolve snapshot once. The batch handler Arc-shares the snapshot
    // itself and forwards `snapshot_id` as the response field/header.
    let (snapshot, fingerprint, content_hash, snapshot_id) = match req.snapshot.source.as_str() {
        "fresh" => match fetch_fresh_snapshot(&state).await {
            Ok((s, fp, id, hash)) => (Arc::new(s), fp, hash, id),
            Err(err) => return snapshot_error_to_response(err),
        },
        "supplied" => match req.snapshot.blob {
            Some(raw) => match parse_supplied_snapshot(raw) {
                Ok(s) => {
                    // Mirror the single supplied path: bind the synthesized
                    // fingerprint to the requested app; no raw bytes hashed
                    // on the supplied path (content hash is None).
                    let fp = qontinui_types::spec_check::BridgeFingerprint {
                        app_id: req.app_id.clone(),
                        app_version: None,
                        route: None,
                        bridge_version: None,
                        snapshot_timestamp: String::new(),
                        element_count: s.elements.len() as u32,
                    };
                    (
                        Arc::new(s),
                        fp,
                        None,
                        format!("scs_supplied_{}", uuid::Uuid::now_v7()),
                    )
                }
                Err(detail) => {
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(SpecError::with_detail(
                            "snapshot-malformed",
                            json!({ "cause": "supplied-snapshot-parse-failed", "detail": detail }),
                        )),
                    )
                        .into_response();
                }
            },
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(SpecError::with_detail(
                        "invalid-batch-request",
                        json!({ "cause": "supplied-snapshot-missing-blob" }),
                    )),
                )
                    .into_response();
            }
        },
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(SpecError::with_detail(
                    "invalid-batch-request",
                    json!({ "cause": "unknown-snapshot-source", "value": other }),
                )),
            )
                .into_response();
        }
    };

    // Stream D: resolve the specs root against the request's `app_id`.
    // Registry miss is a hard 404 with `app-not-found` so the batch
    // doesn't silently turn every per-page lookup into spec-not-found.
    let root = Arc::new(
        match storage::resolve_specs_root(&state.app_state.pg_db, &req.app_id).await {
            Ok(p) => p,
            Err(qontinui_types::apps::AppError::NotRegistered { app_id }) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(SpecError::with_detail(
                        "app-not-found",
                        json!({ "cause": "app-not-found", "appId": app_id }),
                    )),
                )
                    .into_response();
            }
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(SpecError::with_detail(
                        "specs-root-unresolved",
                        json!({ "appId": req.app_id, "error": e.to_string() }),
                    )),
                )
                    .into_response();
            }
        },
    );

    info!(
        "spec_check batch pages={} stream={} snapshot_id={}",
        req.pages.len(),
        req.stream,
        snapshot_id
    );

    // Plan 06: emit Invoked once for the batch. Both the streaming and
    // collected paths reach the evaluator below.
    // Stream D: emit on the request's `app_id` channel.
    let input_page_count = req.pages.len();
    let page_ids: Vec<String> = req.pages.iter().map(|p| p.page_id.clone()).collect();
    invoke_emit(&req.app_id, &snapshot_id, page_ids, "http");
    let batch_started_ms = events::now_ms();

    // Fetch app once for threshold application across all batch elements
    let app_option = match state.app_state.pg_db.get_app(&req.app_id).await {
        Ok(app) => app,
        Err(e) => {
            warn!(
                "failed to fetch app {} for batch threshold application: {}",
                req.app_id, e
            );
            None
        }
    };
    let app_arc = Arc::new(app_option);

    // Helper Task Queue (Phase 1.3 Part B): resolve the registrar handle ONCE,
    // outside any stream/task closure — an Arc-backed clone is cheap, and
    // capturing it before construction is what lets the NDJSON unfold closure
    // (which has no Tauri state handle) participate in the yellow-band emit.
    let helper_registrar = crate::helper_tasks::registrar_from_app(&state.app_handle);

    if req.stream {
        return stream_batch_results(
            req.app_id.clone(),
            snapshot,
            snapshot_id,
            fingerprint,
            content_hash,
            root,
            req.pages,
            req.shared_policy,
            app_arc,
            helper_registrar,
        )
        .await;
    }

    // Concurrent eval — spawn all N (N ≤ 256), snapshot is Arc-shared.
    let mut set: JoinSet<BatchElementResult> = JoinSet::new();
    for entry in req.pages {
        let snapshot = snapshot.clone();
        let root = root.clone();
        let shared_policy = req.shared_policy.clone();
        let snapshot_id_owned = snapshot_id.clone();
        let app_id_owned = req.app_id.clone();
        let fingerprint_owned = fingerprint.clone();
        let content_hash_owned = content_hash.clone();
        let app_owned = app_arc.clone();
        let registrar_owned = helper_registrar.clone();
        set.spawn(async move {
            evaluate_one(
                &app_id_owned,
                &root,
                &entry,
                &snapshot,
                &snapshot_id_owned,
                &fingerprint_owned,
                content_hash_owned.as_deref(),
                shared_policy.as_ref(),
                (*app_owned).as_ref(),
                registrar_owned.as_ref(),
            )
            .await
        });
    }
    let mut results = Vec::with_capacity(set.len());
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(r) => results.push(r),
            Err(e) => results.push(BatchElementResult::eval_error(
                "<join-failed>",
                e.to_string(),
            )),
        }
    }
    // Stable order by input pageId for determinism.
    results.sort_by(|a, b| a.page_id.cmp(&b.page_id));

    // Plan 06: emit Completed once after all per-element evaluations have
    // landed. The `eval_error_count` derives from input vs successfully-evaluated.
    let ok_results: Vec<&SpecCheckResult> = results
        .iter()
        .filter(|r| r.status == "ok")
        .filter_map(|r| r.result.as_ref())
        .collect();
    let (perfect, partial, no_match, eval_error, overall_rate) =
        completion_counts(&ok_results, input_page_count);
    let completed_ms = events::now_ms();
    events::emit(SpecApiEvent::SpecCheckCompleted {
        app_id: req.app_id.clone(),
        snapshot_id: snapshot_id.clone(),
        page_count: input_page_count,
        overall_match_rate: overall_rate,
        perfect_match_count: perfect,
        partial_match_count: partial,
        no_match_count: no_match,
        eval_error_count: eval_error,
        total_duration_ms: completed_ms.saturating_sub(batch_started_ms),
        at_ms: completed_ms,
    });

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "snapshot_id": snapshot_id,
            "results": results,
        })),
    )
        .into_response()
}

#[derive(Debug, serde::Serialize)]
pub struct BatchElementResult {
    #[serde(rename = "pageId")]
    pub page_id: String,
    pub status: &'static str, // "ok" | "spec-not-found" | "spec-malformed" | "eval-error"
    pub result: Option<SpecCheckResult>,
    pub policy_evaluation: Option<PolicyEvaluation>,
    pub error: Option<String>,
}

impl BatchElementResult {
    fn ok(
        page_id: String,
        result: SpecCheckResult,
        policy_evaluation: Option<PolicyEvaluation>,
    ) -> Self {
        Self {
            page_id,
            status: "ok",
            result: Some(result),
            policy_evaluation,
            error: None,
        }
    }

    fn spec_not_found(page_id: impl Into<String>) -> Self {
        Self {
            page_id: page_id.into(),
            status: "spec-not-found",
            result: None,
            policy_evaluation: None,
            error: None,
        }
    }

    fn spec_malformed(page_id: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            page_id: page_id.into(),
            status: "spec-malformed",
            result: None,
            policy_evaluation: None,
            error: Some(error.into()),
        }
    }

    fn invalid_page_id(page_id: impl Into<String>) -> Self {
        Self {
            page_id: page_id.into(),
            status: "eval-error",
            result: None,
            policy_evaluation: None,
            error: Some("invalid-page-id".to_string()),
        }
    }

    fn eval_error(page_id: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            page_id: page_id.into(),
            status: "eval-error",
            result: None,
            policy_evaluation: None,
            error: Some(error.into()),
        }
    }
}

/// Helper Task Queue (plan 2026-06-29, Phase 1.3 Part B): the ONE yellow-band
/// spot-check emit shared by all three handler paths (single-shot, batch
/// collected, batch NDJSON — the latter two via [`evaluate_one`]). A Yellow
/// (partial-match) classification is exactly the ambiguous band a human
/// spot-check resolves cheaply — Green needs no help and Red is already a
/// hard failure. Owner-gated (settings.helper_tasks, default OFF) and
/// cooldown-gated inside the registrar; best-effort and never affects the
/// response. `None` registrar (early boot, tests) is a silent no-op.
fn maybe_emit_yellow_spot_check(
    registrar: Option<&crate::helper_tasks::HelperTaskRegistrar>,
    app_id: &str,
    page_id: &str,
    result: &SpecCheckResult,
) {
    if result.classification != ClassificationStatus::Yellow {
        return;
    }
    if let Some(reg) = registrar {
        crate::helper_tasks::maybe_emit_spot_check(
            reg,
            app_id,
            page_id,
            f64::from(result.summary.overall_match_rate),
        );
    }
}

/// Evaluate one batch entry. Identical to the single-shot handler except
/// errors become per-element statuses, not HTTP responses (§5.14).
#[allow(clippy::too_many_arguments)]
async fn evaluate_one(
    app_id: &str,
    root: &std::path::Path,
    entry: &BatchPageEntry,
    snapshot: &Arc<UIBridgeSnapshot>,
    snapshot_id: &str,
    fingerprint: &qontinui_types::spec_check::BridgeFingerprint,
    content_sha256: Option<&str>,
    shared_policy: Option<&SpecCheckPolicy>,
    app_option: Option<&qontinui_types::apps::App>,
    helper_registrar: Option<&crate::helper_tasks::HelperTaskRegistrar>,
) -> BatchElementResult {
    if invalid_page_id(&entry.page_id) {
        return BatchElementResult::invalid_page_id(entry.page_id.clone());
    }

    let ir = match storage::read_ir(root, app_id, &entry.page_id) {
        Ok(Some(doc)) => doc,
        Ok(None) => return BatchElementResult::spec_not_found(entry.page_id.clone()),
        Err(e) => return BatchElementResult::spec_malformed(entry.page_id.clone(), e),
    };

    // Pure crate call. `evaluate` is sync + rayon-internal; for v1 N ≤ 256
    // we run it inline on the spawned task (see Risks §"contention").
    // Thread the batch's shared fingerprint + snapshot identity through so
    // the per-element result carries real telemetry, not the sentinel.
    let result = evaluate_ir_classified(
        snapshot,
        &ir,
        fingerprint.clone(),
        snapshot_id.to_string(),
        content_sha256.map(str::to_string),
        app_option,
    );

    // Shared classification site for both batch paths (collected + NDJSON).
    // Runs AFTER threshold application so the Yellow-band check sees the
    // final (app-adjusted) classification, matching the single-shot path.
    maybe_emit_yellow_spot_check(helper_registrar, app_id, &entry.page_id, &result);

    // Per-entry override wins over the shared policy.
    let policy = entry.policy_override.as_ref().or(shared_policy);
    let policy_eval = policy.map(|p| spec_check::apply_policy(&result, p));

    // Plan 06 / Issue 3 (2026-05-17): emit SpecCheckPolicyViolation per
    // failing conjunct. Carries the batch's *shared* snapshot_id (not the
    // crate's internal sentinel from `result.snapshot_id`) so subscribers
    // can join all per-element violations under one batch run. The
    // workflow-step handler does the same emit, but it self-calls
    // /spec-check (single), not /spec-check/batch, so no double-counting.
    // Stream D: emit on the batch request's `app_id` channel.
    if let (Some(pol), Some(eval)) = (policy, policy_eval.as_ref()) {
        events::emit_policy_violations(app_id, snapshot_id, &entry.page_id, pol, eval);
    }

    BatchElementResult::ok(entry.page_id.clone(), result, policy_eval)
}

/// NDJSON streaming variant: one `BatchElementResult` JSON object per line,
/// `application/x-ndjson`. SSE (`text/event-stream`) is wrong here — this is
/// raw NDJSON via a streamed body.
///
/// Stream D: `app_id` is threaded through so per-page evaluation routes to
/// the right specs root and `SpecCheckCompleted` emits on the right channel.
#[allow(clippy::too_many_arguments)]
async fn stream_batch_results(
    app_id: String,
    snapshot: Arc<UIBridgeSnapshot>,
    snapshot_id: String,
    fingerprint: qontinui_types::spec_check::BridgeFingerprint,
    content_hash: Option<String>,
    root: Arc<std::path::PathBuf>,
    pages: Vec<BatchPageEntry>,
    shared_policy: Option<SpecCheckPolicy>,
    app_option: Arc<Option<qontinui_types::apps::App>>,
    // Cloned OUT of Tauri state by the caller so the unfold closure below can
    // own it — Arc-backed, so per-iteration clones are cheap.
    helper_registrar: Option<crate::helper_tasks::HelperTaskRegistrar>,
) -> Response {
    // Plan 06: stream-path Completed emission. Accumulate counts as we
    // walk each item, then emit on stream end (when the inner iterator is
    // exhausted). The `started_ms` is captured outside the unfold so it's
    // consistent with the Invoked emit in the caller.
    let input_page_count = pages.len();
    let started_ms = events::now_ms();
    let snapshot_id_for_completion = snapshot_id.clone();
    struct StreamState {
        iter: std::vec::IntoIter<BatchPageEntry>,
        perfect: usize,
        partial: usize,
        no_match: usize,
        eval_error: usize,
        rate_sum: f32,
        ok_count: usize,
        emitted: bool,
    }
    let initial = StreamState {
        iter: pages.into_iter(),
        perfect: 0,
        partial: 0,
        no_match: 0,
        eval_error: 0,
        rate_sum: 0.0,
        ok_count: 0,
        emitted: false,
    };
    let body_stream = stream::unfold(initial, move |mut st| {
        let snapshot = snapshot.clone();
        let root = root.clone();
        let shared_policy = shared_policy.clone();
        let snap_id = snapshot_id_for_completion.clone();
        let app_id = app_id.clone();
        let fingerprint = fingerprint.clone();
        let content_hash = content_hash.clone();
        let app_option = app_option.clone();
        let helper_registrar = helper_registrar.clone();
        async move {
            let entry = match st.iter.next() {
                Some(e) => e,
                None => {
                    if !st.emitted {
                        let overall = if st.ok_count == 0 {
                            0.0
                        } else {
                            st.rate_sum / st.ok_count as f32
                        };
                        let completed_ms = events::now_ms();
                        events::emit(SpecApiEvent::SpecCheckCompleted {
                            // Stream D: emit on the batch request's `app_id`.
                            app_id: app_id.clone(),
                            snapshot_id: snap_id,
                            page_count: input_page_count,
                            overall_match_rate: overall,
                            perfect_match_count: st.perfect,
                            partial_match_count: st.partial,
                            no_match_count: st.no_match,
                            eval_error_count: st.eval_error,
                            total_duration_ms: completed_ms.saturating_sub(started_ms),
                            at_ms: completed_ms,
                        });
                        st.emitted = true;
                    }
                    return None;
                }
            };
            let r = evaluate_one(
                &app_id,
                &root,
                &entry,
                &snapshot,
                &snap_id,
                &fingerprint,
                content_hash.as_deref(),
                shared_policy.as_ref(),
                (*app_option).as_ref(),
                helper_registrar.as_ref(),
            )
            .await;
            match (r.status, r.result.as_ref()) {
                ("ok", Some(res)) => {
                    st.ok_count += 1;
                    st.rate_sum += res.summary.overall_match_rate;
                    match res.summary.match_outcome {
                        MatchOutcome::FullMatch => st.perfect += 1,
                        MatchOutcome::PartialMatch => st.partial += 1,
                        MatchOutcome::NoMatch => st.no_match += 1,
                    }
                }
                _ => st.eval_error += 1,
            }
            let mut line = match serde_json::to_vec(&r) {
                Ok(v) => v,
                Err(e) => {
                    warn!("spec_check batch stream serialize failed: {e}");
                    return None;
                }
            };
            line.push(b'\n');
            Some((Ok::<_, std::io::Error>(line), st))
        }
    });
    match Response::builder()
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header("X-Snapshot-Id", snapshot_id)
        .body(axum::body::Body::from_stream(body_stream))
    {
        Ok(resp) => resp,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(SpecError::with_detail(
                "stream-init-failed",
                json!({ "error": e.to_string() }),
            )),
        )
            .into_response(),
    }
}

// ===========================================================================
// Step 10 — Rust test modules (HTTP smoke + helper round-trip)
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec_api::storage;
    use serde_json::json;

    /// A real refusal from the canonicalizer, built without naming a variant:
    /// they differ between qontinui-types revisions and this file must
    /// compile against both.
    fn canonical_refusal() -> qontinui_types::canonical_hash::CanonicalHashError {
        struct Unserializable;
        impl serde::Serialize for Unserializable {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("refused for the test"))
            }
        }
        qontinui_types::canonical_hash::canonical_hash(&Unserializable).unwrap_err()
    }

    fn minimal_snapshot_json() -> serde_json::Value {
        json!({
            "timestamp": 1_700_000_000_000_i64,
            "elements": [],
            "components": []
        })
    }

    /// A real-ish fingerprint for `evaluate_one` test callsites, bound to a
    /// fixed `app_id` so the adapted assertions can verify the caller value
    /// flows through instead of the sentinel.
    fn test_fingerprint(
        snapshot: &UIBridgeSnapshot,
    ) -> qontinui_types::spec_check::BridgeFingerprint {
        qontinui_types::spec_check::BridgeFingerprint {
            app_id: "test-app".to_string(),
            app_version: None,
            route: None,
            bridge_version: None,
            snapshot_timestamp: String::new(),
            element_count: snapshot.elements.len() as u32,
        }
    }

    #[test]
    fn invalid_page_id_rejects_traversal_and_empty() {
        assert!(invalid_page_id(""));
        assert!(invalid_page_id("../etc/passwd"));
        assert!(invalid_page_id("a/b"));
        assert!(invalid_page_id("a\\b"));
        assert!(!invalid_page_id("settings-general"));
        assert!(!invalid_page_id("active-runs"));
    }

    #[test]
    fn classify_sdk_error_prefix_matches() {
        use spec_check::SnapshotFetchError as E;
        assert!(matches!(
            classify_sdk_error("no SDK app connected"),
            E::NotConnected
        ));
        assert!(matches!(
            classify_sdk_error("request timed out after 5000ms"),
            E::Timeout { .. }
        ));
        assert!(matches!(
            classify_sdk_error("upstream returned forbidden 403"),
            E::Forbidden { .. }
        ));
        assert!(matches!(
            classify_sdk_error("connection reset by peer"),
            E::Network(_)
        ));
    }

    #[test]
    fn snapshot_error_maps_to_expected_status() {
        use spec_check::SnapshotFetchError as E;

        let resp = snapshot_error_to_response(E::NotConnected);
        assert_eq!(resp.status(), StatusCode::FAILED_DEPENDENCY);

        let resp = snapshot_error_to_response(E::Timeout { elapsed_ms: 9 });
        assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT);

        let resp = snapshot_error_to_response(E::Partial { from: 1, to: 2 });
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        let resp = snapshot_error_to_response(E::Network("x".into()));
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);

        let resp = snapshot_error_to_response(E::Forbidden { status: 403 });
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);

        let resp = snapshot_error_to_response(E::Malformed("x".into()));
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn snapshot_error_malformed_forwards_inner_detail() {
        // Bug C / 2026-05-17: the user-facing envelope must carry the inner
        // String so /spec-check (and self-snapshot) callers don't lose the
        // strict parser's "strict canonical parse: ..." serde path under
        // the opaque "malformed" label.
        let inner = "self-snapshot parse: invalid type: string \"x\", expected struct Foo";
        let resp = snapshot_error_to_response(spec_check::SnapshotFetchError::Malformed(
            inner.to_string(),
        ));
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("body parses");
        assert_eq!(v["ok"], false);
        assert_eq!(v["reason"], "snapshot-unavailable");
        assert_eq!(v["detail"]["cause"], "malformed");
        assert_eq!(v["detail"]["detail"], inner);
    }

    #[test]
    #[should_panic(expected = "Stale is folded into success warnings")]
    fn snapshot_error_stale_is_unreachable() {
        let _ = snapshot_error_to_response(spec_check::SnapshotFetchError::Stale { age_ms: 1 });
    }

    #[tokio::test]
    async fn evaluate_one_returns_spec_not_found_for_unknown_page() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let snapshot: UIBridgeSnapshot = serde_json::from_value(minimal_snapshot_json()).unwrap();
        let snapshot = Arc::new(snapshot);
        let entry = BatchPageEntry {
            page_id: "no-such-page".to_string(),
            policy_override: None,
        };
        let fp = test_fingerprint(&snapshot);
        let r = evaluate_one(
            RUNNER_APP_ID,
            &root,
            &entry,
            &snapshot,
            "scs_test",
            &fp,
            None,
            None,
            None,
            None,
        )
        .await;
        assert_eq!(r.status, "spec-not-found");
        assert!(r.result.is_none());
        assert_eq!(r.page_id, "no-such-page");
    }

    #[tokio::test]
    async fn evaluate_one_rejects_invalid_page_id() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let snapshot: UIBridgeSnapshot = serde_json::from_value(minimal_snapshot_json()).unwrap();
        let snapshot = Arc::new(snapshot);
        let entry = BatchPageEntry {
            page_id: "../escape".to_string(),
            policy_override: None,
        };
        let fp = test_fingerprint(&snapshot);
        let r = evaluate_one(
            RUNNER_APP_ID,
            &root,
            &entry,
            &snapshot,
            "scs_test",
            &fp,
            None,
            None,
            None,
            None,
        )
        .await;
        assert_eq!(r.status, "eval-error");
        assert_eq!(r.error.as_deref(), Some("invalid-page-id"));
    }

    fn minimal_ir_doc(id: &str) -> qontinui_types::ir::IrPageSpec {
        let raw = json!({
            "version": "1.0",
            "id": id,
            "name": "Batch Page",
            "description": "Minimal IR for batch handler tests",
            "metadata": { "tags": [] },
            "states": [
                {
                    "id": "running",
                    "name": "Running",
                    "description": "Workflow executing",
                    "assertions": [
                        {
                            "id": "running-elem-0",
                            "description": "Required element 0 for state Running",
                            "category": "element-presence",
                            "severity": "critical",
                            "assertionType": "exists",
                            "target": {
                                "type": "search",
                                "criteria": { "role": "button", "textContent": "Stop" },
                                "label": "Required element for Running"
                            },
                            "source": "ai-generated",
                            "reviewed": false,
                            "enabled": true
                        }
                    ],
                    "isInitial": false
                }
            ],
            "transitions": []
        });
        serde_json::from_value(raw).expect("minimal IR doc must deserialize")
    }

    #[tokio::test]
    async fn evaluate_one_evaluates_known_page() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // Seed a minimal IR page on disk so read_ir finds it.
        let doc = minimal_ir_doc("batch-page");
        storage::write_ir_and_regenerate(root, RUNNER_APP_ID, &doc).unwrap();

        let snapshot: UIBridgeSnapshot = serde_json::from_value(minimal_snapshot_json()).unwrap();
        let snapshot = Arc::new(snapshot);
        let entry = BatchPageEntry {
            page_id: "batch-page".to_string(),
            policy_override: None,
        };
        let fp = test_fingerprint(&snapshot);
        let r = evaluate_one(
            RUNNER_APP_ID,
            root,
            &entry,
            &snapshot,
            "scs_test",
            &fp,
            None,
            None,
            None,
            None,
        )
        .await;
        assert_eq!(r.status, "ok");
        let result = r.result.expect("ok status carries a result");
        assert_eq!(result.page_id, "batch-page");
        assert_eq!(result.result_schema_version, 1);
        // The caller-supplied fingerprint + snapshot identity flow through
        // instead of the in-process sentinel.
        assert_eq!(result.bridge_fingerprint.app_id, "test-app");
        assert_eq!(result.snapshot_id, "scs_test");
        // No content_sha256 (None) leaves snapshot_sha256 as None.
        assert_eq!(result.snapshot_sha256, None);
    }

    #[tokio::test]
    async fn evaluate_one_emits_policy_violation_with_batch_snapshot_id() {
        // Issue 3 (2026-05-17): when /spec-check/batch's evaluate_one applies
        // a failing policy, it must emit SpecCheckPolicyViolation tagged with
        // the BATCH's shared snapshot_id (not the crate's internal sentinel).
        use qontinui_types::spec_api_events::SpecApiEvent;
        use qontinui_types::spec_check::{AssertionScope, ConjunctRule, PolicyConjunct};
        // Seed an IR with one critical assertion that will not match an
        // empty snapshot — guarantees the policy's all_pass fails.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let page_dir = root.join("pages").join("batch-violation-page");
        std::fs::create_dir_all(&page_dir).unwrap();
        let ir = serde_json::json!({
            "version": "1.0",
            "id": "batch-violation-page",
            "name": "Batch Violation Test",
            "states": [{
                "id": "s1",
                "name": "Sole State",
                "assertions": [{
                    "id": "must-have-button",
                    "description": "must have a Submit button",
                    "category": "element-presence",
                    "severity": "critical",
                    "assertionType": "exists",
                    "target": {
                        "type": "search",
                        "criteria": { "role": "button", "text": "Submit" },
                        "label": "Submit button"
                    },
                    "source": "ai-generated",
                    "reviewed": false,
                    "enabled": true
                }]
            }],
            "transitions": []
        });
        std::fs::write(
            page_dir.join("state-machine.derived.json"),
            serde_json::to_string_pretty(&ir).unwrap(),
        )
        .unwrap();

        let snapshot: UIBridgeSnapshot = serde_json::from_value(minimal_snapshot_json()).unwrap();
        let snapshot = Arc::new(snapshot);
        let entry = BatchPageEntry {
            page_id: "batch-violation-page".into(),
            policy_override: None,
        };
        let policy = SpecCheckPolicy {
            conjuncts: vec![PolicyConjunct {
                name: "critical-all-pass".into(),
                scope: AssertionScope::default(),
                rule: ConjunctRule::AllPass,
            }],
        };

        let mut rx = events::subscribe(RUNNER_APP_ID);
        let marker = "scs_batch_emit_test_marker_xyz";
        let fp = test_fingerprint(&snapshot);
        let r = evaluate_one(
            RUNNER_APP_ID,
            root,
            &entry,
            &snapshot,
            marker,
            &fp,
            None,
            Some(&policy),
            None,
            None,
        )
        .await;
        assert_eq!(r.status, "ok");
        let pe = r.policy_evaluation.as_ref().expect("policy_evaluation set");
        assert_eq!(
            pe.overall_status,
            qontinui_types::spec_check::PolicyStatus::Fail
        );

        // Drain; find the violation event tagged with our marker.
        let mut found = None;
        for _ in 0..64 {
            match rx.try_recv() {
                Ok(SpecApiEvent::SpecCheckPolicyViolation {
                    snapshot_id,
                    page_id,
                    conjunct_name,
                    rule_kind,
                    ..
                }) if snapshot_id == marker => {
                    found = Some((page_id, conjunct_name, rule_kind));
                    break;
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        let (page_id, conjunct_name, rule_kind) =
            found.expect("violation emit must arrive with batch snapshot_id");
        assert_eq!(page_id, "batch-violation-page");
        assert_eq!(conjunct_name, "critical-all-pass");
        assert_eq!(rule_kind, "all_pass");
    }

    #[test]
    fn batch_request_deserializes_camel_case_fields() {
        let body = json!({
            "appId": "qontinui-runner",
            "snapshot": { "source": "supplied", "blob": minimal_snapshot_json() },
            "pages": [
                { "pageId": "p1" },
                { "pageId": "p2", "policyOverride": { "conjuncts": [] } }
            ],
            "stream": false
        });
        let req: BatchRequest = serde_json::from_value(body).unwrap();
        assert_eq!(req.app_id, "qontinui-runner");
        assert_eq!(req.snapshot.source, "supplied");
        assert!(req.snapshot.blob.is_some());
        assert_eq!(req.pages.len(), 2);
        assert_eq!(req.pages[0].page_id, "p1");
        assert!(req.pages[1].policy_override.is_some());
        assert!(!req.stream);
    }

    #[test]
    fn spec_check_request_snapshot_is_optional() {
        let req: SpecCheckRequest = serde_json::from_value(json!({
            "appId": "qontinui-runner",
            "pageId": "settings-general"
        }))
        .unwrap();
        assert_eq!(req.app_id, "qontinui-runner");
        assert_eq!(req.page_id, "settings-general");
        assert!(req.snapshot.is_none());
    }

    #[test]
    fn spec_check_request_rejects_snake_case_page_id() {
        // Post-remediation: wire is camelCase. snake_case must NOT silently
        // succeed — would mask caller mistakes (the very class of bug this
        // PR fixes).
        let result: Result<SpecCheckRequest, _> = serde_json::from_value(
            json!({ "appId": "qontinui-runner", "page_id": "settings-general" }),
        );
        assert!(
            result.is_err(),
            "snake_case page_id must be rejected; got {:?}",
            result
        );
    }

    // ------------------------------------------------------------------------
    // parse_supplied_snapshot — strict canonical parse (adapter deleted,
    // plan 2026-05-17-sdk-canonical-shape-unification)
    // ------------------------------------------------------------------------

    #[test]
    fn parse_supplied_snapshot_accepts_canonical_shape() {
        // A snapshot in the canonical shape round-trips without modification.
        let s: UIBridgeSnapshot =
            serde_json::from_value(minimal_snapshot_json()).expect("fixture parses");
        let raw = serde_json::to_value(&s).expect("serialize");
        let parsed = parse_supplied_snapshot(raw).expect("strict-parse path");
        assert_eq!(parsed.timestamp, s.timestamp);
        assert_eq!(parsed.elements.len(), s.elements.len());
    }

    #[test]
    fn parse_supplied_snapshot_rejects_non_object_payload() {
        assert!(parse_supplied_snapshot(json!("not an object")).is_err());
    }

    #[test]
    fn parse_supplied_snapshot_accepts_missing_elements_as_empty() {
        // `elements`/`components`/`workflows` are `#[serde(default)]` on the
        // canonical type; an empty snapshot object is a valid empty snapshot.
        let snap = parse_supplied_snapshot(json!({ "timestamp": 5i64 }))
            .expect("missing arrays are valid empty");
        assert!(snap.elements.is_empty());
        assert_eq!(snap.timestamp, 5);
    }

    #[test]
    fn sdk_snapshot_hash_refusal_still_fetches_with_hash_absent() {
        // The SDK branch of fetch_fresh_snapshot: a canonical-hash refusal
        // must cost only content_sha256 (None), never the fetch. Injected,
        // because today's canonical_hash cannot refuse a serde_json::Value.
        let envelope = json!({ "success": true, "data": { "timestamp": 1_700_000_000_000i64 } });
        let (snap, fp, snapshot_id, hash) = wrap_sdk_snapshot(
            envelope,
            "qontinui-web".to_string(),
            None,
            None,
            None,
            |_: &serde_json::Value| Err(canonical_refusal()),
        )
        .expect("a refused telemetry hash must not fail the SDK snapshot fetch");
        assert_eq!(hash, None);
        assert!(snapshot_id.starts_with("scs_"));
        assert_eq!(snap.timestamp, 1_700_000_000_000);
        assert_eq!(fp.app_id, "qontinui-web");
        assert_eq!(fp.snapshot_timestamp, "2023-11-14T22:13:20.000Z");

        // And the accepting path still carries the real hash.
        let envelope = json!({ "success": true, "data": { "timestamp": 0i64 } });
        let (_s, _fp, _id, hash) = wrap_sdk_snapshot(
            envelope.clone(),
            "qontinui-web".to_string(),
            None,
            None,
            None,
            qontinui_types::canonical_hash::canonical_hash::<serde_json::Value>,
        )
        .expect("accepted");
        assert_eq!(
            hash,
            Some(qontinui_types::canonical_hash::canonical_hash(&envelope).unwrap())
        );
    }

    #[tokio::test]
    async fn refused_sdk_snapshot_hash_still_evaluates_with_snapshot_sha256_none() {
        // Plan 2026-11-22-canonical-hash-genuine-rfc8785 Phase 2: a snapshot
        // whose telemetry hash is refused still fetches AND evaluates, with
        // `snapshot_sha256` absent. The fetch tuple is carried into
        // `evaluate_one` exactly as `post_spec_check_batch` carries it.
        // (Not entered through POST: the route reaches a live SDK client,
        // and today's canonical_hash cannot refuse a serde_json::Value, so a
        // refusal can only be injected at the `wrap_sdk_snapshot` seam.)
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let doc = minimal_ir_doc("refused-hash-page");
        storage::write_ir_and_regenerate(root, RUNNER_APP_ID, &doc).unwrap();

        let envelope = json!({ "success": true, "data": minimal_snapshot_json() });
        let (snapshot, fp, snapshot_id, hash) = wrap_sdk_snapshot(
            envelope,
            "qontinui-web".to_string(),
            None,
            None,
            None,
            |_: &serde_json::Value| Err(canonical_refusal()),
        )
        .expect("a refused telemetry hash must not fail the SDK snapshot fetch");
        assert_eq!(hash, None);

        let entry = BatchPageEntry {
            page_id: "refused-hash-page".to_string(),
            policy_override: None,
        };
        let r = evaluate_one(
            RUNNER_APP_ID,
            root,
            &entry,
            &Arc::new(snapshot),
            &snapshot_id,
            &fp,
            hash.as_deref(),
            None,
            None,
            None,
        )
        .await;
        assert_eq!(r.status, "ok");
        let result = r.result.expect("ok status carries a result");
        assert_eq!(result.snapshot_id, snapshot_id);
        assert_eq!(result.bridge_fingerprint.app_id, "qontinui-web");
        assert_eq!(result.snapshot_sha256, None);

        // And an accepted hash is carried through evaluate_one, so a
        // regression that always drops it cannot pass as the None case.
        let r = evaluate_one(
            RUNNER_APP_ID,
            root,
            &entry,
            &Arc::new(serde_json::from_value(minimal_snapshot_json()).unwrap()),
            &snapshot_id,
            &fp,
            Some("sha256-accepted"),
            None,
            None,
            None,
        )
        .await;
        assert_eq!(r.status, "ok");
        assert_eq!(
            r.result
                .expect("ok status carries a result")
                .snapshot_sha256
                .as_deref(),
            Some("sha256-accepted")
        );
    }

    #[test]
    fn parse_supplied_snapshot_rejects_pre_0_22_control_mode_shape() {
        // The pre-0.22.0 SDK wire (no identifier/state/registeredAt/mounted,
        // bare-string component actions) must fail LOUDLY with a serde path
        // now that the shape-patching adapter is gone — silent shape-patching
        // is exactly what the unification removed.
        let raw = json!({
            "timestamp": 1000i64,
            "elements": [{
                "id": "btn-1",
                "actions": ["click"],
                "bbox": { "x": 1.0, "y": 2.0, "width": 30.0, "height": 40.0 },
            }]
        });
        let err = parse_supplied_snapshot(raw).expect_err("legacy wire must be rejected");
        assert!(
            err.contains("strict canonical parse"),
            "error should carry the strict-parse prefix; got {err}"
        );
    }

    #[test]
    fn parse_supplied_snapshot_accepts_live_0_22_fixture() {
        // Captured from ui-bridge 0.22.0 `createSnapshot()` (the payload
        // `GET /ui-bridge/control/snapshot` serves): the canonical superset
        // with every SDK extra on the wire (tagName, category/kind, stableRef,
        // origin, componentActionBasePath, actionInvocationPath, scope,
        // registration metadata, visibility, undoDepth, ...). Strict parse
        // must succeed and read the canonical fields through the extras.
        let raw: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/sdk_0_22_control_snapshot.json"))
                .expect("fixture is valid JSON");
        let snap = parse_supplied_snapshot(raw).expect("0.22.0 wire strict-parses");

        assert_eq!(snap.elements.len(), 2);
        let el = &snap.elements[0];
        assert_eq!(el.id, "save-btn");
        assert_eq!(el.element_type, "button");
        assert!(!el.identifier.xpath.is_empty());
        assert!(el.mounted);
        assert!(el.registered_at > 0);

        assert_eq!(snap.components.len(), 1);
        let comp = &snap.components[0];
        assert_eq!(comp.id, "editor");
        assert!(comp.mounted);
        assert_eq!(comp.actions.len(), 2);
        assert_eq!(comp.actions[0].id, "save");
        assert_eq!(comp.actions[0].label.as_deref(), Some("Save"));
        assert_eq!(comp.actions[1].id, "reset");

        let undo = snap.undo_redo.expect("undoRedo present");
        assert!(undo.can_undo);
        assert!(!undo.can_redo);
        assert_eq!(undo.summary, "Can undo (Typing).");

        assert_eq!(snap.workflows.len(), 1);
        assert_eq!(snap.workflows[0].step_count, 1);
    }

    // ------------------------------------------------------------------------
    // Plan 06 — emit-callsite helpers
    // ------------------------------------------------------------------------

    /// Drain any pre-existing events on the broadcast (cross-test
    /// contamination) and recv up to `max_attempts` items, returning the
    /// first one whose `snapshot_id` matches the supplied marker.
    /// Defensive against parallel-test interference on the singleton.
    fn recv_matching_invoked(
        rx: &mut tokio::sync::broadcast::Receiver<SpecApiEvent>,
        marker: &str,
        max_attempts: usize,
    ) -> Option<SpecApiEvent> {
        for _ in 0..max_attempts {
            match rx.try_recv() {
                Ok(ev) => match &ev {
                    SpecApiEvent::SpecCheckInvoked { snapshot_id, .. }
                    | SpecApiEvent::SpecCheckCompleted { snapshot_id, .. }
                        if snapshot_id == marker =>
                    {
                        return Some(ev)
                    }
                    _ => continue,
                },
                Err(_) => return None,
            }
        }
        None
    }

    #[test]
    fn invoke_emit_publishes_spec_check_invoked() {
        let mut rx = events::subscribe(RUNNER_APP_ID);
        let marker = "scs_test_invoke_emit_1";
        invoke_emit(
            RUNNER_APP_ID,
            marker,
            vec!["settings-general".into()],
            "http",
        );
        let event = recv_matching_invoked(&mut rx, marker, 32)
            .expect("SpecCheckInvoked with marker must arrive");
        match event {
            SpecApiEvent::SpecCheckInvoked {
                page_ids,
                invoked_via,
                ..
            } => {
                assert_eq!(page_ids, vec!["settings-general".to_string()]);
                assert_eq!(invoked_via, "http");
            }
            other => panic!("expected SpecCheckInvoked, got {other:?}"),
        }
    }

    #[test]
    #[allow(clippy::useless_conversion)] // spec_content_hash: String or Option<String>
    fn completion_counts_rolls_up_match_outcomes() {
        // Hand-construct three SpecCheckResults with deterministic outcomes
        // to exercise the rate-mean + outcome-bucket math.
        let mk = |outcome: MatchOutcome, rate: f32| SpecCheckResult {
            result_schema_version: 1,
            snapshot_id: String::new(),
            snapshot_sha256: None,
            spec_content_hash: String::new().into(),
            spec_version: "1.0".into(),
            page_id: "p".into(),
            state_results: vec![],
            summary: qontinui_types::spec_check::SpecCheckSummary {
                match_outcome: outcome,
                overall_match_rate: rate,
                severity_counts: Default::default(),
                recommended_state: None,
                recommendation_reason: None,
            },
            bridge_fingerprint: qontinui_types::spec_check::BridgeFingerprint {
                app_id: "test".into(),
                app_version: None,
                route: None,
                bridge_version: None,
                snapshot_timestamp: String::new(),
                element_count: 0,
            },
            evaluated_at: String::new(),
            warnings: vec![],
            classification: ThresholdConfig::default().classify_match_rate(rate),
            thresholds_used: ThresholdConfig::default(),
        };
        let a = mk(MatchOutcome::FullMatch, 1.0);
        let b = mk(MatchOutcome::PartialMatch, 0.5);
        let c = mk(MatchOutcome::NoMatch, 0.0);
        let results = vec![&a, &b, &c];
        let (perfect, partial, no_match, eval_error, overall) = completion_counts(&results, 4); // 4 inputs, 3 evaluated → 1 eval_error
        assert_eq!(perfect, 1);
        assert_eq!(partial, 1);
        assert_eq!(no_match, 1);
        assert_eq!(eval_error, 1);
        assert!((overall - 0.5).abs() < f32::EPSILON);

        // Empty results bucket: zero across the board, overall = 0.0.
        let (p, q, n, e, o) = completion_counts(&[], 0);
        assert_eq!((p, q, n, e), (0, 0, 0, 0));
        assert_eq!(o, 0.0);
    }

    // ========================================================================
    // Stream D — POST /spec-check + /spec-check/batch body extensions
    // ========================================================================

    /// D.8 #7: `POST /spec-check` deserialization must reject a body that
    /// omits `app_id`. axum's `Json` extractor maps a Deserialize error to
    /// HTTP 400 — we verify the contract at the struct level (same effect,
    /// independent of the full ApiState test harness).
    #[test]
    fn post_spec_check_missing_app_id_returns_400() {
        // Missing the required `appId` field → deserialize must fail.
        let result: Result<SpecCheckRequest, _> = serde_json::from_value(json!({
            "pageId": "active-runs"
        }));
        assert!(
            result.is_err(),
            "SpecCheckRequest with no appId must fail to deserialize (which axum maps to 400); got {:?}",
            result
        );

        // Both fields present → deserialize succeeds.
        let result_ok: SpecCheckRequest = serde_json::from_value(json!({
            "appId": "qontinui-web",
            "pageId": "active-runs"
        }))
        .expect("body with both fields must deserialize");
        assert_eq!(result_ok.app_id, "qontinui-web");
        assert_eq!(result_ok.page_id, "active-runs");

        // Empty-string app_id deserializes successfully at the wire level —
        // the storage::resolve_specs_root layer rejects it via the registry
        // lookup (no row with empty app_id). The wire contract is "present
        // and a String"; emptiness is a runtime / lookup concern.
        let result_empty: SpecCheckRequest = serde_json::from_value(json!({
            "appId": "",
            "pageId": "active-runs"
        }))
        .expect("empty appId is accepted at the wire level");
        assert_eq!(result_empty.app_id, "");
    }

    /// D.8 #8 (PG-gated): unknown app_id → 404 + cause `app-not-found`.
    /// Verified at the resolver level — the same code path the handler uses.
    #[tokio::test]
    #[ignore = "requires PG via DATABASE_URL"]
    async fn post_spec_check_unknown_app_id_returns_404_app_not_found() {
        use crate::database::pg::PgDb;
        let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
            "postgres://qontinui_user:qontinui_password@localhost:5433/qontinui_db".to_string()
        });
        let pg = PgDb::new(&url)
            .await
            .expect("PgDb::new for Stream D spec_check tests");
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let unknown_id = format!("d8-unknown-{}", nanos);
        let err = storage::resolve_specs_root(&pg, &unknown_id)
            .await
            .expect_err("unregistered app must error");
        match err {
            qontinui_types::apps::AppError::NotRegistered { app_id } => {
                // The handler maps this to HTTP 404 with cause `app-not-found`.
                assert_eq!(app_id, unknown_id);
            }
            other => panic!("expected NotRegistered, got {:?}", other),
        }
    }

    /// D.8 #9 (PG-gated): known app, unknown page → handler returns 404 +
    /// cause `spec-not-found`. Verified at the storage layer (the handler
    /// short-circuits on `read_ir` returning `Ok(None)`).
    #[tokio::test]
    #[ignore = "requires PG via DATABASE_URL"]
    async fn post_spec_check_known_app_unknown_page_returns_404_spec_not_found() {
        use crate::database::pg::PgDb;
        use qontinui_types::apps::RegisterAppRequest;
        let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
            "postgres://qontinui_user:qontinui_password@localhost:5433/qontinui_db".to_string()
        });
        let pg = PgDb::new(&url)
            .await
            .expect("PgDb::new for Stream D spec_check tests");

        let tmp = tempfile::tempdir().unwrap();
        let specs_root = tmp.path().join("specs");
        std::fs::create_dir_all(&specs_root).unwrap();

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let app_id = format!("d9-known-{}", nanos);
        let req = RegisterAppRequest::new(
            app_id.clone(),
            tmp.path().to_string_lossy(),
            format!("http://localhost:3001/{}", app_id),
            format!("Test App {}", app_id),
        );
        pg.insert_app(&req).await.expect("insert app");

        // Resolve succeeds (app is registered).
        let root = storage::resolve_specs_root(&pg, &app_id)
            .await
            .expect("registered app resolves");
        // But read_ir for a non-existent page returns Ok(None) — the handler
        // maps this to HTTP 404 with cause `spec-not-found`.
        let result = storage::read_ir(&root, &app_id, "no-such-page-d9").expect("read_ir ok");
        assert!(result.is_none(), "unknown page must return None");

        // Cleanup.
        let _ = pg.delete_app(&app_id).await;
    }

    /// D.8 #10: `POST /spec-check/batch` accepts a single `app_id` field —
    /// cross-app batching is rejected by the struct shape (one `app_id` per
    /// request). Clients with multi-app workloads must split into N batches.
    #[test]
    fn post_spec_check_batch_resolves_against_one_app_root() {
        // Single app per batch is the canonical shape.
        let single: BatchRequest = serde_json::from_value(json!({
            "appId": "qontinui-web",
            "snapshot": { "source": "supplied", "blob": minimal_snapshot_json() },
            "pages": [
                { "pageId": "active-runs" },
                { "pageId": "completed-runs" }
            ],
            "stream": false
        }))
        .expect("single-app batch must deserialize");
        assert_eq!(single.app_id, "qontinui-web");
        assert_eq!(single.pages.len(), 2);

        // Omitting appId rejects.
        let no_app: Result<BatchRequest, _> = serde_json::from_value(json!({
            "snapshot": { "source": "supplied", "blob": minimal_snapshot_json() },
            "pages": [{ "pageId": "active-runs" }],
            "stream": false
        }));
        assert!(
            no_app.is_err(),
            "BatchRequest with no appId must fail to deserialize; got {:?}",
            no_app
        );

        // Even if a caller tries to put `appId` on a per-page entry, the
        // BatchPageEntry struct ignores unknown fields (only pageId +
        // policyOverride) — there's no per-page app routing.
        // (Verified indirectly: the BatchPageEntry deserializer rejects no
        // unknown fields explicitly but the batch handler only ever passes
        // `req.app_id` to `evaluate_one` — see the spawn loop above.)
    }
}
