//! Design Review HTTP handlers.
//!
//! These are the "control mode" design endpoints that wrap a handful of
//! `design_*` IPC commands (computed styles, state styles, snapshot,
//! responsive snapshots, style-guide load/get/clear, audit). The macro-
//! generated `design/evaluate*` handlers stay in `mod.rs` because their
//! definitions live in a different idiom (`ipc_handler_post!` /
//! `ipc_handler_get!`) and don't fit the manual-handler shape extracted
//! here.
//!
//! The `/ai/design-audit` alias also lives here since it points at the
//! design-audit handler defined below.
//!
//! Element styles, snapshot, responsive and audit send their request as
//! `{params: <body>}` (see `params_payload`), the shape every route answered
//! by ui-bridge's shared design runtime uses.

use std::sync::Arc;

use axum::{
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
    response::Json,
};
use tracing::info;

use crate::mcp::types::{ApiResponse, ApiState};

use super::request::{
    get_ui_bridge_timeout_ms, ui_bridge_request_sync, wrap_ipc_result, TARGET_WINDOW_FIELD,
};
use super::vision_routes::limit_untrusted_vision_body;

/// The IPC payload for a request the frontend answers through ui-bridge's
/// shared request runtime: the HTTP body under `params`, the same wrapping the
/// `ipc_handler_post!` routes apply (`mod.rs`), so `useDesignEvents` reads a
/// request's fields from `payload.params` and nowhere else. An absent body is
/// `{}` — every one of these requests has defaults for all of its fields — so
/// these routes stay body-optional where the macro's `Json` extractor would
/// refuse a bodyless POST.
///
/// A body `windowLabel` is routing, not request data: it is lifted OUT of
/// `params` onto the outer payload, where `split_target_window` reads it, so
/// these routes still address a pop-out window the way they did when the body
/// was forwarded unwrapped (CONTRACT.md, "windowLabel").
fn params_payload(body: Option<Json<serde_json::Value>>) -> serde_json::Value {
    let mut params = body
        .map(|Json(b)| b)
        .unwrap_or_else(|| serde_json::json!({}));
    let window = params
        .as_object_mut()
        .and_then(|fields| fields.remove(TARGET_WINDOW_FIELD));
    let mut payload = serde_json::json!({ "params": params });
    if let (Some(window), Some(outer)) = (window, payload.as_object_mut()) {
        outer.insert(TARGET_WINDOW_FIELD.to_string(), window);
    }
    payload
}

/// How much of the IPC wait a root-width request leaves for the round trip:
/// ui-bridge's relay keeps the same margin (`ROOT_WIDTH_RELAY_MARGIN_MS`).
const ROOT_WIDTH_MARGIN_MS: u64 = 1_000;

/// The lock wait the page applies to a request that names no `budgetMs`:
/// ui-bridge's `DEFAULT_ROOT_WIDTH_BUDGET_MS`. The package does not export it,
/// so `the_root_width_constants_match_the_pinned_sdk` reads it, and the relay's
/// margin above, out of the pinned ui-bridge sibling: a pin bump that moves
/// either fails there.
const PAGE_DEFAULT_ROOT_WIDTH_BUDGET_MS: u64 = 7_000;

/// [`params_payload`] for a request that takes ui-bridge's root-width lock
/// (`design/responsive`, `control/viewport-constraints`), with `params.budgetMs` —
/// how long the page may wait for the lock — fitted under this envelope's own
/// wait, as the SDK's relay fits it under its command timeout
/// (`fitRootWidthBudget`). Without it a caller's budget past the IPC wait let
/// the page go on narrowing and restoring the root after the HTTP call had
/// already answered TIMEOUT. A larger budget becomes the cap; a smaller one is
/// kept; a malformed one is passed through for the page to refuse. An absent
/// budget is left to the page's own default while that fits under the cap, and
/// becomes the cap only when it does not. A request that names no budget
/// therefore waits the page's own 7 s, the deadline `design/responsive` had
/// before this fit existed. (`control/viewport-constraints` took no lock at all
/// before the shared runtime answered it.)
pub(super) fn root_width_payload(body: Option<Json<serde_json::Value>>) -> serde_json::Value {
    fit_root_width_budget(params_payload(body), get_ui_bridge_timeout_ms())
}

