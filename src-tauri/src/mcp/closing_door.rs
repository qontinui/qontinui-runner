//! The doors of the closer of finished sessions ([`crate::session::closing`],
//! plan `2026-12-23-finished-sessions-close-themselves`).
//!
//! - `GET /sessions/closing`: the finished sessions that are still open, what
//!   holds each of them, and whether this computer closes them by itself.
//! - `POST /terminals/{id}/graceful-exit`: judge one tab now and close it when
//!   nothing holds it. The same nine rows as on the closer's own pass; it
//!   changes when a tab is judged, never whether it qualifies. With
//!   `{"anyway": true}` it is a person's order: the tab ends, whatever holds it
//!   ([`crate::session::closing::anyway`]). `claudeSessionId` and `finishedAt`
//!   beside it say which session the person saw there, and when it had finished.
//!   Another one, or one that has worked again since, is not ended
//!   (`session_changed`).
//! - `POST /sessions/closing/unpause`: closing by itself goes on after a close
//!   that ended something, once a finding names the cause. A person's order to let
//!   it go on without one is a command of the window
//!   ([`crate::commands::closing_pause`]).
//! - `GET /sessions/{id}/finish-check`: what a session still has open, and what
//!   it would be answered if it reported finished now. Changes nothing.
//!
//! All of them are in [`crate::mcp::origin_guard::CREDENTIAL_DOORS`]: a page
//! from the web neither reads what sessions work on nor ends one.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use tauri::Manager;
use uuid::Uuid;

use crate::mcp::types::{api_error, ApiResponse, ApiState};
use crate::session::closing::anyway::AsSeen;
use crate::session::closing::finish_check::{check, FinishCheck, NotChecked};
use crate::session::closing::on_request::{close_anyway, close_now, CloseNowReply, CloseNowResult};
use crate::session::closing::pause::Pause;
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

/// `POST /sessions/closing/unpause` with `{"finding_id": "<uuid>"}`. The finding
/// may speak of one close only, so the answer names all that had paused it.
async fn unpause(body: Option<Json<Unpause>>) -> Result<Json<ApiResponse<Value>>, HandlerError> {
    let finding = body
        .and_then(|Json(body)| finding_of(&body))
        .ok_or_else(|| refuse(StatusCode::BAD_REQUEST, "finding_id_required"))?;
    let was = pause::end(finding).await;
    Ok(Json(ApiResponse::success(unpaused(was.as_ref()))))
}

fn unpaused(was: Option<&Pause>) -> Value {
    json!({
        "paused": false,
        "wasPaused": was.is_some(),
        "falseCloses": was.map(|pause| pause.closes.as_slice()).unwrap_or_default(),
        "memoryUnreadable": was.is_some_and(|pause| pause.memory_unreadable),
    })
}

fn finding_of(body: &Unpause) -> Option<Uuid> {
    Uuid::parse_str(body.finding_id.as_deref()?.trim()).ok()
}

/// What is asked about a tab. Nothing said: judge it.
#[derive(Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CloseTab {
    /// A person's order to end it, whatever holds it.
    anyway: bool,
    /// Which session they saw in it, and when that had finished. A command says
    /// neither.
    claude_session_id: Option<String>,
    finished_at: Option<i64>,
}

/// A body that cannot be read is refused: it may have been an order, and judging
/// the tab instead would answer something nobody asked.
#[allow(clippy::result_large_err)] // as in `has_tab`
fn asked(body: &[u8]) -> Result<CloseTab, HandlerError> {
    if body.trim_ascii().is_empty() {
        return Ok(CloseTab::default());
    }
    serde_json::from_slice(body)
        .map_err(|e| refuse(StatusCode::BAD_REQUEST, format!("unreadable body: {e}")))
}

/// `POST /terminals/{id}/graceful-exit`, with no body, `{}` or `{"anyway": true}`:
/// `200` with what came of it, `404` for a tab this runner does not have, `409`
/// when another close stood in the way, so that nothing was done.
async fn close_tab(
    State(state): State<Arc<ApiState>>,
    Path(terminal_id): Path<String>,
    body: Bytes,
) -> Result<Json<ApiResponse<CloseNowReply>>, HandlerError> {
    let CloseTab {
        anyway,
        claude_session_id,
        finished_at,
    } = asked(&body)?;
    let manager = state
        .app_handle
        .try_state::<Arc<TerminalManager>>()
        .map(|s| s.inner().clone());
    has_tab(manager.as_deref(), &terminal_id)?;
    // In a task of its own: a caller that hangs up drops this future, and a
    // close given up after `/exit` was typed would be recorded nowhere.
    let app = state.app_handle.clone();
    let closing = async move {
        if anyway {
            let as_seen = AsSeen {
                claude_session_id,
                finished_at,
            };
            close_anyway(&app, &terminal_id, as_seen).await
        } else {
            close_now(&app, &terminal_id).await
        }
    };
    let reply = tauri::async_runtime::spawn(closing).await.map_err(|e| {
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
            "another close is under way on this runner; nothing was judged and nothing was closed",
        ));
    }
    Ok(Json(ApiResponse::success(reply)))
}

pub fn routes() -> axum::Router<Arc<ApiState>> {
    axum::Router::new()
        .route("/sessions/closing", get(closing))
        .route("/sessions/closing/unpause", post(unpause))
        .route("/sessions/{id}/finish-check", get(finish_check))
        .route("/terminals/{id}/graceful-exit", post(close_tab))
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
    fn only_a_body_that_says_so_is_an_order() {
        let anyway = |body: &str| asked(body.as_bytes()).ok().map(|asked| asked.anyway);
        for judge in [
            "",
            " \n",
            "{}",
            r#"{"anyway": false}"#,
            r#"{"anyone": true}"#,
        ] {
            assert_eq!(anyway(judge), Some(false), "{judge:?}");
        }
        assert_eq!(anyway(r#"{"anyway": true}"#), Some(true));
        let whole = r#"{"anyway": true, "claudeSessionId": "s", "finishedAt": 5}"#;
        let whole = asked(whole.as_bytes()).ok().unwrap();
        assert_eq!(whole.claude_session_id.as_deref(), Some("s"));
        assert_eq!(whole.finished_at, Some(5));
        for neither in [
            "{",
            "null",
            "true",
            r#"{"anyway": "true"}"#,
            r#"{"anyway": 1}"#,
            r#"{"anyway": true, "finishedAt": "yesterday"}"#,
        ] {
            assert_eq!(anyway(neither), None, "{neither:?}");
        }
        let (status, _) = asked(b"{").unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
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

    #[test]
    fn the_end_of_a_pause_names_every_close_that_made_it() {
        let named = json!([
            {"claudeSessionId": "s", "reasons": ["dialog_open"]},
            {"claudeSessionId": "t", "reasons": ["dialog_open"]},
        ]);
        let pause = json!({"since": 7, "closes": named, "memoryUnreadable": true});
        let pause: Pause = serde_json::from_value(pause).unwrap();
        assert_eq!(
            unpaused(Some(&pause)),
            json!({"paused": false, "wasPaused": true, "falseCloses": named, "memoryUnreadable": true})
        );
        assert_eq!(
            unpaused(None),
            json!({"paused": false, "wasPaused": false, "falseCloses": [], "memoryUnreadable": false})
        );
    }
}
