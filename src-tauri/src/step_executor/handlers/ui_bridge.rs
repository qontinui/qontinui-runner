use async_trait::async_trait;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{error, info, warn};

use super::{ExecutionStepConfig, HandlerContext, StepHandler, StepHandlerResult};
use crate::str_utils::truncate_str;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

// ---------------------------------------------------------------------------
// Pure helper functions (#1 — foundation for typed parsing and compare logic)
// ---------------------------------------------------------------------------

/// Map a severity threshold string to a numeric order for comparison.
///
/// "critical" → 4, "major" → 3, "minor" → 2, "info" → 1.
/// Unknown values log a warning and default to "major" (3).
fn severity_to_order(threshold: &str) -> u32 {
    match threshold {
        "critical" => 4,
        "major" => 3,
        "minor" => 2,
        "info" => 1,
        other => {
            warn!(
                "Unknown severity threshold '{}', defaulting to 'major'",
                other
            );
            3
        }
    }
}

/// Count the number of findings at or above the given threshold order.
fn compute_failing_count(
    threshold_order: u32,
    critical: u64,
    major: u64,
    minor: u64,
    info: u64,
) -> u64 {
    match threshold_order {
        4 => critical,
        3 => critical + major,
        2 => critical + major + minor,
        1 => critical + major + minor + info,
        _ => critical + major,
    }
}

// ---------------------------------------------------------------------------
// Snapshot assertion types and evaluation (deterministic spec checks)
// ---------------------------------------------------------------------------

/// A single assertion to evaluate against a UI Bridge snapshot.
/// Deserialized from the JSON array packed into the `ui_bridge_target` field.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotAssertion {
    id: String,
    description: String,
    severity: String,
    #[serde(default = "default_assertion_type")]
    assertion_type: String,
    #[serde(default)]
    criteria: serde_json::Map<String, serde_json::Value>,
    expected: Option<String>,
    #[serde(default)]
    related_criteria: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default)]
    min_gap: Option<f64>,
}

fn default_assertion_type() -> String {
    "exists".to_string()
}

