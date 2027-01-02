//! Gated-flow UI Bridge family — identity introspection (P3) + the observe
//! tier for credential-adjacent commands (P2).
//!
//! Two routes, both self-contained in this submodule so the `mod.rs`
//! `manifest_matches_route_calls` drift test sees the `.route(` calls here and
//! matches them against [`route_entries`]:
//!
//! - `GET  /ui-bridge/session` — read-only identity facts (NO token material).
//!   Composed entirely from Rust-side auth accessors; no Tauri round-trip.
//! - `POST /ui-bridge/observe/{command}` — observe-only tier. Performs the SAME
//!   HTTP→Tauri round-trip as the invoke proxy, then returns ONLY the command's
//!   registered `observe_projection` of the result — never the raw payload.
//!   Orthogonal to the invoke allowlist: a command can be observe-allowed while
//!   invoke-denied (e.g. `github_list_repos`). See
//!   `crate::ui_bridge_invoke::{observe_projection_for, UI_BRIDGE_OBSERVE_COMMANDS}`.
//!
//! Both are runner-only (no SDK `UI_BRIDGE_ROUTES` analog), so they are
//! allow-listed in `runner_only_baseline` of
//! `sdk_manifest_routes_are_exposed_by_runner` in `mod.rs`.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Json;
use serde_json::Value;
use tracing::info;

use crate::mcp::types::{api_error, ApiResponse, ApiState};

/// Format an absolute unix-seconds timestamp as an RFC3339 string, or `None`
/// if it is out of range. Used to render bearer expiries without ever touching
/// the token itself.
fn unix_to_rfc3339(secs: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(secs, 0).map(|dt| dt.to_rfc3339())
}

/// `GET /ui-bridge/session`
///
/// Read-only identity introspection. Returns ONLY non-secret identity facts —
/// NEVER token material:
///
/// ```json
/// {
///   "signed_in": bool,
///   "tenant_id": string | null,
///   "cognito_client_id": string | null,
///   "bearer_kind": "access" | "id" | "device" | null,
///   "bearer_expires_at": string | null,
///   "api_base_url": string
/// }
/// ```
///
/// Field provenance:
/// - `signed_in` — `crate::commands::auth::current_auth_status().authenticated`
///   (authoritative local-session check + best-effort `users/me` enrichment).
/// - `tenant_id` — `crate::session::tenant_pin::resolve_tenant_pin().pinned()`
///   (a UUID read from `machine.json`; non-secret).
/// - `cognito_client_id` — the runner's fixed, non-secret Cognito app client id
///   (`qontinui_runner_lib::cognito::COGNITO_CLIENT_ID`), reported only when a
///   Cognito session is the active bearer source; `null` otherwise.
/// - `bearer_kind` — which bearer the runner presents: `"access"` when a
///   Cognito (oauth) session is present (the runner presents the Cognito ACCESS
///   token to the web backend — see `web_backend_user_bearer`), else
///   `"device"` when a valid coord device-JWT is present, else `null`. `"id"`
///   is a valid discriminant but is never selected: the Cognito id token is
///   stored but never used as a request bearer.
/// - `bearer_expires_at` — RFC3339 expiry of the selected bearer, derived from
///   stored expiries (`oauth_expires_at` / the device-JWT's unverified `exp`);
///   never exposes the token.
/// - `api_base_url` — `crate::api_config::get_api_base_url()`.
///
/// Presence checks read only expiry/refresh metadata and never a decrypted
/// token, and deliberately do NOT trigger a token refresh (no side effects).
pub async fn ui_bridge_session_handler(
    State(_state): State<Arc<ApiState>>,
) -> Json<ApiResponse<Value>> {
    info!("UI Bridge API: session (identity introspection)");

    let auth_manager = crate::auth::AuthManager::new();

    // signed_in — authoritative via current_auth_status. Any error (which the
    // command only returns on a transient validation failure) is treated as
    // not-signed-in for this read-only surface.
    let signed_in = match crate::commands::auth::current_auth_status().await {
        Ok(status) => status.authenticated,
        Err(_) => false,
    };

    // tenant_id — non-secret UUID from machine.json (or null).
    let tenant_id = crate::session::tenant_pin::resolve_tenant_pin()
        .pinned()
        .map(|t| t.to_string());

    // Credential presence — derived WITHOUT reading token material or
    // triggering a refresh. A non-empty stored oauth refresh token is the same
    // signal `refresh_cognito_bearer` keys on for "a Cognito session exists".
    let has_cognito_session = auth_manager
        .get_oauth_refresh_token()
        .map(|t| !t.trim().is_empty())
        .unwrap_or(false);
    let has_device_jwt = has_live_device_jwt(&auth_manager);

    let bearer_kind: Option<&str> = if has_cognito_session {
        Some("access")
    } else if has_device_jwt {
        Some("device")
    } else {
        None
    };

    let bearer_expires_at = match bearer_kind {
        Some("access") => auth_manager
            .get_oauth_expires_at()
            .and_then(unix_to_rfc3339),
        Some("device") => auth_manager.access_token_exp().and_then(unix_to_rfc3339),
        _ => None,
    };

    // The client id is a compile-time constant identifier, not a credential.
    // Reported only when a Cognito session is the active bearer source.
    let cognito_client_id = if has_cognito_session {
        Some(qontinui_runner_lib::cognito::COGNITO_CLIENT_ID)
    } else {
        None
    };

    let api_base_url = crate::api_config::get_api_base_url();

    Json(ApiResponse::success(serde_json::json!({
        "signed_in": signed_in,
        "tenant_id": tenant_id,
        "cognito_client_id": cognito_client_id,
        "bearer_kind": bearer_kind,
        "bearer_expires_at": bearer_expires_at,
        "api_base_url": api_base_url,
    })))
}

