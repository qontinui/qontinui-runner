//! AI Context CRUD handlers for MCP API
//!
//! Provides HTTP handlers for managing AI contexts (user, project, builtin):
//! list, create, update, delete, duplicate, categories, tags, enable/disable,
//! and web sync approval/dismissal.

use axum::{extract::State, http::StatusCode, response::Json};
use serde::Deserialize;
use std::sync::Arc;
use tracing::{error, info, warn};

use crate::context;
use crate::mcp::types::{api_error, ApiResponse, ApiState};

// ============================================================================
// Observation memory (prompt injection)
// ============================================================================

/// Fetch observation memory and render it as a prompt section.
///
/// The fetch half of what used to live in `context::resolution`: that
/// module is now a pure formatter, so the PostgreSQL read sits here,
/// beside the handlers that already own a `PgDb`.
///
/// Accepts either a `project_id` (project-scoped retrieval) or a
/// `search_query` (e.g. workflow name) for relevance-based retrieval.
/// Returns `None` when neither is usable, PG is unavailable, or nothing
/// was found.
pub async fn format_observation_memory_for_prompt(
    pg_db: &crate::database::pg::PgDb,
    project_id: Option<&str>,
    search_query: Option<&str>,
) -> Option<String> {
    let observations = if let Some(pid) = project_id.filter(|s| !s.is_empty()) {
        pg_db
            .get_project_context(pid, None, 15)
            .await
            .unwrap_or_default()
    } else if let Some(query) = search_query.filter(|s| !s.is_empty()) {
        pg_db
            .search_observations(query, None, 10)
            .await
            .unwrap_or_default()
    } else {
        return None;
    };

    let summaries: Vec<context::ObservationSummary> = observations
        .into_iter()
        .map(|o| context::ObservationSummary {
            id: o.id,
            title: o.title,
            content_preview: o.content_preview,
            observation_type: o.observation_type,
            topic_key: o.topic_key,
            revision_count: o.revision_count,
        })
        .collect();

    context::format_observation_memory_for_prompt(&summaries)
}

// ============================================================================
// Request Types
// ============================================================================

/// Request body for creating a context
#[derive(Debug, Deserialize)]
pub struct CreateContextRequest {
    pub name: String,
    pub content: String,
    pub category: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(rename = "autoInclude")]
    pub auto_include: Option<context::ContextAutoInclude>,
}

/// Request body for updating a context
#[derive(Debug, Deserialize)]
pub struct UpdateContextRequest {
    pub name: Option<String>,
    pub content: Option<String>,
    pub category: Option<Option<String>>,
    pub tags: Option<Vec<String>>,
    #[serde(rename = "autoInclude")]
    pub auto_include: Option<Option<context::ContextAutoInclude>>,
}

/// Request body for duplicating a context
#[derive(Debug, Deserialize)]
pub struct DuplicateContextRequest {
    #[serde(rename = "targetScope")]
    pub target_scope: String,
}

