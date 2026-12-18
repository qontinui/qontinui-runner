//! HTTP API handlers for the trigger system.
//!
//! CRUD operations, enable/disable, test, history, and webhook ingestion.

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Json,
};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{info, warn};

/// Query parameters for history filtering.
#[derive(Debug, serde::Deserialize)]
pub struct HistoryQuery {
    #[serde(default = "default_history_limit")]
    pub limit: u32,
    pub action: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
}

fn default_history_limit() -> u32 {
    100
}

use crate::mcp::scheduler::invalid_schedule;
use crate::mcp::types::{api_error, ApiResponse, ApiState};
use crate::trigger_system::types::*;

// ============================================================================
// Routes
// ============================================================================

pub fn routes() -> axum::Router<Arc<ApiState>> {
    use axum::routing::{get, post, put};

    axum::Router::new()
        .route("/triggers", get(list_triggers).post(create_trigger))
        .route(
            "/triggers/{id}",
            get(get_trigger).put(update_trigger).delete(delete_trigger),
        )
        .route("/triggers/{id}/enabled", put(set_enabled))
        .route("/triggers/{id}/test", post(test_trigger))
        .route("/triggers/{id}/history", get(get_history))
        .route("/triggers/webhook/{id}", post(webhook_ingestion))
        .route("/triggers/status", get(get_status))
}

// ============================================================================
// CRUD Handlers
// ============================================================================

/// List all triggers.
async fn list_triggers(
    State(state): State<Arc<ApiState>>,
) -> Json<ApiResponse<Vec<WorkflowTrigger>>> {
    match state.app_state.pg_db.get_all_triggers().await {
        Ok(triggers) => Json(ApiResponse::success(triggers)),
        Err(e) => Json(ApiResponse::error(format!(
            "Failed to list triggers: {}",
            e
        ))),
    }
}

/// Refuse a trigger config whose watcher could never start, before it is stored.
///
/// Only the `Schedule` watcher parses its config up front. Registration after the
/// write cannot do this job: its failure can only be logged, because the row is
/// already stored.
fn validate_trigger_config(config: &TriggerConfig) -> Result<(), String> {
    match config {
        TriggerConfig::Schedule {
            cron_expression,
            timezone,
        } => crate::trigger_system::watchers::schedule::parse_schedule_config(
            cron_expression,
            timezone,
        )
        .map(|_| ()),
        _ => Ok(()),
    }
}

/// Create a new trigger.
async fn create_trigger(
    State(state): State<Arc<ApiState>>,
    Json(request): Json<CreateTriggerRequest>,
) -> Result<(StatusCode, Json<ApiResponse<WorkflowTrigger>>), (StatusCode, Json<ApiResponse<()>>)> {
    validate_trigger_config(&request.trigger_config)
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(invalid_schedule(e))))?;

    // Derive trigger_type from config
    let trigger_type = match &request.trigger_config {
        TriggerConfig::Webhook { .. } => "webhook",
        TriggerConfig::FileWatch { .. } => "file_watch",
        TriggerConfig::WorkflowChain { .. } => "workflow_chain",
        TriggerConfig::GitEvent { .. } => "git_event",
        TriggerConfig::HealthCheck { .. } => "health_check",
        TriggerConfig::Schedule { .. } => "schedule",
        TriggerConfig::TicketSync { .. } => "ticket_sync",
    };

    let now = chrono::Utc::now();
    let trigger = WorkflowTrigger {
        id: uuid::Uuid::new_v4().to_string(),
        name: request.name,
        description: request.description,
        trigger_type: trigger_type.to_string(),
        trigger_config: request.trigger_config,
        workflow_id: request.workflow_id,
        workflow_overrides: request.workflow_overrides,
        conditions: request.conditions,
        debounce_ms: request.debounce_ms,
        cooldown_seconds: request.cooldown_seconds,
        max_concurrent: request.max_concurrent,
        retry_count: request.retry_count,
        retry_delay_seconds: request.retry_delay_seconds,
        enabled: true,
        last_triggered_at: None,
        last_execution_id: None,
        trigger_count: 0,
        created_at: now,
        updated_at: now,
    };

    state
        .app_state
        .pg_db
        .create_trigger(&trigger)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to create trigger: {}", e))),
            )
        })?;

    // Register watcher if service is running
    if let Some(service) = crate::trigger_system::get_trigger_service().await {
        if let Err(e) = service.register_watcher(&trigger).await {
            warn!("Failed to register watcher for new trigger: {}", e);
        }
    }

    Ok((StatusCode::CREATED, Json(ApiResponse::success(trigger))))
}