/// `POST /ui-bridge/observe/{command}`
///
/// Observe-only tier for credential-adjacent commands. The gate is orthogonal
/// to the invoke allowlist: this is allowed iff the command has a registered
/// `observe_projection` (see `crate::ui_bridge_invoke::observe_projection_for`)
/// — it does NOT consult `is_allowlisted`, and it never widens the invoke
/// surface (`github_list_repos` stays invoke-denied).
///
/// Performs the SAME HTTP→Tauri round-trip as
/// `ui_bridge_invoke_handler`, then applies the command's projection to the raw
/// result and returns ONLY the projection in the `ApiResponse::success`
/// envelope. On invoke error, returns the same error envelope the invoke
/// handler returns (the raw payload is never leaked).
///
/// The body follows the invoke route's rule
/// (`InvokeRequestBody::resolve_args`): a top-level key other than `args` is
/// a 400 naming it, never silently dropped.
pub async fn ui_bridge_observe_handler(
    State(state): State<Arc<ApiState>>,
    Path(command): Path<String>,
    Query(q): Query<crate::mcp::ui_bridge_invoke_handlers::InvokeTimeoutQuery>,
    Json(body): Json<crate::mcp::ui_bridge_invoke_handlers::InvokeRequestBody>,
) -> Result<Json<ApiResponse<Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    // Observe-tier gate — orthogonal to `is_allowlisted`.
    let Some(projection) = crate::ui_bridge_invoke::observe_projection_for(&command) else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(api_error(format!(
                "command '{}' is not observe-allowed — no observe projection is registered for it",
                command
            ))),
        ));
    };

    let timeout_ms = q
        .timeout_ms
        .unwrap_or(crate::mcp::ui_bridge_invoke_handlers::DEFAULT_INVOKE_TIMEOUT_MS);

    // P5 — snapshot the trace sequence BEFORE the round-trip so we only collect
    // outbound calls this invocation caused (there is no request id threaded
    // across the IPC boundary to correlate on).
    let trace_seq = crate::outbound_trace::current_seq();

    // Same body rule as invoke: a stray top-level key is resolved or refused,
    // never dropped.
    let args = body.resolve_args(&command)?;

    // Same round-trip as invoke; error envelope is returned verbatim (`?`).
    let raw = crate::mcp::ui_bridge_invoke_handlers::perform_invoke_round_trip(
        &state, &command, &args, timeout_ms,
    )
    .await?;

    // Return ONLY the projection — the raw command payload never leaves here.
    let mut observed = projection(&raw);

    // P5 — append the redacted outbound trace, opt-in per command. Additive:
    // the projection's own keys are unchanged, so the P2 contract still holds.
    if crate::ui_bridge_invoke::traces_outbound(&command) {
        let traces = crate::outbound_trace::drain_since(&command, trace_seq);
        if let Some(obj) = observed.as_object_mut() {
            obj.insert(
                "outbound_trace".to_string(),
                serde_json::to_value(&traces).unwrap_or(Value::Null),
            );
        }
    }

    Ok(Json(ApiResponse::success(observed)))
}

