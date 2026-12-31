//! Settings HTTP API handlers
//!
//! Provides HTTP endpoints for reading and writing all settings categories.
//! Wraps the existing settings functions from `crate::settings` and
//! keychain operations from `crate::config_facade`.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::Json,
    routing::{delete, get, post},
    Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tauri::Emitter;
use tracing::{error, info};

use crate::commands::backup::{ComprehensiveExport, ComprehensiveImportResult};
use crate::config_facade;
use crate::mcp::types::{api_error, ApiResponse, ApiState};
use crate::settings;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

// ============================================================================
// Request / Response types
// ============================================================================

/// General (top-level) settings that don't belong to a specific sub-struct.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneralSettingsPayload {
    pub auto_load_last_config: bool,
    pub include_summary_step_by_default: bool,
    /// `Settings.report_pressure_stops` (plan
    /// `2026-11-24-pressure-stops-record-box-stats-in-coord`). Optional on PUT:
    /// absent leaves the stored value alone, so a client that predates the
    /// field cannot reset it.
    #[serde(default)]
    pub report_pressure_stops: Option<bool>,
}

/// Agentic settings payload (compression, retry, routing).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgenticSettingsPayload {
    pub compression: crate::orchestrator::CompressionConfig,
    pub retry: crate::orchestrator::RetryConfig,
    pub routing: crate::ai_router::RoutingConfig,
}

/// Request to save an API key for a given provider.
#[derive(Debug, Deserialize)]
pub struct SaveApiKeyRequest {
    pub provider: String,
    pub api_key: String,
}

/// Request for storage cleanup.
#[derive(Debug, Deserialize)]
pub struct StorageCleanupRequest {
    pub storage_type: String,
    pub older_than_days: u32,
}

/// App mode payload (simple / advanced).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppModePayload {
    pub mode: String,
}

/// Device info response.
#[derive(Debug, Serialize)]
pub struct DeviceInfoResponse {
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub platform: String,
}

// ============================================================================
// General Settings
// ============================================================================

/// GET /settings/general
async fn get_general_settings(
) -> Result<Json<ApiResponse<GeneralSettingsPayload>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(|| {
        let s = settings::load_settings();
        GeneralSettingsPayload {
            auto_load_last_config: s.auto_load_last_config,
            include_summary_step_by_default: s.include_summary_step_by_default,
            // `null` when the settings file could not be read authoritatively
            // (UNKNOWN), never the placeholder default.
            report_pressure_stops: settings::get_report_pressure_stops(),
        }
    })
    .await
    .map_err(|e| {
        error!("Failed to get general settings: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    Ok(Json(ApiResponse::success(result)))
}

/// PUT /settings/general
async fn save_general_settings(
    Json(payload): Json<GeneralSettingsPayload>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || {
        settings::update_settings(|s| {
            s.auto_load_last_config = payload.auto_load_last_config;
            s.include_summary_step_by_default = payload.include_summary_step_by_default;
            if let Some(report) = payload.report_pressure_stops {
                s.report_pressure_stops = report;
            }
        })
        .inspect(|()| {
            if let Some(report) = payload.report_pressure_stops {
                crate::pressure_stop::set_enabled(report);
            }
        })
    })
    .await
    .map_err(|e| {
        error!("Failed to save general settings: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(()) => {
            info!("General settings saved via HTTP");
            Ok(Json(ApiResponse::success(())))
        }
        Err(e) => {
            error!("Failed to save general settings: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to save settings: {}", e))),
            ))
        }
    }
}

// ============================================================================
// App Mode
// ============================================================================

/// GET /settings/app-mode
async fn get_app_mode(
) -> Result<Json<ApiResponse<AppModePayload>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(|| {
        let s = settings::load_settings();
        AppModePayload { mode: s.app_mode }
    })
    .await
    .map_err(|e| {
        error!("Failed to get app mode: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    Ok(Json(ApiResponse::success(result)))
}

/// PUT /settings/app-mode
async fn save_app_mode(
    State(api_state): State<Arc<ApiState>>,
    Json(payload): Json<AppModePayload>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let mode = payload.mode.clone();
    let result =
        spawn_blocking_tracked(move || settings::update_settings(|s| s.app_mode = payload.mode))
            .await
            .map_err(|e| {
                error!("Failed to save app mode: {}", e);
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(api_error(format!("Task failed: {}", e))),
                )
            })?;

    match result {
        Ok(()) => {
            info!("App mode saved via HTTP: {}", mode);
            // Emit Tauri event so runner frontend updates immediately
            let _ = api_state.app_handle.emit("app-mode-changed", &mode);
            Ok(Json(ApiResponse::success(())))
        }
        Err(e) => {
            error!("Failed to save app mode: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to save app mode: {}", e))),
            ))
        }
    }
}

// ============================================================================
// AI Settings
// ============================================================================

/// GET /settings/ai
///
/// Returns the stored settings FLATTENED together with four read-only derived
/// keys — see [`settings::AiSettingsView`]: `effective_account_selection_mode`,
/// `account_selection_source` (`fleet` | `local` | `pinned`),
/// `fleet_account_selection_mode` (the raw fleet value, `null` = no opinion)
/// and `fleet_account_selection_answered` (`false` = coord has not answered
/// yet, so that `null` means "not yet asked" and an unpinned `local` source is
/// provisional — read the two together). A client echoing them back on PUT is
/// harmless.
async fn get_ai_settings(
) -> Result<Json<ApiResponse<settings::AiSettingsView>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(settings::AiSettingsView::current)
        .await
        .map_err(|e| {
            error!("Failed to get AI settings: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Task failed: {}", e))),
            )
        })?;

    Ok(Json(ApiResponse::success(result)))
}