fn fit_root_width_budget(mut payload: serde_json::Value, ipc_wait_ms: u64) -> serde_json::Value {
    let cap = ipc_wait_ms.saturating_sub(ROOT_WIDTH_MARGIN_MS).max(1);
    let Some(params) = payload
        .get_mut("params")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return payload;
    };
    let over_cap = match params.get("budgetMs") {
        None | Some(serde_json::Value::Null) => PAGE_DEFAULT_ROOT_WIDTH_BUDGET_MS > cap,
        Some(asked) => asked
            .as_f64()
            .is_some_and(|ms| ms.is_finite() && ms > cap as f64),
    };
    if over_cap {
        params.insert("budgetMs".to_string(), serde_json::json!(cap));
    }
    payload
}

/// Get extended computed styles for a single element.
pub async fn ui_bridge_design_element_styles_handler(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Design - get element styles for {}", id);

    let payload = serde_json::json!({ "params": { "elementId": id } });

    wrap_ipc_result(ui_bridge_request_sync(&state, "design_get_element_styles", payload).await)
}

/// Get styles across interaction states (hover, focus, active, disabled).
pub async fn ui_bridge_design_state_styles_handler(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Design - get state styles for {}", id);

    let mut payload = serde_json::json!({
        "elementId": id
    });

    if let Some(Json(body)) = body {
        if let (Some(base), Some(extra)) = (payload.as_object_mut(), body.as_object()) {
            for (key, value) in extra {
                base.insert(key.clone(), value.clone());
            }
        }
    }

    wrap_ipc_result(ui_bridge_request_sync(&state, "design_get_state_styles", payload).await)
}

/// Get design snapshot for all or filtered elements.
pub async fn ui_bridge_design_snapshot_handler(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Design - get design snapshot");

    wrap_ipc_result(
        ui_bridge_request_sync(&state, "design_get_snapshot", params_payload(body)).await,
    )
}

/// Capture responsive snapshots at multiple viewport widths.
pub async fn ui_bridge_design_responsive_handler(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Design - get responsive snapshots");

    wrap_ipc_result(
        ui_bridge_request_sync(&state, "design_get_responsive", root_width_payload(body)).await,
    )
}

/// Run a style audit against a loaded or provided style guide.
///
/// With no style guide in the body or loaded, the audit runs ui-bridge's
/// built-in heuristics and answers 200 (`mode: "heuristic"`). On inner-error
/// responses (e.g. a `rootFontSizePx` that is not a positive number, refused as
/// `INVALID_REQUEST`), `wrap_ipc_result` flattens the two-tier
/// `{success:true, data:{success:false}}` envelope into a flat HTTP 400 with
/// `{success:false, error:"..."}`. The happy path
/// is unchanged: HTTP 200 with `{success:true, data:<audit report>}`. This
/// is the F2 fix originally landed here as `unwrap_inner_audit_error` and
/// now centralized in `wrap_ipc_result` (sweep 2026-04-22).
pub async fn ui_bridge_design_audit_handler(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Design - run style audit");

    wrap_ipc_result(ui_bridge_request_sync(&state, "design_run_audit", params_payload(body)).await)
}

/// Load a style guide for subsequent audits.
pub async fn ui_bridge_design_load_style_guide_handler(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Design - load style guide");

    wrap_ipc_result(ui_bridge_request_sync(&state, "design_load_style_guide", body).await)
}

/// Get the currently loaded style guide.
pub async fn ui_bridge_design_get_style_guide_handler(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Design - get style guide");

    let payload = serde_json::json!({});

    wrap_ipc_result(ui_bridge_request_sync(&state, "design_get_style_guide", payload).await)
}