/// Capability flag gating [`ui_bridge_view_open_handler`] (P1).
///
/// **Off by default.** `POST /ui-bridge/control/view/open` can drive the app
/// into arbitrary named states, so a released operator build must not expose it
/// as a live footgun — an agent "just looking at the setup wizard" must not be
/// able to surprise an operator by re-opening it.
///
/// The plan originally specified an auth gate ("the same `UI_BRIDGE_REQUIRE_AUTH`
/// bearer the authed-web relay already enforces"), but that flag gates the
/// **qontinui-web relay**, not the runner: the runner's own UI Bridge server
/// binds `127.0.0.1` and has no auth layer at all. So a capability flag is the
/// real control here, chosen by the operator (2026-07-13). View *discovery*
/// (`GET /ui-bridge/views`, P4) is read-only and stays ungated.
const VIEW_CONTROL_FLAG: &str = "QONTINUI_UI_BRIDGE_VIEW_CONTROL";

/// Whether view control is enabled for this process. Read per-request (not
/// cached) so an operator can flip it without a restart.
fn view_control_enabled() -> bool {
    std::env::var(VIEW_CONTROL_FLAG)
        .map(|v| v == "1")
        .unwrap_or(false)
}

/// `GET /ui-bridge/views`
///
/// Enumerate the frontend's registered openable views (P4) — the map of
/// gated/openable flows an agent would otherwise have to learn by grepping TSX.
/// Read-only, so it is NOT behind the capability flag: knowing a view *exists*
/// is inert; opening it is the privileged act.
///
/// IPC-bridge route: the registry lives in React (`src/lib/openable-views.ts`),
/// so this funnels through `ui_bridge_request_sync`.
///
/// The response also advertises whether the *opening* half is enabled
/// (`viewControlEnabled` + the flag name + the exact instruction). Without it a
/// driver learned the requirement only by taking a 403 from
/// `POST /control/view/open` — the designed escape hatch was off by default AND
/// undiscoverable, so nothing pointed at either the route or the flag.
pub async fn ui_bridge_views_handler(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("UI Bridge API: views (openable-view discovery)");

    let result = crate::mcp::ui_bridge::request::ui_bridge_request_sync(
        &state,
        "list_openable_views",
        serde_json::json!({}),
    )
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("failed to list openable views: {}", e))),
        )
    })?;

    Ok(Json(ApiResponse::success(with_view_control_capability(
        result,
    ))))
}

