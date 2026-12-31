//! HTTP handlers for the multi-tenant app registry — spec-multi-app Stream B.
//!
//! Five routes mounted at `/apps` + `/apps/:app_id` (see `spec_api/mod.rs`):
//!
//! | Method | Path              | Handler              |
//! |--------|-------------------|----------------------|
//! | GET    | `/apps`           | `handle_list_apps`   |
//! | POST   | `/apps`           | `handle_register_app`|
//! | GET    | `/apps/:app_id`   | `handle_get_app`     |
//! | PATCH  | `/apps/:app_id`   | `handle_update_app`  |
//! | DELETE | `/apps/:app_id`   | `handle_delete_app`  |
//!
//! Storage primitive calls go through `PgDb::{list_apps, get_app, insert_app,
//! update_app, delete_app}` (see `database/pg/apps.rs`). Validation lives on
//! the schema side — `qontinui_types::apps::validate_app_id` is invoked from
//! `insert_app`; this module just wires HTTP → DB → JSON.
//!
//! Error responses follow the `spec_api/responses.rs::SpecError` shape:
//! `{ ok: false, reason: <kebab-case>, detail: <message> }`. The
//! `IntoResponse for AppError` impl below maps each `AppError` variant to a
//! status code per PLAN.md §C.3 (Stream C will share the impl via
//! `spec_api/handlers.rs` — for now it lives here).

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use tracing::instrument;

use qontinui_types::apps::{App, AppError, AppListResponse, RegisterAppRequest, UpdateAppRequest};

use super::responses::SpecError;
use crate::mcp::relay_path_policy::is_relayed_request;
use crate::mcp::types::ApiState;

// ---------------------------------------------------------------------------
// AppError → HTTP response
// ---------------------------------------------------------------------------

/// Map a schema-side `AppError` onto the `SpecError` envelope + a status code.
/// Status mapping per PLAN.md §C.3 of spec-multi-app:
/// - `NotRegistered` → 404
/// - `InvalidAppId` → 400
/// - `InvalidRepoRoot` → 500
/// - `AlreadyRegistered` → 409 (only reachable from `POST /apps`)
/// - `InvalidUpdateStrategy` → 400
pub fn app_error_into_response(err: AppError) -> Response {
    let (status, reason, detail) = match &err {
        AppError::NotRegistered { app_id } => (
            StatusCode::NOT_FOUND,
            "app-not-found",
            json!({ "appId": app_id }),
        ),
        AppError::InvalidAppId { app_id } => (
            StatusCode::BAD_REQUEST,
            "invalid-app-id",
            json!({ "appId": app_id }),
        ),
        AppError::InvalidRepoRoot { repo_root } => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid-repo-root",
            json!({ "repoRoot": repo_root }),
        ),
        AppError::AlreadyRegistered { app_id } => (
            StatusCode::CONFLICT,
            "already-registered",
            json!({ "appId": app_id }),
        ),
        AppError::InvalidUpdateStrategy { update_strategy } => (
            StatusCode::BAD_REQUEST,
            "invalid-update-strategy",
            json!({ "updateStrategy": update_strategy }),
        ),
    };
    (status, Json(SpecError::with_detail(reason, detail))).into_response()
}

/// Extension trait so consuming modules can write
/// `err.into_app_response()` once they `use AppErrorExt;`. We cannot
/// `impl IntoResponse for AppError` directly because `AppError` is defined
/// in `qontinui-types` (orphan rules forbid). The method is named
/// `into_app_response` to avoid colliding with `IntoResponse::into_response`.
pub trait AppErrorExt {
    fn into_app_response(self) -> Response;
}

impl AppErrorExt for AppError {
    fn into_app_response(self) -> Response {
        app_error_into_response(self)
    }
}

// ---------------------------------------------------------------------------
// GET /apps
// ---------------------------------------------------------------------------

/// Drop `app`'s build and start commands from the answer to a RELAYED request
/// (`relay_path_policy`); a local answer keeps them.
///
/// They are free text that can hold inline secrets, and no relay consumer
/// reads them. A withheld command reads the same as one never set: the field
/// is absent.
fn withhold_commands_if_relayed(headers: &HeaderMap, app: &mut App) {
    if is_relayed_request(headers) {
        app.build_command = None;
        app.start_command = None;
    }
}

/// Every registered app. A RELAYED request (`relay_path_policy`) gets the rows
/// without their `build_command` and `start_command`; see
/// [`list_apps_response`].
#[instrument(skip(state, headers))]
pub async fn handle_list_apps(State(state): State<Arc<ApiState>>, headers: HeaderMap) -> Response {
    list_apps_response(&headers, state.app_state.pg_db.list_apps().await)
}

