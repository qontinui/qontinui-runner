//! `POST /terminals/{id}/graceful-exit` — the production graceful-exit door
//! (plan
//! `2026-10-01-overlord-session-supervisor-classifies-stops-and-absorbs-avoidable-escalations`
//! Phase 6, runner half).
//!
//! # What it is
//!
//! An on-demand pass of the runner's ONE closer, not a second one. It runs the
//! wind-down executor's `finished_close` arm over the one pane the path names,
//! now, instead of waiting for the arm's next census
//! ([`crate::session::wind_down_executor::close_one_now`]). Every close
//! condition is read at the close exactly as on the tick: coord-finished, idle
//! for the FULL grace, custody clean, obligations watched, and the close guard,
//! whose `Close` is the only way a close authority is minted. So the door
//! changes when a pane is judged, never whether it qualifies (served policy
//! `finished-criteria` `the-product-closes-only-a-finished-custody-clean-session`:
//! capacity may hurry a qualifying close, never create one). A pane the tick
//! would not close, the door does not close, and `/exit` is typed only at an
//! empty prompt, by the same `graceful_exit` primitive.
//!
//! The debug door (`POST /__debug/terminals/{id}/graceful-exit`) is a different
//! thing: it presents no close authority, so it is refused on a live `claude`.
//! What becomes of it is plan `2026-10-28-one-session-lifecycle-authority`'s
//! Phase 93 to decide; this door neither replaces nor widens it.
//!
//! # What it answers
//!
//! `200` with [`CloseNowReply`]: `result` is `closed`, `not_closed` (with the
//! custody, obligations, guard or exit answer that stopped it),
//! `not_a_candidate`, `skipped` (with the reason) or `no_census`. `404` for a
//! pane this runner does not hold, `409` while a wind-down pass (the tick or
//! another request) holds the close pass past [`CLOSE_NOW_LOCK_WAIT`], in which
//! case nothing was judged, `503` with no pane manager, and `500` when the
//! pass's own task fails (it panicked or was cancelled).
//!
//! The pass runs in a task of its own, so a caller that hangs up does not
//! cancel it: a close it has started runs to its end and records its outcome
//! as on the tick.
//!
//! # Posture
//!
//! A door: it can end an agent session. `/terminals/*` is already a
//! credential door ([`crate::mcp::origin_guard::CREDENTIAL_DOORS`]), so no
//! browser origin but the runner's own webview reaches it, and it is not on the
//! relay allowlist, so the `http_request` relay arm refuses it.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use tauri::Manager;

use crate::mcp::types::{api_error, ApiResponse, ApiState};
use crate::session::wind_down_executor::{
    close_one_now, CloseNowReply, CloseNowResult, CLOSE_NOW_LOCK_WAIT,
};
use crate::terminal::TerminalManager;

type HandlerError = (StatusCode, Json<ApiResponse<()>>);

/// `POST /terminals/{id}/graceful-exit` — see the module docs.
pub async fn finished_close_graceful_exit_handler(
    State(state): State<Arc<ApiState>>,
    Path(terminal_id): Path<String>,
) -> Result<Json<ApiResponse<CloseNowReply>>, HandlerError> {
    let manager = state
        .app_handle
        .try_state::<Arc<TerminalManager>>()
        .map(|s| s.inner().clone());
    pane_held(manager.as_deref(), &terminal_id)?;
    // Detached: a caller that hangs up drops this handler's future, and a
    // pass dropped after `/exit` is typed would leave the pane half closed
    // with no `windDownOutcome` recorded. The task runs to its end, and
    // `close_one_now` logs what it answered, whether or not anyone is still
    // waiting for the answer.
    let app = state.app_handle.clone();
    let reply = tauri::async_runtime::spawn(async move { close_one_now(&app, &terminal_id).await })
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("the close pass task failed: {e}"))),
            )
        })?;
    answer(reply)
}

/// What a pass needs before it runs: the pane manager (`503` without one) and
/// the pane, in it (`404` for a pane this runner does not hold).
#[allow(clippy::result_large_err)] // the crate's shared handler-error tuple, as in mcp/terminals.rs
fn pane_held(manager: Option<&TerminalManager>, terminal_id: &str) -> Result<(), HandlerError> {
    let manager = manager.ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(api_error("TerminalManager is not available")),
        )
    })?;
    if manager.get(terminal_id).is_none() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(api_error(format!(
                "no terminal {terminal_id} on this runner"
            ))),
        ));
    }
    Ok(())
}

/// PURE: the pass's HTTP answer. `busy` is a `409`, since nothing was judged;
/// every other result is a `200` whose body says what the pass did.
#[allow(clippy::result_large_err)] // same tuple, same reason as `pane_held`
fn answer(reply: CloseNowReply) -> Result<Json<ApiResponse<CloseNowReply>>, HandlerError> {
    if reply.result == CloseNowResult::Busy {
        return Err((
            StatusCode::CONFLICT,
            Json(api_error(format!(
                "a wind-down pass (the tick or another request) held the close pass for {} s; \
                 nothing was judged",
                CLOSE_NOW_LOCK_WAIT.as_secs()
            ))),
        ));
    }
    Ok(Json(ApiResponse::success(reply)))
}

pub fn routes() -> axum::Router<Arc<ApiState>> {
    axum::Router::new().route(
        "/terminals/{id}/graceful-exit",
        axum::routing::post(finished_close_graceful_exit_handler),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `503` with no pane manager and `404` for a pane it does not hold; a
    /// pane it holds goes on to the pass.
    #[test]
    fn a_pass_runs_only_for_a_pane_this_runner_holds() {
        let Err((status, _)) = pane_held(None, "t1") else {
            panic!("no pane manager, and the pass would run");
        };
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        let manager = TerminalManager::new();
        let Err((status, Json(body))) = pane_held(Some(&manager), "t1") else {
            panic!("an empty manager holds no t1");
        };
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body.error.as_deref(), Some("no terminal t1 on this runner"));

        manager.insert_for_test(
            "t1",
            Arc::new(crate::terminal::session::tests::make_test_session_with_id(
                "t1",
            )),
        );
        assert!(pane_held(Some(&manager), "t1").is_ok());
        let Err((status, _)) = pane_held(Some(&manager), "t2") else {
            panic!("the manager holds t1, not t2");
        };
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// `busy` is a `409` that says another pass held the lock and nothing was
    /// judged; every other result is a `200` carrying the reply.
    #[test]
    fn busy_is_a_conflict_and_every_other_result_is_answered() {
        let Err((status, Json(body))) =
            answer(CloseNowReply::bare("t1", CloseNowResult::Busy, None))
        else {
            panic!("busy was answered 200");
        };
        assert_eq!(status, StatusCode::CONFLICT);
        let text = body.error.unwrap_or_default();
        assert!(
            text.contains("(the tick or another request)") && text.contains("nothing was judged"),
            "{text}"
        );
        assert!(!text.contains("retry"), "{text}");

        for result in [
            CloseNowResult::Closed,
            CloseNowResult::NotClosed,
            CloseNowResult::NotACandidate,
            CloseNowResult::Skipped,
            CloseNowResult::NoCensus,
        ] {
            let Ok(Json(body)) = answer(CloseNowReply::bare("t1", result, None)) else {
                panic!("{result:?} was refused");
            };
            assert!(body.success, "{result:?}");
            assert_eq!(body.data.map(|reply| reply.result), Some(result));
        }
    }
}