/// Clear the currently loaded style guide.
pub async fn ui_bridge_design_clear_style_guide_handler(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Design - clear style guide");

    let payload = serde_json::json!({});

    wrap_ipc_result(ui_bridge_request_sync(&state, "design_clear_style_guide", payload).await)
}

/// Infer a draft style guide and a ranked token inventory from the computed
/// styles of the registered elements (SDK action `inferStyleGuide`,
/// `POST /design/style-guide/infer`). A relay: the inference is ui-bridge's
/// shared request runtime, run in the webview (`design_infer_style_guide`).
pub async fn ui_bridge_design_infer_style_guide_handler(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Design - infer style guide");

    wrap_ipc_result(
        ui_bridge_request_sync(&state, "design_infer_style_guide", params_payload(body)).await,
    )
}

/// Report drift between the values the registered elements use and the
/// declared design tokens (SDK action `diffDesignTokens`,
/// `POST /design/tokens/drift`). Same relay shape as the infer route.
pub async fn ui_bridge_design_tokens_drift_handler(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Design - diff design tokens");

    wrap_ipc_result(
        ui_bridge_request_sync(&state, "design_diff_tokens", params_payload(body)).await,
    )
}

/// The request-body ceiling of the four compare / fingerprint routes (these two
/// and their `/ui-bridge/sdk/design/*` proxies), raised from axum's 2 MiB
/// `Json` default: a `design/compare` body can carry two stored captures, which
/// ui-bridge caps by element count to fit under 4 MiB (`MAX_COMPARE_ELEMENTS`).
/// The page answers an over-cap capture with a typed refusal naming that cap,
/// so this limit is only the outer guard.
///
/// It applies to a NonBrowser or FirstParty requester only: each of the four
/// also mounts the vision routes' `limit_untrusted_vision_body`, which holds
/// every other one to 2 MiB. That rule applies here for the same reason: these
/// routes are not credential doors, so a Foreign browser page the origin guard
/// admits can POST them, and it gets no more input than axum's default gives.
pub(crate) const DESIGN_COMPARE_BODY_LIMIT: usize = 8 * 1024 * 1024;

/// Compare a target page with a reference, dimension by dimension (SDK action
/// `compareDesigns`, `POST /design/compare`). Same relay shape as the infer
/// route; a `live` side is captured in the webview.
pub async fn ui_bridge_design_compare_handler(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Design - compare designs");

    wrap_ipc_result(ui_bridge_request_sync(&state, "design_compare", params_payload(body)).await)
}

/// Report one page's per-component style vector and, with `against`, its
/// per-component distance to another (SDK action `styleFingerprint`,
/// `POST /design/style-fingerprint`). Same relay shape as the compare route.
pub async fn ui_bridge_design_style_fingerprint_handler(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: Design - style fingerprint");

    wrap_ipc_result(
        ui_bridge_request_sync(&state, "design_style_fingerprint", params_payload(body)).await,
    )
}