/// Fold the view-control capability advertisement into a `GET /ui-bridge/views`
/// payload, preserving whatever shape the React side answered with.
///
/// Pure (apart from the env read inside `view_control_enabled`) so the shape is
/// unit-testable without a running bridge.
fn with_view_control_capability(views: Value) -> Value {
    let enabled = view_control_enabled();
    let capability = serde_json::json!({
        "viewControlEnabled": enabled,
        "viewControlFlag": VIEW_CONTROL_FLAG,
        "viewControlInstruction": if enabled {
            format!(
                "POST /ui-bridge/control/view/open is ENABLED ({}=1). Body: {{\"name\": \"<view>\"}}.",
                VIEW_CONTROL_FLAG
            )
        } else {
            format!(
                "POST /ui-bridge/control/view/open is DISABLED and will 403. \
                 Set {}=1 in the runner's environment to enable it (for a supervisor \
                 temp runner: spawn with extra_env: {{\"{}\": \"1\"}}). This discovery \
                 route works regardless.",
                VIEW_CONTROL_FLAG, VIEW_CONTROL_FLAG
            )
        },
    });
    let capability_obj = capability.as_object().cloned().unwrap_or_default();

    match views {
        // Usual shape: an object of view metadata — merge the capability keys
        // in beside it.
        Value::Object(mut m) => {
            m.extend(capability_obj);
            Value::Object(m)
        }
        // A bare array of views — wrap it rather than lose it.
        other => {
            let mut m = capability_obj;
            m.insert("views".to_string(), other);
            Value::Object(m)
        }
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/control/view/open` opens an app-registered view: a `navigation` edge
/// (`push`, `view:<name>`).
pub async fn ui_bridge_view_open_handler(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<ViewOpenRequest>,
) -> Result<Json<ApiResponse<Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let action = crate::journey::cursor::ActionSpec::navigation(
        &format!("view:{}", body.name),
        qontinui_types::journey::NavigationTriggerKind::Push,
    );
    let result = ui_bridge_view_open_handler_dispatch(State(Arc::clone(&state)), Json(body)).await;
    crate::journey::capture::record_control_result(&state, &result, action);
    result
}

/// `POST /ui-bridge/control/view/open` — body `{ "name": "setup-wizard" }`
///
/// Drive the app into a named, state-gated view (P1). The runner has no router,
/// so views that mount on component state (the setup wizard, and the GitHub
/// clone picker inside it) are otherwise unreachable by the bridge.
///
/// **Gated by [`VIEW_CONTROL_FLAG`], off by default** — returns 403 otherwise.
/// Registered openers are non-destructive by contract: they flip in-memory view
/// state and never clear persisted data (opening the setup wizard must not reset
/// `setup_completed`). See `src/lib/openable-views.ts`.
///
/// IPC-bridge route: the opener registry lives in React, so this funnels through
/// `ui_bridge_request_sync`.
async fn ui_bridge_view_open_handler_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<ViewOpenRequest>,
) -> Result<Json<ApiResponse<Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    if !view_control_enabled() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(api_error(format!(
                "view control is disabled. Set {}=1 to enable \
                 POST /ui-bridge/control/view/open (off by default so released \
                 builds don't expose it). GET /ui-bridge/views works regardless.",
                VIEW_CONTROL_FLAG
            ))),
        ));
    }

    if body.name.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(api_error("`name` is required".to_string())),
        ));
    }

    info!(view = %body.name, "UI Bridge API: view/open");

    let result = crate::mcp::ui_bridge::request::ui_bridge_request_sync(
        &state,
        "open_view",
        serde_json::json!({ "name": body.name }),
    )
    .await
    .map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(api_error(format!("failed to open view: {}", e))),
        )
    })?;

    Ok(Json(ApiResponse::success(result)))
}

/// Body of `POST /ui-bridge/control/view/open`.
#[derive(Debug, serde::Deserialize)]
pub struct ViewOpenRequest {
    /// Registered view name, e.g. `"setup-wizard"`.
    pub name: String,
}

/// Gated-flow routes.
pub fn routes() -> axum::Router<Arc<ApiState>> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/ui-bridge/session", get(ui_bridge_session_handler))
        .route(
            "/ui-bridge/observe/{command}",
            post(ui_bridge_observe_handler),
        )
        .route("/ui-bridge/views", get(ui_bridge_views_handler))
        .route(
            "/ui-bridge/control/view/open",
            post(ui_bridge_view_open_handler),
        )
}

/// Static (method, path) tuples mirroring [`routes`]. Concatenated into
/// `route_manifest()` in `mod.rs`.
pub fn route_entries() -> &'static [(&'static str, &'static str)] {
    &[
        ("GET", "/ui-bridge/session"),
        ("POST", "/ui-bridge/observe/{command}"),
        ("GET", "/ui-bridge/views"),
        ("POST", "/ui-bridge/control/view/open"),
    ]
}

/// A valid (UNEXPIRED) coord device JWT sits in the access_token slot. Keyed on
/// actual expiry ([`crate::auth::AuthManager::device_jwt_is_live`]), not on the
/// refresher's TTL/2 refresh threshold: a JWT inside its refresh window still
/// authenticates, and during a coord outage that window lasts two hours.
fn has_live_device_jwt(auth_manager: &crate::auth::AuthManager) -> bool {
    matches!(auth_manager.device_jwt_is_live(), Ok(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_jwt_inside_its_refresh_window_still_counts() {
        use base64::Engine as _;
        let enc = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        let jwt = |exp: i64| {
            format!(
                "{}.{}.sig",
                enc(br#"{"alg":"none"}"#),
                enc(format!(r#"{{"exp":{exp}}}"#).as_bytes())
            )
        };
        let dir = crate::test_env::process_scratch_dir("qontinui_test_gated_flow_jwt");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("gated.enc");
        let _ = std::fs::remove_file(&path);
        let storage = crate::secure_storage::SecureStorage::with_path(path).expect("storage");
        let auth = crate::auth::AuthManager::with_storage_no_keychain(storage);
        let now = chrono::Utc::now().timestamp();
        assert!(!has_live_device_jwt(&auth), "absent");
        auth.store_tokens(&jwt(now + 100 * 60), "").unwrap();
        assert!(has_live_device_jwt(&auth), "inside the refresh window");
        auth.store_tokens(&jwt(now - 120), "").unwrap();
        assert!(!has_live_device_jwt(&auth), "expired");
    }

    use crate::test_env::env_lock;

    #[test]
    fn route_entries_match_route_count() {
        // Keep in lockstep with the `.route(` calls in `routes()`.
        assert_eq!(route_entries().len(), 4);
        for (method, path) in route_entries() {
            assert!(path.starts_with("/ui-bridge/"));
            assert!(matches!(*method, "GET" | "POST"));
        }
    }

    #[test]
    fn view_control_is_disabled_unless_flag_is_exactly_1() {
        let _env_lock = env_lock();
        // P1's capability gate. Default (unset) MUST be disabled — a released
        // operator build must not expose the view-open footgun.
        std::env::remove_var(VIEW_CONTROL_FLAG);
        assert!(!view_control_enabled(), "must be off when unset");

        for off in ["", "0", "true", "yes", "2"] {
            std::env::set_var(VIEW_CONTROL_FLAG, off);
            assert!(
                !view_control_enabled(),
                "must be off for {off:?} — only an exact \"1\" enables it"
            );
        }

        std::env::set_var(VIEW_CONTROL_FLAG, "1");
        assert!(view_control_enabled(), "explicit opt-in enables it");

        std::env::remove_var(VIEW_CONTROL_FLAG);
    }

    // R9: the views payload must TELL a driver that the opening half exists
    // and how to enable it, instead of leaving them to discover the
    // requirement by taking a 403 from view/open.
    #[test]
    fn views_payload_advertises_the_view_control_capability() {
        let _env_lock = env_lock();

        std::env::remove_var(VIEW_CONTROL_FLAG);
        let disabled = with_view_control_capability(serde_json::json!({ "views": [] }));
        assert_eq!(disabled["viewControlEnabled"], serde_json::json!(false));
        assert_eq!(
            disabled["viewControlFlag"],
            serde_json::json!(VIEW_CONTROL_FLAG)
        );
        let instruction = disabled["viewControlInstruction"].as_str().unwrap();
        assert!(instruction.contains(VIEW_CONTROL_FLAG));
        assert!(instruction.contains("403"));
        // The views themselves survive the merge.
        assert!(disabled.get("views").is_some());

        std::env::set_var(VIEW_CONTROL_FLAG, "1");
        let enabled = with_view_control_capability(serde_json::json!({ "views": [] }));
        assert_eq!(enabled["viewControlEnabled"], serde_json::json!(true));

        std::env::remove_var(VIEW_CONTROL_FLAG);
    }

    #[test]
    fn views_payload_wraps_a_bare_array_without_losing_it() {
        let _env_lock = env_lock();
        std::env::remove_var(VIEW_CONTROL_FLAG);
        let wrapped = with_view_control_capability(serde_json::json!([{ "name": "setup-wizard" }]));
        assert_eq!(wrapped["viewControlEnabled"], serde_json::json!(false));
        assert_eq!(
            wrapped["views"][0]["name"],
            serde_json::json!("setup-wizard")
        );
    }

    #[test]
    fn unix_to_rfc3339_formats_and_rejects_out_of_range() {
        // 2021-01-01T00:00:00Z
        let s = unix_to_rfc3339(1_609_459_200).expect("in-range timestamp formats");
        assert!(s.starts_with("2021-01-01T00:00:00"));
        // i64::MAX seconds is out of chrono's representable range → None.
        assert!(unix_to_rfc3339(i64::MAX).is_none());
    }

    #[test]
    fn observe_gate_uses_projection_registry_not_invoke_allowlist() {
        // github_list_repos is observe-allowed (Some projection) and
        // invoke-denied (not in the invoke allowlist) — the observe handler
        // gates on the former.
        assert!(crate::ui_bridge_invoke::observe_projection_for("github_list_repos").is_some());
        assert!(!crate::ui_bridge_invoke::is_allowlisted(
            "github_list_repos"
        ));
    }
}