/// The answer to `GET /apps` for a request carrying `headers`.
///
/// Every row goes through [`withhold_commands_if_relayed`].
fn list_apps_response(headers: &HeaderMap, apps: Result<Vec<App>, String>) -> Response {
    match apps {
        Ok(mut apps) => {
            for app in &mut apps {
                withhold_commands_if_relayed(headers, app);
            }
            Json(AppListResponse { ok: true, apps }).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(SpecError::with_detail(
                "list-apps-failed",
                json!({ "error": e }),
            )),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// POST /apps
// ---------------------------------------------------------------------------

#[instrument(skip(state, body), fields(app_id = %body.app_id))]
pub async fn handle_register_app(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<RegisterAppRequest>,
) -> Response {
    let pg = state.app_state.pg_db.clone();
    match pg.insert_app(&body).await {
        Ok(app) => (StatusCode::CREATED, Json(app)).into_response(),
        Err(e) => app_error_into_response(e),
    }
}

// ---------------------------------------------------------------------------
// GET /apps/:app_id
// ---------------------------------------------------------------------------

/// One app's record. The relay's allowlist refuses this route, but the
/// verdict is taken on a normalised path and the request is forwarded
/// verbatim: `/apps/%20` is judged as `/apps` and arrives here. No app id is
/// blank, so that finds nothing; the commands are withheld all the same, so
/// they do not rest on that.
#[instrument(skip(state, headers), fields(app_id = %app_id))]
pub async fn handle_get_app(
    Path(app_id): Path<String>,
    State(state): State<Arc<ApiState>>,
    headers: HeaderMap,
) -> Response {
    let pg = state.app_state.pg_db.clone();
    match pg.get_app(&app_id).await {
        Ok(Some(mut app)) => {
            withhold_commands_if_relayed(&headers, &mut app);
            Json(app).into_response()
        }
        Ok(None) => app_error_into_response(AppError::NotRegistered { app_id }),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(SpecError::with_detail(
                "get-app-failed",
                json!({ "appId": app_id, "error": e }),
            )),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// PATCH /apps/:app_id
// ---------------------------------------------------------------------------

#[instrument(skip(state, body), fields(app_id = %app_id))]
pub async fn handle_update_app(
    Path(app_id): Path<String>,
    State(state): State<Arc<ApiState>>,
    Json(body): Json<UpdateAppRequest>,
) -> Response {
    let pg = state.app_state.pg_db.clone();
    match pg.update_app(&app_id, &body).await {
        Ok(app) => Json(app).into_response(),
        Err(e) => app_error_into_response(e),
    }
}

// ---------------------------------------------------------------------------
// DELETE /apps/:app_id
// ---------------------------------------------------------------------------

#[instrument(skip(state), fields(app_id = %app_id))]
pub async fn handle_delete_app(
    Path(app_id): Path<String>,
    State(state): State<Arc<ApiState>>,
) -> Response {
    let pg = state.app_state.pg_db.clone();
    match pg.delete_app(&app_id).await {
        Ok(true) => Json(json!({ "ok": true })).into_response(),
        Ok(false) => app_error_into_response(AppError::NotRegistered { app_id }),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(SpecError::with_detail(
                "delete-app-failed",
                json!({ "appId": app_id, "error": e }),
            )),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::relay_path_policy::{RELAYED_REQUEST_HEADER, RELAYED_REQUEST_HEADER_VALUE};
    use serde_json::Value;

    fn registered_app() -> App {
        serde_json::from_value(json!({
            "appId": "shop",
            "repoRoot": "/srv/shop",
            "uiBridgeUrl": "http://127.0.0.1:3000",
            "displayName": "Shop",
            "createdAtMs": 1,
            "lastSeenAtMs": 2,
            "authRequired": true,
            "redThreshold": 0.4,
            "yellowThreshold": 0.9,
            "updateStrategy": "pull_build",
            "buildCommand": "API_KEY=hunter2 make",
            "startCommand": "API_KEY=hunter2 ./run",
        }))
        .expect("an App")
    }

    async fn body_of(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a body");
        serde_json::from_slice(&bytes).expect("JSON")
    }

    /// A relayed list drops both commands from every row and keeps everything
    /// else a local reader gets.
    #[tokio::test]
    async fn a_relayed_app_list_withholds_the_commands_and_nothing_else() {
        let mut headers = HeaderMap::new();
        headers.insert(
            RELAYED_REQUEST_HEADER,
            RELAYED_REQUEST_HEADER_VALUE.parse().unwrap(),
        );
        let apps = vec![registered_app(), registered_app()];

        let response = list_apps_response(&headers, Ok(apps));
        assert_eq!(response.status(), StatusCode::OK);
        let relayed = body_of(response).await;

        assert!(!relayed.to_string().contains("hunter2"), "{relayed}");
        let mut expected = serde_json::to_value(registered_app()).unwrap();
        let fields = expected.as_object_mut().unwrap();
        assert!(fields.remove("buildCommand").is_some());
        assert!(fields.remove("startCommand").is_some());
        assert_eq!(
            relayed,
            json!({ "ok": true, "apps": [expected.clone(), expected] })
        );
    }

    /// A local list still carries the commands: the runner's own UI edits them.
    #[tokio::test]
    async fn a_local_app_list_keeps_the_commands() {
        let response = list_apps_response(&HeaderMap::new(), Ok(vec![registered_app()]));
        assert_eq!(response.status(), StatusCode::OK);
        let local = body_of(response).await;
        assert_eq!(local["apps"][0]["buildCommand"], "API_KEY=hunter2 make");
        assert_eq!(local["apps"][0]["startCommand"], "API_KEY=hunter2 ./run");
    }

    /// Both handlers hand the request's own headers to the withholding, so
    /// the tests above are the handlers' behaviour. Source-scanned: a handler
    /// cannot run without an `ApiState`.
    #[test]
    fn the_handlers_withhold_by_the_requests_own_headers() {
        let source = include_str!("apps.rs");
        let body_of = |signature: &str| {
            let start = source.find(signature).expect(signature);
            let rest = &source[start..];
            &rest[..rest.find("\n}\n").expect("the end of the handler")]
        };

        let list = body_of("pub async fn handle_list_apps(");
        assert!(
            list.trim_end()
                .ends_with("list_apps_response(&headers, state.app_state.pg_db.list_apps().await)"),
            "the list answers only through `list_apps_response`: {list}"
        );

        let one = body_of("pub async fn handle_get_app(");
        let withheld = one
            .find("withhold_commands_if_relayed(&headers, &mut app);")
            .expect("the single-app read withholds");
        let answered = one.find("Json(app)").expect("the single-app read answers");
        assert!(withheld < answered, "withheld before it answers: {one}");
        assert_eq!(one.matches("Json(app)").count(), 1, "one answer: {one}");
    }
}