/// Manual design-review routes (does not include the macro-generated
/// `design/evaluate*` family — those stay in `mod.rs`).
pub fn routes() -> axum::Router<Arc<ApiState>> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/ui-bridge/control/design/element/{id}/styles",
            get(ui_bridge_design_element_styles_handler),
        )
        .route(
            "/ui-bridge/control/design/element/{id}/state-styles",
            post(ui_bridge_design_state_styles_handler),
        )
        .route(
            "/ui-bridge/control/design/snapshot",
            post(ui_bridge_design_snapshot_handler),
        )
        .route(
            "/ui-bridge/control/design/responsive",
            post(ui_bridge_design_responsive_handler),
        )
        .route(
            "/ui-bridge/control/design/audit",
            post(ui_bridge_design_audit_handler),
        )
        .route(
            "/ui-bridge/control/design/style-guide/load",
            post(ui_bridge_design_load_style_guide_handler),
        )
        .route(
            "/ui-bridge/control/design/style-guide",
            get(ui_bridge_design_get_style_guide_handler),
        )
        .route(
            "/ui-bridge/control/design/style-guide/clear",
            post(ui_bridge_design_clear_style_guide_handler),
        )
        // /ai/* alias for the design audit handler
        .route(
            "/ui-bridge/ai/design-audit",
            post(ui_bridge_design_audit_handler),
        )
        // SDK top-level /design/* aliases — same handlers as the
        // /control/design/* family above. Mounted here for symmetry with
        // the SDK contract (see UI_BRIDGE_ROUTES `path: '/design/...'`).
        .route(
            "/ui-bridge/design/element/{id}/styles",
            get(ui_bridge_design_element_styles_handler),
        )
        .route(
            "/ui-bridge/design/element/{id}/state-styles",
            post(ui_bridge_design_state_styles_handler),
        )
        .route(
            "/ui-bridge/design/snapshot",
            post(ui_bridge_design_snapshot_handler),
        )
        .route(
            "/ui-bridge/design/responsive",
            post(ui_bridge_design_responsive_handler),
        )
        .route(
            "/ui-bridge/design/audit",
            post(ui_bridge_design_audit_handler),
        )
        .route(
            "/ui-bridge/design/style-guide/infer",
            post(ui_bridge_design_infer_style_guide_handler),
        )
        .route(
            "/ui-bridge/design/tokens/drift",
            post(ui_bridge_design_tokens_drift_handler),
        )
        .route(
            "/ui-bridge/design/compare",
            post(ui_bridge_design_compare_handler)
                .layer(DefaultBodyLimit::max(DESIGN_COMPARE_BODY_LIMIT))
                .layer(axum::middleware::from_fn(limit_untrusted_vision_body)),
        )
        .route(
            "/ui-bridge/design/style-fingerprint",
            post(ui_bridge_design_style_fingerprint_handler)
                .layer(DefaultBodyLimit::max(DESIGN_COMPARE_BODY_LIMIT))
                .layer(axum::middleware::from_fn(limit_untrusted_vision_body)),
        )
        .route(
            "/ui-bridge/design/style-guide/load",
            post(ui_bridge_design_load_style_guide_handler),
        )
        .route(
            "/ui-bridge/design/style-guide",
            get(ui_bridge_design_get_style_guide_handler)
                .delete(ui_bridge_design_clear_style_guide_handler),
        )
}

