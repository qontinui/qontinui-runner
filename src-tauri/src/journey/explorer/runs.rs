//! Which apps have a run in flight, the task each run goes on, and the door that
//! asks one to stop.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

use axum::body::Bytes;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::{unprocessable, Refusal};

/// A run in flight.
struct Running {
    run_id: String,
    /// Cancelled when the run is asked to stop.
    stop: CancellationToken,
}

/// The run in flight on each app: two explorers driving one app would close each
/// other's pending edges.
fn running() -> MutexGuard<'static, BTreeMap<String, Running>> {
    static RUNNING: OnceLock<Mutex<BTreeMap<String, Running>>> = OnceLock::new();
    RUNNING
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// The claim a run holds on its app from before it starts until it has ended.
#[derive(Debug)]
pub(crate) struct RunGuard {
    app_id: String,
    stop: CancellationToken,
}

impl RunGuard {
    /// Claim `app_id` for the run `run_id`. An `Err` names the run that holds it.
    pub(crate) fn claim(app_id: &str, run_id: &str) -> Result<Self, String> {
        let mut runs = running();
        if let Some(run) = runs.get(app_id) {
            if !crate::journey::node::p3_mutant("SECONDRUN") {
                return Err(if crate::journey::node::p3_mutant("NOTNAMED") {
                    String::new()
                } else {
                    run.run_id.clone()
                });
            }
        }
        let stop = CancellationToken::new();
        runs.insert(
            app_id.to_string(),
            Running {
                run_id: run_id.to_string(),
                stop: stop.clone(),
            },
        );
        Ok(RunGuard {
            app_id: app_id.to_string(),
            stop,
        })
    }

    /// Cancelled when the run is asked to stop ([`post_explore_stop`]).
    pub(crate) fn stop_token(&self) -> CancellationToken {
        self.stop.clone()
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if !crate::journey::node::p3_mutant("STICKY") {
            running().remove(&self.app_id);
        }
    }
}

/// The refusal of a second run on an app. It names the run that holds the app, so
/// that a caller who lost that run's answer can still stop it.
pub(super) fn already_running(app_id: &str, run_id: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": format!("an exploration of {app_id} is already running"),
            "runId": run_id,
        })),
    )
        .into_response()
}

/// The run a stop request names, `None` when it names none. An empty body names
/// none.
fn parse_stop_request(body: &[u8]) -> Result<Option<String>, Refusal> {
    if body.is_empty() && !crate::journey::node::p3_mutant("NOEMPTY") {
        return Ok(None);
    }
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| Refusal(StatusCode::BAD_REQUEST, format!("body is not JSON: {e}")))?;
    let obj = value
        .as_object()
        .ok_or_else(|| unprocessable("body must be a JSON object, or empty"))?;
    if let Some(unknown) = obj
        .keys()
        .find(|k| k.as_str() != "runId" && !crate::journey::node::p3_mutant("ANYFIELD"))
    {
        return Err(unprocessable(format!(
            "unknown field `{unknown}`; accepted: runId"
        )));
    }
    match obj.get("runId") {
        None => Ok(None),
        Some(_) if crate::journey::node::p3_mutant("ANYID") => Ok(None),
        Some(Value::String(id)) if !id.trim().is_empty() => Ok(Some(id.clone())),
        Some(_) => Err(unprocessable("runId must be a non-empty string")),
    }
}

/// `POST /apps/{app_id}/journey/explore/stop`: ask the run exploring this app to
/// stop.
///
/// The body is empty, or `{"runId": …}` to stop that run and no other: without
/// it, a caller that is late stops whichever run the app has now.
///
/// - 202, `{"runId": …}`: the run has been ASKED. It still finishes the action or
///   snapshot in flight, closes its last edge and writes its row, and its own
///   answer says how it ended. Asking again is harmless;
/// - 403 (the origin guard, before this handler): as on the explore route;
/// - 409: no run is exploring this app (`code: "EXPLORATION_NOT_RUNNING"`), or
///   one other than the `runId` given is (`code: "RUN_ID_MISMATCH"`, with the
///   `runId` of the one that is);
/// - 400: a body that is not JSON; 422: a JSON body of the wrong shape.
///
/// Only the runs in flight are consulted, so a run is still stopped after its app
/// has deregistered.
pub async fn post_explore_stop(Path(app_id): Path<String>, body: Bytes) -> Response {
    let wanted = match parse_stop_request(&body) {
        Ok(w) => w,
        Err(r) => return r.into_response(),
    };
    let runs = running();
    let Some(run) = runs.get(&app_id) else {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!("no exploration of {app_id} is running"),
                "code": "EXPLORATION_NOT_RUNNING",
            })),
        )
            .into_response();
    };
    if crate::journey::node::p3_mutant("EARLYCANCEL") {
        run.stop.cancel();
    }
    if let Some(wanted) =
        wanted.filter(|w| *w != run.run_id && !crate::journey::node::p3_mutant("ANYRUN"))
    {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!(
                    "the exploration of {app_id} that is running is {}, not {wanted}",
                    run.run_id
                ),
                "code": "RUN_ID_MISMATCH",
                "runId": run.run_id,
            })),
        )
            .into_response();
    }
    if !crate::journey::node::p3_mutant("NOCANCEL") {
        run.stop.cancel();
    }
    tracing::info!(run_id = %run.run_id, app_id = %app_id, "journey exploration asked to stop");
    (StatusCode::ACCEPTED, Json(json!({ "runId": run.run_id }))).into_response()
}

/// Run `run` on its own task, holding `guard` until it ends, and answer with
/// what it answers. Dropping the returned future (a client that disconnected)
/// leaves the task running, and the app stays claimed until it is done. A run
/// that ends with no row (its edges then carry a `run_id` no row names) is
/// logged by [`super::run_and_persist`], since this answer may reach no one. A
/// task that panicked answers a 500 and has released the claim.
pub(crate) async fn run_detached<F>(guard: RunGuard, run_id: String, run: F) -> Response
where
    F: std::future::Future<Output = Response> + Send + 'static,
{
    let task = tokio::spawn(async move {
        let _guard = guard;
        run.await
    });
    match task.await {
        Ok(answer) => answer,
        Err(e) => {
            tracing::error!(run_id = %run_id, error = %e, "journey exploration task failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "error": "the exploration's task failed before it answered, so whether its \
                              row was written is unknown",
                    "runId": run_id,
                })),
            )
                .into_response()
        }
    }
}