/// Get a single trigger.
async fn get_trigger(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<ApiResponse<WorkflowTrigger>> {
    match state.app_state.pg_db.get_trigger(&id).await {
        Ok(Some(trigger)) => Json(ApiResponse::success(trigger)),
        Ok(None) => Json(ApiResponse::error(format!("Trigger not found: {}", id))),
        Err(e) => Json(ApiResponse::error(format!("Failed to get trigger: {}", e))),
    }
}

/// Update a trigger.
async fn update_trigger(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    Json(request): Json<UpdateTriggerRequest>,
) -> Json<ApiResponse<WorkflowTrigger>> {
    let mut trigger = match state.app_state.pg_db.get_trigger(&id).await {
        Ok(Some(t)) => t,
        Ok(None) => return Json(ApiResponse::error(format!("Trigger not found: {}", id))),
        Err(e) => return Json(ApiResponse::error(format!("Failed to get trigger: {}", e))),
    };

    // Apply updates
    if let Some(name) = request.name {
        trigger.name = name;
    }
    if let Some(desc) = request.description {
        trigger.description = desc;
    }
    if let Some(config) = request.trigger_config {
        if let Err(e) = validate_trigger_config(&config) {
            return Json(invalid_schedule(e));
        }
        trigger.trigger_type = match &config {
            TriggerConfig::Webhook { .. } => "webhook".to_string(),
            TriggerConfig::FileWatch { .. } => "file_watch".to_string(),
            TriggerConfig::WorkflowChain { .. } => "workflow_chain".to_string(),
            TriggerConfig::GitEvent { .. } => "git_event".to_string(),
            TriggerConfig::HealthCheck { .. } => "health_check".to_string(),
            TriggerConfig::Schedule { .. } => "schedule".to_string(),
            TriggerConfig::TicketSync { .. } => "ticket_sync".to_string(),
        };
        trigger.trigger_config = config;
    }
    // PATCH semantics: providing workflow_id sets it; omitting leaves it
    // unchanged. There is no way to clear workflow_id to NULL via this
    // PATCH endpoint — supervision rows are created via the bootstrap
    // path, not via the HTTP API, and existing trigger-spawn rows have
    // no use-case for becoming "untargeted".
    if let Some(wf_id) = request.workflow_id {
        trigger.workflow_id = Some(wf_id);
    }
    if let Some(overrides) = request.workflow_overrides {
        trigger.workflow_overrides = overrides;
    }
    if let Some(conditions) = request.conditions {
        trigger.conditions = conditions;
    }
    if let Some(debounce) = request.debounce_ms {
        trigger.debounce_ms = debounce;
    }
    if let Some(cooldown) = request.cooldown_seconds {
        trigger.cooldown_seconds = cooldown;
    }
    if let Some(max_concurrent) = request.max_concurrent {
        trigger.max_concurrent = max_concurrent;
    }
    if let Some(retry_count) = request.retry_count {
        trigger.retry_count = retry_count;
    }
    if let Some(retry_delay_seconds) = request.retry_delay_seconds {
        trigger.retry_delay_seconds = retry_delay_seconds;
    }

    trigger.updated_at = chrono::Utc::now();

    match state.app_state.pg_db.update_trigger(&trigger).await {
        Ok(()) => {
            // Re-register watcher if trigger is enabled (config may have changed)
            if trigger.enabled {
                if let Some(service) = crate::trigger_system::get_trigger_service().await {
                    if let Err(e) = service.register_watcher(&trigger).await {
                        warn!("Failed to re-register watcher after update: {}", e);
                    }
                }
            }
            Json(ApiResponse::success(trigger))
        }
        Err(e) => Json(ApiResponse::error(format!(
            "Failed to update trigger: {}",
            e
        ))),
    }
}

/// Delete a trigger.
async fn delete_trigger(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<ApiResponse<()>> {
    // Unregister the watcher first
    if let Some(service) = crate::trigger_system::get_trigger_service().await {
        service.unregister_watcher(&id).await;
    }

    match state.app_state.pg_db.delete_trigger(&id).await {
        Ok(()) => Json(ApiResponse::success(())),
        Err(e) => Json(ApiResponse::error(format!(
            "Failed to delete trigger: {}",
            e
        ))),
    }
}

/// Enable or disable a trigger.
async fn set_enabled(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    Json(request): Json<SetEnabledRequest>,
) -> Json<ApiResponse<()>> {
    match state
        .app_state
        .pg_db
        .set_trigger_enabled(&id, request.enabled)
        .await
    {
        Ok(()) => {
            info!(
                "Trigger {} {}",
                id,
                if request.enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            );

            // Register or unregister watcher based on enabled state
            if let Some(service) = crate::trigger_system::get_trigger_service().await {
                if request.enabled {
                    // Re-register the watcher
                    if let Ok(Some(trigger)) = state.app_state.pg_db.get_trigger(&id).await {
                        if let Err(e) = service.register_watcher(&trigger).await {
                            warn!("Failed to register watcher after enable: {}", e);
                        }
                    }
                } else {
                    // Unregister the watcher
                    service.unregister_watcher(&id).await;
                }
            }

            Json(ApiResponse::success(()))
        }
        Err(e) => Json(ApiResponse::error(format!(
            "Failed to set trigger enabled: {}",
            e
        ))),
    }
}

/// Dry-run: evaluate conditions without spawning a workflow.
async fn test_trigger(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<ApiResponse<serde_json::Value>> {
    let trigger = match state.app_state.pg_db.get_trigger(&id).await {
        Ok(Some(t)) => t,
        Ok(None) => return Json(ApiResponse::error(format!("Trigger not found: {}", id))),
        Err(e) => return Json(ApiResponse::error(e)),
    };

    // Create a test event
    let event = crate::trigger_system::types::TriggerEvent {
        trigger_id: id.clone(),
        event_type: "test".to_string(),
        event_data: serde_json::json!({"test": true}),
        variables: HashMap::new(),
        chain_depth: 0,
    };

    // Evaluate without executing
    let service = crate::trigger_system::get_trigger_service().await;
    let result = if let Some(service) = service {
        let eval = service.evaluator().evaluate(&trigger, &event).await;
        serde_json::json!({
            "would_execute": eval.should_execute(),
            "action": eval.action_name(),
            "trigger_name": trigger.name,
            "workflow_id": trigger.workflow_id,
        })
    } else {
        serde_json::json!({
            "error": "Trigger service not running",
            "trigger_name": trigger.name,
        })
    };

    Json(ApiResponse::success(result))
}

/// Get trigger execution history with optional filtering.
async fn get_history(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> Json<ApiResponse<Vec<TriggerHistoryEntry>>> {
    // Parse since/until at the HTTP boundary so the DB layer can bind
    // them as native TIMESTAMPTZ values (no `::TIMESTAMPTZ` casts).
    let since = match query
        .since
        .as_deref()
        .map(|s| chrono::DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&chrono::Utc)))
    {
        Some(Ok(d)) => Some(d),
        Some(Err(e)) => {
            return Json(ApiResponse::error(format!(
                "Invalid `since` (expected RFC3339): {}",
                e
            )));
        }
        None => None,
    };
    let until = match query
        .until
        .as_deref()
        .map(|s| chrono::DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&chrono::Utc)))
    {
        Some(Ok(d)) => Some(d),
        Some(Err(e)) => {
            return Json(ApiResponse::error(format!(
                "Invalid `until` (expected RFC3339): {}",
                e
            )));
        }
        None => None,
    };

    match state
        .app_state
        .pg_db
        .get_trigger_history_filtered(&id, query.limit, query.action.as_deref(), since, until)
        .await
    {
        Ok(entries) => Json(ApiResponse::success(entries)),
        Err(e) => Json(ApiResponse::error(format!("Failed to get history: {}", e))),
    }
}

