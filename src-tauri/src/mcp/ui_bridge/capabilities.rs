//! Miscellaneous handlers: capabilities manifest, keyboard shortcuts,
//! interaction metrics, action history, structured assertions, expect-text,
//! route manifest, ping/pong, IPC response, batch execution, render log,
//! workflow runner, element state.
//!
//! Grouped here because each handler is a thin stand-alone endpoint that
//! doesn't fit any of the bigger thematic families (screenshots, ai,
//! intents). `routes_manifest_handler` still needs the static
//! `route_manifest()` in `mod.rs` so it's re-exported via `pub(super)`.

use std::sync::Arc;
use std::time::Instant;

use axum::{
    extract::{Path, Query, RawQuery, State},
    http::StatusCode,
    response::Json,
};
use serde::{Deserialize, Serialize};
use tracing::{debug, error, info};

use crate::mcp::types::{api_error, ApiResponse, ApiState};
use crate::spec_api::storage::RUNNER_APP_ID;

use super::helpers::compute_snapshot_diff;
use super::request::{handle_ui_bridge_response, ui_bridge_request_sync};
use super::types::{classify_transport_error, UiBridgeError};

// ============================================================================
// Structured Assert (declarative assertions over DOM)
// ============================================================================

/// Request for a structured UI assertion.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StructuredAssertRequest {
    /// CSS selector or text to search for
    pub query: String,
    /// How to search: "css" (CSS selector), "text" (text content match), "textContains" (substring)
    #[serde(default = "default_query_type")]
    pub query_type: String,
    /// What to assert: "exists", "notExists", "count", "hasText", "hasClass", "isVisible", "hasAttribute"
    pub assertion: String,
    /// Expected value (for count, hasText, hasClass, hasAttribute assertions)
    #[serde(default)]
    pub expected: Option<serde_json::Value>,
    /// Attribute name (for hasAttribute assertion)
    #[serde(default)]
    pub attribute: Option<String>,
}

fn default_query_type() -> String {
    "css".to_string()
}

/// Result of a structured assertion.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssertResult {
    pub passed: bool,
    pub assertion: String,
    pub query: String,
    pub actual: serde_json::Value,
    pub expected: serde_json::Value,
    pub message: String,
}

/// A caller-supplied value as a complete JavaScript string literal, quotes
/// included, for splicing into the script the structured assert route
/// evaluates.
///
/// JSON encoding is the escape. It doubles every backslash, escapes the double
/// quote and escapes every C0 control character (CR and LF among them), so no
/// value can end the literal early or leave it unterminated. The two line
/// terminators JSON leaves raw, U+2028 and U+2029, are legal inside a
/// JavaScript string literal since ES2019, which made JSON string syntax a
/// subset of it. [`ui_bridge_expect_text_handler`] encodes its search text the
/// same way.
fn js_string_literal(value: &str) -> String {
    serde_json::Value::from(value).to_string()
}

/// Build the expression `POST /ui-bridge/control/assert` evaluates in the page.
///
/// Pure, so unit tests pin the script without a page or an [`ApiState`]. Every
/// caller-supplied string (`query`, a string `expected`, `attribute`) enters
/// the script only through [`js_string_literal`]; `count`'s `expected` is
/// formatted from an integer. `Err` is the 400 message for an unknown
/// `query_type` or `assertion`.
fn build_structured_assert_expression(request: &StructuredAssertRequest) -> Result<String, String> {
    // Build the JS expression for this assertion
    let query_js = match request.query_type.as_str() {
        "css" => format!(
            "document.querySelectorAll({})",
            js_string_literal(&request.query)
        ),
        "text" => format!(
            r#"Array.from(document.querySelectorAll('*')).filter(el => el.childNodes.length <= 3 && el.textContent.trim() === {})"#,
            js_string_literal(&request.query)
        ),
        "textContains" => format!(
            r#"Array.from(document.querySelectorAll('*')).filter(el => el.childNodes.length <= 3 && el.textContent.includes({}))"#,
            js_string_literal(&request.query)
        ),
        _ => {
            return Err(format!(
                "Invalid query_type '{}'. Use: css, text, textContains",
                request.query_type
            ));
        }
    };

    let assertion_js = match request.assertion.as_str() {
        "exists" => format!(
            r#"return JSON.stringify({{ found: ({}).length, passed: ({}).length > 0 }})"#,
            query_js, query_js
        ),
        "notExists" => format!(
            r#"return JSON.stringify({{ found: ({}).length, passed: ({}).length === 0 }})"#,
            query_js, query_js
        ),
        "count" => {
            let expected = request
                .expected
                .as_ref()
                .and_then(|v| v.as_i64())
                .ok_or_else(|| "assertion 'count' requires an integer `expected`".to_string())?;
            format!(
                r#"return JSON.stringify({{ found: ({}).length, passed: ({}).length === {}, expected: {} }})"#,
                query_js, query_js, expected, expected
            )
        }
        "isVisible" => {
            format!(
                r#"var els = {}; var visible = Array.from(els).filter(function(el) {{ var r = el.getBoundingClientRect(); return r.width > 0 && r.height > 0 && getComputedStyle(el).display !== 'none'; }}); return JSON.stringify({{ found: els.length, visible: visible.length, passed: visible.length > 0 }})"#,
                query_js
            )
        }
        "hasText" => {
            let expected_text = request
                .expected
                .as_ref()
                .and_then(|v| v.as_str())
                .ok_or_else(|| "assertion 'hasText' requires a string `expected`".to_string())?;
            format!(
                r#"var els = {}; var texts = Array.from(els).map(el => el.textContent.trim()); var found = texts.some(t => t.includes({})); return JSON.stringify({{ found: els.length, texts: texts.slice(0, 3), passed: found }})"#,
                query_js,
                js_string_literal(expected_text)
            )
        }
        "hasClass" => {
            let expected_class = request
                .expected
                .as_ref()
                .and_then(|v| v.as_str())
                .ok_or_else(|| "assertion 'hasClass' requires a string `expected`".to_string())?;
            format!(
                r#"var els = {}; var found = Array.from(els).some(el => el.classList.contains({})); var classes = Array.from(els).slice(0, 3).map(el => Array.from(el.classList).join(' ')); return JSON.stringify({{ found: els.length, classes: classes, passed: found }})"#,
                query_js,
                js_string_literal(expected_class)
            )
        }
        "hasAttribute" => {
            let attr = request
                .attribute
                .as_deref()
                .ok_or_else(|| "assertion 'hasAttribute' requires `attribute`".to_string())?;
            let expected_val = request.expected.as_ref().and_then(|v| v.as_str());
            let check = if let Some(val) = expected_val {
                format!(
                    "el.getAttribute({}) === {}",
                    js_string_literal(attr),
                    js_string_literal(val)
                )
            } else {
                format!("el.hasAttribute({})", js_string_literal(attr))
            };
            format!(
                r#"var els = {}; var found = Array.from(els).some(el => {}); return JSON.stringify({{ found: els.length, passed: found }})"#,
                query_js, check
            )
        }
        _ => {
            return Err(format!(
                "Invalid assertion '{}'. Use: exists, notExists, count, isVisible, hasText, hasClass, hasAttribute",
                request.assertion
            ));
        }
    };

    // Every arm is a statement list ending in a top-level `return`: this
    // wrapper's value is what the page hands back. An arm that wraps itself in
    // its own IIFE computes the result and discards it, so the page returns
    // `undefined` and the route reports `passed: false` for an element that
    // matches (coord finding edfbb26a: hasText, hasClass and hasAttribute).
    Ok(format!("(() => {{ {assertion_js} }})()"))
}

/// POST /ui-bridge/control/assert
///
/// Evaluate a structured UI assertion without writing JavaScript.
/// Supports CSS selectors and text search with common assertion types.
/// Returns a structured pass/fail result.
pub async fn ui_bridge_structured_assert_handler(
    State(state): State<Arc<ApiState>>,
    Json(request): Json<StructuredAssertRequest>,
) -> Result<Json<ApiResponse<AssertResult>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!(
        "UI Bridge API: Structured assert ({} {} on '{}')",
        request.assertion, request.query_type, request.query
    );

    let full_expr = build_structured_assert_expression(&request)
        .map_err(|message| (StatusCode::BAD_REQUEST, Json(api_error(message))))?;

    // Use the safe evaluate path
    let payload = serde_json::json!({ "expression": full_expr });

    match ui_bridge_request_sync(&state, "page_evaluate", payload).await {
        Ok(data) => {
            // No verdict is an ERROR, never `passed: false`: a script that
            // produced no JSON string with a boolean `passed` says nothing
            // about the UI under test.
            let no_verdict = |why: &str| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(api_error(format!(
                        "Assertion '{}' produced no verdict: {}",
                        request.assertion, why
                    ))),
                )
            };
            let result_str = super::helpers::evaluate_ipc_value(&data)
                .and_then(|v| v.as_str())
                .ok_or_else(|| no_verdict("the page returned no string value"))?;
            let parsed: serde_json::Value = serde_json::from_str(result_str)
                .map_err(|e| no_verdict(&format!("unparseable result ({})", e)))?;
            let passed = parsed
                .get("passed")
                .and_then(|p| p.as_bool())
                .ok_or_else(|| no_verdict("result has no boolean `passed`"))?;

            let result = AssertResult {
                passed,
                assertion: request.assertion.clone(),
                query: request.query.clone(),
                actual: parsed.clone(),
                expected: request.expected.clone().unwrap_or(serde_json::Value::Null),
                message: if passed {
                    format!(
                        "Assertion '{}' passed for '{}'",
                        request.assertion, request.query
                    )
                } else {
                    format!(
                        "Assertion '{}' failed for '{}': {:?}",
                        request.assertion, request.query, parsed
                    )
                },
            };

            Ok(Json(ApiResponse::success(result)))
        }
        Err(e) => {
            error!("UI Bridge API: structured assert evaluation failed: {}", e);
            match super::request::wrap_ipc_result(Err(e)) {
                Err(status_body) => Err(status_body),
                Ok(_) => unreachable!("wrap_ipc_result(Err) is always an error"),
            }
        }
    }
}

// ============================================================================
// Keyboard Shortcuts
// ============================================================================

/// Get discovered keyboard shortcuts.
pub async fn ui_bridge_get_keyboard_shortcuts_handler(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Getting keyboard shortcuts");

    match ui_bridge_request_sync(&state, "get_keyboard_shortcuts", serde_json::json!({})).await {
        Ok(data) => Ok(Json(ApiResponse::success(data))),
        Err(e) => {
            error!("UI Bridge API: {}", e);
            Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e))))
        }
    }
}

// ============================================================================
// Expect text
// ============================================================================