/// Request body for creating a context from a file path
#[derive(Debug, Deserialize)]
pub struct CreateContextFromFileRequest {
    pub file_path: String,
    pub name: Option<String>,
    pub category: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

// ============================================================================
// Helpers
// ============================================================================

/// Convert Context to ContextWithMetadata
fn context_to_with_metadata(
    ctx: context::Context,
    scope: context::ContextScope,
    library: &context::UserContextLibrary,
) -> context::ContextWithMetadata {
    let metadata = library.metadata.iter().find(|m| m.context_id == ctx.id);

    context::ContextWithMetadata {
        context: ctx,
        scope,
        enabled: metadata.map(|m| m.enabled).unwrap_or(true),
        use_count: metadata.map(|m| m.use_count).unwrap_or(0),
        last_used_at: metadata.and_then(|m| m.last_used_at.clone()),
        web_sync_status: metadata.and_then(|m| m.web_sync_status.clone()),
    }
}

// ============================================================================
// Handlers
// ============================================================================

/// GET /contexts - List all contexts from all scopes
pub async fn list_all_contexts(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<Vec<context::ContextWithMetadata>>>, (StatusCode, Json<ApiResponse<()>>)>
{
    let library = context::load_user_context_library();
    let mut all_contexts: Vec<context::ContextWithMetadata> = Vec::new();

    // Add project contexts from loaded config (if any)
    if let Ok(config_lock) = state.app_state.current_config.lock() {
        if let Some(ref config) = *config_lock {
            for ctx in context::get_project_contexts_from_config(&config.contexts) {
                all_contexts.push(context_to_with_metadata(
                    ctx,
                    context::ContextScope::Project,
                    &library,
                ));
            }
        }
    }

    // Add user contexts
    for ctx in context::get_all_user_contexts() {
        all_contexts.push(context_to_with_metadata(
            ctx,
            context::ContextScope::User,
            &library,
        ));
    }

    // Add builtin contexts
    for ctx in context::get_builtin_contexts() {
        all_contexts.push(context_to_with_metadata(
            ctx,
            context::ContextScope::Builtin,
            &library,
        ));
    }

    Ok(Json(ApiResponse::success(all_contexts)))
}

/// GET /contexts/categories - List all unique categories
pub async fn list_context_categories(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<Vec<String>>>, (StatusCode, Json<ApiResponse<()>>)> {
    let mut categories = context::get_user_context_categories();

    // Add categories from project contexts
    if let Ok(config_lock) = state.app_state.current_config.lock() {
        if let Some(ref config) = *config_lock {
            for ctx in context::get_project_contexts_from_config(&config.contexts) {
                if let Some(cat) = ctx.category {
                    if !categories.contains(&cat) {
                        categories.push(cat);
                    }
                }
            }
        }
    }

    // Add categories from builtin contexts
    for ctx in context::get_builtin_contexts() {
        if let Some(cat) = ctx.category {
            if !categories.contains(&cat) {
                categories.push(cat);
            }
        }
    }

    categories.sort();
    categories.dedup();

    Ok(Json(ApiResponse::success(categories)))
}

/// GET /contexts/tags - List all unique tags
pub async fn list_context_tags(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<Vec<String>>>, (StatusCode, Json<ApiResponse<()>>)> {
    let library = context::load_user_context_library();
    let mut tags: Vec<String> = Vec::new();

    // Collect tags from user contexts
    for ctx in &library.contexts {
        for tag in &ctx.tags {
            if !tags.contains(tag) {
                tags.push(tag.clone());
            }
        }
    }

    // Collect tags from project contexts
    if let Ok(config_lock) = state.app_state.current_config.lock() {
        if let Some(ref config) = *config_lock {
            for ctx in context::get_project_contexts_from_config(&config.contexts) {
                for tag in ctx.tags {
                    if !tags.contains(&tag) {
                        tags.push(tag);
                    }
                }
            }
        }
    }

    // Collect tags from builtin contexts
    for ctx in context::get_builtin_contexts() {
        for tag in ctx.tags {
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
    }

    tags.sort();

    Ok(Json(ApiResponse::success(tags)))
}

/// Why the project contexts were not changed.
#[derive(Debug, PartialEq)]
enum ProjectContextError {
    /// `change` refused, for example because there is no such context.
    NotChanged(String),
    NotSaved(String),
}

/// Apply `change` to the project contexts of `config` and of the file `save`
/// writes. `config` changes only after the file did: a failed save leaves both
/// as they were, instead of a change here that is undone by the next load.
fn change_project_contexts(
    config: &mut crate::config::QontinuiConfig,
    change: impl FnOnce(&mut Vec<serde_json::Value>) -> Result<(), String>,
    save: impl FnOnce(&crate::config::QontinuiConfig) -> Result<(), String>,
) -> Result<(), ProjectContextError> {
    // MUTANT C1: changes the memory first, and a failed save is only logged.
    change(&mut config.contexts).map_err(ProjectContextError::NotChanged)?;
    if let Err(e) = save(config) {
        warn!(
            "Failed to save config after changing project contexts: {}",
            e
        );
    }
    Ok(())
}

/// The answer for a failed [`change_project_contexts`]: a refused change with
/// `refused` as its status and lead, an unsaved one as "not `done`".
fn project_context_failure(
    error: ProjectContextError,
    refused: (StatusCode, &str),
    done: &str,
) -> (StatusCode, Json<ApiResponse<()>>) {
    match error {
        ProjectContextError::NotChanged(e) => {
            (refused.0, Json(api_error(format!("{}: {}", refused.1, e))))
        }
        ProjectContextError::NotSaved(e) => {
            warn!("Project context not {}: {}", done, e);
            // MUTANT C2: answers a change that was not saved as a success.
            (StatusCode::OK, Json(ApiResponse::success(())))
        }
    }
}

/// POST /contexts/{scope} - Create a new context
pub async fn create_context_handler(
    State(state): State<Arc<ApiState>>,
    axum::extract::Path(scope): axum::extract::Path<String>,
    Json(req): Json<CreateContextRequest>,
) -> Result<Json<ApiResponse<context::ContextWithMetadata>>, (StatusCode, Json<ApiResponse<()>>)> {
    match scope.as_str() {
        "project" => {
            // Project contexts are stored in the loaded config
            let ctx = {
                let mut config_lock = state.app_state.current_config.lock().map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(api_error(format!("Failed to lock config: {}", e))),
                    )
                })?;

                let config = config_lock.as_mut().ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(api_error(
                            "No project loaded. Please load a project configuration first.",
                        )),
                    )
                })?;

                // Create the context
                let ctx = context::create_project_context(
                    req.name,
                    req.content,
                    req.category,
                    req.tags,
                    req.auto_include,
                );

                // Add to config
                change_project_contexts(
                    config,
                    |contexts| context::add_project_context_to_config(contexts, ctx.clone()),
                    crate::mcp::shared::save_config_to_file,
                )
                .map_err(|e| {
                    project_context_failure(
                        e,
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Failed to add context to config",
                        ),
                        "created",
                    )
                })?;

                ctx
            }; // config_lock dropped here