/// Static (method, path) tuples corresponding to every route registered
/// by `routes()`. Concatenated into `route_manifest()` in `mod.rs` so the
/// `/ui-bridge/_routes` discovery endpoint stays in sync.
pub fn route_entries() -> &'static [(&'static str, &'static str)] {
    &[
        ("GET", "/ui-bridge/control/design/element/{id}/styles"),
        (
            "POST",
            "/ui-bridge/control/design/element/{id}/state-styles",
        ),
        ("POST", "/ui-bridge/control/design/snapshot"),
        ("POST", "/ui-bridge/control/design/responsive"),
        ("POST", "/ui-bridge/control/design/audit"),
        ("POST", "/ui-bridge/control/design/style-guide/load"),
        ("GET", "/ui-bridge/control/design/style-guide"),
        ("POST", "/ui-bridge/control/design/style-guide/clear"),
        ("POST", "/ui-bridge/ai/design-audit"),
        // SDK top-level /design/* aliases
        ("GET", "/ui-bridge/design/element/{id}/styles"),
        ("POST", "/ui-bridge/design/element/{id}/state-styles"),
        ("POST", "/ui-bridge/design/snapshot"),
        ("POST", "/ui-bridge/design/responsive"),
        ("POST", "/ui-bridge/design/audit"),
        ("POST", "/ui-bridge/design/style-guide/infer"),
        ("POST", "/ui-bridge/design/tokens/drift"),
        ("POST", "/ui-bridge/design/compare"),
        ("POST", "/ui-bridge/design/style-fingerprint"),
        ("POST", "/ui-bridge/design/style-guide/load"),
        ("GET", "/ui-bridge/design/style-guide"),
        ("DELETE", "/ui-bridge/design/style-guide"),
    ]
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod params_payload_tests {
    //! The design routes answered by ui-bridge's shared runtime send their
    //! body under `params` — the one place `useDesignEvents` reads a field —
    //! so a caller's `viewports` on `/design/responsive` is no longer dropped.
    use super::{
        fit_root_width_budget, params_payload, PAGE_DEFAULT_ROOT_WIDTH_BUDGET_MS,
        ROOT_WIDTH_MARGIN_MS,
    };
    use axum::response::Json;
    use serde_json::json;
    use std::path::PathBuf;

    #[test]
    fn a_body_is_sent_under_params() {
        assert_eq!(
            params_payload(Some(Json(json!({ "viewports": [480] })))),
            json!({ "params": { "viewports": [480] } })
        );
    }

    #[test]
    fn an_absent_body_is_empty_params() {
        assert_eq!(params_payload(None), json!({ "params": {} }));
    }

    /// A body `windowLabel` stays where `split_target_window` reads it — on
    /// the outer payload — so snapshot / responsive / audit still reach a
    /// pop-out window instead of silently answering from the main one.
    #[test]
    fn a_body_window_label_is_lifted_out_of_params() {
        assert_eq!(
            params_payload(Some(Json(
                json!({ "windowLabel": "term-1", "viewports": [480] })
            ))),
            json!({ "windowLabel": "term-1", "params": { "viewports": [480] } })
        );
    }

    /// A root-width budget never outlasts the IPC wait (10 s here, so the cap
    /// is 9 s): a larger one is cut to it, a smaller one is kept, a malformed
    /// one reaches the page to refuse, and an absent one is left to the page's
    /// own 7 s default, which fits.
    #[test]
    fn a_root_width_budget_is_fitted_under_the_ipc_wait() {
        let fit = |body: serde_json::Value| {
            fit_root_width_budget(params_payload(Some(Json(body))), 10_000)["params"]["budgetMs"]
                .clone()
        };
        assert_eq!(fit(json!({})), json!(null));
        assert_eq!(fit(json!({ "budgetMs": null })), json!(null));
        assert_eq!(fit(json!({ "budgetMs": 60_000 })), json!(9000));
        assert_eq!(fit(json!({ "budgetMs": 2_500 })), json!(2500));
        assert_eq!(fit(json!({ "budgetMs": -1 })), json!(-1));
        assert_eq!(fit(json!({ "budgetMs": "soon" })), json!("soon"));
    }

    /// Under an IPC wait too short for the page's 7 s default, an absent
    /// budget becomes the cap.
    #[test]
    fn an_absent_budget_becomes_the_cap_when_the_page_default_does_not_fit() {
        let fitted = fit_root_width_budget(params_payload(None), 5_000);
        assert_eq!(fitted["params"]["budgetMs"], json!(4000));
    }

    #[test]
    fn a_tiny_ipc_wait_still_leaves_a_positive_budget() {
        let fitted = fit_root_width_budget(params_payload(None), 500);
        assert_eq!(fitted["params"]["budgetMs"], json!(1));
    }

    /// One `const <name> = <integer literal>;` out of the pinned ui-bridge
    /// sibling's source, or `None` when the sibling is not checked out beside
    /// qontinui-runner. That skip is the same one
    /// `sdk_manifest_routes_are_exposed_by_runner` makes: CI checks the sibling
    /// out at the pin in `.github/sibling-pins.conf`.
    fn pinned_sdk_const(file: &str, name: &str) -> Option<u64> {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../ui-bridge/packages/ui-bridge/src")
            .join(file);
        let src = match std::fs::read_to_string(&path) {
            Ok(src) => src,
            Err(e) => {
                eprintln!("skip {name}: {} unreadable ({e})", path.display());
                return None;
            }
        };
        let pattern = format!(r"\bconst\s+{name}\s*=\s*([0-9_]+)\s*;");
        let re = regex::Regex::new(&pattern).expect("pattern compiles");
        let caps = re
            .captures(&src)
            .unwrap_or_else(|| panic!("{name} not found in {}", path.display()));
        Some(
            caps[1]
                .replace('_', "")
                .parse()
                .expect("an integer literal"),
        )
    }

    /// The two root-width figures this module copies from ui-bridge, which the
    /// package does not export, still match the pinned SDK.
    #[test]
    fn the_root_width_constants_match_the_pinned_sdk() {
        if let Some(ms) =
            pinned_sdk_const("core/root-width-lock.ts", "DEFAULT_ROOT_WIDTH_BUDGET_MS")
        {
            assert_eq!(ms, PAGE_DEFAULT_ROOT_WIDTH_BUDGET_MS);
        }
        if let Some(ms) = pinned_sdk_const("server/relay-handlers.ts", "ROOT_WIDTH_RELAY_MARGIN_MS")
        {
            assert_eq!(ms, ROOT_WIDTH_MARGIN_MS);
        }
    }
}