/// POST /ui-bridge/ai/expect
///
/// Wait for a substring to appear anywhere in the page text.
pub async fn ui_bridge_expect_text_handler(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let body = body
        .map(|Json(v)| v)
        .unwrap_or_else(|| serde_json::json!({}));

    let text = match body.get("text").and_then(|v| v.as_str()) {
        Some(t) if !t.is_empty() => t.to_string(),
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(api_error("expect: 'text' is required")),
            ));
        }
    };
    let timeout_ms = body.get("timeout").and_then(|v| v.as_u64()).unwrap_or(5000);
    let poll_interval_ms = body
        .get("pollIntervalMs")
        .and_then(|v| v.as_u64())
        .unwrap_or(250)
        .max(50);
    let case_insensitive = body
        .get("caseInsensitive")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Truncate on a char boundary — &text[..60] panics on multi-byte UTF-8.
    let text_preview: String = text.chars().take(60).collect();

    info!(
        "UI Bridge API: expect text=\"{}\" timeout={}ms ci={}",
        text_preview, timeout_ms, case_insensitive
    );

    // Use serde_json::to_string to produce a fully RFC-compliant JS string
    // literal.
    let js_literal = serde_json::to_string(&text).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Failed to encode search text: {}", e))),
        )
    })?;
    let js = if case_insensitive {
        format!(
            "document.body.innerText.toLowerCase().includes({}.toLowerCase())",
            js_literal
        )
    } else {
        format!("document.body.innerText.includes({})", js_literal)
    };

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    let start = std::time::Instant::now();
    let mut polls: u32 = 0;
    let mut consecutive_errors: u32 = 0;
    let mut last_error: Option<String> = None;

    loop {
        polls += 1;

        let payload = serde_json::json!({ "expression": js });
        match ui_bridge_request_sync(&state, "page_evaluate", payload).await {
            Ok(data) => {
                consecutive_errors = 0;
                last_error = None;
                let raw = super::helpers::evaluate_ipc_value(&data);
                let value = raw
                    .and_then(|v| v.as_bool())
                    .or_else(|| raw.and_then(|v| v.as_str()).map(|s| s == "true"))
                    .unwrap_or(false);
                if value {
                    let elapsed_ms = start.elapsed().as_millis() as u64;
                    return Ok(Json(ApiResponse::success(serde_json::json!({
                        "found": true,
                        "elapsed_ms": elapsed_ms,
                        "polls": polls,
                    }))));
                }
            }
            Err(e) => {
                consecutive_errors += 1;
                debug!("expect: poll {} transport error: {}", polls, e);
                last_error = Some(e);
                if consecutive_errors >= 3 {
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(api_error(format!(
                            "expect: {} consecutive transport errors, giving up. Last error: {}",
                            consecutive_errors,
                            last_error.as_deref().unwrap_or("unknown")
                        ))),
                    ));
                }
            }
        }

        let now = std::time::Instant::now();
        if now >= deadline {
            let elapsed_ms = start.elapsed().as_millis() as u64;
            let msg = format!(
                "expect: timeout after {}ms ({} polls) waiting for text",
                elapsed_ms, polls
            );
            info!("UI Bridge API: {}", msg);
            return Err((
                StatusCode::REQUEST_TIMEOUT,
                Json(api_error(format!("{} \"{}\"", msg, text_preview))),
            ));
        }

        let poll_sleep = std::time::Duration::from_millis(poll_interval_ms);
        let remaining = deadline.saturating_duration_since(now);
        tokio::time::sleep(poll_sleep.min(remaining)).await;
    }
}

// ============================================================================
// Tier 3.2 — Mixed action/wait/snapshot batch execution
// ============================================================================

/// Resolve the step array for `/control/batch-execute`, accepting both
/// spellings.
///
/// This endpoint reads `actions` while its sibling `/control/batch` reads
/// `steps`, and nothing reconciled them: the repo's own
/// `scripts/contract-smoke.ps1` probed this route with `{"steps":[]}` — a key
/// matching neither the handler nor any caller. The old `unwrap_or_default()`
/// then turned that mismatch into an EMPTY batch returning 200 success having
/// executed nothing, so the endpoint's only in-repo probe could not have
/// detected it being broken. That is part of why the `id` / `elementId` defect
/// fixed alongside `request::element_action_payload` survived here as long as
/// it did.
///
/// An empty batch stays a legitimate no-op, but it now has to be *requested*
/// (`{"actions": []}`); a body carrying neither key is malformed and says so,
/// which is what makes a vacuous probe impossible to reintroduce silently.
fn resolve_batch_steps(
    request: &serde_json::Value,
) -> Result<Vec<serde_json::Value>, (&'static str, &'static str)> {
    let found = ["actions", "steps"]
        .into_iter()
        .find_map(|k| request.get(k));

    match found {
        Some(serde_json::Value::Array(arr)) => Ok(arr.clone()),
        Some(_) => Err((
            "steps_not_an_array",
            "`actions` (alias: `steps`) must be an array of steps",
        )),
        None => Err((
            "steps_missing",
            "request must carry an `actions` array (alias: `steps`)",
        )),
    }
}

/// Read the stop-on-error flag for `/control/batch-execute`, accepting the
/// spellings its sibling endpoints use. This handler read only snake_case while
/// `/control/batch` reads `stopOnError` / `stopOnFailure`, so a caller moving
/// between the two silently lost the flag and fell back to the `true` default.
fn batch_stop_on_error(request: &serde_json::Value) -> bool {
    ["stop_on_error", "stopOnError", "stopOnFailure"]
        .into_iter()
        .find_map(|k| request.get(k).and_then(|v| v.as_bool()))
        .unwrap_or(true)
}

