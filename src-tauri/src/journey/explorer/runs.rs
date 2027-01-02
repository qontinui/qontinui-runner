//! Which apps have a run in flight, and the task each run goes on.

use std::collections::BTreeSet;
use std::sync::{Mutex, OnceLock};

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

/// Apps with a run in flight: two explorers driving one app would close each
/// other's pending edges.
fn running() -> &'static Mutex<BTreeSet<String>> {
    static RUNNING: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
    RUNNING.get_or_init(|| Mutex::new(BTreeSet::new()))
}

pub(crate) struct RunGuard(String);

impl RunGuard {
    pub(crate) fn claim(app_id: &str) -> Option<Self> {
        let mut set = running().lock().unwrap_or_else(|p| p.into_inner());
        set.insert(app_id.to_string())
            .then(|| RunGuard(app_id.to_string()))
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        running()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.0);
    }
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