/// Evaluate a single assertion against snapshot elements.
/// Returns (passed: bool, detail: String).
fn evaluate_snapshot_assertion(
    assertion: &SnapshotAssertion,
    elements: &[serde_json::Value],
) -> (bool, String) {
    // Find elements matching the criteria
    let matching: Vec<&serde_json::Value> = elements
        .iter()
        .filter(|el| element_matches_criteria(el, &assertion.criteria))
        .collect();

    match assertion.assertion_type.as_str() {
        "exists" => {
            if matching.is_empty() {
                (
                    false,
                    format!(
                        "No element found matching criteria {:?}",
                        criteria_summary(&assertion.criteria)
                    ),
                )
            } else {
                (
                    true,
                    format!("Found {} element(s) matching criteria", matching.len()),
                )
            }
        }
        "not_exists" => {
            if matching.is_empty() {
                (true, "No matching element found (as expected)".to_string())
            } else {
                (
                    false,
                    format!(
                        "Expected no elements but found {} matching {:?}",
                        matching.len(),
                        criteria_summary(&assertion.criteria)
                    ),
                )
            }
        }
        "visible" => {
            let visible_matches: Vec<_> = matching
                .iter()
                .filter(|el| {
                    el.get("state")
                        .and_then(|s| s.get("visible"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                })
                .collect();
            if visible_matches.is_empty() {
                if matching.is_empty() {
                    (
                        false,
                        format!(
                            "No element found matching criteria {:?}",
                            criteria_summary(&assertion.criteria)
                        ),
                    )
                } else {
                    (
                        false,
                        format!("Found {} element(s) but none are visible", matching.len()),
                    )
                }
            } else {
                (
                    true,
                    format!("{} visible element(s) found", visible_matches.len()),
                )
            }
        }
        "contains" => {
            let expected = assertion.expected.as_deref().unwrap_or("");
            let has_match = matching.iter().any(|el| {
                let text = el
                    .get("state")
                    .and_then(|s| s.get("textContent"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                text.contains(expected)
            });
            if has_match {
                (true, format!("Found element containing '{}'", expected))
            } else if matching.is_empty() {
                (
                    false,
                    format!(
                        "No element found matching criteria {:?}",
                        criteria_summary(&assertion.criteria)
                    ),
                )
            } else {
                (
                    false,
                    format!(
                        "Found {} element(s) but none contain '{}'",
                        matching.len(),
                        expected
                    ),
                )
            }
        }
        "noOverlap" => {
            let related = match &assertion.related_criteria {
                Some(rc) if !rc.is_empty() => rc,
                _ => {
                    return (
                        false,
                        "noOverlap assertion requires 'relatedCriteria' to identify the second element".to_string(),
                    );
                }
            };

            if matching.is_empty() {
                return (
                    false,
                    format!(
                        "No element found matching criteria {:?}",
                        criteria_summary(&assertion.criteria)
                    ),
                );
            }

            let related_matching: Vec<&serde_json::Value> = elements
                .iter()
                .filter(|el| element_matches_criteria(el, related))
                .collect();

            if related_matching.is_empty() {
                return (
                    false,
                    format!(
                        "No element found matching relatedCriteria {:?}",
                        criteria_summary(related)
                    ),
                );
            }

            let a = matching[0];
            let b = related_matching[0];

            let a_rect = match extract_rect(a) {
                Some(r) => r,
                None => {
                    return (
                        false,
                        format!(
                            "Could not extract rect from element matching {:?}",
                            criteria_summary(&assertion.criteria)
                        ),
                    );
                }
            };
            let b_rect = match extract_rect(b) {
                Some(r) => r,
                None => {
                    return (
                        false,
                        format!(
                            "Could not extract rect from element matching {:?}",
                            criteria_summary(related)
                        ),
                    );
                }
            };

            let (_a_x, _a_y, _a_w, _a_h, a_top, a_right, a_bottom, a_left) = a_rect;
            let (_b_x, _b_y, _b_w, _b_h, b_top, b_right, b_bottom, b_left) = b_rect;

            let overlaps =
                a_right > b_left && a_left < b_right && a_bottom > b_top && a_top < b_bottom;

            if overlaps {
                (
                    false,
                    format!(
                        "Elements overlap: A(left={}, top={}, right={}, bottom={}) B(left={}, top={}, right={}, bottom={})",
                        a_left, a_top, a_right, a_bottom, b_left, b_top, b_right, b_bottom
                    ),
                )
            } else {
                (true, "Elements do not overlap".to_string())
            }
        }
        "minSpacing" => {
            let related = match &assertion.related_criteria {
                Some(rc) if !rc.is_empty() => rc,
                _ => {
                    return (
                        false,
                        "minSpacing assertion requires 'relatedCriteria' to identify the second element".to_string(),
                    );
                }
            };

            if matching.is_empty() {
                return (
                    false,
                    format!(
                        "No element found matching criteria {:?}",
                        criteria_summary(&assertion.criteria)
                    ),
                );
            }

            let related_matching: Vec<&serde_json::Value> = elements
                .iter()
                .filter(|el| element_matches_criteria(el, related))
                .collect();

            if related_matching.is_empty() {
                return (
                    false,
                    format!(
                        "No element found matching relatedCriteria {:?}",
                        criteria_summary(related)
                    ),
                );
            }

            let a = matching[0];
            let b = related_matching[0];

            let a_rect = match extract_rect(a) {
                Some(r) => r,
                None => {
                    return (
                        false,
                        format!(
                            "Could not extract rect from element matching {:?}",
                            criteria_summary(&assertion.criteria)
                        ),
                    );
                }
            };
            let b_rect = match extract_rect(b) {
                Some(r) => r,
                None => {
                    return (
                        false,
                        format!(
                            "Could not extract rect from element matching {:?}",
                            criteria_summary(related)
                        ),
                    );
                }
            };

            let (_a_x, _a_y, _a_w, _a_h, a_top, a_right, a_bottom, a_left) = a_rect;
            let (_b_x, _b_y, _b_w, _b_h, b_top, b_right, b_bottom, b_left) = b_rect;

            let h_gap = f64::max(b_left - a_right, a_left - b_right);
            let v_gap = f64::max(b_top - a_bottom, a_top - b_bottom);

            let actual_gap = if h_gap > 0.0 && v_gap > 0.0 {
                f64::min(h_gap, v_gap)
            } else if h_gap > 0.0 {
                h_gap
            } else if v_gap > 0.0 {
                v_gap
            } else {
                0.0
            };

            let required = assertion.min_gap.unwrap_or(0.0);

            if actual_gap >= required {
                (
                    true,
                    format!(
                        "Spacing {:.1}px meets minimum {:.1}px",
                        actual_gap, required
                    ),
                )
            } else {
                (
                    false,
                    format!(
                        "Spacing {:.1}px is less than required {:.1}px (A: left={}, top={}, right={}, bottom={} | B: left={}, top={}, right={}, bottom={})",
                        actual_gap, required, a_left, a_top, a_right, a_bottom, b_left, b_top, b_right, b_bottom
                    ),
                )
            }
        }
        // behavior/semantic assertions describe page behaviors and data model
        // semantics — treat as existence checks for snapshot verification.
        "behavior" | "semantic" => {
            if matching.is_empty() {
                (
                    false,
                    format!(
                        "No element found matching criteria {:?}",
                        criteria_summary(&assertion.criteria)
                    ),
                )
            } else {
                (
                    true,
                    format!("Found {} element(s) matching criteria", matching.len()),
                )
            }
        }
        other => (
            false,
            format!(
                "Unknown assertion type '{}' — cannot evaluate deterministically",
                other
            ),
        ),
    }
}

/// Check if an element matches the given search criteria.
///
/// Criteria map keys:
/// - "textContent": substring match against element.state.textContent or element.label
/// - "id" / "elementId": exact match against element.id
/// - "testId": exact match against element.identifier.testId
/// - "htmlId": exact match against element.identifier.htmlId
/// - "type": the named type's family against element.type, case-insensitive
///   (`input` also matches a `textbox`, `select` a `combobox` or `listbox`)
/// - "role": case-insensitive substring match against the role names the
///   element answers to — element.state.role, element.type, the role the type
///   implies, and `select` / `input` for those kinds' families
/// - "label": substring match against element.label
fn element_matches_criteria(
    element: &serde_json::Value,
    criteria: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    if criteria.is_empty() {
        return false; // No criteria = no match (safety)
    }

    for (key, value) in criteria {
        let expected = match value.as_str() {
            Some(s) => s,
            None => continue, // Skip non-string criteria values
        };

        let matches = match key.as_str() {
            "textContent" => {
                // Check state.textContent (substring, case-insensitive)
                let text = element
                    .get("state")
                    .and_then(|s| s.get("textContent"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                let label = element.get("label").and_then(|l| l.as_str()).unwrap_or("");
                text.to_lowercase().contains(&expected.to_lowercase())
                    || label.to_lowercase().contains(&expected.to_lowercase())
            }
            "id" | "elementId" => {
                let id = element.get("id").and_then(|i| i.as_str()).unwrap_or("");
                id == expected
            }
            "testId" => {
                let test_id = element
                    .get("identifier")
                    .and_then(|i| i.get("testId"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                test_id == expected
            }
            "htmlId" => {
                let html_id = element
                    .get("identifier")
                    .and_then(|i| i.get("htmlId"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                html_id == expected
            }
            "type" => {
                // A criterion NAMES a type, so it matches the name's family
                // (`input`↔`textbox`, `select`↔`combobox`↔`listbox`) — see
                // `element_kind`.
                let el_type = element.get("type").and_then(|t| t.as_str());
                crate::mcp::ui_bridge::element_kind::answers_to_named_type(el_type, expected)
            }
            "role" => {
                // A declared ROLE matches by EQUALITY, as every SDK role matcher
                // does — never by the named-type family (`listbox` is not
                // `combobox`). The names an element answers to are its
                // `state.role`, its type, the role its type implies, and the
                // one-way `select` / `input` reach for the kinds the pre-0.46
                // registry typed that way (`element_kind::role_names_answered`).
                // This matcher has always been a case-insensitive SUBSTRING
                // match, and stays one over those names.
                let expected = expected.to_lowercase();
                if expected.is_empty() {
                    true
                } else {
                    let el_type = element.get("type").and_then(|t| t.as_str());
                    let state_role = element
                        .get("state")
                        .and_then(|s| s.get("role"))
                        .and_then(|r| r.as_str());
                    crate::mcp::ui_bridge::element_kind::role_names_answered(state_role, el_type)
                        .iter()
                        .any(|name| name.contains(&expected))
                }
            }
            "label" => {
                let label = element.get("label").and_then(|l| l.as_str()).unwrap_or("");
                label.to_lowercase().contains(&expected.to_lowercase())
            }
            _ => {
                // Unknown criteria key — try state.<key> as fallback
                let state_val = element
                    .get("state")
                    .and_then(|s| s.get(key))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                state_val.to_lowercase().contains(&expected.to_lowercase())
            }
        };

        if !matches {
            return false;
        }
    }

    true
}

/// Inspect a criteria map and, when it amounts to a single id- or
/// label-based lookup, return the corresponding
/// [`click_providers::ElementIdentifier`] borrowing from the map.
///
/// Returns `None` when the caller mixed in richer criteria (testId,
/// role, textContent, etc.) — those cases fall through to the generic
/// matcher, since the bbox provider intentionally does not fuzzy-match.
fn extract_bbox_identifier(
    criteria: &serde_json::Map<String, serde_json::Value>,
) -> Option<super::click_providers::ElementIdentifier<'_>> {
    if criteria.len() != 1 {
        return None;
    }
    let (key, value) = criteria.iter().next()?;
    let v = value.as_str()?;
    match key.as_str() {
        "id" | "elementId" => Some(super::click_providers::ElementIdentifier::Id(v)),
        "label" => Some(super::click_providers::ElementIdentifier::Label(v)),
        _ => None,
    }
}

/// Parse a `ui_bridge_target` string as a JSON criteria object.
///
/// The field is stored as `Option<String>` so authors can hand the backend
/// either a bare criteria object (`{"role":"button","textContent":"Save"}`)
/// or — for `snapshot_assert` — a stringified array of assertions. The
/// `click` action only accepts the object form; this helper surfaces a
/// clear error otherwise.
fn parse_ui_bridge_target_as_criteria(raw: Option<&str>) -> Result<serde_json::Value, String> {
    let s = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "UI Bridge click requires 'ui_bridge_target' (JSON criteria object, e.g. \
             {\"role\":\"button\",\"textContent\":\"Save\"})"
                .to_string()
        })?;
    serde_json::from_str::<serde_json::Value>(s)
        .map_err(|e| format!("ui_bridge_target is not valid JSON: {} (raw: {:?})", e, s))
}

/// Decode a `component_action` step's `ui_bridge_target` into its typed
/// target (qontinui-schemas `UiBridgeComponentActionTarget`).
fn parse_component_action_target(
    raw: Option<&str>,
) -> Result<qontinui_types::workflow_step::UiBridgeComponentActionTarget, String> {
    let raw = raw.ok_or(
        "UI Bridge component_action requires 'ui_bridge_target' {componentId, actionId, params}",
    )?;
    serde_json::from_str(raw)
        .map_err(|e| format!("UI Bridge component_action: invalid target {raw:?}: {e}"))
}

/// The component-action route for a snapshot target, mirroring the snapshot
/// arm: `sdk` is the SDK's route through the runner
/// (`POST /ui-bridge/sdk/component/:id/action/:actionId`, `sdk_client.rs`),
/// `control` (the default) the runner's own UI, `proxy:PORT` a proxied app.
fn component_action_endpoint(
    base_url: &str,
    snapshot_target: Option<&str>,
    target: &qontinui_types::workflow_step::UiBridgeComponentActionTarget,
) -> Result<String, String> {
    let path = format!(
        "component/{}/action/{}",
        urlencoding::encode(&target.component_id),
        urlencoding::encode(&target.action_id)
    );
    let base = base_url.trim_end_matches('/');
    match snapshot_target {
        None | Some("control") => Ok(format!("{base}/control/{path}")),
        Some("sdk") => Ok(format!("{base}/sdk/{path}")),
        Some(t) => match t.strip_prefix("proxy:") {
            // Parse the port: raw text here would let `proxy:80@host` turn
            // `127.0.0.1:80` into userinfo and send this state-changing POST
            // to `host`, past the network policy (which checks only raw_url).
            Some(port) => {
                let port: u16 = port.parse().map_err(|_| {
                    format!("Invalid proxy port in snapshot target '{t}': expected proxy:PORT")
                })?;
                Ok(format!(
                    "http://127.0.0.1:{port}/__ui-bridge/control/{path}"
                ))
            }
            None => Err(format!(
                "Unknown snapshot target: '{t}'. Use 'control', 'sdk', or 'proxy:PORT'"
            )),
        },
    }
}

/// Whether an action route's response reports success: a 2xx status, no
/// top-level `success: false` (the SDK routes answer a refused action with
/// HTTP 200), and no nested `data.success: false` (the control route wraps the
/// app's own reply in `ApiResponse::success(value)`). Shared by the
/// `component_action` and `element_action` steps.
fn action_response_succeeded(status: reqwest::StatusCode, body: &serde_json::Value) -> bool {
    let refused = |v: &serde_json::Value| v.get("success").and_then(|s| s.as_bool()) == Some(false);
    status.is_success() && !refused(body) && !body.get("data").is_some_and(refused)
}

/// The step result for an `element_action` response, with the same refusal
/// shapes as [`component_action_result`]: the `sdk` target's route answers a
/// failed action with HTTP 200 and `success: false` in the body, so a
/// status-only check passed the step.
fn element_action_result(
    action_name: &str,
    element_id: &str,
    status: reqwest::StatusCode,
    body: serde_json::Value,
) -> StepHandlerResult {
    if action_response_succeeded(status, &body) {
        StepHandlerResult::success_with_data(serde_json::json!({
            "action": "element_action",
            "elementAction": action_name,
            "elementId": element_id,
            "result": body,
        }))
    } else {
        StepHandlerResult::failure(format!(
            "Action {} failed on element '{}': {} - {}",
            action_name, element_id, status, body
        ))
    }
}

/// The step result for a component-action response. Fails on a non-2xx
/// status, on a top-level `success: false` (the SDK route answers a refused
/// action with HTTP 200), and on a nested `data.success: false` (the control
/// route's WS dispatch wraps the app's own reply in
/// `ApiResponse::success(value)`).
fn component_action_result(
    target: &qontinui_types::workflow_step::UiBridgeComponentActionTarget,
    status: reqwest::StatusCode,
    body: serde_json::Value,
) -> StepHandlerResult {
    if action_response_succeeded(status, &body) {
        StepHandlerResult::success_with_data(serde_json::json!({
            "action": "component_action",
            "componentId": target.component_id,
            "actionId": target.action_id,
            "result": body,
        }))
    } else {
        StepHandlerResult::failure(format!(
            "component_action {} on '{}' failed: {} - {}",
            target.action_id, target.component_id, status, body
        ))
    }
}

/// Create a human-readable summary of search criteria for error messages.
fn criteria_summary(criteria: &serde_json::Map<String, serde_json::Value>) -> String {
    criteria
        .iter()
        .map(|(k, v)| {
            let val = v.as_str().unwrap_or("?");
            format!("{}={}", k, val)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Extract bounding rect from a snapshot element.
///
/// Returns `(x, y, width, height, top, right, bottom, left)` or `None` if
/// neither source is available.
///
/// ## Precedence
///
/// 1. **Top-level `bbox`** (preferred, Phase-A and later): `{ x, y, width,
///    height }` — this is the bbox-first field produced by the UI Bridge
///    SDK. `top/right/bottom/left` are derived arithmetically
///    (`top = y`, `left = x`, `right = x + width`, `bottom = y + height`).
/// 2. **Legacy `state.rect`** (fallback): the older nested DOMRect-shaped
///    object. Used for pre-Phase-A snapshots and elements that don't
///    expose a live-tracked bbox. Richer fields (`top/right/bottom/left`)
///    are read through when present; otherwise they are derived from
///    `x/y/width/height` the same way as the bbox path.
///
/// Note: `state.rect` remains part of the snapshot payload as a
/// debug-oriented field. Only the runtime hot path (layout assertions,
/// click targeting) prefers the top-level `bbox`.
fn extract_rect(element: &serde_json::Value) -> Option<(f64, f64, f64, f64, f64, f64, f64, f64)> {
    // Preferred path: top-level `bbox` (Phase-A and later).
    if let Some(bbox) = element.get("bbox") {
        if let (Some(x), Some(y), Some(width), Some(height)) = (
            bbox.get("x").and_then(|v| v.as_f64()),
            bbox.get("y").and_then(|v| v.as_f64()),
            bbox.get("width").and_then(|v| v.as_f64()),
            bbox.get("height").and_then(|v| v.as_f64()),
        ) {
            let top = y;
            let left = x;
            let right = x + width;
            let bottom = y + height;
            return Some((x, y, width, height, top, right, bottom, left));
        }
    }

    // Legacy fallback: nested `state.rect` (pre-Phase-A snapshots).
    let rect = element.get("state")?.get("rect")?;
    let x = rect.get("x")?.as_f64()?;
    let y = rect.get("y")?.as_f64()?;
    let width = rect.get("width")?.as_f64()?;
    let height = rect.get("height")?.as_f64()?;
    let top = rect.get("top").and_then(|v| v.as_f64()).unwrap_or(y);
    let right = rect
        .get("right")
        .and_then(|v| v.as_f64())
        .unwrap_or(x + width);
    let bottom = rect
        .get("bottom")
        .and_then(|v| v.as_f64())
        .unwrap_or(y + height);
    let left = rect.get("left").and_then(|v| v.as_f64()).unwrap_or(x);
    Some((x, y, width, height, top, right, bottom, left))
}

// ---------------------------------------------------------------------------
// Typed comparison result (#6 — replace dynamic JSON field access)
// ---------------------------------------------------------------------------

fn default_summary() -> String {
    "Comparison completed".into()
}

/// Typed representation of a UI Bridge comparison result.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ComparisonResult {
    #[serde(default)]
    critical_count: u64,
    #[serde(default)]
    major_count: u64,
    #[serde(default)]
    minor_count: u64,
    #[serde(default)]
    info_count: u64,
    #[serde(default)]
    total_differences: u64,
    #[serde(default = "default_summary")]
    summary: String,
}

// ---------------------------------------------------------------------------
// Extract origin helper
// ---------------------------------------------------------------------------

/// The URL a UI Bridge step dials and locks: the step's own `ui_bridge_url`
/// with a `localhost` host canonicalized to `127.0.0.1`, else `default`.
///
/// A persisted step (or a skill default) may still say `localhost`; left as
/// written it would pay the doomed `::1` connect on every new connection and
/// key the per-URL workflow lock and the failure tracker apart from a
/// `127.0.0.1` step on the SAME runner. Plan
/// 2026-10-25-runner-self-calls-dial-localhost-and-pay-a-doomed-ipv6-connect.
fn step_dial_url(step_url: Option<&str>, default: &str) -> String {
    step_url
        .map(crate::mcp::types::canonical_loopback_url)
        .unwrap_or_else(|| default.to_string())
}

/// Extract the origin (scheme + host + port) from a URL.
///
/// Given `http://127.0.0.1:9876/ui-bridge`, returns `http://127.0.0.1:9876`.
/// Falls back to this runner's own base (`get_self_base_url_from_env`) if
/// parsing fails.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn extract_origin(url: &str) -> String {
    // Find the start of the path after "scheme://host[:port]"
    if let Some(scheme_end) = url.find("://") {
        let after_scheme = &url[scheme_end + 3..];
        // The origin ends at the first '/' after the host (or end of string)
        if let Some(path_start) = after_scheme.find('/') {
            return url[..scheme_end + 3 + path_start].to_string();
        }
        // No path — the entire URL is the origin
        return url.to_string();
    }
    // No scheme — try prepending http:// and re-extracting
    if url.contains(':') {
        return format!("http://{}", url.split('/').next().unwrap_or(url));
    }
    // Fallback — NOTE: no AppState in scope here (pure URL parsing helper);
    // uses the env-var lookup as the intentional AppState-less fallback.
    crate::mcp::types::get_self_base_url_from_env()
}

// ---------------------------------------------------------------------------
// Retry helper (#6 — retry with exponential backoff for transient failures)
// ---------------------------------------------------------------------------

/// Whether an error is transient and should be retried.
fn is_retryable_error(err: &reqwest::Error) -> bool {
    err.is_connect() || err.is_timeout() || err.is_request()
}

/// Whether an HTTP status code indicates a transient server error.
fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    status.is_server_error() // 5xx
}

// ---------------------------------------------------------------------------
// UiBridgeFailureTracker (#9 — AI diagnostic after N consecutive failures)
// ---------------------------------------------------------------------------

/// Tracks consecutive UI Bridge failures per URL for AI diagnostic triggering.
pub struct UiBridgeFailureTracker {
    failures: Arc<tokio::sync::Mutex<HashMap<String, Vec<String>>>>,
}

impl UiBridgeFailureTracker {
    pub fn new() -> Self {
        Self {
            failures: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
    }

    /// Record a failure for a URL. Returns the current consecutive failure count.
    pub async fn record_failure(&self, url: &str, error: &str) -> u32 {
        let mut map = self.failures.lock().await;
        let entries = map.entry(url.to_string()).or_default();
        entries.push(error.to_string());
        entries.len() as u32
    }

    /// Record a success for a URL, resetting its failure counter.
    pub async fn record_success(&self, url: &str) {
        let mut map = self.failures.lock().await;
        map.remove(url);
    }

    /// Get the N most recent errors for a URL.
    pub async fn get_recent_errors(&self, url: &str, n: usize) -> Vec<String> {
        let map = self.failures.lock().await;
        match map.get(url) {
            Some(entries) => entries.iter().rev().take(n).cloned().collect(),
            None => Vec::new(),
        }
    }

    /// Reset failure tracking for a URL.
    pub async fn reset(&self, url: &str) {
        let mut map = self.failures.lock().await;
        map.remove(url);
    }
}

impl Default for UiBridgeFailureTracker {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// UiBridgeHandler
// ---------------------------------------------------------------------------

/// The action an action-less ui_bridge step runs. Both step editors display
/// an action-less step as `snapshot`, and the typed view
/// (`to_full_runner_step`, qontinui-schemas `UiBridgeAction`'s `#[default]`)
/// agrees, so what the user was shown is what runs.
pub(crate) const DEFAULT_UI_BRIDGE_ACTION: &str = "snapshot";

/// Handler for UI Bridge steps.
///
/// Performs UI Bridge SDK operations:
/// - navigate: Navigate to a URL
/// - execute: Execute a natural language instruction
/// - assert: Assert a condition on a UI element
/// - snapshot: Capture a snapshot of the current UI state
/// - compare: Compare current snapshot against a reference
/// - component_action: Run a registered component's action
pub struct UiBridgeHandler;

#[async_trait]
impl StepHandler for UiBridgeHandler {
    fn step_type(&self) -> &'static str {
        "ui_bridge"
    }

    fn display_name(&self) -> &'static str {
        "UI Bridge"
    }

    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    async fn execute(
        &self,
        step: &ExecutionStepConfig,
        context: &HandlerContext,
    ) -> StepHandlerResult {
        let action = step
            .ui_bridge_action
            .as_deref()
            .unwrap_or(DEFAULT_UI_BRIDGE_ACTION);
        let self_base = crate::mcp::types::get_self_base_url(&context.app_state);
        let default_ui_bridge = format!("{}/ui-bridge", self_base);
        // The URL as the step wrote it: what the audit log and the network
        // policy judge.
        let authored_url = step.ui_bridge_url.as_deref().unwrap_or(&default_ui_bridge);
        // The URL dialed and locked: canonical, see `step_dial_url`.
        let dial_url = step_dial_url(step.ui_bridge_url.as_deref(), &default_ui_bridge);
        let raw_url: &str = &dial_url;

        // SDK operations (navigate, execute, assert) always go through the runner's SDK proxy.
        // The `ui_bridge_url` may be a page URL (e.g., "http://localhost:3001/build/page-sweep")
        // rather than a UI Bridge API base — detect this and use the runner proxy instead.
        let base_url: &str = if matches!(action, "navigate" | "execute" | "assert") {
            // Always use runner SDK proxy for SDK operations
            &default_ui_bridge
        } else if raw_url.contains("/ui-bridge") {
            // URL already contains UI Bridge path — use as-is
            raw_url
        } else {
            // Fallback: use runner SDK proxy
            &default_ui_bridge
        };

        let timeout_ms =
            step.ui_bridge_timeout_ms
                .unwrap_or(if action == "compare" { 120000 } else { 30000 });

        let step_name = step.name.as_deref().unwrap_or("UI Bridge");

        // Security: audit UI Bridge action
        context.audit_logger.log(
            crate::security::audit::SecurityAuditEvent::new(
                crate::security::audit::AuditEventType::PolicyEvaluation,
                format!("UI Bridge {}: {}", action, authored_url),
                crate::security::audit::AuditDecision::Allowed,
            )
            .with_step(step_name)
            .with_metadata(serde_json::json!({
                "action": action,
                "url": authored_url,
                "profile": context.security_policy.profile_name,
            })),
        );

        // Security: check network policy for UI Bridge URLs (when not unrestricted)
        if context.security_policy.network.mode
            != crate::security::policy::NetworkMode::Unrestricted
        {
            let (domain, protocol) = extract_domain_from_url(authored_url);
            if !domain.is_empty() {
                if let Err(denial) = crate::security::PolicyEngine::evaluate_network(
                    &context.security_policy,
                    &domain,
                    &protocol,
                ) {
                    warn!(
                        "UI Bridge step '{}' URL blocked by network policy: {}",
                        step_name, denial
                    );
                    context.audit_logger.log_denial(
                        &denial,
                        context.task_run_id.as_deref(),
                        Some(step_name),
                    );
                    return StepHandlerResult::failure(format!(
                        "Security policy violation: {}",
                        denial.reason
                    ));
                }
            }
        }

        info!(
            "UI Bridge step: action={}, url={}, base={}",
            action, raw_url, base_url
        );

        // (#7) Clean up stale locks before acquiring — only in workflow context
        if let Some(ref task_run_id) = context.task_run_id {
            context
                .app_state
                .url_lock_manager
                .cleanup_stale_locks()
                .await;

            // Acquire per-URL lock if running inside a workflow (has task_run_id).
            // The lock is held for the workflow's lifetime, not just this step,
            // ensuring consecutive UI Bridge steps don't interleave with other workflows.
            let workflow_name = step.name.as_deref().unwrap_or("unnamed workflow");
            context
                .app_state
                .url_lock_manager
                .acquire(base_url, task_run_id, workflow_name)
                .await;
        }

        let client = qontinui_runner_lib::outbound_net::client_builder()
            .timeout(std::time::Duration::from_millis(timeout_ms))
            .build()
            .map_err(|e| format!("Failed to create HTTP client: {}", e));

        let client = match client {
            Ok(c) => c,
            Err(e) => {
                return StepHandlerResult::failure(e);
            }
        };

        // (#2) Health check before operations — skip for snapshot (it IS the health check)
        if action != "snapshot" {
            let is_sdk_op = matches!(action, "navigate" | "execute" | "assert");

            if is_sdk_op {
                // For SDK operations, check SDK connection status (not runner webview).
                // The SDK proxy is independent of the runner's Tauri webview — the proxy
                // can be functional even when the webview is temporarily unavailable.
                let status_url = format!("{}/sdk/status", base_url.trim_end_matches('/'));
                let health_client = qontinui_runner_lib::outbound_net::client_builder()
                    .timeout(std::time::Duration::from_secs(5))
                    .build()
                    .ok();

                if let Some(hc) = &health_client {
                    let mut connected = false;

                    // Check SDK connection status with retry
                    for attempt in 1..=3u32 {
                        match hc.get(&status_url).send().await {
                            Ok(resp) if resp.status().is_success() => {
                                if let Ok(body) = resp.text().await {
                                    connected = body.contains("\"connected\":true");
                                    if connected {
                                        break;
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(e) => {
                                warn!("SDK status check attempt {}/3 failed: {}", attempt, e);
                            }
                        }

                        if !connected && attempt < 3 {
                            // Try to auto-reconnect using origin from step URL
                            let app_origin = step
                                .ui_bridge_url
                                .as_deref()
                                .and_then(|u| {
                                    if let Some(scheme_end) = u.find("://") {
                                        let after = &u[scheme_end + 3..];
                                        if let Some(path_start) = after.find('/') {
                                            Some(&u[..scheme_end + 3 + path_start])
                                        } else {
                                            Some(u)
                                        }
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or("http://localhost:3001");

                            info!(
                                "SDK not connected, attempting reconnect to {} (attempt {}/3)",
                                app_origin, attempt
                            );

                            let connect_url =
                                format!("{}/sdk/connect", base_url.trim_end_matches('/'));
                            let connect_body = serde_json::json!({ "url": app_origin });

                            match hc.post(&connect_url).json(&connect_body).send().await {
                                Ok(r) if r.status().is_success() => {
                                    info!("SDK reconnect succeeded");
                                    // Wait briefly for connection to stabilize
                                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                                }
                                Ok(r) => {
                                    warn!("SDK reconnect returned status {}", r.status());
                                }
                                Err(e) => {
                                    warn!("SDK reconnect failed: {}", e);
                                }
                            }
                        }
                    }

                    if !connected {
                        // Final check after reconnect attempts
                        if let Ok(resp) = hc.get(&status_url).send().await {
                            if let Ok(body) = resp.text().await {
                                connected = body.contains("\"connected\":true");
                            }
                        }
                    }

                    if !connected {
                        let msg = format!(
                            "UI Bridge SDK is not connected (checked {} — no active connection after reconnect attempts)",
                            status_url
                        );
                        error!("{}", msg);
                        return StepHandlerResult::failure(msg);
                    }
                }
            } else {
                // For non-SDK operations (compare, etc.), check control endpoint
                let health_url = format!("{}/control/snapshot", base_url.trim_end_matches('/'));
                let health_client = qontinui_runner_lib::outbound_net::client_builder()
                    .timeout(std::time::Duration::from_secs(5))
                    .build()
                    .ok();

                if let Some(hc) = health_client {
                    let mut reachable = false;
                    for attempt in 1..=3u32 {
                        match hc.get(&health_url).send().await {
                            Ok(_) => {
                                reachable = true;
                                break;
                            }
                            Err(e) => {
                                if attempt < 3 {
                                    warn!(
                                        "Health check attempt {}/3 failed: {}, retrying...",
                                        attempt, e
                                    );
                                    tokio::time::sleep(std::time::Duration::from_secs(
                                        attempt as u64,
                                    ))
                                    .await;
                                } else {
                                    let msg = format!(
                                        "UI Bridge at {} is not reachable (health check failed after 3 attempts: {})",
                                        base_url, e
                                    );
                                    error!("{}", msg);
                                    return StepHandlerResult::failure(msg);
                                }
                            }
                        }
                    }
                    if !reachable {
                        let msg = format!(
                            "UI Bridge at {} is not reachable after 3 attempts",
                            base_url,
                        );
                        error!("{}", msg);
                        return StepHandlerResult::failure(msg);
                    }
                }
            }
        }

        // Handle compare action separately — it has multi-step logic
        if action == "compare" {
            let result = self
                .execute_compare(step, context, &client, base_url, timeout_ms)
                .await;
            self.track_result(context, base_url, &result).await;
            return result;
        }

        // Handle element_action: forward click/type/etc. to the SDK's action endpoint
        if action == "element_action" {
            let result = self
                .execute_element_action(step, base_url, timeout_ms)
                .await;
            self.track_result(context, base_url, &result).await;
            return result;
        }

        // Handle component_action: run a registered component's action
        if action == "component_action" {
            let result = self.execute_component_action(step, &client, base_url).await;
            self.track_result(context, base_url, &result).await;
            return result;
        }

        // Handle wait_for_element: poll snapshot until element appears
        if action == "wait_for_element" {
            let result = self
                .execute_wait_for_element(step, base_url, timeout_ms)
                .await;
            self.track_result(context, base_url, &result).await;
            return result;
        }

        // Handle wait: simple delay
        if action == "wait" {
            let ms: u64 = step
                .ui_bridge_target
                .as_deref()
                .and_then(|s| s.parse().ok())
                .unwrap_or(1000);
            info!("UI Bridge wait: {}ms", ms);
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            return StepHandlerResult::success_with_data(
                serde_json::json!({ "action": "wait", "duration_ms": ms }),
            );
        }

        // Handle snapshot_assert: fetch snapshot once, evaluate all assertions locally
        if action == "snapshot_assert" {
            let result = self
                .execute_snapshot_assert(step, base_url, timeout_ms)
                .await;
            self.track_result(context, base_url, &result).await;
            return result;
        }

        // (#1) Retry loop for transient failures — 3 attempts, exponential backoff
        let max_attempts: u32 = 3;
        let mut last_error: Option<String> = None;

        for attempt in 1..=max_attempts {
            let start = std::time::Instant::now();

            let result = match action {
                "navigate" => {
                    let url = match &step.ui_bridge_url {
                        Some(u) => u.clone(),
                        None => {
                            return StepHandlerResult::failure(
                                "UI Bridge navigate requires 'url' field",
                            );
                        }
                    };
                    let endpoint = format!("{}/sdk/page/navigate", base_url.trim_end_matches('/'));
                    let body = serde_json::json!({ "url": url });
                    client.post(&endpoint).json(&body).send().await
                }
                "execute" => {
                    let instruction = step.ui_bridge_instruction.as_deref().unwrap_or("");
                    let endpoint = format!("{}/sdk/ai/execute", base_url.trim_end_matches('/'));
                    let mut body = serde_json::json!({ "instruction": instruction });
                    if let Some(timeout) = step.ui_bridge_timeout_ms {
                        body["timeout"] = serde_json::json!(timeout);
                    }
                    client.post(&endpoint).json(&body).send().await
                }
                "assert" => {
                    let target = step.ui_bridge_target.as_deref().unwrap_or("");
                    let assert_type = step.ui_bridge_assert_type.as_deref().unwrap_or("exists");
                    let expected = step.ui_bridge_expected.as_deref();
                    let endpoint = format!("{}/sdk/ai/assert", base_url.trim_end_matches('/'));
                    let mut body = serde_json::json!({
                        "target": target,
                        "type": assert_type,
                    });
                    if let Some(exp) = expected {
                        body["expected"] = serde_json::json!(exp);
                    }
                    client.post(&endpoint).json(&body).send().await
                }
                "snapshot" => {
                    let endpoint = match step.ui_bridge_snapshot_target.as_deref() {
                        None | Some("control") => {
                            format!("{}/control/snapshot", base_url.trim_end_matches('/'))
                        }
                        Some("sdk") => {
                            format!("{}/sdk/snapshot", base_url.trim_end_matches('/'))
                        }
                        Some(t) if t.starts_with("proxy:") => {
                            let port = &t["proxy:".len()..];
                            format!("http://127.0.0.1:{}/__ui-bridge/control/snapshot", port)
                        }
                        Some(other) => {
                            return StepHandlerResult::failure(format!(
                                "Unknown snapshot target: '{}'. Use 'control', 'sdk', or 'proxy:PORT'",
                                other
                            ));
                        }
                    };
                    client.get(&endpoint).send().await
                }
                "action_plan" => {
                    let plan_json = match &step.ui_bridge_action_plan {
                        Some(p) => p.clone(),
                        None => {
                            return StepHandlerResult::failure(
                                "UI Bridge action_plan requires 'ui_bridge_action_plan' field with a structured action plan",
                            );
                        }
                    };
                    let endpoint =
                        format!("{}/control/action-plan", base_url.trim_end_matches('/'));
                    client.post(&endpoint).json(&plan_json).send().await
                }
                "click" => {
                    // Find-and-click against runner-self control. The Builder
                    // emits this for spec setupActions of `type: "click"` where
                    // `target` carries a criteria object ({role, textContent,
                    // accessibleName, ...}). Resolve the criteria against a
                    // fresh snapshot, take the first match's id, then POST to
                    // /control/element/<id>/action. Fails cleanly with a
                    // criteria summary when no match is found.
                    let criteria_value = match parse_ui_bridge_target_as_criteria(
                        step.ui_bridge_target.as_deref(),
                    ) {
                        Ok(v) => v,
                        Err(e) => return StepHandlerResult::failure(e),
                    };
                    let criteria_map = match criteria_value.as_object() {
                        Some(m) => m.clone(),
                        None => {
                            return StepHandlerResult::failure(
                                "UI Bridge click: 'ui_bridge_target' must decode to a criteria object (e.g. {\"role\":\"button\",\"textContent\":\"Save\"})"
                            );
                        }
                    };
                    let snapshot_endpoint =
                        format!("{}/control/snapshot", base_url.trim_end_matches('/'));
                    let snap_resp = match client.get(&snapshot_endpoint).send().await {
                        Ok(r) => r,
                        Err(e) => {
                            last_error = Some(format!("snapshot fetch failed: {}", e));
                            if attempt < max_attempts {
                                let backoff =
                                    std::time::Duration::from_millis(500 * 2u64.pow(attempt - 1));
                                tokio::time::sleep(backoff).await;
                                continue;
                            }
                            return StepHandlerResult::failure(
                                last_error.unwrap_or_else(|| "snapshot fetch failed".into()),
                            );
                        }
                    };
                    let snap_json = match snap_resp.json::<serde_json::Value>().await {
                        Ok(j) => j,
                        Err(e) => {
                            return StepHandlerResult::failure(format!(
                                "snapshot JSON parse failed: {}",
                                e
                            ));
                        }
                    };
                    let empty_vec: Vec<serde_json::Value> = Vec::new();
                    let elements = snap_json
                        .get("data")
                        .and_then(|d| d.get("elements"))
                        .and_then(|e| e.as_array())
                        .unwrap_or(&empty_vec);
                    let matched = elements
                        .iter()
                        .find(|el| element_matches_criteria(el, &criteria_map));
                    let target_id = match matched.and_then(|e| e.get("id")).and_then(|i| i.as_str())
                    {
                        Some(id) => id.to_string(),
                        None => {
                            return StepHandlerResult::failure(format!(
                                "UI Bridge click: no element matched criteria {}",
                                criteria_summary(&criteria_map)
                            ));
                        }
                    };
                    let action_endpoint = format!(
                        "{}/control/element/{}/action",
                        base_url.trim_end_matches('/'),
                        urlencoding::encode(&target_id)
                    );
                    let body = serde_json::json!({"action": "click"});
                    client.post(&action_endpoint).json(&body).send().await
                }
                other => {
                    return StepHandlerResult::failure(format!(
                        "Unknown UI Bridge action: {}",
                        other
                    ));
                }
            };

            match result {
                Ok(response) => {
                    let status = response.status();
                    let elapsed = start.elapsed();

                    // (#3) Proper error propagation for response body read
                    let body_text = match response.text().await {
                        Ok(t) => t,
                        Err(e) => {
                            let msg = format!("Failed to read response body: {}", e);
                            if is_retryable_error(&e) && attempt < max_attempts {
                                warn!(
                                    "UI Bridge {} attempt {}/{} failed: {}, retrying...",
                                    action, attempt, max_attempts, msg
                                );
                                last_error = Some(msg);
                                tokio::time::sleep(std::time::Duration::from_millis(
                                    200 * (1 << (attempt - 1)),
                                ))
                                .await;
                                continue;
                            }
                            let result = StepHandlerResult::failure(msg);
                            self.track_result(context, base_url, &result).await;
                            return result;
                        }
                    };

                    // (#1) Retry on 5xx server errors
                    if is_retryable_status(status) && attempt < max_attempts {
                        let msg = format!(
                            "UI Bridge {} returned server error {}: {}",
                            action, status, body_text
                        );
                        warn!(
                            "UI Bridge {} attempt {}/{} failed: {}, retrying...",
                            action, attempt, max_attempts, msg
                        );
                        last_error = Some(msg);
                        tokio::time::sleep(std::time::Duration::from_millis(
                            200 * (1 << (attempt - 1)),
                        ))
                        .await;
                        continue;
                    }

                    // (#4) Warn on JSON parse failures
                    let output_data: serde_json::Value = match serde_json::from_str(&body_text) {
                        Ok(v) => v,
                        Err(e) => {
                            warn!("Failed to parse UI Bridge response as JSON: {}", e);
                            serde_json::json!({ "raw_response": body_text })
                        }
                    };

                    let success = status.is_success();
                    let error = if !success {
                        Some(format!(
                            "UI Bridge {} returned status {}: {}",
                            action, status, body_text
                        ))
                    } else {
                        None
                    };

                    // (#5) Response time logging
                    info!(
                        "UI Bridge {} completed in {:?} (status: {})",
                        action, elapsed, status
                    );

                    let result = StepHandlerResult {
                        success,
                        error,
                        output_data: Some(output_data),
                        screenshot_path: None,
                        interrupted: false,
                    };
                    self.track_result(context, base_url, &result).await;
                    return result;
                }
                Err(e) => {
                    let msg = format!("UI Bridge {} request failed: {}", action, e);

                    // (#1) Retry on transient network errors
                    if is_retryable_error(&e) && attempt < max_attempts {
                        warn!(
                            "UI Bridge {} attempt {}/{} failed: {}, retrying...",
                            action, attempt, max_attempts, msg
                        );
                        last_error = Some(msg);
                        tokio::time::sleep(std::time::Duration::from_millis(
                            200 * (1 << (attempt - 1)),
                        ))
                        .await;
                        continue;
                    }

                    error!("{}", msg);
                    let result = StepHandlerResult::failure(msg);
                    self.track_result(context, base_url, &result).await;
                    return result;
                }
            }
        }

        // All retries exhausted
        let msg = last_error.unwrap_or_else(|| {
            format!(
                "UI Bridge {} failed after {} attempts",
                action, max_attempts
            )
        });
        error!("{}", msg);
        let result = StepHandlerResult::failure(msg);
        self.track_result(context, base_url, &result).await;
        result
    }
}

impl UiBridgeHandler {
    /// Track success/failure in the failure tracker and optionally run AI diagnosis.
    async fn track_result(
        &self,
        context: &HandlerContext,
        base_url: &str,
        result: &StepHandlerResult,
    ) {
        let tracker = &context.app_state.ui_bridge_failure_tracker;

        if result.success {
            tracker.record_success(base_url).await;
        } else if let Some(ref err) = result.error {
            let count = tracker.record_failure(base_url, err).await;
            if count >= 3 {
                // Run AI diagnostic
                let recent_errors = tracker.get_recent_errors(base_url, 5).await;
                tracker.reset(base_url).await;
                self.run_ai_diagnostic(context, base_url, &recent_errors)
                    .await;
            }
        }
    }

    /// Run an AI diagnostic prompt after repeated failures.
    async fn run_ai_diagnostic(
        &self,
        context: &HandlerContext,
        base_url: &str,
        recent_errors: &[String],
    ) {
        let errors_text = recent_errors
            .iter()
            .enumerate()
            .map(|(i, e)| format!("{}. {}", i + 1, e))
            .collect::<Vec<_>>()
            .join("\n");

        // Best-effort snapshot for additional context
        let snapshot_text = match qontinui_runner_lib::outbound_net::client_builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
        {
            Ok(hc) => {
                let snap_url = format!("{}/control/snapshot", base_url.trim_end_matches('/'));
                match hc.get(&snap_url).send().await {
                    Ok(resp) => resp.text().await.unwrap_or_default(),
                    Err(_) => String::new(),
                }
            }
            Err(_) => String::new(),
        };

        let snapshot_section = if snapshot_text.is_empty() {
            String::new()
        } else {
            format!(
                "\n\nCurrent UI Bridge snapshot (if available):\n{}",
                truncate_str(&snapshot_text, 2000)
            )
        };

        let prompt = format!(
            "The UI Bridge at {} has failed 3+ times consecutively. \
             Diagnose the likely root cause and suggest a fix.\n\n\
             Recent errors:\n{}{}\n\n\
             Respond with a concise diagnosis (2-3 sentences max).",
            base_url, errors_text, snapshot_section
        );

        let task_context = crate::ai_router::TaskContext::from_prompt(&prompt);
        let prompt_clone = prompt.clone();
        let doctor_handle = context.app_state.doctor_handle.lock().await.clone();

        let ai_result = spawn_blocking_tracked(move || {
            crate::ai_provider::run_prompt_with_routing(
                &prompt_clone,
                &task_context,
                doctor_handle.as_ref(),
            )
        })
        .await;

        match ai_result {
            Ok(response) if response.success => {
                warn!(
                    "AI diagnosis for UI Bridge at {}: {}",
                    base_url, response.output
                );
            }
            Ok(response) => {
                warn!(
                    "AI diagnosis request failed for {}: {}",
                    base_url,
                    response.error.unwrap_or_else(|| "unknown".to_string())
                );
            }
            Err(e) => {
                warn!("AI diagnosis task panicked for {}: {}", base_url, e);
            }
        }
    }

    /// Execute an "element_action" — find element by criteria and perform an action.
    /// Target JSON: { "action": "click"|"type", "criteria": {...}, "params": {...} }
    async fn execute_element_action(
        &self,
        step: &ExecutionStepConfig,
        base_url: &str,
        timeout_ms: u64,
    ) -> StepHandlerResult {
        let target_json = step.ui_bridge_target.as_deref().unwrap_or("{}");
        let target: serde_json::Value = match serde_json::from_str(target_json) {
            Ok(v) => v,
            Err(e) => {
                return StepHandlerResult::failure(format!(
                    "Failed to parse element_action target: {}",
                    e
                ));
            }
        };

        // A target with no action name fails the step. It used to click.
        let action_name = match crate::mcp::ui_bridge::action_wire::require_action_name(&target) {
            Ok(name) => name,
            Err(missing) => {
                return StepHandlerResult::failure(format!(
                    "element_action target has no usable `action`: {}",
                    missing.message()
                ));
            }
        };
        let action_name = action_name.as_str();
        let criteria = target
            .get("criteria")
            .and_then(|c| c.as_object())
            .cloned()
            .unwrap_or_default();

        // Fetch snapshot to find element ID matching criteria. The same target
        // resolution the action POST below uses, so a `proxy:PORT` target's
        // port is parsed, never spliced into the URL raw.
        let snapshot_endpoint = match crate::mcp::ui_bridge::action_wire::snapshot_target_root(
            base_url,
            step.ui_bridge_snapshot_target.as_deref(),
        ) {
            Ok(root) => format!("{root}/snapshot"),
            Err(e) => return StepHandlerResult::failure(e),
        };

        let client = match qontinui_runner_lib::outbound_net::client_builder()
            .timeout(std::time::Duration::from_millis(timeout_ms))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                return StepHandlerResult::failure(format!("Failed to create HTTP client: {}", e));
            }
        };

        // Get snapshot and find matching element
        let snapshot_resp = match client.get(&snapshot_endpoint).send().await {
            Ok(r) => r,
            Err(e) => {
                return StepHandlerResult::failure(format!("Failed to fetch snapshot: {}", e));
            }
        };

        let snapshot: serde_json::Value = match snapshot_resp.json().await {
            Ok(v) => v,
            Err(e) => {
                return StepHandlerResult::failure(format!("Failed to parse snapshot: {}", e));
            }
        };

        let elements = snapshot
            .get("data")
            .and_then(|d| d.get("elements"))
            .or_else(|| snapshot.get("elements"))
            .and_then(|e| e.as_array());

        let elements = match elements {
            Some(e) => e,
            None => {
                return StepHandlerResult::failure("Snapshot does not contain elements array");
            }
        };

        // ── Provider chain: bbox-first resolver ──
        //
        // When the caller asks by id or label, consult the bbox click
        // provider before the generic criteria matcher. On a hit we
        // log the resolved coords so downstream analysis can verify
        // the SDK-scope fast path took the element's live DOM
        // `getBoundingClientRect()`; on miss we fall through to the
        // existing structured criteria-based lookup (testId, role,
        // textContent, etc.). No VLM / visual-grounding provider is
        // invoked from this path — that surface is Visual GUI
        // Automation, handled outside the runner.
        let bbox_identifier = extract_bbox_identifier(&criteria);
        let bbox_target = bbox_identifier
            .as_ref()
            .and_then(|ident| super::click_providers::resolve_click_target(ident, &snapshot));

        let element_id: String = if let Some(ref target) = bbox_target {
            info!(
                "element_action: {} on element '{}' via {} provider at ({:.1}, {:.1})",
                action_name, target.element_id, target.provider, target.x, target.y
            );
            target.element_id.clone()
        } else {
            let matching: Vec<&serde_json::Value> = elements
                .iter()
                .filter(|el| element_matches_criteria(el, &criteria))
                .collect();

            if matching.is_empty() {
                return StepHandlerResult::failure(format!(
                    "No element found matching criteria {:?} for {} action",
                    criteria_summary(&criteria),
                    action_name
                ));
            }

            let id = matching[0]
                .get("id")
                .and_then(|id| id.as_str())
                .unwrap_or("")
                .to_string();

            info!(
                "element_action: {} on element '{}' (criteria: {:?})",
                action_name,
                id,
                criteria_summary(&criteria)
            );
            id
        };
        let element_id = element_id.as_str();

        // Execute the action on the SAME target the snapshot above named: an
        // element id taken from one target's snapshot has to act on that
        // target. The step posts the target minus its step-addressing key
        // (`criteria`), whole, instead of rebuilding `{action, params}`.
        let (action_endpoint, body) =
            match crate::mcp::ui_bridge::action_wire::element_action_request(
                base_url,
                step.ui_bridge_snapshot_target.as_deref(),
                element_id,
                &target,
            ) {
                Ok(request) => request,
                Err(e) => return StepHandlerResult::failure(e),
            };

        match client.post(&action_endpoint).json(&body).send().await {
            Ok(resp) => {
                let status = resp.status();
                let resp_body: serde_json::Value =
                    resp.json().await.unwrap_or(serde_json::json!({}));
                element_action_result(action_name, element_id, status, resp_body)
            }
            Err(e) => StepHandlerResult::failure(format!(
                "Failed to execute action {}: {}",
                action_name, e
            )),
        }
    }

    /// Execute a "component_action" — run a registered component's action.
    /// Target JSON: `UiBridgeComponentActionTarget` `{componentId, actionId, params}`.
    async fn execute_component_action(
        &self,
        step: &ExecutionStepConfig,
        client: &reqwest::Client,
        base_url: &str,
    ) -> StepHandlerResult {
        let target = match parse_component_action_target(step.ui_bridge_target.as_deref()) {
            Ok(t) => t,
            Err(e) => return StepHandlerResult::failure(e),
        };
        let endpoint = match component_action_endpoint(
            base_url,
            step.ui_bridge_snapshot_target.as_deref(),
            &target,
        ) {
            Ok(e) => e,
            Err(e) => return StepHandlerResult::failure(e),
        };
        let params = target
            .params
            .clone()
            .unwrap_or_else(|| serde_json::json!({}));
        info!(
            "component_action: {} on component '{}' via {}",
            target.action_id, target.component_id, endpoint
        );
        let resp = match client
            .post(&endpoint)
            .json(&serde_json::json!({ "params": params }))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                return StepHandlerResult::failure(format!(
                    "component_action {} on '{}' failed: {}",
                    target.action_id, target.component_id, e
                ));
            }
        };
        let status = resp.status();
        let body: serde_json::Value = resp.json().await.unwrap_or(serde_json::json!({}));
        component_action_result(&target, status, body)
    }

    /// Execute a "wait_for_element" — poll snapshot until an element matching criteria appears.
    /// Target JSON: { "criteria": {...}, "timeout": 5000 }
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    async fn execute_wait_for_element(
        &self,
        step: &ExecutionStepConfig,
        base_url: &str,
        _timeout_ms: u64,
    ) -> StepHandlerResult {
        let target_json = step.ui_bridge_target.as_deref().unwrap_or("{}");
        let target: serde_json::Value = match serde_json::from_str(target_json) {
            Ok(v) => v,
            Err(e) => {
                return StepHandlerResult::failure(format!(
                    "Failed to parse wait_for_element target: {}",
                    e
                ));
            }
        };

        let criteria = target
            .get("criteria")
            .and_then(|c| c.as_object())
            .cloned()
            .unwrap_or_default();
        let timeout_ms = target
            .get("timeout")
            .and_then(|t| t.as_u64())
            .unwrap_or(5000);

        let snapshot_target = step
            .ui_bridge_snapshot_target
            .as_deref()
            .unwrap_or("control");
        let snapshot_endpoint = match snapshot_target {
            "sdk" => format!("{}/sdk/snapshot", base_url.trim_end_matches('/')),
            "control" => format!("{}/control/snapshot", base_url.trim_end_matches('/')),
            t if t.starts_with("proxy:") => {
                let port = &t["proxy:".len()..];
                format!("http://127.0.0.1:{}/__ui-bridge/control/snapshot", port)
            }
            other => {
                return StepHandlerResult::failure(format!("Unknown snapshot target: '{}'", other));
            }
        };

        let client = match qontinui_runner_lib::outbound_net::client_builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                return StepHandlerResult::failure(format!("Failed to create HTTP client: {}", e));
            }
        };

        let start = std::time::Instant::now();
        let poll_interval = std::time::Duration::from_millis(500);
        let deadline = std::time::Duration::from_millis(timeout_ms);

        loop {
            if let Ok(resp) = client.get(&snapshot_endpoint).send().await {
                if let Ok(snapshot) = resp.json::<serde_json::Value>().await {
                    let elements = snapshot
                        .get("data")
                        .and_then(|d| d.get("elements"))
                        .or_else(|| snapshot.get("elements"))
                        .and_then(|e| e.as_array());

                    if let Some(els) = elements {
                        let found = els.iter().any(|el| element_matches_criteria(el, &criteria));
                        if found {
                            let elapsed = start.elapsed().as_millis();
                            return StepHandlerResult::success_with_data(serde_json::json!({
                                "action": "wait_for_element",
                                "found": true,
                                "elapsed_ms": elapsed,
                            }));
                        }
                    }
                }
            }

            if start.elapsed() >= deadline {
                return StepHandlerResult::failure(format!(
                    "Timed out after {}ms waiting for element matching {:?}",
                    timeout_ms,
                    criteria_summary(&criteria)
                ));
            }

            tokio::time::sleep(poll_interval).await;
        }
    }

    /// Execute a "snapshot_assert" action (deterministic spec assertion):
    /// 1. Fetch a UI Bridge snapshot (one HTTP call)
    /// 2. Parse the assertion specs from `ui_bridge_target` (JSON array)
    /// 3. For each assertion, search snapshot elements for matches
    /// 4. Return per-assertion pass/fail results — no AI tokens used
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    async fn execute_snapshot_assert(
        &self,
        step: &ExecutionStepConfig,
        base_url: &str,
        timeout_ms: u64,
    ) -> StepHandlerResult {
        let start = std::time::Instant::now();

        // Parse assertion specs from the target field
        let assertions_json = step.ui_bridge_target.as_deref().unwrap_or("[]");
        let assertions: Vec<SnapshotAssertion> = match serde_json::from_str(assertions_json) {
            Ok(a) => a,
            Err(e) => {
                return StepHandlerResult::failure(format!(
                    "Failed to parse snapshot_assert assertions: {}",
                    e
                ));
            }
        };

        if assertions.is_empty() {
            return StepHandlerResult {
                success: true,
                error: None,
                output_data: Some(serde_json::json!({
                    "action": "snapshot_assert",
                    "passed": 0,
                    "failed": 0,
                    "total": 0,
                    "results": [],
                })),
                screenshot_path: None,
                interrupted: false,
            };
        }

        // Fetch snapshot
        let snapshot_target = step
            .ui_bridge_snapshot_target
            .as_deref()
            .unwrap_or("control");
        let snapshot_endpoint = match snapshot_target {
            "sdk" => format!("{}/sdk/snapshot", base_url.trim_end_matches('/')),
            "control" => format!("{}/control/snapshot", base_url.trim_end_matches('/')),
            t if t.starts_with("proxy:") => {
                let port = &t["proxy:".len()..];
                format!("http://127.0.0.1:{}/__ui-bridge/control/snapshot", port)
            }
            other => {
                return StepHandlerResult::failure(format!(
                    "Unknown snapshot target: '{}'. Use 'control', 'sdk', or 'proxy:PORT'",
                    other
                ));
            }
        };

        let client = match qontinui_runner_lib::outbound_net::client_builder()
            .timeout(std::time::Duration::from_millis(timeout_ms))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                return StepHandlerResult::failure(format!("Failed to create HTTP client: {}", e));
            }
        };

        let snapshot_response = match client.get(&snapshot_endpoint).send().await {
            Ok(resp) => resp,
            Err(e) => {
                return StepHandlerResult::failure(format!(
                    "Failed to fetch snapshot from {}: {}",
                    snapshot_endpoint, e
                ));
            }
        };

        if !snapshot_response.status().is_success() {
            let status = snapshot_response.status();
            let body = snapshot_response.text().await.unwrap_or_default();
            return StepHandlerResult::failure(format!(
                "Snapshot request returned {}: {}",
                status, body
            ));
        }

        let snapshot_text = match snapshot_response.text().await {
            Ok(t) => t,
            Err(e) => {
                return StepHandlerResult::failure(format!(
                    "Failed to read snapshot response: {}",
                    e
                ));
            }
        };

        let snapshot: serde_json::Value = match serde_json::from_str(&snapshot_text) {
            Ok(v) => v,
            Err(e) => {
                return StepHandlerResult::failure(format!("Failed to parse snapshot JSON: {}", e));
            }
        };

        // Extract elements array from snapshot
        // The snapshot may be wrapped in { data: { elements: [...] } } or { elements: [...] }
        let elements = snapshot
            .get("data")
            .and_then(|d| d.get("elements"))
            .or_else(|| snapshot.get("elements"))
            .and_then(|e| e.as_array());

        let elements = match elements {
            Some(e) => e,
            None => {
                return StepHandlerResult::failure(
                    "Snapshot response does not contain an elements array",
                );
            }
        };

        // Evaluate each assertion against the snapshot elements
        let mut results: Vec<serde_json::Value> = Vec::new();
        let mut passed = 0u32;
        let mut failed = 0u32;
        let mut failure_descriptions: Vec<String> = Vec::new();

        for assertion in &assertions {
            let (pass, detail) = evaluate_snapshot_assertion(assertion, elements);

            if pass {
                passed += 1;
            } else {
                failed += 1;
                failure_descriptions.push(format!(
                    "[{}] {}: {}",
                    assertion.severity, assertion.description, detail
                ));
            }

            results.push(serde_json::json!({
                "id": assertion.id,
                "description": assertion.description,
                "severity": assertion.severity,
                "assertionType": assertion.assertion_type,
                "passed": pass,
                "detail": detail,
            }));
        }

        let elapsed = start.elapsed();
        let total = passed + failed;

        // Determine overall success: fail if any critical/warning assertions failed
        let has_critical_failure = assertions.iter().zip(results.iter()).any(|(a, r)| {
            let is_failing = r.get("passed").and_then(|p| p.as_bool()) == Some(false);
            is_failing && (a.severity == "critical" || a.severity == "warning")
        });

        let success = !has_critical_failure;

        let error = if !success {
            Some(format!(
                "{} of {} assertions failed:\n{}",
                failed,
                total,
                failure_descriptions.join("\n")
            ))
        } else {
            None
        };

        info!(
            "snapshot_assert completed in {:?}: {}/{} passed (success={})",
            elapsed, passed, total, success
        );

        StepHandlerResult {
            success,
            error,
            output_data: Some(serde_json::json!({
                "action": "snapshot_assert",
                "passed": passed,
                "failed": failed,
                "total": total,
                "duration_ms": elapsed.as_millis() as u64,
                "results": results,
            })),
            screenshot_path: None,
            interrupted: false,
        }
    }

    /// Execute a "compare" action:
    /// 1. Take a snapshot of the current app state
    /// 2. Load the reference snapshot (from step config or saved snapshot store)
    /// 3. Call the AI compare endpoint
    /// 4. Return ComparisonResult as step output
    /// 5. Pass/fail based on severity_threshold
    async fn execute_compare(
        &self,
        step: &ExecutionStepConfig,
        _context: &HandlerContext,
        client: &reqwest::Client,
        base_url: &str,
        _timeout_ms: u64,
    ) -> StepHandlerResult {
        let comparison_mode = step
            .ui_bridge_compare_mode
            .as_deref()
            .unwrap_or("structural");
        let severity_threshold = step
            .ui_bridge_severity_threshold
            .as_deref()
            .unwrap_or("major");

        // Step 1: Take a snapshot of the current app state
        info!("Compare: taking target snapshot...");
        let snapshot_start = std::time::Instant::now();
        let snapshot_endpoint = format!("{}/control/snapshot", base_url.trim_end_matches('/'));
        let target_snapshot = match client.get(&snapshot_endpoint).send().await {
            Ok(resp) if resp.status().is_success() => {
                // (#3) Proper error propagation
                let body = match resp.text().await {
                    Ok(t) => t,
                    Err(e) => {
                        return StepHandlerResult::failure(format!(
                            "Failed to read target snapshot response body: {}",
                            e
                        ));
                    }
                };
                // (#4) Warn on parse failure
                match serde_json::from_str::<serde_json::Value>(&body) {
                    Ok(v) => v,
                    Err(e) => {
                        warn!("Failed to parse target snapshot as JSON: {}", e);
                        serde_json::json!({ "raw": body })
                    }
                }
            }
            Ok(resp) => {
                let status = resp.status();
                return StepHandlerResult::failure(format!(
                    "Failed to take target snapshot: HTTP {}",
                    status
                ));
            }
            Err(e) => {
                return StepHandlerResult::failure(format!(
                    "Failed to take target snapshot: {}",
                    e
                ));
            }
        };
        info!(
            "Compare: target snapshot taken in {:?}",
            snapshot_start.elapsed()
        );

        // Step 2: Load reference snapshot
        let ref_start = std::time::Instant::now();
        let reference_snapshot = if let Some(ref snap) = step.ui_bridge_reference_snapshot {
            // Inline reference snapshot provided in step config
            snap.clone()
        } else if let Some(ref snap_id) = step.ui_bridge_reference_snapshot_id {
            // Load from saved snapshots via runner API
            info!("Compare: loading saved reference snapshot {}...", snap_id);
            let origin = extract_origin(base_url);
            let snap_endpoint = format!("{}/comparison-snapshots/{}", origin, snap_id);
            match client.get(&snap_endpoint).send().await {
                Ok(resp) if resp.status().is_success() => {
                    // (#3) Proper error propagation
                    let body = match resp.text().await {
                        Ok(t) => t,
                        Err(e) => {
                            return StepHandlerResult::failure(format!(
                                "Failed to read reference snapshot response body: {}",
                                e
                            ));
                        }
                    };
                    // (#4) Warn on parse failure
                    let saved: serde_json::Value = match serde_json::from_str(&body) {
                        Ok(v) => v,
                        Err(e) => {
                            warn!("Failed to parse reference snapshot as JSON: {}", e);
                            serde_json::json!({ "raw": body })
                        }
                    };
                    // The saved snapshot has snapshot_data field
                    saved.get("snapshot_data").cloned().unwrap_or(saved)
                }
                Ok(resp) => {
                    return StepHandlerResult::failure(format!(
                        "Failed to load reference snapshot {}: HTTP {}",
                        snap_id,
                        resp.status()
                    ));
                }
                Err(e) => {
                    return StepHandlerResult::failure(format!(
                        "Failed to load reference snapshot {}: {}",
                        snap_id, e
                    ));
                }
            }
        } else {
            return StepHandlerResult::failure(
                "Compare action requires either reference_snapshot or reference_snapshot_id",
            );
        };
        info!(
            "Compare: reference snapshot loaded in {:?}",
            ref_start.elapsed()
        );

        // Step 3: Call AI comparison endpoint
        info!(
            "Compare: running AI comparison (mode={})...",
            comparison_mode
        );
        let compare_start = std::time::Instant::now();
        let origin = extract_origin(base_url);
        let compare_endpoint = format!("{}/ai/compare-snapshots", origin);
        let compare_body = serde_json::json!({
            "reference_snapshot": reference_snapshot,
            "target_snapshot": target_snapshot,
            "comparison_mode": comparison_mode,
        });

        let comparison_json = match client
            .post(compare_endpoint)
            .json(&compare_body)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                // (#3) Proper error propagation
                let body = match resp.text().await {
                    Ok(t) => t,
                    Err(e) => {
                        return StepHandlerResult::failure(format!(
                            "Failed to read comparison response body: {}",
                            e
                        ));
                    }
                };
                body
            }
            Ok(resp) => {
                let status = resp.status();
                // (#3) Proper error propagation
                let body = match resp.text().await {
                    Ok(t) => t,
                    Err(e) => format!("(failed to read body: {})", e),
                };
                return StepHandlerResult::failure(format!(
                    "AI comparison failed: HTTP {} - {}",
                    status, body
                ));
            }
            Err(e) => {
                return StepHandlerResult::failure(format!("AI comparison request failed: {}", e));
            }
        };
        info!(
            "Compare: AI comparison completed in {:?}",
            compare_start.elapsed()
        );

        // (#6) Typed deserialization — clear error on parse failure
        let comparison = match serde_json::from_str::<ComparisonResult>(&comparison_json) {
            Ok(c) => c,
            Err(e) => {
                warn!(
                    "Failed to parse comparison result as typed struct: {}. Raw: {}",
                    e,
                    truncate_str(&comparison_json, 500)
                );
                return StepHandlerResult::failure(format!(
                    "Failed to parse comparison result: {}",
                    e
                ));
            }
        };

        // Preserve the raw JSON for frontend rendering
        let comparison_result_json: serde_json::Value =
            serde_json::from_str(&comparison_json).unwrap_or_default();

        // Step 4: Evaluate pass/fail based on severity threshold
        let threshold_order = severity_to_order(severity_threshold);
        let failing_count = compute_failing_count(
            threshold_order,
            comparison.critical_count,
            comparison.major_count,
            comparison.minor_count,
            comparison.info_count,
        );

        // Build output with comparison_result embedded for frontend rendering
        let output_data = serde_json::json!({
            "comparison_result": comparison_result_json,
            "severity_threshold": severity_threshold,
            "failing_count": failing_count,
            "total_differences": comparison.total_differences,
        });

        if failing_count > 0 {
            warn!(
                "Compare: {} findings at or above '{}' threshold (total: {})",
                failing_count, severity_threshold, comparison.total_differences
            );
            StepHandlerResult::failure_with_data(
                format!(
                    "Comparison found {} finding(s) at or above '{}' severity: {}",
                    failing_count, severity_threshold, comparison.summary
                ),
                output_data,
            )
        } else {
            info!(
                "Compare: passed (total differences: {}, none at or above '{}')",
                comparison.total_differences, severity_threshold
            );
            StepHandlerResult::success_with_data(output_data)
        }
    }
}

/// Extract domain and protocol from a URL string.
fn extract_domain_from_url(url: &str) -> (String, String) {
    let (protocol, rest) = if let Some(rest) = url.strip_prefix("https://") {
        ("https".to_string(), rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        ("http".to_string(), rest)
    } else {
        ("http".to_string(), url)
    };
    let domain = rest
        .split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_string();
    (domain, protocol)
}

// ---------------------------------------------------------------------------
// Unit tests (#10)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // --- severity_to_order tests ---

    #[test]
    fn component_action_target_decodes_the_builder_shape() {
        // `buildSpecWorkflow.ts` writes JSON.stringify({componentId, actionId, params}).
        let t = parse_component_action_target(Some(
            r#"{"componentId":"grid","actionId":"setLayout","params":{"layoutId":"single"}}"#,
        ))
        .unwrap();
        assert_eq!(t.component_id, "grid");
        assert_eq!(t.action_id, "setLayout");
        assert_eq!(t.params, Some(serde_json::json!({"layoutId": "single"})));
        assert!(parse_component_action_target(None).is_err());
        assert!(parse_component_action_target(Some("{}")).is_err());
    }

    #[test]
    fn component_action_result_fails_on_every_refusal_shape() {
        use reqwest::StatusCode;
        use serde_json::json;
        let t =
            parse_component_action_target(Some(r#"{"componentId":"c","actionId":"a"}"#)).unwrap();
        let ok = component_action_result(
            &t,
            StatusCode::OK,
            json!({"success": true, "data": {"success": true}}),
        );
        assert!(ok.success, "{:?}", ok.error);
        assert_eq!(ok.output_data.unwrap()["componentId"], "c");
        for (status, body, why) in [
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"success": true}),
                "non-2xx",
            ),
            (
                StatusCode::OK,
                json!({"success": false, "error": "no such action"}),
                "top-level success:false",
            ),
            (
                StatusCode::OK,
                json!({"success": true, "data": {"success": false, "error": "refused"}}),
                "nested data.success:false",
            ),
        ] {
            let r = component_action_result(&t, status, body);
            assert!(!r.success, "{why} must fail");
            assert!(
                r.error
                    .unwrap()
                    .starts_with("component_action a on 'c' failed"),
                "{why}"
            );
        }
    }

    #[test]
    fn component_action_endpoint_follows_the_snapshot_target() {
        let t = parse_component_action_target(Some(r#"{"componentId":"a b","actionId":"go"}"#))
            .unwrap();
        let base = "http://127.0.0.1:9876/ui-bridge/";
        assert_eq!(
            component_action_endpoint(base, Some("sdk"), &t).unwrap(),
            "http://127.0.0.1:9876/ui-bridge/sdk/component/a%20b/action/go"
        );
        assert_eq!(
            component_action_endpoint(base, None, &t).unwrap(),
            "http://127.0.0.1:9876/ui-bridge/control/component/a%20b/action/go"
        );
        assert_eq!(
            component_action_endpoint(base, Some("proxy:4000"), &t).unwrap(),
            "http://127.0.0.1:4000/__ui-bridge/control/component/a%20b/action/go"
        );
        assert!(component_action_endpoint(base, Some("elsewhere"), &t).is_err());
        assert!(component_action_endpoint(base, Some("proxy:80@evil.example"), &t).is_err());
        assert!(component_action_endpoint(base, Some("proxy:"), &t).is_err());
    }

    #[test]
    fn test_severity_to_order_critical() {
        assert_eq!(severity_to_order("critical"), 4);
    }

    #[test]
    fn test_severity_to_order_major() {
        assert_eq!(severity_to_order("major"), 3);
    }

    #[test]
    fn test_severity_to_order_minor() {
        assert_eq!(severity_to_order("minor"), 2);
    }

    #[test]
    fn test_severity_to_order_info() {
        assert_eq!(severity_to_order("info"), 1);
    }

    #[test]
    fn test_severity_to_order_unknown_defaults_to_major() {
        // Unknown threshold should default to major (3)
        assert_eq!(severity_to_order("banana"), 3);
        assert_eq!(severity_to_order(""), 3);
        assert_eq!(severity_to_order("CRITICAL"), 3); // case-sensitive
    }

    // --- compute_failing_count tests ---

    #[test]
    fn test_compute_failing_count_critical_only() {
        assert_eq!(compute_failing_count(4, 2, 5, 3, 1), 2);
    }

    #[test]
    fn test_compute_failing_count_major_and_above() {
        assert_eq!(compute_failing_count(3, 2, 5, 3, 1), 7);
    }

    #[test]
    fn test_compute_failing_count_minor_and_above() {
        assert_eq!(compute_failing_count(2, 2, 5, 3, 1), 10);
    }

    #[test]
    fn test_compute_failing_count_all() {
        assert_eq!(compute_failing_count(1, 2, 5, 3, 1), 11);
    }

    #[test]
    fn test_compute_failing_count_all_zeros() {
        assert_eq!(compute_failing_count(1, 0, 0, 0, 0), 0);
        assert_eq!(compute_failing_count(4, 0, 0, 0, 0), 0);
    }

    #[test]
    fn test_compute_failing_count_unknown_threshold_defaults() {
        // Threshold order 99 falls to default branch: critical + major
        assert_eq!(compute_failing_count(99, 2, 5, 3, 1), 7);
    }

    // --- ComparisonResult deserialization tests ---

    #[test]
    fn test_comparison_result_full_json() {
        let json = r#"{
            "criticalCount": 2,
            "majorCount": 3,
            "minorCount": 5,
            "infoCount": 10,
            "totalDifferences": 20,
            "summary": "Found issues"
        }"#;
        let result: ComparisonResult = serde_json::from_str(json).unwrap();
        assert_eq!(result.critical_count, 2);
        assert_eq!(result.major_count, 3);
        assert_eq!(result.minor_count, 5);
        assert_eq!(result.info_count, 10);
        assert_eq!(result.total_differences, 20);
        assert_eq!(result.summary, "Found issues");
    }

    #[test]
    fn test_comparison_result_missing_fields_default() {
        let json = r#"{ "criticalCount": 1 }"#;
        let result: ComparisonResult = serde_json::from_str(json).unwrap();
        assert_eq!(result.critical_count, 1);
        assert_eq!(result.major_count, 0);
        assert_eq!(result.minor_count, 0);
        assert_eq!(result.info_count, 0);
        assert_eq!(result.total_differences, 0);
        assert_eq!(result.summary, "Comparison completed");
    }

    #[test]
    fn test_comparison_result_empty_json() {
        let json = r#"{}"#;
        let result: ComparisonResult = serde_json::from_str(json).unwrap();
        assert_eq!(result.critical_count, 0);
        assert_eq!(result.major_count, 0);
        assert_eq!(result.total_differences, 0);
        assert_eq!(result.summary, "Comparison completed");
    }

    #[test]
    fn test_comparison_result_invalid_json() {
        let json = r#"not valid json"#;
        let result = serde_json::from_str::<ComparisonResult>(json);
        assert!(result.is_err());
    }

    // --- extract_origin tests ---

    /// A persisted step that still says `localhost` is dialed and locked at
    /// 127.0.0.1; a step with no URL gets the default; any other host, and an
    /// explicit `[::1]`, is left as written.
    #[test]
    fn test_step_dial_url_canonicalizes_a_localhost_step_only() {
        let default = "http://127.0.0.1:9877/ui-bridge";
        assert_eq!(
            step_dial_url(Some("http://localhost:9877/ui-bridge"), default),
            "http://127.0.0.1:9877/ui-bridge"
        );
        assert_eq!(step_dial_url(None, default), default);
        assert_eq!(
            step_dial_url(Some("http://example.test:3001/ui-bridge"), default),
            "http://example.test:3001/ui-bridge"
        );
        assert_eq!(
            step_dial_url(Some("http://[::1]:3001/ui-bridge"), default),
            "http://[::1]:3001/ui-bridge"
        );
    }

    #[test]
    fn test_extract_origin_with_path() {
        assert_eq!(
            extract_origin("http://localhost:9876/ui-bridge"),
            "http://localhost:9876"
        );
    }

    #[test]
    fn test_extract_origin_no_path() {
        assert_eq!(
            extract_origin("http://localhost:9876"),
            "http://localhost:9876"
        );
    }

    #[test]
    fn test_extract_origin_deep_path() {
        assert_eq!(
            extract_origin("http://localhost:3001/api/ui-bridge/sdk/execute"),
            "http://localhost:3001"
        );
    }

    #[test]
    fn test_extract_origin_no_scheme_fallback() {
        assert_eq!(extract_origin("localhost:9876"), "http://localhost:9876");
    }

    // --- UiBridgeFailureTracker tests ---

    #[tokio::test]
    async fn test_failure_tracker_record_and_count() {
        let tracker = UiBridgeFailureTracker::new();
        assert_eq!(
            tracker
                .record_failure("http://localhost:9876", "timeout")
                .await,
            1
        );
        assert_eq!(
            tracker
                .record_failure("http://localhost:9876", "connection refused")
                .await,
            2
        );
        assert_eq!(
            tracker
                .record_failure("http://localhost:9876", "500 error")
                .await,
            3
        );
    }

    #[tokio::test]
    async fn test_failure_tracker_success_resets() {
        let tracker = UiBridgeFailureTracker::new();
        tracker
            .record_failure("http://localhost:9876", "error1")
            .await;
        tracker
            .record_failure("http://localhost:9876", "error2")
            .await;
        tracker.record_success("http://localhost:9876").await;
        assert_eq!(
            tracker
                .record_failure("http://localhost:9876", "error3")
                .await,
            1 // reset to 1 after success
        );
    }

    #[tokio::test]
    async fn test_failure_tracker_get_recent_errors() {
        let tracker = UiBridgeFailureTracker::new();
        tracker
            .record_failure("http://localhost:9876", "error1")
            .await;
        tracker
            .record_failure("http://localhost:9876", "error2")
            .await;
        tracker
            .record_failure("http://localhost:9876", "error3")
            .await;

        let recent = tracker.get_recent_errors("http://localhost:9876", 2).await;
        assert_eq!(recent.len(), 2);
        // Most recent first
        assert_eq!(recent[0], "error3");
        assert_eq!(recent[1], "error2");
    }

    #[tokio::test]
    async fn test_failure_tracker_different_urls_independent() {
        let tracker = UiBridgeFailureTracker::new();
        tracker.record_failure("http://url-a", "err1").await;
        tracker.record_failure("http://url-a", "err2").await;
        assert_eq!(tracker.record_failure("http://url-b", "err3").await, 1);
        assert_eq!(tracker.record_failure("http://url-a", "err4").await, 3);
    }

    #[tokio::test]
    async fn test_failure_tracker_reset() {
        let tracker = UiBridgeFailureTracker::new();
        tracker.record_failure("http://localhost:9876", "err").await;
        tracker.reset("http://localhost:9876").await;
        let recent = tracker.get_recent_errors("http://localhost:9876", 10).await;
        assert!(recent.is_empty());
    }

    // --- extract_rect tests ---

    #[test]
    fn test_extract_rect_prefers_top_level_bbox() {
        // Element exposes only the new top-level `bbox` — no legacy
        // `state.rect`. The helper must pick bbox and derive
        // top/right/bottom/left arithmetically.
        let element = serde_json::json!({
            "id": "primary",
            "bbox": { "x": 10.0, "y": 20.0, "width": 40.0, "height": 15.0 },
            "state": { "visible": true, "enabled": true },
        });

        let (x, y, w, h, top, right, bottom, left) =
            extract_rect(&element).expect("top-level bbox must resolve");

        assert_eq!(x, 10.0);
        assert_eq!(y, 20.0);
        assert_eq!(w, 40.0);
        assert_eq!(h, 15.0);
        assert_eq!(top, 20.0);
        assert_eq!(left, 10.0);
        assert_eq!(right, 50.0);
        assert_eq!(bottom, 35.0);
    }

    #[test]
    fn test_extract_rect_falls_back_to_state_rect_for_legacy_snapshot() {
        // Pre-Phase-A snapshot: no top-level `bbox`, only nested
        // `state.rect`. Helper must read through and honor the rich
        // top/right/bottom/left fields when present.
        let element = serde_json::json!({
            "id": "legacy",
            "state": {
                "visible": true,
                "rect": {
                    "x": 5.0,
                    "y": 6.0,
                    "width": 20.0,
                    "height": 10.0,
                    "top": 6.0,
                    "right": 25.0,
                    "bottom": 16.0,
                    "left": 5.0,
                }
            }
        });

        let (x, y, w, h, top, right, bottom, left) =
            extract_rect(&element).expect("legacy state.rect must resolve");

        assert_eq!(x, 5.0);
        assert_eq!(y, 6.0);
        assert_eq!(w, 20.0);
        assert_eq!(h, 10.0);
        assert_eq!(top, 6.0);
        assert_eq!(right, 25.0);
        assert_eq!(bottom, 16.0);
        assert_eq!(left, 5.0);
    }

    #[test]
    fn test_extract_rect_prefers_bbox_when_both_present() {
        // If both `bbox` and `state.rect` exist, `bbox` wins — we don't
        // want a stale `state.rect` to override a fresh live-tracked
        // bbox. Use differing values to prove which source was read.
        let element = serde_json::json!({
            "id": "both",
            "bbox": { "x": 100.0, "y": 200.0, "width": 30.0, "height": 40.0 },
            "state": {
                "visible": true,
                "rect": { "x": 1.0, "y": 2.0, "width": 3.0, "height": 4.0 }
            }
        });

        let (x, y, w, h, _, _, _, _) =
            extract_rect(&element).expect("must resolve when both present");

        assert_eq!(x, 100.0, "bbox should take precedence over state.rect");
        assert_eq!(y, 200.0);
        assert_eq!(w, 30.0);
        assert_eq!(h, 40.0);
    }

    #[test]
    fn test_extract_rect_returns_none_when_neither_source_present() {
        let element = serde_json::json!({
            "id": "empty",
            "state": { "visible": true }
        });
        assert!(extract_rect(&element).is_none());
    }

    #[test]
    fn test_extract_rect_falls_back_when_bbox_is_malformed() {
        // A bbox object missing one of the required numeric fields
        // should trigger the legacy fallback rather than returning None.
        let element = serde_json::json!({
            "id": "partial-bbox",
            "bbox": { "x": 1.0, "y": 2.0, "width": 3.0 }, // missing height
            "state": {
                "rect": { "x": 9.0, "y": 9.0, "width": 9.0, "height": 9.0 }
            }
        });

        let (x, y, w, h, _, _, _, _) =
            extract_rect(&element).expect("should fall back to state.rect");
        assert_eq!(x, 9.0);
        assert_eq!(y, 9.0);
        assert_eq!(w, 9.0);
        assert_eq!(h, 9.0);
    }

    // --- element_matches_criteria: the named-type family ---

    fn criteria(pairs: &[(&str, &str)]) -> serde_json::Map<String, serde_json::Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::Value::String(v.to_string())))
            .collect()
    }

    #[test]
    fn a_declared_role_and_type_find_the_kinds_ui_bridge_0_46_moved() {
        use serde_json::json;
        // 0.46 types role="combobox" `combobox` and role="textbox" `textbox`;
        // the 0.38 registry typed them `select` and `input`.
        let combobox = json!({"id": "c", "type": "combobox"});
        let listbox = json!({"id": "l", "type": "listbox"});
        let native_select = json!({"id": "s", "type": "select"});
        let textbox = json!({"id": "t", "type": "textbox"});
        let native_input = json!({"id": "i", "type": "input"});
        let textarea = json!({"id": "a", "type": "textarea"});
        let role = |el: &serde_json::Value, named: &str| {
            element_matches_criteria(el, &criteria(&[("role", named)]))
        };
        let kind = |el: &serde_json::Value, named: &str| {
            element_matches_criteria(el, &criteria(&[("type", named)]))
        };
        // ROLE — positive: equality with the type / the implied role, and the
        // one-way reach of the kind names `select` and `input`.
        assert!(role(&combobox, "combobox") && role(&combobox, "Select"));
        assert!(role(&native_select, "combobox"));
        assert!(role(&listbox, "listbox") && role(&listbox, "select"));
        assert!(role(&native_input, "textbox") && role(&textarea, "textbox"));
        assert!(role(&textbox, "input") && role(&textbox, "textbox"));
        // ROLE — negative: a family is not a role.
        assert!(!role(&combobox, "listbox"));
        assert!(!role(&native_select, "listbox"));
        assert!(!role(&listbox, "combobox"));
        assert!(!role(&textarea, "input"));
        // TYPE keeps the family, both directions.
        for named in ["select", "combobox", "listbox", "Select"] {
            assert!(kind(&combobox, named), "type {named}");
        }
        assert!(kind(&textbox, "input") && kind(&native_input, "textbox"));
        assert!(!kind(&textarea, "input"));
    }

    #[test]
    fn the_role_matcher_stays_a_substring_match_outside_the_families() {
        use serde_json::json;
        let menuitem = json!({"id": "m", "type": "menuitem"});
        // A substring that names no family keeps matching by substring...
        assert!(element_matches_criteria(
            &menuitem,
            &criteria(&[("role", "menu")])
        ));
        assert!(element_matches_criteria(
            &json!({"id": "x", "type": "generic", "state": {"role": "tablist"}}),
            &criteria(&[("role", "tab")])
        ));
        // ...and a family does not reach past its members.
        assert!(!element_matches_criteria(
            &json!({"id": "cb", "type": "checkbox"}),
            &criteria(&[("role", "input")])
        ));
        assert!(!element_matches_criteria(
            &json!({"id": "o", "type": "option"}),
            &criteria(&[("type", "select")])
        ));
        // `type` is family equality, not a substring match.
        assert!(!element_matches_criteria(
            &menuitem,
            &criteria(&[("type", "menu")])
        ));
    }
}