            // Mark as pending sync to qontinui-web
            if let Err(e) =
                context::set_web_sync_status(&ctx.id, Some(context::WebSyncStatus::Pending))
            {
                warn!("Failed to set pending sync status for context: {}", e);
            }

            let library = context::load_user_context_library();
            Ok(Json(ApiResponse::success(context_to_with_metadata(
                ctx,
                context::ContextScope::Project,
                &library,
            ))))
        }
        "user" => {
            // User contexts are stored in the user library
            match context::create_user_context(
                req.name,
                req.content,
                req.category,
                req.tags,
                req.auto_include,
            ) {
                Ok(ctx) => {
                    let library = context::load_user_context_library();
                    Ok(Json(ApiResponse::success(context_to_with_metadata(
                        ctx,
                        context::ContextScope::User,
                        &library,
                    ))))
                }
                Err(e) => Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(api_error(format!("Failed to create context: {}", e))),
                )),
            }
        }
        "builtin" => Err((
            StatusCode::BAD_REQUEST,
            Json(api_error("Cannot create builtin contexts")),
        )),
        _ => Err((
            StatusCode::BAD_REQUEST,
            Json(api_error(format!("Invalid scope: {}", scope))),
        )),
    }
}

/// PUT /contexts/{scope}/{id} - Update a context
pub async fn update_context_handler(
    State(state): State<Arc<ApiState>>,
    axum::extract::Path((scope, id)): axum::extract::Path<(String, String)>,
    Json(req): Json<UpdateContextRequest>,
) -> Result<Json<ApiResponse<context::ContextWithMetadata>>, (StatusCode, Json<ApiResponse<()>>)> {
    match scope.as_str() {
        "project" => {
            // Project contexts are stored in the loaded config
            let updated_ctx = {
                let mut config_lock = state.app_state.current_config.lock().map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(api_error(format!("Failed to lock config: {}", e))),
                    )
                })?;

                let config = config_lock.as_mut().ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(api_error(
                            "No project loaded. Please load a project configuration first.",
                        )),
                    )
                })?;

                // Get the existing context
                let existing = context::get_project_context_from_config(&config.contexts, &id)
                    .ok_or_else(|| {
                        (
                            StatusCode::NOT_FOUND,
                            Json(api_error(format!("Context not found: {}", id))),
                        )
                    })?;

                // Create updated context
                let updated_ctx = context::Context {
                    id: existing.id,
                    name: req.name.unwrap_or(existing.name),
                    content: req.content.unwrap_or(existing.content),
                    category: req.category.unwrap_or(existing.category),
                    tags: req.tags.unwrap_or(existing.tags),
                    auto_include: req.auto_include.unwrap_or(existing.auto_include),
                    created_at: existing.created_at,
                    modified_at: chrono::Utc::now().to_rfc3339(),
                };

                // Update in config
                change_project_contexts(
                    config,
                    |contexts| {
                        context::update_project_context_in_config(contexts, updated_ctx.clone())
                    },
                    crate::mcp::shared::save_config_to_file,
                )
                .map_err(|e| {
                    project_context_failure(
                        e,
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Failed to update context",
                        ),
                        "updated",
                    )
                })?;

                updated_ctx
            }; // config_lock dropped here

            let library = context::load_user_context_library();
            Ok(Json(ApiResponse::success(context_to_with_metadata(
                updated_ctx,
                context::ContextScope::Project,
                &library,
            ))))
        }
        "user" => {
            // User contexts are stored in the user library
            match context::update_user_context(
                &id,
                req.name,
                req.content,
                req.category,
                req.tags,
                req.auto_include,
            ) {
                Ok(ctx) => {
                    let library = context::load_user_context_library();
                    Ok(Json(ApiResponse::success(context_to_with_metadata(
                        ctx,
                        context::ContextScope::User,
                        &library,
                    ))))
                }
                Err(e) => Err((
                    StatusCode::NOT_FOUND,
                    Json(api_error(format!("Context not found: {}", e))),
                )),
            }
        }
        "builtin" => Err((
            StatusCode::BAD_REQUEST,
            Json(api_error("Cannot update builtin contexts")),
        )),
        _ => Err((
            StatusCode::BAD_REQUEST,
            Json(api_error(format!("Invalid scope: {}", scope))),
        )),
    }
}

