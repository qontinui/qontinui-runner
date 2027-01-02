//! Interaction recording HTTP endpoints for MCP API
//!
//! Provides HTTP handlers for starting, stopping, and querying
//! interaction recording sessions (video + input capture).
//! These endpoints call the same underlying logic as the Tauri commands
//! in `commands/interaction.rs`.

use axum::{extract::State, http::StatusCode, response::Json};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;
use tracing::{error, info};

use crate::executor::{is_default_bridge_running, run_bridge_blocking, with_default_bridge};
use crate::mcp::types::{api_error, ApiResponse, ApiState};

/// Request body for starting interaction recording
#[derive(Debug, Deserialize)]
pub struct StartRecordingRequest {
    /// Frames per second for video recording (default: 30)
    #[serde(default = "default_fps")]
    pub fps: u32,
    /// Optional output directory (defaults to .dev-logs/interactions)
    pub output_dir: Option<String>,
}

fn default_fps() -> u32 {
    30
}

/// Response for start recording
#[derive(Debug, Serialize)]
pub struct StartRecordingResponse {
    pub session_id: String,
    pub status: String,
}

/// Response for stop recording
#[derive(Debug, Serialize)]
pub struct StopRecordingResponse {
    pub status: String,
}

/// Response for recording status
#[derive(Debug, Serialize)]
pub struct RecordingStatusResponse {
    pub is_recording: bool,
    pub session_id: Option<String>,
    pub duration: Option<f64>,
    pub events_count: Option<u64>,
    pub fps: Option<u32>,
}

/// Send `command` to the default bridge, off the runtime: bridge calls block
/// on it, which panics on a handler's worker thread.
///
/// `Ok(false)` means no bridge is running, so nothing was sent.
async fn send_to_running_bridge(
    state: &ApiState,
    command: &'static str,
    params: Option<serde_json::Value>,
) -> Result<bool, String> {
    let app_state = state.app_state.clone();
    run_bridge_blocking(move || {
        if !is_default_bridge_running(&app_state) {
            return Ok(false);
        }
        with_default_bridge(&app_state, |bridge| bridge.send_command(command, params))
            .map_err(|e| format!("Failed to access Python bridge: {}", e))??;
        Ok(true)
    })
    .await
    .and_then(|result| result)
}

fn executor_not_running() -> (StatusCode, Json<ApiResponse<()>>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(api_error(
            "Python executor is not running. Please start the executor first.",
        )),
    )
}

fn recording_error(action: &str, e: &str) -> (StatusCode, Json<ApiResponse<()>>) {
    let message = format!("Failed to {} interaction recording: {}", action, e);
    error!("{}", message);
    (StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(message)))
}

/// POST /interaction-recording/start
///
/// Start interaction recording (video + input capture).
/// Generates a UUID for the session and delegates to the Python bridge.
pub async fn start_interaction_recording_handler(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<StartRecordingRequest>,
) -> Result<Json<ApiResponse<StartRecordingResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    let session_id = uuid::Uuid::new_v4().to_string();

    info!(
        "HTTP: Starting interaction recording: session_id={}, fps={}",
        session_id, req.fps
    );

    let params = json!({
        "session_id": session_id,
        "fps": req.fps,
        "output_dir": req.output_dir,
    });

    match send_to_running_bridge(&state, "start_interaction_recording", Some(params)).await {
        Ok(true) => Ok(Json(ApiResponse::success(StartRecordingResponse {
            session_id,
            status: "recording".to_string(),
        }))),
        Ok(false) => Err(executor_not_running()),
        Err(e) => Err(recording_error("start", &e)),
    }
}

/// POST /interaction-recording/stop
///
/// Stop interaction recording and save the captured data.
pub async fn stop_interaction_recording_handler(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<StopRecordingResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("HTTP: Stopping interaction recording");

    match send_to_running_bridge(&state, "stop_interaction_recording", None).await {
        Ok(true) => Ok(Json(ApiResponse::success(StopRecordingResponse {
            status: "stopped".to_string(),
        }))),
        Ok(false) => Err(executor_not_running()),
        Err(e) => Err(recording_error("stop", &e)),
    }
}

/// GET /interaction-recording/status
///
/// Get the current interaction recording status.
/// Note: The Python bridge's send_command is fire-and-forget, so this
/// endpoint sends the status query command and returns a default response.
/// The actual status is managed on the Python side.
pub async fn get_interaction_recording_status_handler(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<RecordingStatusResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    // Not recording when no executor runs. Otherwise `send_command` is
    // fire-and-forget: the actual status is managed by the Python executor, so
    // the default status is returned either way.
    match send_to_running_bridge(&state, "get_interaction_recording_status", None).await {
        Ok(_) => Ok(Json(ApiResponse::success(RecordingStatusResponse {
            is_recording: false,
            session_id: None,
            duration: None,
            events_count: None,
            fps: None,
        }))),
        Err(e) => Err(recording_error("get the status of", &e)),
    }
}

/// Create routes for this module.
pub fn routes() -> axum::Router<std::sync::Arc<crate::mcp::types::ApiState>> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/interaction-recording/start",
            post(start_interaction_recording_handler),
        )
        .route(
            "/interaction-recording/stop",
            post(stop_interaction_recording_handler),
        )
        .route(
            "/interaction-recording/status",
            get(get_interaction_recording_status_handler),
        )
}