#[cfg(test)]
mod request_name_tests {
    //! A `design_*` request name the frontend does not know is answered with a
    //! 400, which `contract-smoke.ps1` accepts, so the names are compared here.
    use std::collections::BTreeSet;

    fn names(pattern: &str, src: &str) -> BTreeSet<String> {
        regex::Regex::new(pattern)
            .expect("pattern compiles")
            .captures_iter(src)
            .map(|c| c[1].to_string())
            .collect()
    }

    /// Every `design_*` request this module sends is a member of the frontend's
    /// event union and has a `case` in `useDesignEvents`.
    #[test]
    fn every_design_request_sent_is_one_the_frontend_handles() {
        let (sender, _) = include_str!("design.rs")
            .split_once("#[cfg(test)]")
            .expect("the test modules follow the handlers");
        // Every send names its request as a literal this scan can read (not a
        // constant or a `format!`); two handlers may send the same one.
        let sends = regex::Regex::new(r"ui_bridge_request_sync\(\s*&state")
            .expect("pattern compiles")
            .find_iter(sender)
            .count();
        let named = r#"ui_bridge_request_sync\(\s*&state,\s*"(design_[a-z_]+)""#;
        let readable = regex::Regex::new(named)
            .expect("pattern compiles")
            .find_iter(sender)
            .count();
        assert!(sends > 0, "no ui_bridge_request_sync call found");
        assert_eq!(readable, sends, "a send names no design_* literal");
        let sent = names(named, sender);
        for name in ["design_compare", "design_style_fingerprint"] {
            assert!(sent.contains(name), "{name} is not sent: {sent:?}");
        }

        let declared = names(
            r#"\|\s*"(design_[a-z_]+)""#,
            include_str!("../../../../src/hooks/ui-bridge-events/types.ts"),
        );
        let handled = names(
            r#"\bcase\s+"(design_[a-z_]+)"\s*:"#,
            include_str!("../../../../src/hooks/ui-bridge-events/useDesignEvents.ts"),
        );
        let undeclared: Vec<_> = sent.difference(&declared).collect();
        assert!(undeclared.is_empty(), "not in types.ts: {undeclared:?}");
        let unhandled: Vec<_> = sent.difference(&handled).collect();
        assert!(
            unhandled.is_empty(),
            "no case in useDesignEvents.ts: {unhandled:?}"
        );
    }
}

#[cfg(test)]
mod compare_body_limit_tests {
    use super::{limit_untrusted_vision_body, DESIGN_COMPARE_BODY_LIMIT};
    use crate::mcp::origin_guard::{OriginClass, RequesterPrincipal};
    use axum::{
        body::Body, extract::DefaultBodyLimit, http::StatusCode, response::Json, routing::post,
        Router,
    };
    use tower::ServiceExt;