/// DELETE /contexts/{scope}/{id} - Delete a context
pub async fn delete_context_handler(
    State(state): State<Arc<ApiState>>,
    axum::extract::Path((scope, id)): axum::extract::Path<(String, String)>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    match scope.as_str() {
        "project" => {
            // Project contexts are stored in the loaded config
            let mut config_lock = state.app_state.current_config.lock().map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(api_error(format!("Failed to lock config: {}", e))),
                )
            })?;

            let config = config_lock.as_mut().ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(api_error(
                        "No project loaded. Please load a project configuration first.",
                    )),
                )
            })?;

            change_project_contexts(
                config,
                |contexts| context::delete_project_context_from_config(contexts, &id),
                crate::mcp::shared::save_config_to_file,
            )
            .map_err(|e| {
                project_context_failure(e, (StatusCode::NOT_FOUND, "Context not found"), "deleted")
            })?;

            Ok(Json(ApiResponse::success(())))
        }
        "user" => match context::delete_user_context(&id) {
            Ok(()) => Ok(Json(ApiResponse::success(()))),
            Err(e) => Err((
                StatusCode::NOT_FOUND,
                Json(api_error(format!("Context not found: {}", e))),
            )),
        },
        "builtin" => Err((
            StatusCode::BAD_REQUEST,
            Json(api_error("Cannot delete builtin contexts")),
        )),
        _ => Err((
            StatusCode::BAD_REQUEST,
            Json(api_error(format!("Invalid scope: {}", scope))),
        )),
    }
}

/// POST /contexts/{scope}/{id}/duplicate - Duplicate a context
pub async fn duplicate_context_handler(
    State(state): State<Arc<ApiState>>,
    axum::extract::Path((scope, id)): axum::extract::Path<(String, String)>,
    Json(req): Json<DuplicateContextRequest>,
) -> Result<Json<ApiResponse<context::ContextWithMetadata>>, (StatusCode, Json<ApiResponse<()>>)> {
    // Find the source context from the appropriate scope
    let source_ctx = match scope.as_str() {
        "builtin" => context::get_builtin_contexts()
            .into_iter()
            .find(|c| c.id == id),
        "project" => {
            // Try to find in project contexts
            let config_lock = state.app_state.current_config.lock().map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(api_error(format!("Failed to lock config: {}", e))),
                )
            })?;

            if let Some(ref config) = *config_lock {
                context::get_project_context_from_config(&config.contexts, &id)
            } else {
                None
            }
        }
        _ => context::get_user_context(&id),
    };

    let Some(source) = source_ctx else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(api_error(format!("Context not found: {}", id))),
        ));
    };

    // Create copy based on target scope
    let library = context::load_user_context_library();

    if req.target_scope == "project" {
        // Create copy in project config
        let ctx = {
            let mut config_lock = state.app_state.current_config.lock().map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(api_error(format!("Failed to lock config: {}", e))),
                )
            })?;

            let config = config_lock.as_mut().ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(api_error(
                        "No project loaded. Please load a project configuration first.",
                    )),
                )
            })?;

            let ctx = context::create_project_context(
                format!("{} (Copy)", source.name),
                source.content.clone(),
                source.category.clone(),
                source.tags.clone(),
                source.auto_include.clone(),
            );

            change_project_contexts(
                config,
                |contexts| context::add_project_context_to_config(contexts, ctx.clone()),
                crate::mcp::shared::save_config_to_file,
            )
            .map_err(|e| {
                project_context_failure(
                    e,
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to add context to config",
                    ),
                    "duplicated",
                )
            })?;

            ctx
        }; // config_lock dropped here

        Ok(Json(ApiResponse::success(context_to_with_metadata(
            ctx,
            context::ContextScope::Project,
            &library,
        ))))
    } else {
        // Create copy in user library
        match context::create_user_context(
            format!("{} (Copy)", source.name),
            source.content.clone(),
            source.category.clone(),
            source.tags.clone(),
            source.auto_include.clone(),
        ) {
            Ok(ctx) => Ok(Json(ApiResponse::success(context_to_with_metadata(
                ctx,
                context::ContextScope::User,
                &library,
            )))),
            Err(e) => Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to duplicate context: {}", e))),
            )),
        }
    }
}