#[cfg(test)]
mod element_action_step_wire_tests {
    //! A workflow `element_action` step posts its target, minus the
    //! step-addressing `criteria`, to the route its snapshot target names.
    use crate::mcp::ui_bridge::action_wire::test_support::{
        one_test_per_control_field, sample_value,
    };
    use crate::mcp::ui_bridge::action_wire::{
        element_action_endpoint, require_action_name, step_element_action_body,
    };
    use serde_json::json;

    fn field_check(key: &str) {
        let mut target = serde_json::Map::new();
        target.insert("criteria".into(), json!({"textContent": "Save"}));
        target.insert("action".into(), json!("type"));
        target.insert(key.into(), sample_value(key));
        let target = serde_json::Value::Object(target);
        assert!(require_action_name(&target).is_ok());
        let body = step_element_action_body(&target);
        assert_eq!(
            body.get(key),
            Some(&sample_value(key)),
            "step body dropped `{key}`: {body}"
        );
        assert!(
            body.get("criteria").is_none(),
            "`criteria` addresses the step, not the action: {body}"
        );
    }
    one_test_per_control_field!(field_check);

    #[test]
    fn a_target_with_no_action_name_fails_the_step_before_any_request() {
        for target in [
            json!({"criteria": {}}),
            json!({"action": null}),
            json!({"action": 42}),
        ] {
            let err = require_action_name(&target).expect_err("nameless target");
            assert!(err.message().contains("`action`"), "{target}");
        }
    }