/// Merge `patch` over `base` with ABSENT-MEANS-KEEP semantics. PURE.
///
/// - Both objects: every key the patch carries is applied — recursively when
///   both sides hold an object at that key, else the patch value REPLACES the
///   base value (an explicit `null` included, which is how a caller clears an
///   `Option` field such as `claude_cli.config_dir`). A key the patch does not
///   carry keeps the base value.
/// - Anything else: the patch replaces the base outright (so a non-object
///   body fails the subsequent `AiSettings` deserialize rather than being
///   silently ignored).
///
/// This differs from RFC 7396 JSON Merge Patch in exactly one place: `null`
/// SETS null instead of deleting the key — deleting would let a
/// `#[serde(default)]` field silently fall back to its default, the very
/// reset this function exists to stop.
fn merge_json_patch_keep_absent(
    base: serde_json::Value,
    patch: serde_json::Value,
) -> serde_json::Value {
    match (base, patch) {
        (serde_json::Value::Object(mut base), serde_json::Value::Object(patch)) => {
            for (key, patch_value) in patch {
                let merged = match base.remove(&key) {
                    Some(base_value @ serde_json::Value::Object(_)) if patch_value.is_object() => {
                        merge_json_patch_keep_absent(base_value, patch_value)
                    }
                    _ => patch_value,
                };
                base.insert(key, merged);
            }
            serde_json::Value::Object(base)
        }
        (_, patch) => patch,
    }
}

/// Why a `PUT /settings/ai` body could not be applied, split by whose fault
/// it is: a bad body is the caller's (422), an unserializable STORED document
/// is the server's (500).
#[derive(Debug)]
enum PutAiSettingsError {
    InvalidBody(String),
    StoredUnserializable(String),
}

/// Apply a `PUT /settings/ai` body to the STORED settings. PURE: the stored
/// document is passed in, so tests never touch the machine's `settings.json`
/// or `claude-accounts.json`.
fn apply_ai_settings_patch(
    stored: &settings::AiSettings,
    patch: serde_json::Value,
) -> Result<settings::AiSettings, PutAiSettingsError> {
    let base = serde_json::to_value(stored).map_err(|e| {
        PutAiSettingsError::StoredUnserializable(format!(
            "Failed to serialize stored AI settings: {}",
            e
        ))
    })?;
    // `AccountSelectionMode` deserializes leniently (an unknown spelling is the
    // default) so an older runner can read a roster a newer one wrote. A caller
    // SENDING an unknown mode is a bad body, not a newer runner, so it is
    // refused here rather than silently saved as the default.
    if let Some(mode) = patch
        .pointer("/claude_cli/account_selection_mode")
        .and_then(|m| m.as_str())
    {
        if settings::AccountSelectionMode::from_wire(mode).is_none() {
            return Err(PutAiSettingsError::InvalidBody(format!(
                "Invalid AI settings body: unknown claude_cli.account_selection_mode {mode:?}"
            )));
        }
    }
    serde_json::from_value(merge_json_patch_keep_absent(base, patch))
        .map_err(|e| PutAiSettingsError::InvalidBody(format!("Invalid AI settings body: {}", e)))
}

/// PUT /settings/ai
///
/// MERGE-PATCH over the stored settings (plan
/// `2026-10-01-fleet-account-selection-effective-mode-visibility-and-pin-safe-saves`
/// Phase 1): a key the body omits KEEPS its stored value, an explicit value —
/// `null` included — sets it. Before this, the body was deserialized straight
/// into `AiSettings`, so every `#[serde(default)]` field a caller omitted was
/// reset to its default and SAVED — including the three machine-global roster
/// fields mirrored into `claude-accounts.json` (`config_dir`,
/// `account_selection_mode`, `account_selection_pinned`), which re-pointed
/// every runner on the machine. The stored document comes from
/// `settings::get_ai_settings()`, which already carries the
/// `claude-accounts.json` overlay, so an omitted roster field is written back
/// unchanged. Same absent-means-keep rule as `PUT /settings/paths`. The
/// read-merge-write runs under [`settings::update_ai_settings`]'s process
/// lock, so two concurrent partial PUTs cannot lose each other's fields.
async fn save_ai_settings(
    Json(payload): Json<serde_json::Value>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || {
        settings::update_ai_settings(|stored| apply_ai_settings_patch(&stored, payload)).map(|_| ())
    })
    .await
    .map_err(|e| {
        error!("Failed to save AI settings: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(()) => {
            info!("AI settings saved via HTTP");
            Ok(Json(ApiResponse::success(())))
        }
        Err(settings::AiSettingsUpdateError::Rejected(PutAiSettingsError::InvalidBody(e))) => {
            Err((StatusCode::UNPROCESSABLE_ENTITY, Json(api_error(e))))
        }
        Err(settings::AiSettingsUpdateError::Rejected(
            PutAiSettingsError::StoredUnserializable(e),
        ))
        | Err(settings::AiSettingsUpdateError::SaveFailed(e)) => {
            error!("Failed to save AI settings: {}", e);
            Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e))))
        }
    }
}

/// POST /settings/ai/test-connection - stub
async fn test_ai_connection(
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    // Testing AI connection requires spawning a CLI process; not yet implemented via HTTP.
    Ok(Json(ApiResponse::success(serde_json::json!({
        "success": false,
        "message": "AI connection testing is available in the desktop app"
    }))))
}

/// Body for `POST /settings/ai/path-prediction`.
#[derive(Debug, Deserialize)]
pub struct PathPredictionTogglePayload {
    pub enabled: bool,
}

/// Response shape for `POST /settings/ai/path-prediction` — the resolved
/// post-toggle value, so smoke callers don't need to GET to confirm.
#[derive(Debug, Serialize)]
pub struct PathPredictionToggleResponse {
    pub ai_path_prediction_enabled: bool,
}