/// POST /contexts/metadata/{id}/enable - Enable a context
pub async fn enable_context_handler(
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    match context::set_context_enabled(&id, true) {
        Ok(()) => Ok(Json(ApiResponse::success(()))),
        Err(e) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Failed to enable context: {}", e))),
        )),
    }
}

/// POST /contexts/metadata/{id}/disable - Disable a context
pub async fn disable_context_handler(
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    match context::set_context_enabled(&id, false) {
        Ok(()) => Ok(Json(ApiResponse::success(()))),
        Err(e) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Failed to disable context: {}", e))),
        )),
    }
}

/// POST /contexts/:id/approve-sync - Approve syncing a project context to qontinui-web
pub async fn approve_context_sync(
    State(state): State<Arc<ApiState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("Approving context sync for: {}", id);

    // Get the context from the loaded config
    let ctx = {
        let config_lock = state.app_state.current_config.lock().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to lock config: {}", e))),
            )
        })?;

        let config = config_lock.as_ref().ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(api_error(
                    "No project loaded. Please load a project configuration first.",
                )),
            )
        })?;

        context::get_project_context_from_config(&config.contexts, &id).ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(api_error(format!("Context not found: {}", id))),
            )
        })?
    };

    // Get the project ID from the loaded config
    let project_id = {
        let config_lock = state.app_state.current_config.lock().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to lock config: {}", e))),
            )
        })?;

        let config = config_lock.as_ref().ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(api_error("No project loaded")),
            )
        })?;

        config.metadata.project_id.clone().ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(api_error(
                    "No project ID found in configuration. Cannot sync to qontinui-web.",
                )),
            )
        })?
    };

    // Sync to qontinui-web
    match sync_context_to_web(&project_id, &ctx).await {
        Ok(_) => {
            // Mark as synced
            if let Err(e) = context::set_web_sync_status(&id, Some(context::WebSyncStatus::Synced))
            {
                warn!("Failed to update sync status: {}", e);
            }

            info!("Successfully synced context {} to qontinui-web", id);
            Ok(Json(ApiResponse::success(serde_json::json!({
                "synced": true,
                "contextId": id,
                "projectId": project_id
            }))))
        }
        Err(e) => {
            error!("Failed to sync context to qontinui-web: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to sync to qontinui-web: {}", e))),
            ))
        }
    }
}

/// POST /contexts/:id/dismiss-sync - Dismiss syncing a project context
pub async fn dismiss_context_sync(
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    info!("Dismissing context sync for: {}", id);

    match context::set_web_sync_status(&id, Some(context::WebSyncStatus::Dismissed)) {
        Ok(()) => {
            info!("Dismissed sync for context: {}", id);
            Ok(Json(ApiResponse::success(())))
        }
        Err(e) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Failed to dismiss sync: {}", e))),
        )),
    }
}