    /// The `sdk` target's route answers a failed action with HTTP 200 and
    /// `success: false` in the body; the control route nests the app's reply
    /// under `data`. Every refusal shape must fail the step.
    #[test]
    fn element_action_result_fails_on_every_refusal_shape() {
        use reqwest::StatusCode;
        let ok = super::element_action_result(
            "click",
            "e1",
            StatusCode::OK,
            json!({"success": true, "data": {"success": true}}),
        );
        assert!(ok.success, "{:?}", ok.error);
        assert_eq!(ok.output_data.unwrap()["elementId"], "e1");
        for (status, body, why) in [
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"success": true}),
                "non-2xx",
            ),
            (
                StatusCode::OK,
                json!({"success": false, "error": "element not found"}),
                "top-level success:false (the sdk route)",
            ),
            (
                StatusCode::OK,
                json!({"success": true, "data": {"success": false, "error": "refused"}}),
                "nested data.success:false",
            ),
        ] {
            let r = super::element_action_result("click", "e1", status, body);
            assert!(!r.success, "{why} must fail the step");
            assert!(
                r.error
                    .unwrap()
                    .starts_with("Action click failed on element 'e1'"),
                "{why}"
            );
        }
    }

    #[test]
    fn the_step_posts_to_the_snapshot_targets_singular_route() {
        assert_eq!(
            element_action_endpoint("http://127.0.0.1:9876/ui-bridge", Some("sdk"), "e1").unwrap(),
            "http://127.0.0.1:9876/ui-bridge/sdk/element/e1/action"
        );
    }
}