/// POST /settings/ai/path-prediction
///
/// Single-field toggle for `AiSettings.ai_path_prediction_enabled`. Exists
/// alongside the full `PUT /settings/ai` so smoke tests can flip the AI
/// extractor on the predictive-conflict probe without round-tripping the
/// entire AiSettings object (which would race other agents and require a
/// prior GET). Returns the resolved value after persistence.
async fn save_ai_path_prediction_enabled(
    Json(payload): Json<PathPredictionTogglePayload>,
) -> Result<Json<ApiResponse<PathPredictionToggleResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || {
        settings::update_ai_settings(|mut current| {
            current.ai_path_prediction_enabled = payload.enabled;
            Ok::<_, std::convert::Infallible>(current)
        })
        .map(|saved| saved.ai_path_prediction_enabled)
        .map_err(|e| match e {
            settings::AiSettingsUpdateError::SaveFailed(msg) => msg,
            settings::AiSettingsUpdateError::Rejected(never) => match never {},
        })
    })
    .await
    .map_err(|e| {
        error!("Failed to toggle ai_path_prediction_enabled: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(enabled) => {
            info!("ai_path_prediction_enabled toggled to {} via HTTP", enabled);
            Ok(Json(ApiResponse::success(PathPredictionToggleResponse {
                ai_path_prediction_enabled: enabled,
            })))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

/// POST /settings/ai/api-key
async fn save_ai_api_key(
    Json(req): Json<SaveApiKeyRequest>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || {
        config_facade::ai_keychain()
            .store(&req.provider, &req.api_key)
            .map_err(|e| format!("Failed to store API key: {}", e))
    })
    .await
    .map_err(|e| {
        error!("Failed to save AI API key: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(()) => {
            info!("AI API key saved via HTTP");
            Ok(Json(ApiResponse::success(())))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

/// DELETE /settings/ai/api-key/:provider
async fn delete_ai_api_key(
    Path(provider): Path<String>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || {
        config_facade::ai_keychain()
            .delete(&provider)
            .map_err(|e| format!("Failed to delete API key: {}", e))
    })
    .await
    .map_err(|e| {
        error!("Failed to delete AI API key: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(()) => Ok(Json(ApiResponse::success(()))),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

/// GET /settings/ai/has-key/:provider
async fn has_ai_api_key(
    Path(provider): Path<String>,
) -> Result<Json<ApiResponse<bool>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || {
        config_facade::ai_keychain()
            .exists(&provider)
            .map_err(|e| format!("Failed to check API key: {}", e))
    })
    .await
    .map_err(|e| {
        error!("Failed to check AI API key: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(exists) => Ok(Json(ApiResponse::success(exists))),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

// ============================================================================
// Agentic Settings
// ============================================================================

/// GET /settings/agentic
async fn get_agentic_settings(
) -> Result<Json<ApiResponse<AgenticSettingsPayload>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(|| {
        let ai = settings::get_ai_settings();
        AgenticSettingsPayload {
            compression: ai.compression,
            retry: ai.retry,
            routing: ai.routing,
        }
    })
    .await
    .map_err(|e| {
        error!("Failed to get agentic settings: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    Ok(Json(ApiResponse::success(result)))
}

/// PUT /settings/agentic
async fn save_agentic_settings(
    Json(payload): Json<AgenticSettingsPayload>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || {
        settings::update_ai_settings(|mut ai| {
            ai.compression = payload.compression;
            ai.retry = payload.retry;
            ai.routing = payload.routing;
            Ok::<_, std::convert::Infallible>(ai)
        })
        .map(|_| ())
        .map_err(|e| match e {
            settings::AiSettingsUpdateError::SaveFailed(msg) => msg,
            settings::AiSettingsUpdateError::Rejected(never) => match never {},
        })
    })
    .await
    .map_err(|e| {
        error!("Failed to save agentic settings: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(()) => {
            info!("Agentic settings saved via HTTP");
            Ok(Json(ApiResponse::success(())))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

// ============================================================================
// Debug Settings
// ============================================================================

/// GET /settings/debug
async fn get_debug_settings(
) -> Result<Json<ApiResponse<settings::DebugSettings>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(settings::get_debug_settings)
        .await
        .map_err(|e| {
            error!("Failed to get debug settings: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Task failed: {}", e))),
            )
        })?;

    Ok(Json(ApiResponse::success(result)))
}

/// PUT /settings/debug
async fn save_debug_settings(
    Json(payload): Json<settings::DebugSettings>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || settings::save_debug_settings(payload))
        .await
        .map_err(|e| {
            error!("Failed to save debug settings: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Task failed: {}", e))),
            )
        })?;

    match result {
        Ok(()) => {
            info!("Debug settings saved via HTTP");
            Ok(Json(ApiResponse::success(())))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

// ============================================================================
// Playwright Settings
// ============================================================================

/// GET /settings/playwright
async fn get_playwright_settings(
) -> Result<Json<ApiResponse<settings::PlaywrightSettings>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(settings::get_playwright_settings)
        .await
        .map_err(|e| {
            error!("Failed to get Playwright settings: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Task failed: {}", e))),
            )
        })?;

    Ok(Json(ApiResponse::success(result)))
}

/// PUT /settings/playwright
async fn save_playwright_settings(
    Json(payload): Json<settings::PlaywrightSettings>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || settings::save_playwright_settings(payload))
        .await
        .map_err(|e| {
            error!("Failed to save Playwright settings: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Task failed: {}", e))),
            )
        })?;

    match result {
        Ok(()) => {
            info!("Playwright settings saved via HTTP");
            Ok(Json(ApiResponse::success(())))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

/// GET /settings/playwright/has-password
async fn has_playwright_password(
) -> Result<Json<ApiResponse<bool>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(|| {
        config_facade::playwright_keychain()
            .exists(config_facade::keychain_keys::PLAYWRIGHT_PASSWORD)
            .map_err(|e| format!("Failed to check password: {}", e))
    })
    .await
    .map_err(|e| {
        error!("Failed to check Playwright password: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(exists) => Ok(Json(ApiResponse::success(exists))),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

/// DELETE /settings/playwright/password
async fn delete_playwright_password(
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(|| {
        config_facade::playwright_keychain()
            .delete(config_facade::keychain_keys::PLAYWRIGHT_PASSWORD)
            .map_err(|e| format!("Failed to delete password: {}", e))
    })
    .await
    .map_err(|e| {
        error!("Failed to delete Playwright password: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(()) => Ok(Json(ApiResponse::success(()))),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

// ============================================================================
// Self-Healing Settings
// ============================================================================

/// GET /settings/self-healing
async fn get_self_healing_settings(
) -> Result<Json<ApiResponse<settings::SelfHealingSettings>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(settings::get_self_healing_settings)
        .await
        .map_err(|e| {
            error!("Failed to get self-healing settings: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Task failed: {}", e))),
            )
        })?;

    Ok(Json(ApiResponse::success(result)))
}

/// PUT /settings/self-healing
async fn save_self_healing_settings(
    Json(payload): Json<settings::SelfHealingSettings>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || settings::save_self_healing_settings(payload))
        .await
        .map_err(|e| {
            error!("Failed to save self-healing settings: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Task failed: {}", e))),
            )
        })?;

    match result {
        Ok(()) => {
            info!("Self-healing settings saved via HTTP");
            Ok(Json(ApiResponse::success(())))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

/// POST /settings/self-healing/api-key
async fn save_self_healing_api_key(
    Json(req): Json<SaveApiKeyRequest>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || {
        config_facade::self_healing_keychain()
            .store(&req.provider, &req.api_key)
            .map_err(|e| format!("Failed to store API key: {}", e))
    })
    .await
    .map_err(|e| {
        error!("Failed to save self-healing API key: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(()) => {
            info!("Self-healing API key saved via HTTP");
            Ok(Json(ApiResponse::success(())))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

/// DELETE /settings/self-healing/api-key/:provider
async fn delete_self_healing_api_key(
    Path(provider): Path<String>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || {
        config_facade::self_healing_keychain()
            .delete(&provider)
            .map_err(|e| format!("Failed to delete API key: {}", e))
    })
    .await
    .map_err(|e| {
        error!("Failed to delete self-healing API key: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(()) => Ok(Json(ApiResponse::success(()))),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

/// GET /settings/self-healing/has-key/:provider
async fn has_self_healing_api_key(
    Path(provider): Path<String>,
) -> Result<Json<ApiResponse<bool>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || {
        config_facade::self_healing_keychain()
            .exists(&provider)
            .map_err(|e| format!("Failed to check API key: {}", e))
    })
    .await
    .map_err(|e| {
        error!("Failed to check self-healing API key: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(exists) => Ok(Json(ApiResponse::success(exists))),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

// ============================================================================
// Mobile Settings
// ============================================================================

/// GET /settings/mobile
async fn get_mobile_settings(
) -> Result<Json<ApiResponse<settings::MobileSettings>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(settings::get_mobile_settings)
        .await
        .map_err(|e| {
            error!("Failed to get mobile settings: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Task failed: {}", e))),
            )
        })?;

    Ok(Json(ApiResponse::success(result)))
}

/// PUT /settings/mobile
async fn save_mobile_settings(
    Json(payload): Json<settings::MobileSettings>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || settings::save_mobile_settings(payload))
        .await
        .map_err(|e| {
            error!("Failed to save mobile settings: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Task failed: {}", e))),
            )
        })?;

    match result {
        Ok(()) => {
            info!("Mobile settings saved via HTTP");
            Ok(Json(ApiResponse::success(())))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

// ============================================================================
// Storage
// ============================================================================

/// GET /settings/storage
async fn get_storage_info(
    State(api_state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let app_state = api_state.app_state.clone();
    let result = spawn_blocking_tracked(move || {
        let storage =
            crate::safe_lock::safe_lock_or_recover(&app_state.local_storage, "local_storage");
        let usage = storage
            .get_storage_usage()
            .map_err(|e| format!("Failed to get storage usage: {}", e))?;
        let config = &storage.config;
        Ok::<_, String>(serde_json::json!({
            "screenshot_path": config.screenshot_path.to_string_lossy().to_string(),
            "video_path": config.video_path.to_string_lossy().to_string(),
            "max_screenshot_mb": config.max_screenshot_mb,
            "max_video_mb": config.max_video_mb,
            "auto_cleanup": config.auto_cleanup,
            "usage": serde_json::to_value(&usage).unwrap_or_default(),
        }))
    })
    .await
    .map_err(|e| {
        error!("Failed to get storage info: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(data) => Ok(Json(ApiResponse::success(data))),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

/// POST /settings/storage/cleanup
async fn cleanup_storage(
    State(api_state): State<Arc<ApiState>>,
    Json(req): Json<StorageCleanupRequest>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let app_state = api_state.app_state.clone();
    let result = spawn_blocking_tracked(move || {
        let storage =
            crate::safe_lock::safe_lock_or_recover(&app_state.local_storage, "local_storage");
        storage
            .delete_old_sessions(&req.storage_type, req.older_than_days)
            .map_err(|e| format!("Failed to cleanup storage: {}", e))
    })
    .await
    .map_err(|e| {
        error!("Failed to cleanup storage: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(()) => {
            info!("Storage cleanup completed via HTTP");
            Ok(Json(ApiResponse::success(())))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

/// POST /settings/storage/clear-all
async fn clear_all_storage(
    State(api_state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let app_state = api_state.app_state.clone();
    let result = spawn_blocking_tracked(move || {
        let storage =
            crate::safe_lock::safe_lock_or_recover(&app_state.local_storage, "local_storage");
        storage
            .clear_all_storage()
            .map_err(|e| format!("Failed to clear all storage: {}", e))
    })
    .await
    .map_err(|e| {
        error!("Failed to clear all storage: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(()) => {
            info!("All storage cleared via HTTP");
            Ok(Json(ApiResponse::success(())))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

// ============================================================================
// Device Info
// ============================================================================

/// GET /settings/device-info
async fn get_device_info(
) -> Result<Json<ApiResponse<DeviceInfoResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(|| {
        let device_id = crate::runtime_env::get_runner_id();
        let device_name = hostname::get().ok().and_then(|h| h.into_string().ok());
        let platform = std::env::consts::OS.to_string();
        DeviceInfoResponse {
            device_id,
            device_name,
            platform,
        }
    })
    .await
    .map_err(|e| {
        error!("Failed to get device info: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    Ok(Json(ApiResponse::success(result)))
}

// ============================================================================
// Backup / Export / Import
// ============================================================================

/// GET /settings/backup/summary
async fn get_backup_summary(
    State(api_state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = api_state.app_state.pg_db.get_export_summary().await;

    match result {
        Ok(summary) => Ok(Json(ApiResponse::success(summary))),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

/// POST /settings/backup/export
async fn export_all_data(
    State(api_state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<ComprehensiveExport>>, (StatusCode, Json<ApiResponse<()>>)> {
    match crate::commands::backup::export_all_data_impl(&api_state.app_state.pg_db, None).await {
        Ok(export) => Ok(Json(ApiResponse::success(export))),
        Err(e) => {
            error!("Failed to export all data: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to export data: {}", e))),
            ))
        }
    }
}

/// POST /settings/backup/import
async fn import_all_data(
    State(api_state): State<Arc<ApiState>>,
    Json(data): Json<ComprehensiveExport>,
) -> Result<Json<ApiResponse<ComprehensiveImportResult>>, (StatusCode, Json<ApiResponse<()>>)> {
    match crate::commands::backup::import_all_data_impl(&api_state.app_state.pg_db, data, None)
        .await
    {
        Ok(result) => Ok(Json(ApiResponse::success(result))),
        Err(e) => {
            error!("Failed to import all data: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to import data: {}", e))),
            ))
        }
    }
}

// ============================================================================
// Accessibility Settings
// ============================================================================

/// Response payload for GET /settings/accessibility
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessibilitySettingsPayload {
    pub use_rust_accessibility: bool,
    pub cdp_port: u16,
    pub chrome_path: Option<String>,
}

/// GET /settings/accessibility
async fn get_accessibility_settings(
) -> Result<Json<ApiResponse<AccessibilitySettingsPayload>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(|| {
        let s = settings::get_accessibility_settings();
        AccessibilitySettingsPayload {
            use_rust_accessibility: s.use_rust_accessibility,
            cdp_port: s.cdp_port,
            chrome_path: s.chrome_path,
        }
    })
    .await
    .map_err(|e| {
        error!("Failed to get accessibility settings: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    Ok(Json(ApiResponse::success(result)))
}

// ============================================================================
// Discovery Ports (UI Bridge app scanner — user-configurable port list)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryPortsPayload {
    /// Extra ports to probe during `/ui-bridge/apps/scan/desktop`. Merged with
    /// the hardcoded defaults — duplicates and out-of-range values are dropped.
    pub ports: Vec<u16>,
}

/// Payload for `GET/PUT /settings/claude-config-dirs`.
///
/// `dirs` is the list of Claude Code config directories (each containing a
/// `.credentials.json` for one account) that the runner is allowed to
/// rotate among in any automatic `AccountSelectionMode` (every mode but
/// `Manual`). On `PUT`, entries
/// without a `projects/` subdirectory are filtered out — the response
/// echoes the accepted list so callers can detect the drop.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeConfigDirsPayload {
    pub dirs: Vec<String>,
}

/// GET /settings/claude-config-dirs
async fn get_claude_config_dirs_setting(
) -> Result<Json<ApiResponse<ClaudeConfigDirsPayload>>, (StatusCode, Json<ApiResponse<()>>)> {
    let dirs = spawn_blocking_tracked(settings::get_claude_config_dirs)
        .await
        .map_err(|e| {
            error!("Failed to get claude config dirs: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Task failed: {}", e))),
            )
        })?;

    Ok(Json(ApiResponse::success(ClaudeConfigDirsPayload { dirs })))
}

/// PUT /settings/claude-config-dirs
///
/// Mirrors the validation in `commands::config::save_claude_config_dirs`:
/// each path must have a `projects/` subdirectory or it is silently
/// dropped. The response includes the filtered (accepted) list.
async fn save_claude_config_dirs_setting(
    Json(payload): Json<ClaudeConfigDirsPayload>,
) -> Result<Json<ApiResponse<ClaudeConfigDirsPayload>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || {
        let valid_dirs: Vec<String> = payload
            .dirs
            .into_iter()
            .filter(|d| std::path::Path::new(d).join("projects").exists())
            .collect();
        settings::save_claude_config_dirs(valid_dirs.clone()).map(|()| valid_dirs)
    })
    .await
    .map_err(|e| {
        error!("Failed to save claude config dirs: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    match result {
        Ok(dirs) => {
            info!("Saved {} Claude config dirs via HTTP", dirs.len());
            Ok(Json(ApiResponse::success(ClaudeConfigDirsPayload { dirs })))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllowedOriginsPayload {
    /// Exact browser origins (`scheme://host[:port]`) admitted as the
    /// `trusted` class by `mcp::origin_guard`.
    pub origins: Vec<String>,
}

/// GET /settings/api/allowed-origins
async fn get_allowed_origins_setting() -> Json<ApiResponse<serde_json::Value>> {
    let origins = spawn_blocking_tracked(|| {
        settings::read_settings_from_disk()
            .settings
            .api
            .allowed_origins
    })
    .await
    .unwrap_or_default();
    Json(ApiResponse::success(serde_json::json!({
        "origins": origins,
        "defaults": crate::mcp::origin_guard::DEFAULT_TRUSTED_ORIGINS,
        "envVar": crate::mcp::origin_guard::ENV_ALLOWED_ORIGINS,
    })))
}

/// PUT /settings/api/allowed-origins — validated and canonicalised; live
/// within ~2 s (the guard's read TTL), no restart. A credential door in `mcp::origin_guard`, so
/// only the runner's own webview and non-browser callers can change it.
async fn save_allowed_origins_setting(
    Json(payload): Json<AllowedOriginsPayload>,
) -> Result<Json<ApiResponse<AllowedOriginsPayload>>, (StatusCode, Json<ApiResponse<()>>)> {
    let mut origins = Vec::new();
    for raw in &payload.origins {
        if raw.trim().is_empty() {
            continue;
        }
        let o = crate::mcp::origin_guard::canonical_allowed_origin(raw)
            .map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, Json(api_error(e))))?;
        if !origins.contains(&o) {
            origins.push(o);
        }
    }
    let to_save = origins.clone();
    let result = spawn_blocking_tracked(move || {
        settings::update_settings(move |s| s.api.allowed_origins = to_save)
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;
    match result {
        Ok(()) => {
            info!(
                count = origins.len(),
                "Saved allowed browser origins via HTTP"
            );
            Ok(Json(ApiResponse::success(AllowedOriginsPayload {
                origins,
            })))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

/// GET /settings/discovery-ports
async fn get_discovery_ports_setting(
) -> Result<Json<ApiResponse<DiscoveryPortsPayload>>, (StatusCode, Json<ApiResponse<()>>)> {
    let ports = spawn_blocking_tracked(settings::get_discovery_ports)
        .await
        .map_err(|e| {
            error!("Failed to get discovery ports: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Task failed: {}", e))),
            )
        })?;

    Ok(Json(ApiResponse::success(DiscoveryPortsPayload { ports })))
}

/// PUT /settings/discovery-ports
async fn save_discovery_ports_setting(
    Json(payload): Json<DiscoveryPortsPayload>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let result = spawn_blocking_tracked(move || settings::save_discovery_ports(payload.ports))
        .await
        .map_err(|e| {
            error!("Failed to save discovery ports: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Task failed: {}", e))),
            )
        })?;

    match result {
        Ok(()) => {
            info!("Discovery ports saved via HTTP");
            Ok(Json(ApiResponse::success(())))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e)))),
    }
}

// ============================================================================
// Path Settings
// ============================================================================

/// Query for `GET /settings/paths`.
///
/// **This door carries no principal** — no extractor, no `DeviceTokenContext`,
/// nothing a tenant could be derived from — so a caller that wants a tenant's
/// resolution has to NAME it. That is a fact about this route, not a design
/// preference. A named tenant here is a **lookup key, never an attribution
/// claim**: it selects a stored string out of the tenant-keyed path maps, and
/// nothing downstream may read it as evidence of who owns a captured artifact
/// (plan `2026-09-22-plans-dir-is-a-single-path-so-a-multi-bound-device-cannot-author-per-tenant`
/// §2 D1). Trusting it costs nothing that matters because the thing it reads is
/// a device-local filesystem setting.
#[derive(Debug, Default, serde::Deserialize)]
struct PathSettingsQuery {
    /// Optional tenant UUID string. Omitted ⇒ the device-wide view.
    #[serde(default)]
    tenant_id: Option<String>,
}

/// GET /settings/paths[?tenant_id=<uuid>]
///
/// The `paths` section: the configured struct plus what each field resolves
/// to now (`commands::path_settings::PathSettingsView`) — the HTTP twin of the
/// `get_path_settings` Tauri command, so the UI Bridge can drive the section.
///
/// With `tenant_id`, `resolved.resolved_for_tenant` additionally carries the
/// three keyed directories (`plans_dir`, `plans_archive_dir`, `prompts_dir`)
/// resolved for THAT tenant — its own entry where it has one, the device-wide
/// scalar where it does not. Without it the response is byte-identical to the
/// one this route served before the settings were keyed, `resolved_for_tenant`
/// included: the field is absent rather than null.
async fn get_path_settings(
    Query(query): Query<PathSettingsQuery>,
) -> Result<
    Json<ApiResponse<crate::commands::path_settings::PathSettingsView>>,
    (StatusCode, Json<ApiResponse<()>>),
> {
    let view = spawn_blocking_tracked(move || {
        crate::commands::path_settings::view(query.tenant_id.as_deref())
    })
    .await
    .map_err(|e| {
        error!("Failed to get path settings: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Task failed: {}", e))),
        )
    })?;

    Ok(Json(ApiResponse::success(view)))
}

/// PUT /settings/paths
///
/// Body: a `commands::path_settings::PathSettingsPatch`. Blank strings are
/// stored as unset. **Absence never changes a stored value, for every field.**
/// The five scalar path fields read `null` as unset and a string as set, so an
/// omitted scalar SURVIVES — do not re-send one to preserve it, which is the
/// lost update the patch retired. The four keyed maps
/// (`plans_dir_by_tenant`, `plans_archive_dir_by_tenant`,
/// `prompts_dir_by_tenant`, `repo_checkouts`) are **merged**: absent or `null`
/// leaves the stored map untouched, and `{}` is a deliberate clear.
///
/// That merge is a **server-side** guarantee, and it replaces a claim that was
/// never true of this route. The doc here used to say "fields the caller does
/// not show round-trip untouched", but the save was a whole-struct replace and
/// the preservation lived in the React helper — so a `PUT` from an agent or a
/// script that omitted `repo_checkouts` erased it. Answers the fresh **device**
/// view; ask `GET` with a `tenant_id` for a tenant's resolution.
async fn save_path_settings(
    Json(payload): Json<crate::commands::path_settings::PathSettingsPatch>,
) -> Result<
    Json<ApiResponse<crate::commands::path_settings::PathSettingsView>>,
    (StatusCode, Json<ApiResponse<()>>),
> {
    let result = spawn_blocking_tracked(move || crate::commands::path_settings::save(payload))
        .await
        .map_err(|e| {
            error!("Failed to save path settings: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Task failed: {}", e))),
            )
        })?;

    match result {
        Ok(view) => {
            info!("Path settings saved via HTTP");
            Ok(Json(ApiResponse::success(view)))
        }
        Err(e) => {
            error!("Failed to save path settings: {}", e);
            Err((StatusCode::INTERNAL_SERVER_ERROR, Json(api_error(e))))
        }
    }
}

// ============================================================================
// Routes
// ============================================================================

pub fn routes() -> Router<Arc<ApiState>> {
    Router::new()
        // General settings
        .route(
            "/settings/general",
            get(get_general_settings).put(save_general_settings),
        )
        // App mode
        .route("/settings/app-mode", get(get_app_mode).put(save_app_mode))
        // AI settings
        .route("/settings/ai", get(get_ai_settings).put(save_ai_settings))
        .route("/settings/ai/test-connection", post(test_ai_connection))
        .route(
            "/settings/ai/path-prediction",
            post(save_ai_path_prediction_enabled),
        )
        .route("/settings/ai/api-key", post(save_ai_api_key))
        .route("/settings/ai/api-key/{provider}", delete(delete_ai_api_key))
        .route("/settings/ai/has-key/{provider}", get(has_ai_api_key))
        // Multi-account Claude config dirs (used by `pick_best_account` in
        // `account_selection_mode = "least_usage"`)
        .route(
            "/settings/claude-config-dirs",
            get(get_claude_config_dirs_setting).put(save_claude_config_dirs_setting),
        )
        // Agentic settings
        .route(
            "/settings/agentic",
            get(get_agentic_settings).put(save_agentic_settings),
        )
        // Debug settings
        .route(
            "/settings/debug",
            get(get_debug_settings).put(save_debug_settings),
        )
        // Playwright settings
        .route(
            "/settings/playwright",
            get(get_playwright_settings).put(save_playwright_settings),
        )
        .route(
            "/settings/playwright/has-password",
            get(has_playwright_password),
        )
        .route(
            "/settings/playwright/password",
            delete(delete_playwright_password),
        )
        // Self-healing settings
        .route(
            "/settings/self-healing",
            get(get_self_healing_settings).put(save_self_healing_settings),
        )
        .route(
            "/settings/self-healing/api-key",
            post(save_self_healing_api_key),
        )
        .route(
            "/settings/self-healing/api-key/{provider}",
            delete(delete_self_healing_api_key),
        )
        .route(
            "/settings/self-healing/has-key/{provider}",
            get(has_self_healing_api_key),
        )
        // Mobile settings
        .route(
            "/settings/mobile",
            get(get_mobile_settings).put(save_mobile_settings),
        )
        // Path settings (plans / prompts / workspace / dev-logs dirs) —
        // configured + resolved view
        .route(
            "/settings/paths",
            get(get_path_settings).put(save_path_settings),
        )
        // Accessibility settings
        .route("/settings/accessibility", get(get_accessibility_settings))
        // Browser origins the loopback API admits as `trusted`
        // (`mcp::origin_guard`; re-read per request, no restart).
        .route(
            "/settings/api/allowed-origins",
            get(get_allowed_origins_setting).put(save_allowed_origins_setting),
        )
        // UI Bridge discovery — user-configurable port list
        .route(
            "/settings/discovery-ports",
            get(get_discovery_ports_setting).put(save_discovery_ports_setting),
        )
        // Storage
        .route("/settings/storage", get(get_storage_info))
        .route("/settings/storage/cleanup", post(cleanup_storage))
        .route("/settings/storage/clear-all", post(clear_all_storage))
        // Device info
        .route("/settings/device-info", get(get_device_info))
        // Backup
        .route("/settings/backup/summary", get(get_backup_summary))
        .route("/settings/backup/export", post(export_all_data))
        .route("/settings/backup/import", post(import_all_data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{AccountSelectionMode, AiSettings, ClaudeCliSettings};
    use serde_json::json;

    /// A stored document whose every field under test differs from its serde
    /// default, so "kept" and "reset to default" can never agree by accident.
    /// Built in memory — no test here reads or writes the machine's
    /// `settings.json` or `claude-accounts.json`.
    fn stored() -> AiSettings {
        let mut s: AiSettings = serde_json::from_value(json!({
            "provider": "claude_cli",
            "claude_cli": {
                "execution_mode": "native",
                "custom_path": null,
                "timeout_seconds": 600
            },
            "claude_api": {"model": "m", "max_tokens": 1000}
        }))
        .expect("minimal AiSettings decodes");
        s.claude_cli = ClaudeCliSettings {
            config_dir: Some("/home/u/.claude-work".to_string()),
            account_selection_mode: AccountSelectionMode::Manual,
            account_selection_pinned: true,
            auto_migrate_on_token_exhaustion: !s.claude_cli.auto_migrate_on_token_exhaustion,
            ..s.claude_cli
        };
        s.git_op_federation_enabled = false;
        s.compression.enabled = !s.compression.enabled;
        s
    }

    #[test]
    fn put_ai_settings_absent_roster_fields_keep_stored() {
        let stored = stored();
        // The shape qontinui-web sends: a claude_cli block with neither the
        // mode nor the pin, and no config_dir either.
        let body = json!({
            "provider": "claude_cli",
            "claude_cli": {"execution_mode": "auto", "timeout_seconds": 900},
            "claude_api": {"model": "m2", "max_tokens": 2000}
        });
        let merged = apply_ai_settings_patch(&stored, body).unwrap();
        assert_eq!(
            merged.claude_cli.account_selection_mode,
            AccountSelectionMode::Manual
        );
        assert!(merged.claude_cli.account_selection_pinned);
        assert_eq!(
            merged.claude_cli.config_dir.as_deref(),
            Some("/home/u/.claude-work")
        );
        assert_eq!(
            merged.claude_cli.auto_migrate_on_token_exhaustion,
            stored.claude_cli.auto_migrate_on_token_exhaustion
        );
        // The fields the body DID carry took effect.
        assert_eq!(merged.claude_cli.timeout_seconds, 900);
        assert_eq!(merged.claude_api.model, "m2");
    }

    #[test]
    fn put_ai_settings_explicit_roster_values_change_them() {
        let stored = stored();
        let body = json!({
            "claude_cli": {
                "account_selection_pinned": false,
                "account_selection_mode": "least_usage",
                "config_dir": null
            }
        });
        let merged = apply_ai_settings_patch(&stored, body).unwrap();
        assert!(!merged.claude_cli.account_selection_pinned);
        assert_eq!(
            merged.claude_cli.account_selection_mode,
            AccountSelectionMode::LeastUsage
        );
        assert_eq!(merged.claude_cli.config_dir, None, "explicit null clears");
        // Siblings in the same object the body did not name are kept.
        assert_eq!(merged.claude_cli.timeout_seconds, 600);
    }

    #[test]
    fn put_ai_settings_absent_top_level_fields_keep_stored() {
        let stored = stored();
        let merged = apply_ai_settings_patch(&stored, json!({"provider": "claude_api"})).unwrap();
        assert!(
            !merged.git_op_federation_enabled,
            "an omitted git_op_federation_enabled must not re-enable federation"
        );
        assert_eq!(merged.compression.enabled, stored.compression.enabled);
        assert!(matches!(
            merged.provider,
            crate::settings::AiProvider::ClaudeApi
        ));

        // An empty body is a no-op.
        let same = apply_ai_settings_patch(&stored, json!({})).unwrap();
        assert_eq!(
            serde_json::to_value(&same).unwrap(),
            serde_json::to_value(&stored).unwrap()
        );
    }

    #[test]
    fn put_ai_settings_echoed_view_keys_are_harmless() {
        let stored = stored();
        let view = crate::settings::AiSettingsView::from_parts(
            stored.clone(),
            (
                AccountSelectionMode::HighestExpectedUsage,
                crate::claude_accounts::AccountSelectionSource::Fleet,
                Some(AccountSelectionMode::HighestExpectedUsage),
            ),
            true,
        );
        let body = serde_json::to_value(&view).unwrap();
        assert_eq!(body["fleet_account_selection_answered"], true);
        assert_eq!(
            body["fleet_account_selection_mode"],
            "highest_expected_usage"
        );
        assert_eq!(
            body["effective_account_selection_mode"],
            "highest_expected_usage"
        );
        assert_eq!(body["account_selection_source"], "fleet");
        let merged = apply_ai_settings_patch(&stored, body).unwrap();
        // The EFFECTIVE mode in the view must not be written as the local one.
        assert_eq!(
            merged.claude_cli.account_selection_mode,
            AccountSelectionMode::Manual
        );
        let merged_json = serde_json::to_value(&merged).unwrap();
        assert!(merged_json
            .get("effective_account_selection_mode")
            .is_none());
        assert!(merged_json.get("account_selection_source").is_none());
        assert!(merged_json.get("fleet_account_selection_mode").is_none());
        assert!(merged_json
            .get("fleet_account_selection_answered")
            .is_none());
    }

    #[test]
    fn ai_settings_view_serializes_an_unanswered_fleet_domain() {
        let view = crate::settings::AiSettingsView::from_parts(
            stored(),
            (
                AccountSelectionMode::Manual,
                crate::claude_accounts::AccountSelectionSource::Local,
                None,
            ),
            false,
        );
        let body = serde_json::to_value(&view).unwrap();
        // `false` must be SENT, not skipped: an absent key reads as an older
        // runner on the client, which keeps the provisional `local`.
        assert_eq!(body["fleet_account_selection_answered"], false);
        assert!(body["fleet_account_selection_mode"].is_null());
        assert_eq!(body["account_selection_source"], "local");
    }

    #[test]
    fn put_ai_settings_bad_shape_is_a_body_error() {
        let stored = stored();
        for body in [
            json!({"claude_cli": {"timeout_seconds": "x"}}),
            json!([1, 2]),
            json!({"claude_cli": {"account_selection_mode": "nope"}}),
        ] {
            assert!(
                matches!(
                    apply_ai_settings_patch(&stored, body.clone()),
                    Err(PutAiSettingsError::InvalidBody(_))
                ),
                "a bad body is the caller's fault (422), not the server's: {body}"
            );
        }
    }

    #[test]
    fn put_ai_settings_accepts_every_known_selection_mode() {
        let stored = stored();
        for mode in AccountSelectionMode::ALL {
            let body = json!({"claude_cli": {"account_selection_mode": mode.as_str()}});
            let saved =
                apply_ai_settings_patch(&stored, body).expect("a known mode is a valid body");
            assert_eq!(saved.claude_cli.account_selection_mode, mode);
        }
    }

    #[test]
    fn merge_keep_absent_rules() {
        let base = json!({"a": {"b": 1, "c": 2}, "d": 3, "e": {"f": 4}});
        let patch = json!({"a": {"b": 10}, "e": null, "g": 5});
        assert_eq!(
            merge_json_patch_keep_absent(base, patch),
            json!({"a": {"b": 10, "c": 2}, "d": 3, "e": null, "g": 5})
        );
        // A non-object patch value replaces an object base value wholesale.
        assert_eq!(
            merge_json_patch_keep_absent(json!({"a": {"b": 1}}), json!({"a": 7})),
            json!({"a": 7})
        );
    }

    /// Released clients still send the two switches nothing ever read.
    #[test]
    fn a_general_save_with_the_two_removed_switches_is_accepted() {
        let body = json!({
            "auto_load_last_config": true,
            "include_summary_step_by_default": false,
            "preflight_check_enabled": false,
            "session_auto_fix_on_failure": false
        });
        let saved: GeneralSettingsPayload = serde_json::from_value(body).unwrap();
        assert!(saved.auto_load_last_config && !saved.include_summary_step_by_default);
    }
}