/// Webhook ingestion endpoint.
///
/// External services POST to `/triggers/webhook/{trigger_id}` to fire webhook triggers.
async fn webhook_ingestion(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<ApiResponse<serde_json::Value>>) {
    // Load the trigger
    let trigger = match state.app_state.pg_db.get_trigger(&id).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(ApiResponse::error(format!("Trigger not found: {}", id))),
            )
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse::error(e)),
            )
        }
    };

    // Verify it's a webhook trigger
    let (secret, payload_filter, variable_mapping) = match &trigger.trigger_config {
        TriggerConfig::Webhook {
            secret,
            payload_filter,
            variable_mapping,
        } => (
            secret.clone(),
            payload_filter.clone(),
            variable_mapping.clone(),
        ),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::error("Trigger is not a webhook type")),
            )
        }
    };

    // Verify HMAC signature if secret is configured
    if let Some(ref secret) = secret {
        // HTTP headers are case-insensitive per RFC 7230
        let signature = headers
            .iter()
            .find(|(name, _)| name.as_str().eq_ignore_ascii_case("x-hub-signature-256"))
            .and_then(|(_, value)| value.to_str().ok());

        match signature {
            Some(sig) => {
                if !crate::trigger_system::watchers::webhook::verify_hmac_signature(
                    secret, &body, sig,
                ) {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(ApiResponse::error("Invalid webhook signature")),
                    );
                }
            }
            None => {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(ApiResponse::error(
                        "Missing X-Hub-Signature-256 header (secret is configured)",
                    )),
                )
            }
        }
    }

    // Parse body as JSON
    let payload: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::error(format!("Invalid JSON body: {}", e))),
            )
        }
    };

    // Apply payload filter
    if let Some(ref filter) = payload_filter {
        if !crate::trigger_system::watchers::webhook::matches_payload_filter(&payload, filter) {
            info!(
                "Webhook for trigger '{}' filtered out by payload_filter",
                trigger.name
            );
            return (
                StatusCode::OK,
                Json(ApiResponse::success(serde_json::json!({
                    "action": "filtered",
                    "message": "Payload did not match filter"
                }))),
            );
        }
    }

    // Extract variables from payload
    let variables =
        crate::trigger_system::watchers::webhook::extract_variables(&payload, &variable_mapping);

    // Send event to trigger service
    let event = crate::trigger_system::types::TriggerEvent {
        trigger_id: id.clone(),
        event_type: "webhook_received".to_string(),
        event_data: payload,
        variables,
        chain_depth: 0,
    };

    match crate::trigger_system::service::send_trigger_event(event).await {
        Ok(()) => (
            StatusCode::ACCEPTED,
            Json(ApiResponse::success(serde_json::json!({
                "action": "accepted",
                "trigger_id": id,
            }))),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiResponse::error(format!(
                "Failed to process webhook: {}",
                e
            ))),
        ),
    }
}