    /// The status a JSON body of `len` bytes gets from a stand-in handler with
    /// the real handlers' body extractor, mounted as the four real routes are (the
    /// real handlers take an `ApiState` this crate's tests cannot build;
    /// `all_four_compare_routes_mount_the_body_limits` pins the mounts).
    async fn status_for(class: Option<OriginClass>, len: usize) -> StatusCode {
        let handler = |_: Option<Json<serde_json::Value>>| async { StatusCode::OK };
        let route = post(handler)
            .layer(DefaultBodyLimit::max(DESIGN_COMPARE_BODY_LIMIT))
            .layer(axum::middleware::from_fn(limit_untrusted_vision_body));
        let mut app: Router = Router::new().route("/compare", route);
        if let Some(class) = class {
            app = app.layer(axum::Extension(RequesterPrincipal {
                class,
                origin: None,
            }));
        }
        let body = format!("\"{}\"", "a".repeat(len - 2));
        assert_eq!(body.len(), len);
        let request = axum::http::Request::post("/compare")
            .header("content-type", "application/json")
            .header("content-length", len)
            .body(Body::from(body))
            .unwrap();
        app.oneshot(request).await.unwrap().status()
    }

    /// Two stored captures (up to 4 MiB) fit, which axum's 2 MiB default would
    /// refuse; a body past the raised limit does not.
    #[tokio::test]
    async fn a_trusted_requester_gets_the_raised_limit() {
        for class in [OriginClass::NonBrowser, OriginClass::FirstParty] {
            for len in [4 * 1024 * 1024, DESIGN_COMPARE_BODY_LIMIT] {
                assert_eq!(
                    status_for(Some(class), len).await,
                    StatusCode::OK,
                    "{class:?}, {len}"
                );
            }
            assert_eq!(
                status_for(Some(class), DESIGN_COMPARE_BODY_LIMIT + 1).await,
                StatusCode::PAYLOAD_TOO_LARGE,
                "{class:?}"
            );
        }
    }

    #[tokio::test]
    async fn any_other_requester_stays_at_the_untrusted_limit() {
        let limit = super::super::vision_routes::UNTRUSTED_VISION_BODY_LIMIT;
        for class in [
            None,
            Some(OriginClass::Foreign),
            Some(OriginClass::Extension),
            Some(OriginClass::Trusted),
        ] {
            assert_eq!(status_for(class, limit).await, StatusCode::OK, "{class:?}");
            assert_eq!(
                status_for(class, limit + 1).await,
                StatusCode::PAYLOAD_TOO_LARGE,
                "{class:?}"
            );
        }
    }

    /// The code of `src`'s `routes()`, comments and whitespace removed. (No
    /// string in either `routes()` holds a `//`.)
    fn routes_code(src: &str) -> String {
        let (_, rest) = src.split_once("\npub fn routes()").expect("routes()");
        let (body, _) = rest.split_once("\n}\n").expect("the end of routes()");
        body.lines()
            .filter_map(|line| line.split("//").next())
            .flat_map(str::split_whitespace)
            .collect()
    }

    /// All four routes raise the limit, under the untrusted one: without the
    /// first, a two-capture body is refused at axum's 2 MiB default. And no
    /// other route in either `routes()` raises it without the untrusted limit.
    #[test]
    fn all_four_compare_routes_mount_the_body_limits() {
        let raised = regex::Regex::new(
            r"\.layer\((?:\w+::)*DefaultBodyLimit::max\((?:\w+::)*DESIGN_COMPARE_BODY_LIMIT,?\),?\)",
        )
        .expect("pattern compiles");
        let guard = regex::Regex::new(
            r"\.layer\((?:\w+::)*from_fn\((?:\w+::)*limit_untrusted_vision_body,?\),?\)",
        )
        .expect("pattern compiles");
        for (src, prefix) in [
            (include_str!("design.rs"), "/ui-bridge/design"),
            (include_str!("../sdk_client.rs"), "/ui-bridge/sdk/design"),
        ] {
            let routes = routes_code(src);
            for path in ["compare", "style-fingerprint"] {
                let path = format!("{prefix}/{path}");
                let (_, rest) = routes
                    .split_once(&format!(".route(\"{path}\","))
                    .unwrap_or_else(|| panic!("{path} is not mounted"));
                let mount = rest.split(".route(").next().unwrap_or(rest);
                let at = |layer: &regex::Regex| {
                    layer
                        .find(mount)
                        .unwrap_or_else(|| panic!("{path}: no `{layer}` in {mount}"))
                        .start()
                };
                assert!(
                    at(&raised) < at(&guard),
                    "{path}: the untrusted limit wraps the raised one: {mount}"
                );
            }
            assert_eq!(
                routes.matches("DefaultBodyLimit::max(").count(),
                guard.find_iter(&routes).count(),
                "{prefix}: a route that raises the body limit needs the untrusted limit too"
            );
        }
    }
}

