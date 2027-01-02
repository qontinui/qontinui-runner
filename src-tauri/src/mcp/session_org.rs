//! Loopback HTTP twins of the Session Manager organization store (plan
//! `2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search`,
//! Phase 2, D3): `GET /terminal/session-org` and `POST /terminal/session-org`.
//!
//! They exist so an agent, a script or the UI Bridge can read and change the
//! operator's session groups without the webview — e.g. an orchestrating
//! session filing its children under its plan's group. Both are thin shells
//! over the same [`SessionOrgStore`] the Tauri commands use
//! (`commands::session_org`), so every window refreshes on an HTTP write via
//! the store's change event.
//!
//! AUTH POSTURE: these sit on the existing loopback router under the existing
//! origin guard and widen no allow-set — reviewed NOT a door (they return no
//! secret, read no caller-named path, make no outbound request and drive no
//! process; `REVIEWED_NOT_DOOR` in `mcp/origin_guard/tests.rs`). A browser
//! origin other than the webview is therefore refused under `enforce`, and
//! NonBrowser callers reach them like every other route.
//!
//! Wire shapes:
//! - `GET` → `ApiResponse<SessionOrgSnapshot>`; `data.status` is `"unknown"`
//!   (with `reason` / `preservedAt`, `org: null`) when the file was unreadable.
//!   `?closed=<n>` asks for the newest `n` closed sessions instead of the few
//!   every answer carries.
//! - `POST` body `{"ops": [{"op": "createGroup", "title": "…", …}, …]}` →
//!   `ApiResponse<SessionOrgApplyResponse>` with one result per op. A refused
//!   op is a per-op `ok: false`, not an HTTP error; a 500 means the batch
//!   could not be persisted and NOTHING changed.

use std::sync::Arc;

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::Json,
};
use serde::Deserialize;
use tauri::Manager;

use crate::mcp::types::{ApiResponse, ApiState};
use crate::session::session_org_store::{
    SessionOrgApplyResponse, SessionOrgOp, SessionOrgSnapshot, SessionOrgStore,
};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

type HandlerError = (StatusCode, Json<ApiResponse<()>>);

/// `GET /terminal/session-org` query.
#[derive(Debug, Deserialize)]
pub struct ReadRequest {
    /// How many of the closed sessions to answer, the newest first.
    pub closed: Option<usize>,
}

/// `POST /terminal/session-org` body.
#[derive(Debug, Deserialize)]
pub struct ApplyRequest {
    pub ops: Vec<SessionOrgOp>,
}

/// An error body with its typed refusal beside the runner `code`, so these
/// routes answer no free-text error (`expect_ratchet.rs`).
fn typed_refusal(status: StatusCode, code: &str, message: String) -> HandlerError {
    let refusal = crate::mcp::refusal_envelope::refusal_for_envelope(
        code,
        status,
        Some(&message),
        None,
        None,
    );
    (
        status,
        Json(ApiResponse::error_with_refusal(message, code, refusal)),
    )
}

/// A 500 with the canonical `INTERNAL_ERROR` code.
fn internal_error(message: String) -> HandlerError {
    typed_refusal(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR", message)
}

/// The 503 for a runner whose store is not managed yet.
fn store_not_ready() -> HandlerError {
    typed_refusal(
        StatusCode::SERVICE_UNAVAILABLE,
        "SERVICE_UNAVAILABLE",
        "session org store is not initialized yet".to_string(),
    )
}

/// The managed store, or the 503 that says it is not up yet. `Box`ed only to
/// keep the handler `Result`s small.
fn store(state: &ApiState) -> Result<Arc<SessionOrgStore>, Box<HandlerError>> {
    state
        .app_handle
        .try_state::<Arc<SessionOrgStore>>()
        .map(|s| s.inner().clone())
        .ok_or_else(|| Box::new(store_not_ready()))
}

/// `GET /terminal/session-org`.
pub async fn get_session_org_handler(
    State(state): State<Arc<ApiState>>,
    Query(asked): Query<ReadRequest>,
) -> Result<Json<ApiResponse<SessionOrgSnapshot>>, HandlerError> {
    let store = store(&state).map_err(|e| *e)?;
    // `snapshot` takes the store's std mutex, which an apply holds through its
    // fsync — wait for it off the async workers, as the POST does.
    let snapshot = spawn_blocking_tracked(move || store.snapshot(asked.closed))
        .await
        .map_err(|e| internal_error(format!("session org read task failed: {e}")))?;
    Ok(Json(ApiResponse::success(snapshot)))
}

/// `POST /terminal/session-org`.
pub async fn apply_session_org_handler(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<ApplyRequest>,
) -> Result<Json<ApiResponse<SessionOrgApplyResponse>>, HandlerError> {
    let store = store(&state).map_err(|e| *e)?;
    // File I/O under a std mutex — keep it off the async workers.
    let result = spawn_blocking_tracked(move || store.apply(&body.ops))
        .await
        .map_err(|e| internal_error(format!("session org apply task failed: {e}")))?;
    result
        .map(|resp| Json(ApiResponse::success(resp)))
        .map_err(internal_error)
}

/// Create routes for this module.
pub fn routes() -> axum::Router<Arc<ApiState>> {
    use axum::routing::get;

    axum::Router::new().route(
        "/terminal/session-org",
        get(get_session_org_handler).post(apply_session_org_handler),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both error shapes these routes answer carry a runner `code` and the
    /// shared refusal, and keep the status and message they always had.
    #[test]
    fn errors_are_typed_refusals() {
        for ((status, Json(body)), want_status, want_code, want_message) in [
            (
                store_not_ready(),
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "session org store is not initialized yet",
            ),
            (
                internal_error("disk full".to_string()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "disk full",
            ),
        ] {
            assert_eq!(status, want_status);
            assert!(!body.success);
            assert_eq!(body.code.as_deref(), Some(want_code));
            assert_eq!(body.error.as_deref(), Some(want_message));
            assert!(body.refusal.is_some(), "{want_code} carries no refusal");
        }
    }
}