/// Get overall trigger system status.
async fn get_status(State(_state): State<Arc<ApiState>>) -> Json<ApiResponse<TriggerSystemStatus>> {
    match crate::trigger_system::get_trigger_service().await {
        Some(service) => {
            let status = service.get_status().await;
            Json(ApiResponse::success(status))
        }
        None => Json(ApiResponse::success(TriggerSystemStatus {
            running: false,
            total_triggers: 0,
            enabled_triggers: 0,
            active_watchers: 0,
            active_executions: 0,
            dropped_events: 0,
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_trigger_config_refuses_a_schedule_its_watcher_could_not_start() {
        let schedule = |cron: &str, timezone: &str| TriggerConfig::Schedule {
            cron_expression: cron.to_string(),
            timezone: timezone.to_string(),
        };
        assert_eq!(
            validate_trigger_config(&schedule("0 9 * * 1-5", "UTC")),
            Ok(())
        );
        let bad_cron = validate_trigger_config(&schedule("30 6 * * 8", "UTC")).unwrap_err();
        assert!(bad_cron.contains("invalid day-of-week '8'"), "{bad_cron}");
        let bad_zone = validate_trigger_config(&schedule("0 3 * * *", "Mars/Olympus")).unwrap_err();
        assert!(bad_zone.contains("Mars/Olympus"), "{bad_zone}");
    }

    /// Both routes must refuse BEFORE the write: registration after it can only
    /// log, so a late refusal stores a trigger that never fires. An update
    /// validates only a config it was sent.
    #[test]
    fn the_trigger_api_validates_a_config_before_storing_it() {
        let src = include_str!("triggers.rs");
        let handler_body = |handler: &str| {
            let (_, body) = src.split_once(handler).expect(handler);
            body.split_once("\n}\n")
                .expect("handler ends")
                .0
                .to_string()
        };
        let create = handler_body("async fn create_trigger(");
        let validated = create
            .find("validate_trigger_config(&request.trigger_config)")
            .expect("create validates the config");
        assert!(
            validated
                < create
                    .find(".create_trigger(&trigger)")
                    .expect("create writes")
        );
        // The statement must refuse: a call whose result is dropped stores the row.
        let statement = create
            .get(validated..)
            .expect("find returns a char boundary")
            .split_once(';')
            .expect("statement ends")
            .0;
        assert!(
            statement.contains("BAD_REQUEST") && statement.ends_with('?'),
            "{statement}"
        );

        let update = handler_body("async fn update_trigger(");
        let (sent, _) = update
            .split_once("trigger.trigger_config = config;")
            .expect("update applies a sent config");
        let (_, sent) = sent
            .rsplit_once("if let Some(config) = request.trigger_config {")
            .expect("the apply is guarded on a sent config");
        let (_, refusal) = sent
            .split_once("validate_trigger_config(&config)")
            .expect("update validates a sent config");
        assert!(refusal.contains("return Json(invalid_schedule(e));"));
    }
}