#[cfg(test)]
mod element_action_step_source_guard {
    //! `execute_element_action` must post exactly what `action_wire` built.
    //! The step needs a live HTTP target, so this guards the handler's source:
    //! it fails if the step goes back to a rebuilt body or the plural route.
    fn handler_source() -> &'static str {
        const SRC: &str = include_str!("ui_bridge.rs");
        let start = SRC
            .find("async fn execute_element_action(")
            .expect("execute_element_action present");
        // Structural end: the next method of the impl block.
        let rest = SRC.get(start..).expect("`find` returns a char boundary");
        // Search past the item's first byte (ASCII `a`) so the match is never
        // the item itself.
        let end = rest
            .get(1..)
            .expect("the found item starts with an ASCII byte")
            .find("\n    async fn ")
            .expect("another method follows")
            + 1;
        rest.get(..end).expect("`find` returns a char boundary")
    }

    #[test]
    fn the_step_posts_the_request_action_wire_built() {
        let src = handler_source();
        assert!(
            src.contains("action_wire::element_action_request("),
            "{src}"
        );
        assert!(src.contains(".post(&action_endpoint).json(&body)"), "{src}");
        // The response is judged by the shared refusal check, not by status
        // alone, and the snapshot GET resolves its target like the POST.
        assert!(
            src.contains("element_action_result(action_name, element_id, status, resp_body)"),
            "{src}"
        );
        assert!(src.contains("action_wire::snapshot_target_root("), "{src}");
        assert!(!src.contains("t[\"proxy:\".len()..]"), "{src}");
    }

    #[test]
    fn the_step_does_not_rebuild_the_body_or_post_to_the_plural_route() {
        let src = handler_source();
        for forbidden in ["/control/elements/", "\"params\": params"] {
            assert!(!src.contains(forbidden), "step reintroduced `{forbidden}`");
        }
    }
}
