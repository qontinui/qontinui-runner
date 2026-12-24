//! The doors of the closer of finished sessions ([`crate::session::closing`],
//! plan `2026-12-23-finished-sessions-close-themselves`).
//!
//! - `GET /sessions/closing`: the finished sessions that are still open, what
//!   holds each of them, and whether this computer closes them by itself.
//! - `POST /terminals/{id}/graceful-exit`: judge one tab now and close it when
//!   nothing holds it. The same nine rows as on the closer's own pass; it
//!   changes when a tab is judged, never whether it qualifies.
//! - `POST /sessions/closing/unpause`: closing by itself goes on after a close
//!   that ended something, once a finding names the cause.
//! - `GET /sessions/{id}/finish-check`: what a session still has open, and what
//!   it would be answered if it reported finished now. Changes nothing.
//!
//! All of them are in [`crate::mcp::origin_guard::CREDENTIAL_DOORS`]: a page
//! from the web neither reads what sessions work on nor ends one.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use tauri::Manager;
use uuid::Uuid;

use crate::mcp::types::{api_error, ApiResponse, ApiState};
use crate::session::closing::finish_check::{check, FinishCheck, NotChecked};
use crate::session::closing::on_request::{
    close_now, CloseNowReply, CloseNowResult, WAIT_FOR_THE_PASS,
};
use crate::session::closing::{overview, pause, view::Overview};
use crate::terminal::TerminalManager;

type HandlerError = (StatusCode, Json<ApiResponse<()>>);

fn refuse(status: StatusCode, why: impl Into<String>) -> HandlerError {
    (status, Json(api_error(why)))
}

fn still_starting() -> HandlerError {
    refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        "the runner is still starting, or its sessions could not be read",
    )
}

/// `GET /sessions/closing`. `503` while the runner is still starting.
async fn closing(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<Overview>>, HandlerError> {
    match overview(&state.app_handle).await {
        Some(overview) => Ok(Json(ApiResponse::success(overview))),
        None => Err(still_starting()),
    }
}

/// `GET /sessions/{id}/finish-check`, by Claude session id. `404 not_hosted` for
/// a session this runner has no tab of.
async fn finish_check(
    State(state): State<Arc<ApiState>>,
    Path(session): Path<String>,
) -> Result<Json<ApiResponse<FinishCheck>>, HandlerError> {
    match check(&state.app_handle, &session).await {
        Ok(found) => Ok(Json(ApiResponse::success(found))),
        Err(NotChecked::Starting) => Err(still_starting()),
        Err(NotChecked::NotHosted) => Err(refuse(StatusCode::NOT_FOUND, "not_hosted")),
    }
}

#[derive(Debug, Default, Deserialize)]
struct Unpause {
    finding_id: Option<String>,
}

/// `POST /sessions/closing/unpause` with `{"finding_id": "<uuid>"}`.
async fn unpause(body: Option<Json<Unpause>>) -> Result<Json<ApiResponse<Value>>, HandlerError> {
    let finding = body
        .and_then(|Json(body)| finding_of(&body))
        .ok_or_else(|| refuse(StatusCode::BAD_REQUEST, "finding_id_required"))?;
    let was_paused = pause::end(finding).await;
    Ok(Json(ApiResponse::success(json!({
        "paused": false,
        "wasPaused": was_paused,
    }))))
}

fn finding_of(body: &Unpause) -> Option<Uuid> {
    Uuid::parse_str(body.finding_id.as_deref()?.trim()).ok()
}

/// `POST /terminals/{id}/graceful-exit`: `200` with what came of it, `404` for
/// a tab this runner does not have, `409` when another pass was under way all
/// the time, so that nothing was judged.
async fn graceful_exit(
    State(state): State<Arc<ApiState>>,
    Path(terminal_id): Path<String>,
) -> Result<Json<ApiResponse<CloseNowReply>>, HandlerError> {
    let manager = state
        .app_handle
        .try_state::<Arc<TerminalManager>>()
        .map(|s| s.inner().clone());
    has_tab(manager.as_deref(), &terminal_id)?;
    // In a task of its own: a caller that hangs up drops this future, and a
    // close given up after `/exit` was typed would be recorded nowhere.
    let app = state.app_handle.clone();
    let reply = tauri::async_runtime::spawn(async move { close_now(&app, &terminal_id).await })
        .await
        .map_err(|e| {
            refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("the close failed: {e}"),
            )
        })?;
    answer(reply)
}

#[allow(clippy::result_large_err)] // the crate's shared handler-error tuple, as in mcp/terminals.rs
fn has_tab(manager: Option<&TerminalManager>, terminal_id: &str) -> Result<(), HandlerError> {
    let manager = manager.ok_or_else(|| {
        refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "TerminalManager is not available",
        )
    })?;
    match manager.get(terminal_id) {
        Some(_) => Ok(()),
        None => Err(refuse(
            StatusCode::NOT_FOUND,
            format!("no terminal {terminal_id} on this runner"),
        )),
    }
}

#[allow(clippy::result_large_err)] // as in `has_tab`
fn answer(reply: CloseNowReply) -> Result<Json<ApiResponse<CloseNowReply>>, HandlerError> {
    if reply.result == CloseNowResult::Busy {
        return Err(refuse(
            StatusCode::CONFLICT,
            format!(
                "another pass over the finished sessions was under way for {} s; nothing was \
                 judged",
                WAIT_FOR_THE_PASS.as_secs()
            ),
        ));
    }
    Ok(Json(ApiResponse::success(reply)))
}

pub fn routes() -> axum::Router<Arc<ApiState>> {
    axum::Router::new()
        .route("/sessions/closing", get(closing))
        .route("/sessions/closing/unpause", post(unpause))
        .route("/sessions/{id}/finish-check", get(finish_check))
        .route("/terminals/{id}/graceful-exit", post(graceful_exit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tab_is_judged_only_where_it_is() {
        let (status, _) = has_tab(None, "t1").unwrap_err();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        let manager = TerminalManager::new();
        let (status, Json(body)) = has_tab(Some(&manager), "t1").unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body.error.as_deref(), Some("no terminal t1 on this runner"));

        let tab = crate::terminal::session::tests::make_test_session_with_id("t1");
        manager.insert_for_test("t1", Arc::new(tab));
        assert!(has_tab(Some(&manager), "t1").is_ok());
    }

    #[test]
    fn busy_is_a_conflict_and_every_other_result_is_an_answer() {
        let reply = |result| CloseNowReply::bare("t1", result, None);
        let (status, Json(body)) = answer(reply(CloseNowResult::Busy)).err().unwrap();
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body.error.unwrap().contains("nothing was judged"));
        for result in [
            CloseNowResult::Closed,
            CloseNowResult::NotClosed,
            CloseNowResult::NotACandidate,
            CloseNowResult::Skipped,
        ] {
            let Json(body) = answer(reply(result)).ok().unwrap();
            assert_eq!(body.data.map(|reply| reply.result), Some(result));
        }
    }

    #[test]
    fn a_pause_ends_only_with_a_finding() {
        let given = |id: &str| Unpause {
            finding_id: Some(id.into()),
        };
        let finding = Uuid::from_u128(9);
        assert_eq!(finding_of(&given(&finding.to_string())), Some(finding));
        assert_eq!(finding_of(&given("because")), None);
        assert_eq!(finding_of(&Unpause::default()), None);
    }
}