/// Build the 400 for a `/control/batch-execute` body that carries no usable
/// step array, matching the error envelope `/control/batch` already returns for
/// an oversized batch.
fn batch_execute_bad_request(error: &str, detail: &str) -> (StatusCode, Json<ApiResponse<()>>) {
    (
        StatusCode::BAD_REQUEST,
        Json(ApiResponse {
            success: false,
            data: None,
            error: Some(
                serde_json::to_string(&serde_json::json!({
                    "error": error,
                    "detail": detail,
                }))
                .unwrap_or_default(),
            ),
            error_detail: None,
            hint: None,
            code: None,
            refusal: None,
        }),
    )
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/control/batch-execute` is ONE `batch_action` (`batch:<n>`) on its first target; an empty batch
/// records nothing.
pub async fn ui_bridge_control_batch_execute_handler(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let action = crate::journey::cursor::ActionSpec::batch(
        body.get("actions")
            .or_else(|| body.get("steps"))
            .and_then(|v| v.as_array())
            .map(Vec::as_slice)
            .unwrap_or_default(),
    );
    // `None` until a step is actually DISPATCHED: a batch whose steps were
    // all refused before dispatch reached no UI and records no edge.
    let mut verdict: Option<super::request::ActionOutcome> = None;
    let result = ui_bridge_control_batch_execute_handler_dispatch(
        State(Arc::clone(&state)),
        Json(body),
        &mut verdict,
    )
    .await;
    // An empty batch acted on nothing: no edge (N7).
    if let Some(action) = action {
        crate::journey::capture::record_control_verdict(
            &state,
            dispatched_batch_verdict(&result, verdict),
            action,
        );
    }
    result
}

/// Fold one DISPATCHED step's outcome into a batch's journey verdict. The
/// first dispatched step seeds it; a step refused before dispatch must not be
/// passed here.
fn absorb_dispatched(
    verdict: &mut Option<super::request::ActionOutcome>,
    step: super::request::ActionOutcome,
) {
    verdict
        .get_or_insert(super::request::ActionOutcome::Succeeded)
        .absorb(step);
}

/// The journey verdict for a control batch: on an `Ok` envelope, the fold of
/// its dispatched steps, and NO edge when none was dispatched; on an error
/// envelope, [`crate::journey::capture::control_action_verdict`]'s reading.
fn dispatched_batch_verdict<T: serde::Serialize, E: serde::Serialize>(
    result: &Result<Json<ApiResponse<T>>, (StatusCode, Json<ApiResponse<E>>)>,
    verdict: Option<super::request::ActionOutcome>,
) -> Option<super::request::ActionOutcome> {
    match (result, verdict) {
        (Ok(_), None) => None,
        (_, verdict) => crate::journey::capture::control_action_verdict_with(
            result,
            verdict.unwrap_or(super::request::ActionOutcome::Succeeded),
        ),
    }
}

/// POST /ui-bridge/control/batch-execute
///
/// `verdict` receives the batch's three-state ACTION verdict for the journey
/// ledger (plan 2026-11-18 D2): its `action` steps folded with
/// [`super::request::ActionOutcome::and_then_step`]. The envelope answers
/// `success: true` for a batch that RAN, whatever its steps said, so the
/// envelope cannot be the ledger's verdict.
async fn ui_bridge_control_batch_execute_handler_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(request): Json<serde_json::Value>,
    verdict: &mut Option<super::request::ActionOutcome>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let actions = match resolve_batch_steps(&request) {
        Ok(steps) => steps,
        Err((error, detail)) => return Err(batch_execute_bad_request(error, detail)),
    };
    let stop_on_error = batch_stop_on_error(&request);

    let total = actions.len();

    info!(
        "UI Bridge API: control/batch-execute {} steps, stop_on_error={}",
        total, stop_on_error
    );

    let mut results: Vec<serde_json::Value> = Vec::with_capacity(total);
    let mut completed: usize = 0;

    for (i, step) in actions.iter().enumerate() {
        let step_type = step.get("type").and_then(|v| v.as_str()).unwrap_or("");

        let step_result: serde_json::Value = match step_type {
            "wait" => {
                let ms = step.get("ms").and_then(|v| v.as_u64()).unwrap_or(0);
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                serde_json::json!({ "index": i, "success": true, "data": { "waited_ms": ms } })
            }

            "snapshot" => {
                match ui_bridge_request_sync(&state, "get_snapshot", serde_json::json!({})).await {
                    Ok(snap) => {
                        serde_json::json!({ "index": i, "success": true, "data": snap })
                    }
                    Err(e) => {
                        serde_json::json!({ "index": i, "success": false, "error": e })
                    }
                }
            }

            "action" => {
                // Lift the flat step into a proper action envelope. This used
                // to emit `{"id": ..., "action": "<name>", "params": ...}`:
                // the frontend reads `elementId`, so every "action" step in a
                // batch-execute failed with "elementId and action are
                // required", and `params` was a sibling the handler never
                // reads. It also read only `element_id` while its sibling
                // endpoint below read only `elementId`; the helper accepts
                // both. See `action_wire::element_action_payload`. A step with
                // no action name is refused and nothing is dispatched.
                let payload = super::action_wire::step_action_payload(step);
                // A refused step dispatched nothing, so it is not folded into
                // the journey verdict (a pre-dispatch refusal records no edge).
                let was_dispatched = payload.is_ok();
                let dispatched = match payload {
                    Ok(payload) => ui_bridge_request_sync(&state, "execute_action", payload).await,
                    Err(missing) => Ok(missing.response()),
                };

                match dispatched {
                    Ok(data) => {
                        // Strict: an absent `success` is INDETERMINATE → failure.
                        let (data, outcome) = super::request::normalize_action_result(data);
                        let mut step = serde_json::json!({
                            "index": i,
                            "success": outcome.succeeded(),
                            "data": data,
                        });
                        if let Some(err) = outcome.error_message() {
                            step["error"] = serde_json::Value::String(err);
                        }
                        if was_dispatched {
                            absorb_dispatched(verdict, outcome);
                        }
                        step
                    }
                    Err(e) => {
                        absorb_dispatched(
                            verdict,
                            super::request::ActionOutcome::Failed(Some(e.clone())),
                        );
                        serde_json::json!({ "index": i, "success": false, "error": e })
                    }
                }
            }

            unknown => {
                serde_json::json!({
                    "index": i,
                    "success": false,
                    "error": format!("Unknown step type: {}", unknown)
                })
            }
        };

        let step_ok = step_result
            .get("success")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        results.push(step_result);
        completed += 1;

        if !step_ok && stop_on_error {
            break;
        }
    }

    Ok(Json(ApiResponse::success(serde_json::json!({
        "results": results,
        "completed": completed,
        "total": total,
    }))))
}

// ============================================================================
// Capabilities manifest
// ============================================================================

/// Capabilities endpoint — static listing of all supported features.
pub async fn ui_bridge_capabilities_handler() -> Json<ApiResponse<serde_json::Value>> {
    Json(ApiResponse::success(serde_json::json!({
        "version": "0.3.1",
        // The same constant the frontend stamps into every snapshot as `appId`
        // and `project.apps` is self-registered under — one id, never a
        // second literal (see `state_discovery::capture::resolve_app_id`).
        "appId": RUNNER_APP_ID,
        "appType": "desktop",
        "framework": "tauri",
        "categories": {
            "control": {
                "description": "Element discovery, actions, navigation, forms",
                "endpoints": ["snapshot", "elements", "element/:id", "element/:id/state", "element/:id/action",
                    "discover", "find", "components", "component/:id/state", "navigate-and-wait",
                    "page/navigate", "page/refresh",
                    "page/back", "page/forward", "page/evaluate", "forms", "fill", "forms/snapshot", "forms/diff",
                    // Document/window-level key dispatch (mcp/ui_bridge/keyboard.rs).
                    // `page/send-keys` is the SDK-declared route; `key` is the
                    // runner's own literal-key form. Both were missing here, so
                    // this manifest advertised no key dispatch at all.
                    "page/send-keys", "key",
                    "workflows", "specs", "query-selector", "keyboard-shortcuts", "batch",
                    // Listed here for the first time — see the `batchExecute`
                    // entry below for why its absence mattered.
                    "batch-execute"],
                "batch": {
                    "method": "POST",
                    "path": "/ui-bridge/control/batch",
                    "description": "Execute a sequence of element actions with snapshot diff",
                    "maxBatchSize": 50,
                    "body": {
                        "steps": "[{ elementId, action, params? }]",
                        "stopOnError": "boolean (default: true)"
                    }
                },
                // `/control/batch-execute` is a live route that this manifest
                // did not list at all, so the only in-repo description of its
                // body was the smoke probe -- which posted the WRONG key and
                // still passed. An undocumented endpoint whose handler
                // silently accepted a key mismatch is how the `id`/`elementId`
                // defect survived; documenting the grammar is the other half
                // of that fix.
                "batchExecute": {
                    "method": "POST",
                    "path": "/ui-bridge/control/batch-execute",
                    "description": "Execute mixed action / wait / snapshot steps serially. Unlike `batch`, steps are typed and need not all be element actions.",
                    "body": {
                        "actions": "[{ type: 'action'|'wait'|'snapshot', ... }] (alias: `steps`) — REQUIRED; a body carrying neither key is a 400 `steps_missing`, an empty batch must be asked for explicitly as []",
                        "stopOnError": "boolean (default: true) (aliases: `stop_on_error`, `stopOnFailure`)"
                    },
                    "stepShapes": {
                        "action": "{ type: 'action', elementId (alias: `element_id`), action: string | { action, params?, waitOptions?, ... }, params? }",
                        "wait": "{ type: 'wait', ms: number }",
                        "snapshot": "{ type: 'snapshot' }"
                    }
                },
                "navigateAndWait": {
                    "method": "POST",
                    "path": "/ui-bridge/control/navigate-and-wait",
                    "description": "Click an element, wait for the DOM to stabilize, return a fresh snapshot. Replaces the click → sleep → discover → snapshot pattern.",
                    "body": {
                        "elementId": "string (required)",
                        "action": "string (default: 'click')",
                        "params": "object (optional, passed to the action)",
                        "waitForStableMs": "number (default: 800, how long element count must be unchanged)",
                        "timeoutMs": "number (default: 8000, overall deadline)"
                    },
                    "response": "Same shape as GET /control/snapshot. On timeout, includes navigateAndWait.timedOut: true."
                }
            },
            "ai": {
                "description": "AI-powered search, assertions, semantic snapshots, NL actions, and a pixel diff of two base64 images",
                // `image-diff` is the one live route of the retired `media`
                // category. The `/ai/media/*` family it sat beside died in two
                // steps: the ui-bridge SDK removed its `/ai/media/*` handlers
                // in ui-bridge 2d35d0d (2026-05-14), after which the RUNNER's
                // `/ui-bridge/sdk/ai/media/*` proxies to them returned no
                // image fact; those runner proxies were then deleted by
                // runner#2242 (landed as ce93e149a; plan
                // 2026-10-13-image-generation-and-visual-judgment D6).
                // Image capture and analysis live under `/ui-bridge/vision/*`.
                "endpoints": ["find", "search", "execute", "assert", "assert-batch", "snapshot", "summary",
                    "semantic-search", "diff", "execute-with-diff", "bookmarks", "scoped-diff",
                    "summarize-diff", "categorize-last-diff", "image-diff"]
            },
            "stateMachine": {
                "description": "State discovery, activation, transitions, navigation",
                "endpoints": ["states", "states/active", "states/snapshot", "states/find-path",
                    "states/navigate", "state/:id", "state/:id/activate", "state/:id/deactivate",
                    "state-groups", "transitions", "transition/:id/can-execute", "transition/:id/execute"]
            },
            "navigation": {
                "description": "Deterministic navigation-complete signal with idle fallback",
                "endpoints": ["wait-for-navigation"]
            },
            "idle": {
                "description": "Composite and per-signal idle detection",
                "endpoints": ["idle-status", "idle-status/:signal", "wait-for-idle",
                    "wait-for-idle/:signal", "wait-for-targets"]
            },
            "design": {
                "description": "Design inspection, styles, audit, responsive, evaluation",
                "endpoints": ["design/element/{id}/styles", "design/snapshot", "design/audit", "design/responsive",
                    "design/evaluate", "design/evaluate/baseline", "design/evaluate/contexts", "design/evaluate/diff"]
            },
            "network": {
                "description": "Network request monitoring",
                "endpoints": ["network-requests", "network-requests/in-flight", "network-request/:id",
                    "network-requests/wait"]
            },
            "errorTracking": {
                "description": "Error sessions, baselines, reports, console error grouping",
                "endpoints": ["error-sessions/start", "error-sessions", "error-sessions/end",
                    "error-baselines/capture", "error-baselines/compare", "error-report", "error-snapshots",
                    "console-errors", "console-errors/clear"],
                "consoleErrors": {
                    "queryParams": {
                        "since": "number (epoch ms)",
                        "limit": "number (default 50)",
                        "group": "boolean (default false) — return grouped errors",
                        "groupBy": "'fingerprint' | 'message' | 'source' (default 'fingerprint')"
                    }
                }
            },
            "clipboard": {
                "description": "System clipboard read/write (OS-level via arboard)",
                "available": true
            },
            "jsEvaluation": {
                "description": "Arbitrary JavaScript evaluation in webview",
                "available": true
            },
            "annotations": {
                "description": "Element annotation CRUD with coverage tracking",
                "endpoints": ["annotations", "annotation/{id}", "annotations/coverage", "annotations/export", "annotations/import"]
            },
            "intents": {
                "description": "Intent registration, discovery, and execution",
                "endpoints": ["intents", "intents/find", "intents/execute", "intents/execute-from-query"]
            },
            "history": {
                "description": "Action history, interaction metrics, performance entries",
                "endpoints": ["action-history", "metrics", "performance-entries"]
            },
            "timeline": {
                "description": "Performance timeline, browser events, error snapshots",
                "endpoints": ["timeline", "browser-events", "error-snapshots"]
            },
            "debug": {
                "description": "Debug tools for element inspection and highlighting",
                "endpoints": ["element-tree", "highlight/{id}"]
            },
            "analysis": {
                "description": "AI-powered analysis: data extraction, regions, structured data, cross-app",
                "endpoints": ["analyze/data", "analyze/regions", "analyze/structured-data",
                    "analyze/cross-app-compare", "recovery/attempt"]
            },
            "batch": {
                "description": "Execute multiple UI Bridge operations in a single HTTP call",
                "endpoints": ["batch"],
                "maxBatchSize": 50,
                "parameters": {
                    "operations": "Array of { id, operation, params } objects",
                    "stopOnError": "boolean (default: false) — stop on first failure"
                }
            },
            "withDiff": {
                "description": "Execute action(s) with atomic change-buffer tracking (enable → act → drain → disable)",
                "endpoints": ["control/with-diff"],
                "parameters": {
                    "single": "{ operation, elementId, params } — returns { result, changes, changeCount }",
                    "batch": "{ operations: [{ operation, elementId, params }] } — returns { results, changes, changeCount }"
                }
            },
            "diagnostics": {
                "description": "WebView readiness diagnostics and proactive health checks",
                "endpoints": ["diagnostics", "diagnostics/readiness"],
                "readiness": {
                    "method": "GET",
                    "path": "/ui-bridge/diagnostics/readiness",
                    "description": "Returns 200 when frontend is ready, 503 with diagnostic details when not ready",
                    "response": "{ ready, sdk_connected, last_pong_age_ms, uptime_ms }"
                }
            },
            "stableRefs": {
                "description": "Stable element references that survive React re-renders via fingerprint + semantic path fallback",
                "includeInDiscover": true,
                "resolutionStrategies": ["primaryId", "data-ui-bridge-id", "fingerprint", "semanticPath"]
            }
        }
    })))
}

// ============================================================================
// Action history / interaction metrics
// ============================================================================

/// Get action history.
pub async fn ui_bridge_get_action_history_handler(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Get action history");
    match ui_bridge_request_sync(&state, "get_action_history", serde_json::json!({})).await {
        Ok(data) => Ok(Json(ApiResponse::success(data))),
        Err(e) => {
            error!("UI Bridge API: Get action history failed: {}", e);
            Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e))))
        }
    }
}

/// Get interaction metrics.
pub async fn ui_bridge_get_interaction_metrics_handler(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Get interaction metrics");
    match ui_bridge_request_sync(&state, "get_interaction_metrics", serde_json::json!({})).await {
        Ok(data) => Ok(Json(ApiResponse::success(data))),
        Err(e) => {
            error!("UI Bridge API: Get interaction metrics failed: {}", e);
            Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e))))
        }
    }
}

// ============================================================================
// Workflow run/status + element state
// ============================================================================

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/control/workflow/{id}/run` is ONE `batch_action` (`workflow:<id>`, an
/// app-registered workflow id).
pub async fn ui_bridge_run_workflow_handler(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let action = crate::journey::cursor::ActionSpec::batch_kind(&format!("workflow:{id}"), None);
    let result =
        ui_bridge_run_workflow_handler_dispatch(State(Arc::clone(&state)), Path(id), body).await;
    crate::journey::capture::record_control_result(&state, &result, action);
    result
}

/// POST /ui-bridge/control/workflow/:id/run — Run a workflow via the unified workflow engine.
/// Proxies to the runner's existing `/unified-workflows/:id/run` endpoint via internal HTTP.
async fn ui_bridge_run_workflow_handler_dispatch(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Running workflow {}", id);

    let base_url = crate::mcp::types::get_self_base_url(&state.app_state);
    let url = format!("{}/unified-workflows/{}/run", base_url, id);

    let request_body = body
        .map(|Json(v)| v)
        .unwrap_or_else(|| serde_json::json!({ "force_fresh_start": false }));

    let client = reqwest::Client::new();
    match client.post(&url).json(&request_body).send().await {
        Ok(resp) => {
            let status = resp.status();
            match resp.json::<serde_json::Value>().await {
                Ok(result) => {
                    if status.is_success() {
                        Ok(Json(ApiResponse::success(result)))
                    } else {
                        let err_msg = result
                            .get("error")
                            .and_then(|e| e.as_str())
                            .unwrap_or("Workflow execution failed")
                            .to_string();
                        Err((
                            StatusCode::from_u16(status.as_u16())
                                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                            Json(api_error(err_msg)),
                        ))
                    }
                }
                Err(e) => {
                    error!("UI Bridge API: Failed to parse run response: {}", e);
                    Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(api_error(format!("Failed to parse response: {}", e))),
                    ))
                }
            }
        }
        Err(e) => {
            error!("UI Bridge API: Failed to call unified workflow run: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to run workflow: {}", e))),
            ))
        }
    }
}

/// GET /ui-bridge/control/workflow/:run_id/status
pub async fn ui_bridge_get_workflow_status_handler(
    State(state): State<Arc<ApiState>>,
    Path(run_id): Path<String>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Getting workflow status for run {}", run_id);

    let task_run_result = state.app_state.pg_db.get_task_run(&run_id).await;
    match task_run_result {
        Ok(Some(task_run)) => {
            let status = match task_run.status.as_str() {
                "running" | "in_progress" => "running",
                "complete" | "completed" | "success" => "completed",
                "failed" | "error" => "failed",
                "stopped" | "cancelled" => "cancelled",
                _ => "pending",
            };
            let is_terminal = matches!(status, "completed" | "failed" | "cancelled");
            Ok(Json(ApiResponse::success(serde_json::json!({
                "workflowId": task_run.workflow_id.unwrap_or_default(),
                "runId": run_id,
                "status": status,
                "steps": [],
                "totalSteps": 0,
                "success": if is_terminal { Some(status == "completed") } else { None::<bool> },
                "taskName": task_run.task_name,
                "sessionsCount": task_run.sessions_count,
                "startedAt": task_run.created_at,
                "completedAt": task_run.completed_at,
                "error": task_run.error_message,
            }))))
        }
        Ok(None) => Err((
            StatusCode::NOT_FOUND,
            Json(api_error(format!("Task run not found: {}", run_id))),
        )),
        Err(e) => {
            error!("UI Bridge API: Failed to get task run: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to get task run: {}", e))),
            ))
        }
    }
}

/// Get all workflows.
pub async fn ui_bridge_get_workflows_handler(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Getting workflows");

    match ui_bridge_request_sync(&state, "get_workflows", serde_json::json!({})).await {
        Ok(data) => Ok(Json(ApiResponse::success(data))),
        Err(e) => {
            error!("UI Bridge API: {}", e);
            Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e))))
        }
    }
}

/// Get element state by ID.
pub async fn ui_bridge_get_element_state_handler(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    use crate::mcp::element_state_projection::{ipc_args_for, StateProjection, REFUSAL_CODE};
    info!("UI Bridge API: Getting element state for {}", id);

    let projection = match StateProjection::from_raw_query(raw.as_deref()) {
        Ok(p) => p,
        Err(refusal) => {
            let typed = crate::mcp::refusal_envelope::refusal_for_envelope(
                REFUSAL_CODE,
                StatusCode::BAD_REQUEST,
                Some(&refusal.message),
                None,
                None,
            );
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<()>::error_with_refusal(
                    refusal.message,
                    REFUSAL_CODE,
                    typed,
                )),
            ));
        }
    };

    match ui_bridge_request_sync(
        &state,
        "get_element_state",
        ipc_args_for(projection.as_ref(), &id),
    )
    .await
    {
        Ok(data) => Ok(Json(ApiResponse::success(data))),
        Err(e) => {
            error!("UI Bridge API: {}", e);
            Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e))))
        }
    }
}

// ============================================================================
// Render log
// ============================================================================

/// Optional query params for the render-log GET endpoint.
#[derive(Debug, Default, Deserialize)]
pub struct RenderLogQuery {
    /// Filter to entries from this window. Unlabeled entries are treated as
    /// `"main"`. Omit to return all entries (single-window default).
    #[serde(rename = "windowLabel")]
    pub window_label: Option<String>,
}

/// Get render log entries, optionally filtered by `?windowLabel=`.
pub async fn ui_bridge_get_render_log_handler(
    State(state): State<Arc<ApiState>>,
    Query(params): Query<RenderLogQuery>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Getting render log");

    let log = state.ui_bridge_render_log.lock().await;
    match params.window_label.as_deref() {
        // No filter — return the log verbatim (byte-identical to pre-window
        // behavior; existing single-window callers are unaffected).
        None => Ok(Json(ApiResponse::success(serde_json::json!({
            "entries": *log,
            "count": log.len()
        })))),
        // Filter to one window; an entry with no `windowLabel` counts as "main".
        Some(want) => {
            let entries: Vec<serde_json::Value> = log
                .iter()
                .filter(|e| {
                    e.get("windowLabel")
                        .and_then(|v| v.as_str())
                        .unwrap_or(super::request::MAIN_WINDOW_LABEL)
                        == want
                })
                .cloned()
                .collect();
            Ok(Json(ApiResponse::success(serde_json::json!({
                "count": entries.len(),
                "entries": entries,
            }))))
        }
    }
}

/// Append an entry to the render log.
pub async fn ui_bridge_append_render_log_handler(
    State(state): State<Arc<ApiState>>,
    Json(entry): Json<serde_json::Value>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let mut log = state.ui_bridge_render_log.lock().await;
    // Keep render log bounded to prevent memory leaks
    if log.len() >= 1000 {
        log.drain(0..100);
    }
    log.push(entry);
    Ok(Json(ApiResponse::success(serde_json::json!({
        "count": log.len()
    }))))
}

// ============================================================================
// Runner-owned windows
// ============================================================================

/// Enumerate the runner process's OWN Tauri webview windows.
///
/// Distinct from `/ui-bridge/control/windows`, which enumerates OS desktop
/// windows (Chrome, VS Code, …) for desktop automation. This lists the
/// webviews THIS runner process hosts — the main window plus any pop-out
/// terminal windows (`plans/2026-06-03-runner-popout-terminal-windows.md`) — so
/// UI Bridge clients can discover them and address requests with
/// `?windowLabel=` / a `windowLabel` payload field (see `request.rs`).
pub async fn ui_bridge_list_runner_windows_handler(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    use tauri::Manager;
    let main_label = qontinui_runner_lib::get_main_window_label();
    let mut windows: Vec<serde_json::Value> = state
        .app_handle
        .webview_windows()
        .into_iter()
        .map(|(label, win)| {
            let kind = if label.as_str() == main_label {
                "main"
            } else {
                "secondary"
            };
            serde_json::json!({
                "label": label,
                "kind": kind,
                "title": win.title().ok(),
            })
        })
        .collect();
    // Deterministic ordering so callers/tests get stable output.
    windows.sort_by(|a, b| {
        a.get("label")
            .and_then(|v| v.as_str())
            .cmp(&b.get("label").and_then(|v| v.as_str()))
    });
    Ok(Json(ApiResponse::success(serde_json::json!({
        "count": windows.len(),
        "windows": windows,
    }))))
}

// ============================================================================
// Pong / IPC response
// ============================================================================

/// Provenance of a `POST /ui-bridge/pong`.
///
/// The frontend sends pongs down two paths that mean **completely different
/// things**, and until this query parameter existed they landed in the same
/// atomic and were indistinguishable after the fact:
///
/// * `?source=event` — the `ui-bridge-ping` Tauri event was DELIVERED to the
///   renderer. Since the 2026-10-19 ui-wedge plan this is the PRIMARY answer
///   to a ping (`answerPing` in `src/hooks/ui-bridge-events/utils.ts`): a JS
///   `emit` is an async Tauri command run on `app-rt`, which never settles
///   while `app-rt` is starved, whereas this route is served on `mcp-api-rt`.
///   The Tauri `ui-bridge-pong` event is the fallback leg. Delivery of the
///   ping is proof the native message loop pumped, so this stamps the
///   event-provenance clock.
/// * `?source=safety-net` — the frontend's unconditional 3s interval, which is
///   NOT triggered by anything the loop delivered. It proves the renderer is
///   alive and nothing at all about the UI thread; WebView2 services `fetch`
///   in the browser/network process.
///
/// **Unlabeled is treated as the safety net**, on purpose: an unlabeled pong
/// (an external caller, a curl) genuinely carries no provenance, and reading
/// "unknown" as "the loop is pumping" would silently restore the blindness
/// this split removes.
///
/// # `?label=` — which window sent it
///
/// Every webview built from the embedded bundle (the main window and every
/// pop-out terminal window) answers the broadcast ping, so provenance alone
/// cannot say whether the MAIN window is alive. `label` is the sender's Tauri
/// window label; only a pong labeled with the main window's label stamps
/// `ui_bridge_last_pong`. An absent label is NOT main evidence — the same
/// "unknown is the weaker claim" stance as `source`. See
/// [`crate::ui_error::ingest_window_pong`].
///
/// # `?doc=` — which DOCUMENT sent it
///
/// A reload replaces the document behind one window label, so the label alone
/// cannot say whether a pong came from the reloaded page or from the one the
/// reload was supposed to replace — and that is exactly the evidence a
/// recovery rung is credited on. `doc` is the sender's per-bundle-load nonce
/// (`src/hooks/ui-bridge-events/utils.ts` `DOCUMENT_NONCE`); Rust keeps the
/// main window's current one and credits a rung only when it CHANGED. See
/// [`crate::ui_error::document_identity_changed`].
#[derive(Debug, Default, Deserialize)]
pub struct PongQuery {
    /// `"event"` | `"safety-net"`. Absent ⇒ safety net (see above).
    pub source: Option<String>,
    /// The sending window's label. Absent ⇒ not main-window evidence.
    pub label: Option<String>,
    /// The sending document's nonce. Absent ⇒ an unidentified document, which
    /// is never read as a NEW one.
    pub doc: Option<String>,
}

impl PongQuery {
    /// Whether this pong proves the native event loop delivered something.
    fn is_event_provenance(&self) -> bool {
        self.source.as_deref() == Some("event")
    }
}

/// Handle UI Bridge pong from frontend.
///
/// Routes through [`crate::ui_error::ingest_window_pong`], which stores up to
/// two stamps: `ui_bridge_last_pong` ("the MAIN window's renderer is alive" —
/// main-labeled pongs only) and, for `?source=event` from ANY window,
/// `ui_error::record_event_pong`'s clock ("the native event loop delivered our
/// ping"). Keeping them apart is what lets `derived_status` express a hung UI
/// thread behind a live renderer — see `crate::ui_error::LAST_EVENT_PONG_MS` —
/// and scoping the first to main is what stops a live pop-out from masking a
/// dead main window.
pub async fn ui_bridge_pong_handler(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<PongQuery>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let event_provenance = query.is_event_provenance();
    let main_window = crate::ui_error::ingest_window_pong(
        &state.app_state.ui_bridge_last_pong,
        query.label.as_deref(),
        query.doc.as_deref(),
        event_provenance,
    );
    // Unblock requests waiting for frontend readiness — but only on MAIN
    // evidence: UI Bridge requests are served by the main window, so a
    // pop-out mounting must not open the gate.
    if main_window {
        state.ui_bridge_ready.notify_waiters();
    }
    Ok(Json(ApiResponse::success(serde_json::json!({
        "pong": true,
        // Echoed so a caller (and a manual `curl`) can see which liveness
        // facts it just asserted, rather than guessing at the defaults.
        "eventProvenance": event_provenance,
        "mainWindow": main_window,
    }))))
}

/// The `windowLabel` an IPC response carries, for LIVENESS purposes.
///
/// Deliberately does not inherit the response dispatcher's pairing default
/// (an omitted label is routed as `"main"`): for liveness an unlabeled
/// response is not main-window evidence.
///
/// # Which responses actually carry one — the narrow, true statement
///
/// `useUIBridgeEventHandler`'s `sendResponse` stamps its own window's label on
/// every response it sends that does not already carry one, so responses on
/// THIS path are labeled. `useUIBridgeEvaluateHandler` is the one that is not
/// universal: it echoes `windowLabel` only when the REQUEST carried one, and
/// Rust omits it for main-window requests — so a main-window evaluate reply
/// carries no label at all. Nothing regresses today, because that reply
/// travels on its own event (`ui-bridge:evaluate-response`) and never reaches
/// this function or the `ui-bridge-response` listener. If it ever did, it would
/// arrive unlabeled and be refused as main evidence: correct by this rule, but
/// a liveness signal silently lost, so route it through a labeled response
/// rather than relaxing the rule here.
pub(crate) fn response_window_label(response: &serde_json::Value) -> Option<&str> {
    response.get("windowLabel").and_then(|v| v.as_str())
}

// NOTE: `POST /ui-bridge/heartbeat` used to live here as an IPC forward to a
// React-side `receive_heartbeat` handler that was never implemented (every
// call errored). It now implements the SDK relay-tab registry contract in
// `relay.rs::ui_bridge_relay_heartbeat_handler` (plan
// 2026-06-12-co-pilot-automation-ui-bridge-remediation, item 6a).

/// Accept an IPC response via HTTP (fallback when Tauri event system is unavailable).
pub async fn ui_bridge_ipc_response_handler(
    State(state): State<Arc<ApiState>>,
    Json(response): Json<serde_json::Value>,
) -> Json<ApiResponse<serde_json::Value>> {
    let pending = state.ui_bridge_pending.clone();
    let pending_count = state.ui_bridge_pending_count.clone();
    // A response proves the window that sent it is alive, so it is a pong —
    // main-window evidence only when it carries the main window's label.
    // EVENT PROVENANCE, whatever the window: this answers a
    // `ui-bridge-request` that the native event loop DELIVERED to the
    // renderer. Only the return leg fell back to HTTP, so the delivery half
    // still proves the loop pumped.
    //
    // No document nonce: a response body carries no `doc`, so it leaves the
    // main window's recorded document identity alone. That is deliberately
    // fail-closed for the recovery rungs — a response from the PRE-reload
    // document advances the stamp but never the identity, so it cannot credit
    // a reload it did not prove.
    crate::ui_error::ingest_window_pong(
        &state.app_state.ui_bridge_last_pong,
        response_window_label(&response),
        None,
        true,
    );
    handle_ui_bridge_response(pending, pending_count, response).await;
    Json(ApiResponse::success(
        serde_json::json!({ "received": true }),
    ))
}

// ============================================================================
// Batch execution
// ============================================================================

/// Request to execute multiple UI Bridge operations in a single HTTP call.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchRequest {
    pub operations: Vec<BatchOperation>,
    /// If true, stop executing on first error. Default: false (execute all).
    #[serde(default)]
    pub stop_on_error: bool,
}

/// A single operation within a batch request.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchOperation {
    /// Unique ID for this operation within the batch (for result correlation).
    pub id: String,
    /// The operation type (e.g., "get_elements", "execute_action", "discover").
    pub operation: String,
    /// Operation-specific parameters (merged into the IPC payload).
    #[serde(default)]
    pub params: serde_json::Value,
}

/// Response from a batch execution.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchResponse {
    /// True only if all operations succeeded.
    pub success: bool,
    /// Per-operation results in request order.
    pub results: Vec<BatchOperationResult>,
    /// Total wall-clock time for the entire batch.
    pub total_duration_ms: u64,
}

/// Result of a single operation within a batch.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchOperationResult {
    pub id: String,
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<UiBridgeError>,
    pub duration_ms: u64,
}

/// IPC operation types that ACT on the UI. A `/ui-bridge/batch` carrying any
/// of them is a journey action; one carrying only reads is not.
const JOURNEY_ACTION_OPERATIONS: &[&str] = &[
    "execute_action",
    "execute_component_action",
    "execute_with_diff",
    "execute_batch_with_diff",
    "ai_execute",
    "fill_form",
    "scroll_page",
    "navigate_tab",
    "navigate_by_adapter",
    "execute_transition",
    "navigate_to_state",
    "execute_intent",
    "undo",
    "redo",
];

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/ui-bridge/batch` carries arbitrary IPC operations; when any of them acts
/// on the UI it is ONE `batch_action` (`ipc_batch:<n>`) on the first acting
/// operation's `elementId`, else nothing is recorded.
pub async fn ui_bridge_batch_handler(
    State(state): State<Arc<ApiState>>,
    Json(batch): Json<BatchRequest>,
) -> Result<Json<ApiResponse<BatchResponse>>, (StatusCode, Json<ApiResponse<serde_json::Value>>)> {
    let acting: Vec<&BatchOperation> = batch
        .operations
        .iter()
        .filter(|op| JOURNEY_ACTION_OPERATIONS.contains(&op.operation.as_str()))
        .collect();
    let action = acting.first().map(|first| {
        crate::journey::cursor::ActionSpec::batch_kind(
            &format!("ipc_batch:{}", acting.len()),
            crate::journey::cursor::first_target(&first.params),
        )
    });
    let result = ui_bridge_batch_handler_dispatch(State(Arc::clone(&state)), Json(batch)).await;
    if let Some(action) = action {
        crate::journey::capture::record_control_result(&state, &result, action);
    }
    result
}

/// Execute multiple UI Bridge operations in a single HTTP call.
async fn ui_bridge_batch_handler_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(batch): Json<BatchRequest>,
) -> Result<Json<ApiResponse<BatchResponse>>, (StatusCode, Json<ApiResponse<serde_json::Value>>)> {
    const MAX_BATCH_SIZE: usize = 50;

    if batch.operations.len() > MAX_BATCH_SIZE {
        let error_body = serde_json::json!({
            "error": "batch_size_exceeded",
            "max": MAX_BATCH_SIZE,
            "received": batch.operations.len()
        });
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiResponse {
                success: false,
                data: Some(error_body),
                error: Some(format!(
                    "Batch size {} exceeds maximum of {}",
                    batch.operations.len(),
                    MAX_BATCH_SIZE
                )),
                error_detail: None,
                hint: None,
                code: None,
                refusal: None,
            }),
        ));
    }

    if batch.operations.is_empty() {
        return Ok(Json(ApiResponse::success(BatchResponse {
            success: true,
            results: vec![],
            total_duration_ms: 0,
        })));
    }

    info!(
        "UI Bridge API: Batch executing {} operations (stop_on_error={})",
        batch.operations.len(),
        batch.stop_on_error
    );

    let start = Instant::now();
    let mut results = Vec::with_capacity(batch.operations.len());

    for op in &batch.operations {
        let op_start = Instant::now();
        let result = ui_bridge_request_sync(&state, &op.operation, op.params.clone()).await;

        let (success, data, error, error_detail) = match result {
            Ok(data) => {
                if data.get("success").and_then(|v| v.as_bool()) == Some(false) {
                    let error_msg = data
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Operation failed")
                        .to_string();
                    let detail = classify_transport_error(&error_msg);
                    (false, Some(data), Some(error_msg), Some(detail))
                } else {
                    (true, Some(data), None, None)
                }
            }
            Err(e) => {
                let detail = classify_transport_error(&e);
                (false, None, Some(e), Some(detail))
            }
        };

        let op_duration = op_start.elapsed().as_millis() as u64;

        results.push(BatchOperationResult {
            id: op.id.clone(),
            success,
            data,
            error,
            error_detail,
            duration_ms: op_duration,
        });

        if !success && batch.stop_on_error {
            info!(
                "UI Bridge batch: stopping on error at operation '{}' ({}ms)",
                op.id, op_duration
            );
            break;
        }
    }

    let total_duration = start.elapsed().as_millis() as u64;
    let all_success = results.iter().all(|r| r.success);

    info!(
        "UI Bridge batch: {}/{} succeeded in {}ms",
        results.iter().filter(|r| r.success).count(),
        results.len(),
        total_duration
    );

    let response = BatchResponse {
        success: all_success,
        results,
        total_duration_ms: total_duration,
    };

    Ok(Json(ApiResponse::success(response)))
}

// ============================================================================
// /control/batch (step-level, distinct from /batch which is operation-level)
// ============================================================================

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/control/batch` is ONE `batch_action` (`batch:<n>`) on its first target; an empty batch
/// records nothing.
pub async fn ui_bridge_control_batch_handler(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let action = crate::journey::cursor::ActionSpec::batch(
        body.get("steps")
            .and_then(|v| v.as_array())
            .map(Vec::as_slice)
            .unwrap_or_default(),
    );
    // `None` until a step is actually DISPATCHED: a batch whose steps were
    // all refused before dispatch reached no UI and records no edge.
    let mut verdict: Option<super::request::ActionOutcome> = None;
    let result = ui_bridge_control_batch_handler_dispatch(
        State(Arc::clone(&state)),
        Json(body),
        &mut verdict,
    )
    .await;
    // An empty batch acted on nothing: no edge (N7).
    if let Some(action) = action {
        crate::journey::capture::record_control_verdict(
            &state,
            dispatched_batch_verdict(&result, verdict),
            action,
        );
    }
    result
}

/// POST /ui-bridge/control/batch
///
/// Execute a sequence of element actions and report per-step timing plus a
/// snapshot diff (element ids added / removed) between pre- and post-batch.
///
/// `verdict` receives the batch's three-state verdict for the journey ledger
/// (plan 2026-11-18 D2). The envelope's `success: false` covers an
/// INDETERMINATE step too, so it cannot be the ledger's verdict.
async fn ui_bridge_control_batch_handler_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(request): Json<serde_json::Value>,
    verdict: &mut Option<super::request::ActionOutcome>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    const MAX_BATCH_SIZE: usize = 50;

    let steps = request
        .get("steps")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    if steps.len() > MAX_BATCH_SIZE {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiResponse {
                success: false,
                data: None,
                error: Some(
                    serde_json::to_string(&serde_json::json!({
                        "error": "batch_size_exceeded",
                        "max": MAX_BATCH_SIZE,
                        "received": steps.len()
                    }))
                    .unwrap_or_default(),
                ),
                error_detail: None,
                hint: None,
                code: None,
                refusal: None,
            }),
        ));
    }

    let stop_on_error = request
        .get("stopOnError")
        .or_else(|| request.get("stopOnFailure"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    info!(
        "UI Bridge API: control batch ({} steps, stopOnError={})",
        steps.len(),
        stop_on_error
    );

    // Pre-snapshot for diffing. Best-effort — if it fails we report a null
    // diff but still execute the batch.
    let pre_snapshot = ui_bridge_request_sync(&state, "get_snapshot", serde_json::json!({}))
        .await
        .ok();

    let total_start = std::time::Instant::now();
    let mut results: Vec<serde_json::Value> = Vec::with_capacity(steps.len());
    let mut all_succeeded = true;
    let mut stopped_early = false;

    for (i, step) in steps.iter().enumerate() {
        let element_id = step.get("elementId").and_then(|v| v.as_str()).unwrap_or("");

        // Lift the step into the action envelope. The id and nesting were
        // already right here, but rebuilding the envelope from a hardcoded
        // {action, params} pair dropped `waitOptions`, `expectChange` and every
        // other opt-in the caller sent. Forwarding the non-reserved keys whole
        // means this hop stops being the one that loses them.
        //
        // A step with no action name is refused and nothing is dispatched.
        let payload = super::action_wire::step_action_payload(step);

        // Echo the name that was ACTUALLY dispatched, read back off the payload
        // rather than re-derived from the step. Re-deriving would report
        // "click" for a step carrying a nested envelope (`as_str()` on an
        // object yields None), so the result would name a different action than
        // the one that ran. A refused step names none.
        let action_name = match &payload {
            Ok(payload) => payload
                .pointer("/action/action")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            Err(_) => String::new(),
        };

        let step_start = std::time::Instant::now();
        // A refused step dispatched nothing: it is not folded into the
        // journey verdict (a pre-dispatch refusal records no edge).
        let was_dispatched = payload.is_ok();
        let res = match payload {
            Ok(payload) => ui_bridge_request_sync(&state, "execute_action", payload).await,
            Err(missing) => Ok(missing.response()),
        };
        let duration_ms = step_start.elapsed().as_secs_f64() * 1000.0;

        let (outcome, response_value) = match res {
            Ok(data) => {
                // Strict, normalised: an absent `success` is INDETERMINATE.
                let (data, outcome) = super::request::normalize_action_result(data);
                (outcome, data)
            }
            Err(e) => (
                super::request::ActionOutcome::Failed(Some(e.clone())),
                serde_json::json!({"success": false, "error": e}),
            ),
        };
        let ok = outcome.succeeded();
        if was_dispatched {
            absorb_dispatched(verdict, outcome);
        }

        results.push(serde_json::json!({
            "step": i,
            "success": ok,
            "durationMs": duration_ms,
            "elementId": element_id,
            "action": action_name,
            "response": response_value,
        }));

        if !ok {
            all_succeeded = false;
            if stop_on_error {
                stopped_early = true;
                break;
            }
        }
    }

    let total_ms = total_start.elapsed().as_secs_f64() * 1000.0;

    // Post-snapshot for diffing.
    let post_snapshot = ui_bridge_request_sync(&state, "get_snapshot", serde_json::json!({}))
        .await
        .ok();
    let snapshot_diff = compute_snapshot_diff(pre_snapshot.as_ref(), post_snapshot.as_ref());

    let payload = serde_json::json!({
        "results": results,
        "totalMs": total_ms,
        "snapshotDiff": snapshot_diff,
        "stoppedEarly": stopped_early,
    });

    if all_succeeded {
        Ok(Json(ApiResponse::success(payload)))
    } else {
        Ok(Json(ApiResponse {
            success: false,
            data: Some(payload),
            error: Some("One or more batch steps failed".to_string()),
            error_detail: None,
            hint: None,
            code: None,
            refusal: None,
        }))
    }
}

// ============================================================================
// Routes manifest
// ============================================================================

/// GET /ui-bridge/_routes
///
/// Returns the list of registered UI Bridge routes (method + path) sorted by
/// path. Used by SDKs and tests to discover what the runner exposes without
/// having to read the source.
pub async fn ui_bridge_routes_manifest_handler(
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let mut entries: Vec<(String, String)> = super::route_manifest()
        .iter()
        .map(|(m, p)| (m.to_string(), p.to_string()))
        .collect();
    // Sort by path first, then method, so paths with multiple methods stay
    // adjacent in the output.
    entries.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));

    let routes_json: Vec<serde_json::Value> = entries
        .into_iter()
        .map(|(method, path)| serde_json::json!({"method": method, "path": path}))
        .collect();

    Ok(Json(ApiResponse::success(serde_json::json!({
        "routes": routes_json,
        "count": routes_json.len(),
    }))))
}

// ============================================================================
// Routes + manifest
// ============================================================================

pub fn routes() -> axum::Router<Arc<ApiState>> {
    use crate::mcp::sdk_client::{
        handle_clear_render_log, handle_render_log_path, handle_render_log_snapshot,
    };
    use axum::routing::{delete, get, post};
    axum::Router::new()
        // Endpoint discovery. `_help` is a cross-platform alias that works on
        // both runner and mobile UI Bridge.
        .route("/ui-bridge/_routes", get(ui_bridge_routes_manifest_handler))
        .route("/ui-bridge/_help", get(ui_bridge_routes_manifest_handler))
        // Structured assert
        .route(
            "/ui-bridge/control/assert",
            post(ui_bridge_structured_assert_handler),
        )
        // Keyboard shortcuts
        .route(
            "/ui-bridge/control/keyboard-shortcuts",
            get(ui_bridge_get_keyboard_shortcuts_handler),
        )
        // Expect text
        .route("/ui-bridge/ai/expect", post(ui_bridge_expect_text_handler))
        // Mixed action/wait/snapshot batch
        .route(
            "/ui-bridge/control/batch-execute",
            post(ui_bridge_control_batch_execute_handler),
        )
        // Capabilities
        .route(
            "/ui-bridge/capabilities",
            get(ui_bridge_capabilities_handler),
        )
        // Action history / metrics
        .route(
            "/ui-bridge/control/action-history",
            get(ui_bridge_get_action_history_handler),
        )
        .route(
            "/ui-bridge/control/metrics",
            get(ui_bridge_get_interaction_metrics_handler),
        )
        // SDK aliases — `/control/history` and `/control/interaction-metrics`
        // resolve to the same getActionHistory / getMetrics handlers as the
        // canonical paths above. `/debug/*` mirrors round out the cross-app
        // debug namespace declared by UI_BRIDGE_ROUTES.
        .route(
            "/ui-bridge/control/history",
            get(ui_bridge_get_action_history_handler),
        )
        .route(
            "/ui-bridge/control/interaction-metrics",
            get(ui_bridge_get_interaction_metrics_handler),
        )
        .route(
            "/ui-bridge/debug/action-history",
            get(ui_bridge_get_action_history_handler),
        )
        .route(
            "/ui-bridge/debug/metrics",
            get(ui_bridge_get_interaction_metrics_handler),
        )
        // Workflows
        .route(
            "/ui-bridge/control/workflows",
            get(ui_bridge_get_workflows_handler),
        )
        .route(
            "/ui-bridge/control/workflow/{id}/run",
            post(ui_bridge_run_workflow_handler),
        )
        .route(
            "/ui-bridge/control/workflow/{run_id}/status",
            get(ui_bridge_get_workflow_status_handler),
        )
        .route(
            "/ui-bridge/control/element/{id}/state",
            get(ui_bridge_get_element_state_handler),
        )
        // Render log (control + cross-app alias)
        .route(
            "/ui-bridge/control/render-log",
            get(ui_bridge_get_render_log_handler).post(ui_bridge_append_render_log_handler),
        )
        .route(
            "/ui-bridge/render-log",
            get(ui_bridge_get_render_log_handler)
                .post(ui_bridge_append_render_log_handler)
                .delete(handle_clear_render_log),
        )
        .route(
            "/ui-bridge/render-log/snapshot",
            post(handle_render_log_snapshot),
        )
        .route("/ui-bridge/render-log/path", get(handle_render_log_path))
        // Runner-owned webview windows (this process's own windows; distinct
        // from the OS-window enumerator at `/ui-bridge/control/windows`).
        .route(
            "/ui-bridge/control/runner-windows",
            get(ui_bridge_list_runner_windows_handler),
        )
        // Pong + IPC response
        .route("/ui-bridge/pong", post(ui_bridge_pong_handler))
        .route(
            "/ui-bridge/ipc-response",
            post(ui_bridge_ipc_response_handler),
        )
        // Batch execution (operation-level)
        .route("/ui-bridge/batch", post(ui_bridge_batch_handler))
        // Step-level control batch
        .route(
            "/ui-bridge/control/batch",
            post(ui_bridge_control_batch_handler),
        )
}

pub fn route_entries() -> &'static [(&'static str, &'static str)] {
    &[
        ("GET", "/ui-bridge/_routes"),
        ("GET", "/ui-bridge/_help"),
        ("POST", "/ui-bridge/control/assert"),
        ("GET", "/ui-bridge/control/keyboard-shortcuts"),
        ("POST", "/ui-bridge/ai/expect"),
        ("POST", "/ui-bridge/control/batch-execute"),
        ("GET", "/ui-bridge/capabilities"),
        ("GET", "/ui-bridge/control/action-history"),
        ("GET", "/ui-bridge/control/metrics"),
        // SDK aliases for the same handlers.
        ("GET", "/ui-bridge/control/history"),
        ("GET", "/ui-bridge/control/interaction-metrics"),
        ("GET", "/ui-bridge/debug/action-history"),
        ("GET", "/ui-bridge/debug/metrics"),
        ("GET", "/ui-bridge/control/workflows"),
        ("POST", "/ui-bridge/control/workflow/{id}/run"),
        ("GET", "/ui-bridge/control/workflow/{run_id}/status"),
        ("GET", "/ui-bridge/control/element/{id}/state"),
        ("GET", "/ui-bridge/control/render-log"),
        ("POST", "/ui-bridge/control/render-log"),
        ("GET", "/ui-bridge/render-log"),
        ("POST", "/ui-bridge/render-log"),
        ("DELETE", "/ui-bridge/render-log"),
        ("POST", "/ui-bridge/render-log/snapshot"),
        ("GET", "/ui-bridge/render-log/path"),
        ("GET", "/ui-bridge/control/runner-windows"),
        ("POST", "/ui-bridge/pong"),
        ("POST", "/ui-bridge/ipc-response"),
        ("POST", "/ui-bridge/batch"),
        ("POST", "/ui-bridge/control/batch"),
    ]
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod pong_provenance_tests {
    use super::PongQuery;

    /// Parse through axum's OWN `Query` extractor, so the test exercises the
    /// real wire form and the real deserializer rather than a hand-built
    /// struct that could drift from what the route actually receives.
    fn parse(query: &str) -> PongQuery {
        let uri: axum::http::Uri = format!("http://127.0.0.1/ui-bridge/pong?{query}")
            .parse()
            .expect("uri parses");
        axum::extract::Query::<PongQuery>::try_from_uri(&uri)
            .expect("query parses")
            .0
    }

    #[test]
    fn source_event_is_the_only_event_provenance_value() {
        assert!(parse("source=event").is_event_provenance());
    }

    /// The unlabeled and safety-net forms are the SAME weak claim: the
    /// renderer is alive. Reading either as proof the native loop is pumping
    /// is precisely the blindness the split removes — WebView2 answers these
    /// `fetch`es from its browser process while the UI thread is frozen.
    #[test]
    fn unlabeled_and_safety_net_carry_no_event_provenance() {
        for q in ["", "source=safety-net", "source=", "source=unknown"] {
            assert!(
                !parse(q).is_event_provenance(),
                "{q:?} must not assert the native loop is pumping"
            );
        }
    }

    /// An unlabeled pong must still PARSE — an external tool or a bare
    /// `curl` is not rejected. What it is withheld is covered below: no event
    /// clock without `source=event`, no main-window stamp without `label`.
    #[test]
    fn missing_source_is_accepted_not_rejected() {
        assert_eq!(parse("").source, None);
        assert_eq!(parse("").label, None);
        assert_eq!(parse("").doc, None);
    }

    /// `doc` rides the wire beside `source` and `label`, and is independent of
    /// both: a pong may identify its window without identifying its document
    /// (an older bundle, a `curl`), and that absence is never a new document.
    #[test]
    fn the_document_nonce_parses_independently_of_the_label() {
        let q = parse("source=event&label=main&doc=n-1");
        assert!(q.is_event_provenance());
        assert_eq!(q.label.as_deref(), Some("main"));
        assert_eq!(q.doc.as_deref(), Some("n-1"));

        assert_eq!(parse("label=main").doc, None);
        assert_eq!(parse("doc=n-2").label, None);
        assert_eq!(parse("doc=a%26doc%3Db").doc.as_deref(), Some("a&doc=b"));

        // The verdict the nonce feeds: only a CHANGED identity credits a rung.
        assert!(crate::ui_error::document_identity_changed(
            parse("doc=before").doc.as_deref(),
            parse("doc=after").doc.as_deref()
        ));
        assert!(!crate::ui_error::document_identity_changed(
            parse("doc=same").doc.as_deref(),
            parse("doc=same").doc.as_deref()
        ));
        assert!(!crate::ui_error::document_identity_changed(
            parse("doc=before").doc.as_deref(),
            parse("label=main").doc.as_deref()
        ));
    }

    /// `label` rides the wire beside `source`, percent-decoded, and is
    /// independent of it.
    #[test]
    fn label_parses_alongside_source() {
        let q = parse("source=event&label=main");
        assert!(q.is_event_provenance());
        assert_eq!(q.label.as_deref(), Some("main"));

        let q = parse("source=safety-net&label=terminal%2D7");
        assert!(!q.is_event_provenance());
        assert_eq!(q.label.as_deref(), Some("terminal-7"));

        // A label that tries to smuggle a second `label=main` stays ONE value.
        let q = parse("label=a%26label%3Dmain");
        assert_eq!(q.label.as_deref(), Some("a&label=main"));
    }

    /// The parsed label decides main-window evidence exactly as
    /// `ui_error::is_main_window_pong` says: only the main label counts; an
    /// absent one and a pop-out's do not.
    #[test]
    fn only_a_main_labeled_pong_is_main_window_evidence() {
        let main = "main";
        let is_main =
            |q: &str| crate::ui_error::is_main_window_pong(parse(q).label.as_deref(), main);
        assert!(is_main("source=event&label=main"));
        assert!(is_main("source=safety-net&label=main"));
        assert!(!is_main("source=event"));
        assert!(!is_main(""));
        assert!(!is_main("source=event&label=terminal-1"));
        assert!(!is_main("label="));
    }

    /// IPC responses: the liveness label is the body's `windowLabel` as sent —
    /// it must NOT inherit the dispatcher's routing default of `"main"`.
    #[test]
    fn ipc_response_liveness_label_does_not_default_to_main() {
        use serde_json::json;
        assert_eq!(
            super::response_window_label(&json!({"requestId": "r", "windowLabel": "main"})),
            Some("main")
        );
        assert_eq!(
            super::response_window_label(&json!({"requestId": "r", "windowLabel": "terminal-2"})),
            Some("terminal-2")
        );
        assert_eq!(
            super::response_window_label(&json!({"requestId": "r"})),
            None
        );
        assert_eq!(
            super::response_window_label(&json!({"requestId": "r", "windowLabel": 5})),
            None
        );
    }
}

#[cfg(test)]
mod batch_execute_request_tests {
    use super::{batch_stop_on_error, resolve_batch_steps};
    use serde_json::json;

    #[test]
    fn reads_the_canonical_actions_key() {
        let steps = resolve_batch_steps(&json!({"actions": [{"type": "wait", "ms": 1}]}))
            .expect("actions is the canonical key");
        assert_eq!(steps.len(), 1);
    }

    /// `/control/batch` spells the same array `steps`. Accepting the alias is
    /// what stops a caller moving between the two sibling endpoints from
    /// silently executing nothing.
    #[test]
    fn accepts_the_steps_alias() {
        let steps = resolve_batch_steps(&json!({"steps": [{"type": "wait", "ms": 1}]}))
            .expect("steps is accepted as an alias");
        assert_eq!(steps.len(), 1);
    }

    #[test]
    fn actions_wins_when_both_are_present() {
        let steps = resolve_batch_steps(&json!({
            "actions": [{"type": "wait", "ms": 1}],
            "steps": [],
        }))
        .expect("both keys present");
        assert_eq!(steps.len(), 1);
    }

    /// The regression that made the repo's only probe of this endpoint
    /// vacuous: a body with neither key used to become an empty batch and
    /// return 200 success, so a totally broken endpoint still probed green.
    #[test]
    fn a_body_with_no_step_array_is_rejected() {
        let err = resolve_batch_steps(&json!({"stopOnError": false}))
            .expect_err("neither key present must be an error, not an empty batch");
        assert_eq!(err.0, "steps_missing");
    }

    #[test]
    fn a_non_array_step_field_is_rejected() {
        let err = resolve_batch_steps(&json!({"actions": "click"}))
            .expect_err("a non-array `actions` is malformed");
        assert_eq!(err.0, "steps_not_an_array");
    }

    /// An empty batch stays legal - it just has to be asked for.
    #[test]
    fn an_explicitly_empty_batch_is_a_no_op_not_an_error() {
        let steps = resolve_batch_steps(&json!({"actions": []})).expect("explicit empty is legal");
        assert!(steps.is_empty());
    }

    #[test]
    fn stop_on_error_defaults_to_true() {
        assert!(batch_stop_on_error(&json!({"actions": []})));
    }

    #[test]
    fn stop_on_error_accepts_every_sibling_spelling() {
        assert!(!batch_stop_on_error(&json!({"stop_on_error": false})));
        assert!(!batch_stop_on_error(&json!({"stopOnError": false})));
        assert!(!batch_stop_on_error(&json!({"stopOnFailure": false})));
    }

    #[test]
    fn a_non_bool_flag_falls_back_to_the_default() {
        assert!(batch_stop_on_error(&json!({"stop_on_error": "no"})));
    }
}

#[cfg(test)]
mod structured_assert_script_tests {
    //! `POST /ui-bridge/control/assert` splices caller values into a script
    //! that runs in the runner's own webview. These pin that every spliced
    //! value enters as a JS string literal it cannot end: the backslash
    //! doubled, the quote escaped, CR and LF escaped. Coord finding
    //! 5527320e: the route escaped the quote ONLY, so a backslash before a
    //! quote turned that quote into the end of the literal.

    use super::{build_structured_assert_expression, StructuredAssertRequest};
    use serde_json::json;

    /// One caller value, the literal it must become, and what that literal
    /// looks like when it ends early.
    struct Case {
        name: &'static str,
        /// The value as the caller sends it.
        value: &'static str,
        /// The JS string literal it must become, quotes included.
        escaped: &'static str,
        /// The literal ending early, ANCHORED at its opening quote. The bare
        /// tail of an early close (`\\'),fetch(`) also occurs inside a
        /// correctly escaped `\\\'`, so unanchored it cannot tell a broken
        /// escape from a sound one.
        early_close: &'static str,
    }

    const CASES: &[Case] = &[
        // The old escape turned `'` into `\'` and kept the backslash, so the
        // script read `'*\\'`: an escaped backslash, then a quote that ENDED
        // the literal, and the rest of the value ran as code.
        Case {
            name: "backslash before a single quote",
            value: r"*\'),fetch('/x'),document.querySelectorAll('*",
            escaped: r#""*\\'),fetch('/x'),document.querySelectorAll('*""#,
            early_close: r"'*\\'),fetch(",
        },
        // The same attack aimed at a double-quoted literal.
        Case {
            name: "backslash before a double quote",
            value: r#"*\"),fetch("/x"),document.querySelectorAll("*"#,
            escaped: r#""*\\\"),fetch(\"/x\"),document.querySelectorAll(\"*""#,
            early_close: r#""*\\"),fetch("#,
        },
        Case {
            name: "bare quotes",
            value: r#"say "hi" it's"#,
            escaped: r#""say \"hi\" it's""#,
            early_close: r#""say "hi"#,
        },
        // Unescaped, a trailing backslash escapes the closing quote, and the
        // literal runs on into the rest of the script.
        Case {
            name: "trailing backslash",
            value: r"div\",
            escaped: r#""div\\""#,
            early_close: r#""div\""#,
        },
        // A raw line break inside a JS string literal is a SyntaxError.
        Case {
            name: "line terminators",
            value: "a\r\nb",
            escaped: r#""a\r\nb""#,
            early_close: "\"a\r",
        },
    ];

    /// The script for a request body as a caller sends it: camelCase, through
    /// serde, so the test reads the field names the route actually receives.
    fn script(body: serde_json::Value) -> String {
        let request: StructuredAssertRequest =
            serde_json::from_value(body).expect("the request body deserializes");
        build_structured_assert_expression(&request).expect("a known query type and assertion")
    }

    /// Every case at ONE splice point. `before` and `after` are the script
    /// text on either side of the literal, so the escaped value is found where
    /// the route splices it and nowhere else counts. Names every failing case
    /// rather than stopping at the first.
    fn assert_each_case_spliced_escaped(
        script_for: impl Fn(&str) -> String,
        before: &str,
        after: &str,
    ) {
        let failures: Vec<String> = CASES
            .iter()
            .filter_map(|case| {
                let script = script_for(case.value);
                let escaped = case.escaped;
                let at_splice = format!("{before}{escaped}{after}");
                if !script.contains(&at_splice) {
                    Some(format!("{}: `{at_splice}` is not in `{script}`", case.name))
                } else if script.contains(case.early_close) {
                    Some(format!(
                        "{}: the literal ends early ({:?}) in `{script}`",
                        case.name, case.early_close
                    ))
                } else {
                    None
                }
            })
            .collect();
        assert!(
            failures.is_empty(),
            "{} of {} cases are not spliced as an escaped literal:\n{}",
            failures.len(),
            CASES.len(),
            failures.join("\n")
        );
    }

    #[test]
    fn a_css_query_is_spliced_as_an_escaped_literal() {
        assert_each_case_spliced_escaped(
            |v| script(json!({"query": v, "queryType": "css", "assertion": "exists"})),
            "document.querySelectorAll(",
            ")",
        );
    }

    #[test]
    fn a_text_query_is_spliced_as_an_escaped_literal() {
        assert_each_case_spliced_escaped(
            |v| script(json!({"query": v, "queryType": "text", "assertion": "exists"})),
            "el.textContent.trim() === ",
            ")",
        );
    }

    #[test]
    fn a_text_contains_query_is_spliced_as_an_escaped_literal() {
        assert_each_case_spliced_escaped(
            |v| script(json!({"query": v, "queryType": "textContains", "assertion": "exists"})),
            "el.textContent.includes(",
            "))",
        );
    }

    #[test]
    fn a_has_text_expected_value_is_spliced_as_an_escaped_literal() {
        assert_each_case_spliced_escaped(
            |v| script(json!({"query": "p", "assertion": "hasText", "expected": v})),
            "t.includes(",
            ")",
        );
    }

    #[test]
    fn a_has_class_expected_value_is_spliced_as_an_escaped_literal() {
        assert_each_case_spliced_escaped(
            |v| script(json!({"query": "p", "assertion": "hasClass", "expected": v})),
            "el.classList.contains(",
            ")",
        );
    }

    /// `attribute` alone: the presence check.
    #[test]
    fn a_has_attribute_name_is_spliced_as_an_escaped_literal() {
        assert_each_case_spliced_escaped(
            |v| script(json!({"query": "p", "assertion": "hasAttribute", "attribute": v})),
            "el.hasAttribute(",
            ")",
        );
    }

    /// `attribute` beside an `expected` value: two literals in one check.
    /// Under the quote-only escape, a trailing backslash on the attribute
    /// escaped its closing quote, the expected value's opening quote ended
    /// the attribute literal instead, and the expected value ran as code.
    #[test]
    fn a_has_attribute_name_compared_to_a_value_is_spliced_as_an_escaped_literal() {
        assert_each_case_spliced_escaped(
            |v| {
                script(json!({
                    "query": "p",
                    "assertion": "hasAttribute",
                    "attribute": v,
                    "expected": "Tip",
                }))
            },
            "el.getAttribute(",
            r#") === "Tip""#,
        );
    }

    #[test]
    fn a_has_attribute_expected_value_is_spliced_as_an_escaped_literal() {
        assert_each_case_spliced_escaped(
            |v| {
                script(json!({
                    "query": "p",
                    "assertion": "hasAttribute",
                    "attribute": "title",
                    "expected": v,
                }))
            },
            r#"el.getAttribute("title") === "#,
            ");",
        );
    }
}

#[cfg(test)]
mod structured_assert_result_tests {
    //! The assert route returns the value of its outer
    //! `(() => { … })()` wrapper. Each arm must therefore END in a top-level
    //! `return`; an arm that is itself an IIFE has its result discarded, the
    //! page returns `undefined`, and the route reports `passed: false` even
    //! when the element matches. Coord finding edfbb26a: hasText, hasClass and
    //! hasAttribute were each such an IIFE, so they could never pass.

    use super::{build_structured_assert_expression, StructuredAssertRequest};
    use serde_json::json;

    const WRAPPER_OPEN: &str = "(() => { ";
    const WRAPPER_CLOSE: &str = " })()";

    /// Every assertion the route accepts, as a caller would send it.
    fn every_assertion() -> Vec<(&'static str, serde_json::Value)> {
        vec![
            ("exists", json!({ "query": ".x", "assertion": "exists" })),
            (
                "notExists",
                json!({ "query": ".x", "assertion": "notExists" }),
            ),
            (
                "count",
                json!({ "query": ".x", "assertion": "count", "expected": 2 }),
            ),
            (
                "isVisible",
                json!({ "query": ".x", "assertion": "isVisible" }),
            ),
            (
                "hasText",
                json!({ "query": ".x", "assertion": "hasText", "expected": "Save" }),
            ),
            (
                "hasClass",
                json!({ "query": ".x", "assertion": "hasClass", "expected": "active" }),
            ),
            (
                "hasAttribute",
                json!({ "query": ".x", "assertion": "hasAttribute", "attribute": "title" }),
            ),
            (
                "hasAttribute with a value",
                json!({ "query": ".x", "assertion": "hasAttribute", "attribute": "title", "expected": "Tip" }),
            ),
        ]
    }

    #[test]
    fn every_assertion_arm_returns_its_result_from_the_outer_wrapper() {
        let mut failures = Vec::new();
        for (name, body) in every_assertion() {
            let request: StructuredAssertRequest =
                serde_json::from_value(body).expect("the request body deserializes");
            let script = build_structured_assert_expression(&request)
                .expect("a known query type and assertion");
            let Some(arm) = script
                .strip_prefix(WRAPPER_OPEN)
                .and_then(|rest| rest.strip_suffix(WRAPPER_CLOSE))
            else {
                failures.push(format!(
                    "{name}: not wrapped in `(() => {{ … }})()`: {script}"
                ));
                continue;
            };
            // An arm that opens with `(` is an expression statement, typically
            // its own IIFE, whose value the wrapper throws away.
            if arm.trim_start().starts_with('(') {
                failures.push(format!(
                    "{name}: the arm is an expression whose value is discarded: {arm}"
                ));
            }
            // The arm's last statement is the `return` the wrapper hands back.
            let last_statement = arm
                .trim_end()
                .trim_end_matches(';')
                .rsplit("; ")
                .next()
                .unwrap_or("");
            if !last_statement.starts_with("return JSON.stringify(") {
                failures.push(format!(
                    "{name}: the arm does not end in `return JSON.stringify(…)`: {arm}"
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_missing_required_field_is_refused_not_defaulted() {
        for (name, body) in [
            (
                "hasText no expected",
                json!({ "query": ".x", "assertion": "hasText" }),
            ),
            (
                "hasClass no expected",
                json!({ "query": ".x", "assertion": "hasClass" }),
            ),
            (
                "count non-integer",
                json!({ "query": ".x", "assertion": "count", "expected": "2" }),
            ),
            (
                "hasAttribute no attribute",
                json!({ "query": ".x", "assertion": "hasAttribute" }),
            ),
        ] {
            let request: StructuredAssertRequest =
                serde_json::from_value(body).expect("deserializes");
            assert!(
                build_structured_assert_expression(&request).is_err(),
                "{name} must be refused"
            );
        }
    }

    #[test]
    fn a_misspelled_key_is_refused_by_deserialization() {
        let r = serde_json::from_value::<StructuredAssertRequest>(
            json!({ "query": ".x", "assertion": "exists", "queryTyp": "text" }),
        );
        assert!(r.is_err());
    }
}

#[cfg(test)]
mod dispatched_batch_verdict_tests {
    //! A control batch's journey verdict folds only the steps it DISPATCHED:
    //! a batch whose every step was refused before dispatch reached no UI and
    //! records no edge, rather than an `error` edge.
    use super::*;
    use crate::mcp::ui_bridge::request::ActionOutcome;

    fn ok() -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
        Ok(Json(ApiResponse::success(serde_json::json!({}))))
    }

    #[test]
    fn a_batch_that_dispatched_nothing_records_no_edge() {
        assert_eq!(dispatched_batch_verdict(&ok(), None), None);
    }

    #[test]
    fn dispatched_steps_fold_and_a_refused_one_is_not_absorbed() {
        let mut verdict = None;
        absorb_dispatched(&mut verdict, ActionOutcome::Succeeded);
        assert_eq!(
            dispatched_batch_verdict(&ok(), verdict.clone()),
            Some(ActionOutcome::Succeeded)
        );
        absorb_dispatched(&mut verdict, ActionOutcome::Indeterminate);
        assert_eq!(
            dispatched_batch_verdict(&ok(), verdict.clone()),
            Some(ActionOutcome::Indeterminate)
        );
        absorb_dispatched(&mut verdict, ActionOutcome::Failed(Some("boom".into())));
        assert_eq!(
            dispatched_batch_verdict(&ok(), verdict),
            Some(ActionOutcome::Failed(Some("boom".into())))
        );
    }
}