/// Sync a context to qontinui-web by updating the project configuration
async fn sync_context_to_web(project_id: &str, ctx: &context::Context) -> Result<(), String> {
    use crate::auth::AuthManager;

    let auth_manager = AuthManager::new();

    // Check if authenticated
    if !auth_manager.has_tokens() {
        return Err("Not authenticated. Please log in to qontinui-web first.".to_string());
    }

    let access_token = auth_manager
        .get_access_token()
        .map_err(|e| format!("Failed to get access token: {}", e))?;

    // Get the API base URL
    let api_url = crate::api_config::get_api_base_url();

    let client = reqwest::Client::new();

    // First, get the current project configuration
    let get_response = client
        .get(format!("{}/api/v1/projects/{}", api_url, project_id))
        .bearer_auth(&access_token)
        .send()
        .await
        .map_err(|e| format!("Network error fetching project: {}", e))?;

    if !get_response.status().is_success() {
        let status = get_response.status();
        let error_text = get_response.text().await.unwrap_or_default();
        return Err(format!(
            "Failed to fetch project ({}): {}",
            status, error_text
        ));
    }

    let project: serde_json::Value = get_response
        .json()
        .await
        .map_err(|e| format!("Failed to parse project response: {}", e))?;

    // Get the current configuration and contexts
    let mut configuration = project
        .get("configuration")
        .cloned()
        .unwrap_or(serde_json::json!({}));

    let mut contexts: Vec<serde_json::Value> = configuration
        .get("contexts")
        .and_then(|c| c.as_array())
        .cloned()
        .unwrap_or_default();

    // Check if context already exists (by ID)
    let existing_index = contexts
        .iter()
        .position(|c| c.get("id").and_then(|id| id.as_str()) == Some(&ctx.id));

    // Convert our context to JSON
    let ctx_json =
        serde_json::to_value(ctx).map_err(|e| format!("Failed to serialize context: {}", e))?;

    if let Some(idx) = existing_index {
        // Update existing context
        contexts[idx] = ctx_json;
        info!(
            "Updated existing context {} in qontinui-web project",
            ctx.id
        );
    } else {
        // Add new context
        contexts.push(ctx_json);
        info!("Added new context {} to qontinui-web project", ctx.id);
    }

    // Update the configuration
    configuration["contexts"] = serde_json::Value::Array(contexts);

    // PUT the updated project
    let update_body = serde_json::json!({
        "configuration": configuration
    });

    let put_response = client
        .put(format!("{}/api/v1/projects/{}", api_url, project_id))
        .bearer_auth(&access_token)
        .json(&update_body)
        .send()
        .await
        .map_err(|e| format!("Network error updating project: {}", e))?;

    if !put_response.status().is_success() {
        let status = put_response.status();
        let error_text = put_response.text().await.unwrap_or_default();
        return Err(format!(
            "Failed to update project ({}): {}",
            status, error_text
        ));
    }

    Ok(())
}

/// POST /contexts/{scope}/from-file - Create a context by reading a file
pub async fn create_context_from_file_handler(
    axum::extract::Path(scope): axum::extract::Path<String>,
    Json(req): Json<CreateContextFromFileRequest>,
) -> Result<Json<ApiResponse<context::ContextWithMetadata>>, (StatusCode, Json<ApiResponse<()>>)> {
    if scope != "user" && scope != "project" {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(api_error(format!(
                "File import only supported for 'user' or 'project' scope, got: {}",
                scope
            ))),
        ));
    }

    // Currently only user scope is supported for file import
    if scope != "user" {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(api_error(
                "File import is currently only supported for 'user' scope",
            )),
        ));
    }

    match context::create_context_from_file(&req.file_path, req.name, req.category, req.tags) {
        Ok(ctx) => {
            info!(
                "Created context from file '{}': {}",
                req.file_path, ctx.name
            );
            let library = context::load_user_context_library();
            Ok(Json(ApiResponse::success(context_to_with_metadata(
                ctx,
                context::ContextScope::User,
                &library,
            ))))
        }
        Err(e) => {
            error!(
                "Failed to create context from file '{}': {}",
                req.file_path, e
            );
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!(
                    "Failed to create context from file: {}",
                    e
                ))),
            ))
        }
    }
}

/// Create routes for this module.
pub fn routes() -> axum::Router<std::sync::Arc<crate::mcp::types::ApiState>> {
    use axum::routing::{get, post, put};
    axum::Router::new()
        .route("/contexts", get(list_all_contexts))
        .route("/contexts/categories", get(list_context_categories))
        .route("/contexts/tags", get(list_context_tags))
        .route(
            "/contexts/{scope}/from-file",
            post(create_context_from_file_handler),
        )
        .route("/contexts/{scope}", post(create_context_handler))
        .route(
            "/contexts/{scope}/{id}",
            put(update_context_handler).delete(delete_context_handler),
        )
        .route(
            "/contexts/{scope}/{id}/duplicate",
            post(duplicate_context_handler),
        )
        .route(
            "/contexts/metadata/{id}/enable",
            post(enable_context_handler),
        )
        .route(
            "/contexts/metadata/{id}/disable",
            post(disable_context_handler),
        )
        .route("/contexts/{id}/approve-sync", post(approve_context_sync))
        .route("/contexts/{id}/dismiss-sync", post(dismiss_context_sync))
}