#[cfg(test)]
mod design_audit_envelope_tests {
    //! F2 — Regression tests for the two-tier envelope flattening on
    //! `POST /ui-bridge/ai/design-audit`. The handler can't be exercised
    //! end-to-end without a live frontend + Tauri runtime, so these tests
    //! lock down the centralized `wrap_ipc_result` helper that the handler
    //! delegates to (formerly a local `unwrap_inner_audit_error` helper —
    //! folded into `wrap_ipc_result` during the F2 sweep 2026-04-22).
    //!
    //! Same decision points as before: inner-failure → flat HTTP 400,
    //! healthy success → HTTP 200, missing/non-bool `success` field →
    //! treated as healthy.
    use crate::mcp::ui_bridge::request::wrap_ipc_result;
    use axum::http::StatusCode;
    use std::ops::Deref;

    #[test]
    fn inner_failure_with_explicit_error_is_unwrapped() {
        // The exact wire shape observed during manual testing 2026-04-25 when
        // posting to /ai/design-audit without first loading a style guide. The
        // runner no longer sends it (a guide-less audit now runs the
        // heuristics), but it is still the shape of an untyped inner failure.
        let data = serde_json::json!({
            "error": "No style guide provided or loaded. Load one with design_load_style_guide first, or pass a guide in the request.",
            "requestId": "req-123",
            "success": false,
            "timestamp": 1745552000000_i64,
            "type": "design_run_audit",
        });
        let (status, body) = wrap_ipc_result(Ok(data)).expect_err("inner failure must flatten");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let msg = body.deref().error.as_deref().unwrap_or_default();
        assert!(msg.contains("No style guide provided or loaded"));
        assert!(msg.contains("design_load_style_guide"));
    }

    #[test]
    fn inner_failure_without_error_falls_back_to_default() {
        // Defensive: success:false but no error field shouldn't drop the
        // failure signal — we still return HTTP 400 with a generic message.
        let data = serde_json::json!({"success": false});
        let (status, body) = wrap_ipc_result(Ok(data)).expect_err("must still flag failure as 400");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let msg = body.deref().error.as_deref().unwrap_or_default();
        assert_eq!(msg, "UI bridge call failed");
    }

    #[test]
    fn healthy_success_payload_returns_200() {
        // The audit-report happy path: success:true with results. The
        // handler must NOT convert this into an HTTP 400.
        let data = serde_json::json!({
            "success": true,
            "report": {
                "violations": [],
                "elementsChecked": 42,
            },
        });
        let resp = wrap_ipc_result(Ok(data)).expect("healthy success must return Ok");
        assert!(resp.deref().success);
    }

    #[test]
    fn payload_without_success_field_returns_200() {
        // Some IPC responses don't include `success` at all — those should
        // pass through to the success arm rather than be misclassified.
        let data = serde_json::json!({"report": {"violations": []}});
        let resp = wrap_ipc_result(Ok(data)).expect("absent success must return Ok");
        assert!(resp.deref().success);
    }

    #[test]
    fn success_field_with_non_bool_value_returns_200() {
        // Robustness: if `success` is a string or number, treat it as
        // "shape unknown, don't flag failure" rather than panicking.
        let data = serde_json::json!({"success": "true"});
        let resp = wrap_ipc_result(Ok(data)).expect("string success must return Ok");
        assert!(resp.deref().success);
        let data = serde_json::json!({"success": 1});
        let resp = wrap_ipc_result(Ok(data)).expect("numeric success must return Ok");
        assert!(resp.deref().success);
    }
}