#[cfg(test)]
mod project_context_tests {
    use super::*;

    fn config() -> crate::config::QontinuiConfig {
        serde_json::from_value(serde_json::json!({
            "version": "1.0",
            "metadata": { "name": "p" },
            "images": [], "workflows": [], "states": [], "transitions": [],
            "settings": null,
            "contexts": [{ "id": "a" }, { "id": "b" }],
        }))
        .expect("a minimal config")
    }

    fn ids(config: &crate::config::QontinuiConfig) -> Vec<&str> {
        config
            .contexts
            .iter()
            .filter_map(|c| c["id"].as_str())
            .collect()
    }

    type Change = Box<dyn FnOnce(&mut Vec<serde_json::Value>) -> Result<(), String>>;

    fn delete(id: &'static str) -> Change {
        Box::new(move |contexts| context::delete_project_context_from_config(contexts, id))
    }

    fn named(id: &str) -> context::Context {
        let mut ctx =
            context::create_project_context("New".into(), "text".into(), None, vec![], None);
        ctx.id = id.into();
        ctx
    }

    #[test]
    fn a_deleted_project_context_is_gone_from_the_file_and_from_memory() {
        let mut config = config();
        let mut saved = Vec::new();
        change_project_contexts(&mut config, delete("a"), |next| {
            saved = ids(next).into_iter().map(String::from).collect();
            Ok(())
        })
        .unwrap();
        assert_eq!(saved, ["b"]);
        assert_eq!(ids(&config), ["b"]);
    }

    /// The file still has it, so memory must too, and the caller hears why.
    #[test]
    fn a_failed_save_keeps_the_project_context_and_is_an_error() {
        let mut config = config();
        let err = change_project_contexts(&mut config, delete("a"), |_| Err("disk full".into()));
        assert_eq!(err, Err(ProjectContextError::NotSaved("disk full".into())));
        assert_eq!(ids(&config), ["a", "b"]);
    }

    #[test]
    fn an_unknown_project_context_is_not_found_and_nothing_is_saved() {
        let mut config = config();
        let err = change_project_contexts(&mut config, delete("zz"), |_| panic!("nothing to save"));
        assert!(matches!(err, Err(ProjectContextError::NotChanged(_))));
    }

    #[test]
    fn a_created_and_an_updated_project_context_reach_the_file_and_memory() {
        let mut config = config();
        let mut saved = Vec::new();
        change_project_contexts(
            &mut config,
            |contexts| {
                context::add_project_context_to_config(contexts, named("c"))?;
                context::update_project_context_in_config(contexts, named("a"))
            },
            |next| {
                saved = next.contexts.clone();
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(ids(&config), ["a", "b", "c"]);
        assert_eq!(config.contexts[0]["name"], "New");
        assert_eq!(saved, config.contexts);
    }

    #[test]
    fn a_failed_save_undoes_a_created_and_an_updated_project_context() {
        let add: Change =
            Box::new(|contexts| context::add_project_context_to_config(contexts, named("c")));
        let update: Change =
            Box::new(|contexts| context::update_project_context_in_config(contexts, named("a")));
        for change in [add, update] {
            let mut config = config();
            let err = change_project_contexts(&mut config, change, |_| Err("disk full".into()));
            assert_eq!(err, Err(ProjectContextError::NotSaved("disk full".into())));
            assert_eq!(config.contexts, self::config().contexts);
        }
    }

    #[test]
    fn an_unsaved_change_is_a_server_error_and_a_refused_one_keeps_its_status() {
        let refused = (StatusCode::NOT_FOUND, "Context not found");
        let (status, body) = project_context_failure(
            ProjectContextError::NotSaved("disk full".into()),
            refused,
            "created",
        );
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let body = serde_json::to_value(&body.0).unwrap();
        assert_eq!(body["success"], false);
        assert_eq!(body["error"], "The context was not created: disk full");
        let (status, _) = project_context_failure(
            ProjectContextError::NotChanged("zz".into()),
            refused,
            "deleted",
        );
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
