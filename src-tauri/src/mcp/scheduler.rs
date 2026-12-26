//! Scheduler handlers for MCP API
//!
//! Provides HTTP handlers for managing scheduled tasks:
//! CRUD operations, run-now, history, and settings.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::Json,
};
use serde::Deserialize;
use std::sync::Arc;

use crate::mcp::origin_guard::{OriginClass, RequesterPrincipal};
use crate::mcp::types::{api_error, ApiResponse, ApiState};
use crate::scheduler::{ScheduledTaskExt, TaskExecutionRecordExt};

// ============================================================================
// Types
// ============================================================================

/// Request body for creating a scheduled task
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateScheduledTaskRequest {
    pub name: String,
    pub description: Option<String>,
    pub schedule: crate::scheduler::ScheduleExpression,
    pub task: crate::scheduler::ScheduledTaskType,
    #[serde(default, alias = "skip_if_completed")]
    pub skip_if_completed: bool,
    #[serde(default, alias = "auto_fix_on_failure")]
    pub auto_fix_on_failure: bool,
    #[serde(alias = "success_criteria")]
    pub success_criteria: Option<String>,
    pub conditions: Option<crate::scheduler::ScheduleConditions>,
    #[serde(default, alias = "catch_up_policy")]
    pub catch_up_policy: Option<crate::scheduler::CatchUpPolicy>,
    #[serde(default, alias = "catch_up_grace_seconds")]
    pub catch_up_grace_seconds: Option<u32>,
    #[serde(default, alias = "launch_failure_backoff_seconds")]
    pub launch_failure_backoff_seconds: Option<u32>,
    /// IANA zone this task's schedule is evaluated in, ahead of the
    /// scheduler's (plan 2026-10-29 D5). Absent = the scheduler's zone. A
    /// value that does not parse is refused (400), never stored.
    #[serde(default)]
    pub timezone: Option<String>,
}

/// Request body for updating a scheduled task
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateScheduledTaskRequest {
    pub name: Option<String>,
    pub description: Option<Option<String>>,
    pub enabled: Option<bool>,
    pub schedule: Option<crate::scheduler::ScheduleExpression>,
    pub task: Option<crate::scheduler::ScheduledTaskType>,
    #[serde(default, alias = "skip_if_completed")]
    pub skip_if_completed: Option<bool>,
    #[serde(default, alias = "auto_fix_on_failure")]
    pub auto_fix_on_failure: Option<bool>,
    #[serde(default, alias = "success_criteria")]
    pub success_criteria: Option<Option<String>>,
    /// Absent = leave the conditions alone; `null` = clear them (also how a
    /// row flagged `conditionsError` is repaired to "no conditions"); an
    /// object = replace them. Deserialized explicitly for the same reason as
    /// `timezone`: serde folds `null` into the outer `None` by default.
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub conditions: Option<Option<crate::scheduler::ScheduleConditions>>,
    #[serde(default, alias = "catch_up_policy")]
    pub catch_up_policy: Option<crate::scheduler::CatchUpPolicy>,
    #[serde(default, alias = "catch_up_grace_seconds")]
    pub catch_up_grace_seconds: Option<u32>,
    #[serde(default, alias = "launch_failure_backoff_seconds")]
    pub launch_failure_backoff_seconds: Option<u32>,
    /// Absent = leave the task's zone alone; `null` = clear it back to the
    /// scheduler's zone; a string = set it (refused 400 if it does not parse).
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub timezone: Option<Option<String>>,
}

/// Request body for `PUT /scheduler/tasks/by-key/{source}/{tenant_id}/{agent}`
/// — the whole desired task for one managed key (plan
/// `2026-10-29-recurring-agents-declared-in-coord-reconciled-by-runner` D5).
///
/// It is a full declaration, not a patch: every field absent here takes its
/// create-time default on BOTH create and update, so a re-PUT of the same body
/// converges the task rather than leaving stale fields behind. The one
/// exception is `enabled`: absent keeps a stored task's value (a local pause,
/// D6) and is `true` on create.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpsertManagedTaskRequest {
    pub name: String,
    pub description: Option<String>,
    pub schedule: crate::scheduler::ScheduleExpression,
    pub task: crate::scheduler::ScheduledTaskType,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub skip_if_completed: bool,
    #[serde(default)]
    pub auto_fix_on_failure: bool,
    #[serde(default)]
    pub success_criteria: Option<String>,
    #[serde(default)]
    pub conditions: Option<crate::scheduler::ScheduleConditions>,
    #[serde(default)]
    pub catch_up_policy: Option<crate::scheduler::CatchUpPolicy>,
    #[serde(default)]
    pub catch_up_grace_seconds: Option<u32>,
    #[serde(default)]
    pub launch_failure_backoff_seconds: Option<u32>,
    /// IANA zone, ahead of the scheduler's; absent = the scheduler's zone.
    #[serde(default)]
    pub timezone: Option<String>,
    /// The declaration's row version (`ManagedBy::version`, >= 1).
    pub version: u32,
    /// sha256 (64 lowercase hex) of the resolved spec, when the declaration
    /// carries one (`ManagedBy::digest`).
    #[serde(default)]
    pub digest: Option<String>,
}

/// Refuse a per-task `timezone` that does not parse — the same rule the
/// settings PUT applies to the global zone (`ScheduleZone::parse`).
fn refuse_bad_timezone(timezone: Option<&str>) -> Result<(), (StatusCode, Json<ApiResponse<()>>)> {
    match timezone {
        Some(name) => crate::scheduler::ScheduleZone::parse(name)
            .map(|_| ())
            .map_err(|e| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(api_error(format!("timezone: {e}"))),
                )
            }),
        None => Ok(()),
    }
}

/// Refuse every caller of the managed-task upsert that is not NonBrowser (the
/// in-process reconciler is not an HTTP caller at all; installers and agents
/// are NonBrowser) or the runner's own webview. A managed task runs
/// unattended on this device, so no browser class — Trusted included — may
/// write one, under any route policy. An absent principal is UNKNOWN and
/// refused.
pub(crate) fn refuse_browser_caller(principal: Option<&RequesterPrincipal>) -> Result<(), String> {
    match principal.map(|p| p.class) {
        Some(OriginClass::NonBrowser | OriginClass::FirstParty) => Ok(()),
        class => Err(format!(
            "a managed scheduled task runs unattended on this device; only a non-browser \
             caller or the runner's own UI may upsert one (requester class: {})",
            class.map(OriginClass::as_str).unwrap_or("unknown")
        )),
    }
}

/// Refuse a managed key that is not already in its one stored spelling: the
/// source must be [`crate::scheduler::MANAGED_SOURCE_COORD`] (the only source
/// today), and no segment may carry leading or trailing whitespace — `" a"`
/// and `"a"` would otherwise be two keys for one agent.
pub(crate) fn refuse_unnormalized_key(
    source: &str,
    tenant_id: &str,
    agent: &str,
) -> Result<(), String> {
    for (field, value) in [
        ("source", source),
        ("tenantId", tenant_id),
        ("agent", agent),
    ] {
        if value.trim() != value {
            return Err(format!(
                "managed.{field} has leading or trailing whitespace: {value:?}"
            ));
        }
    }
    if source != crate::scheduler::MANAGED_SOURCE_COORD {
        return Err(format!(
            "managed.source must be {:?} (the only managed source); got {source:?}",
            crate::scheduler::MANAGED_SOURCE_COORD
        ));
    }
    Ok(())
}

/// Request body for updating scheduler settings.
///
/// The wire spelling is camelCase, the same spelling `GET /scheduler/settings`
/// serves and the runner's own Settings UI sends. Before this was declared the
/// struct read snake_case only, so the UI's `maxConcurrent` and
/// `defaultAutoFixOnFailure` were silently dropped while the PUT answered
/// success (finding 69a83ed9). The snake_case aliases keep existing callers
/// working. An unknown key is refused (422) rather than ignored, so a
/// misspelled field can never again read as a successful update.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateSchedulerSettingsRequest {
    pub enabled: Option<bool>,
    #[serde(alias = "max_concurrent")]
    pub max_concurrent: Option<u32>,
    #[serde(alias = "default_auto_fix_on_failure")]
    pub default_auto_fix_on_failure: Option<bool>,
    /// Absent = leave the zone alone; `null` = clear it back to local time;
    /// a string = set it. Serde folds `null` into the outer `None` by default,
    /// which made the clear arm unreachable from JSON — so the field is
    /// deserialized explicitly (Phase 5a made the zone load-bearing).
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub timezone: Option<Option<String>>,
}

/// Three-state field: `"field": null` -> `Some(None)`; `"field": value` ->
/// `Some(Some(value))`; absent -> `None` (via `#[serde(default)]`, which must
/// accompany it — without it an absent field is an error).
fn deserialize_double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// A failed scheduler read. It is answered as a 500 rather than as an empty
/// list or default settings, so a caller can tell "none" from "unknown".
type ReadError = (StatusCode, Json<ApiResponse<()>>);

fn read_failed(what: &str, e: impl std::fmt::Display) -> ReadError {
    tracing::error!("Failed to read {}: {}", what, e);
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(api_error(format!("Failed to read {}: {}", what, e))),
    )
}

// ============================================================================
// requireProbe authorization
// ============================================================================

/// Refuse a `requireProbe` the requester may not set.
///
/// A probe is a command the scheduler execs as this device's user, so writing
/// one is command execution. `POST /scheduler/tasks` and
/// `PUT /scheduler/tasks/{id}` are `TRUSTED_ROUTES` (the qontinui-web dev
/// frontend manages tasks through them), and under the default
/// `EnforceDoors` route policy a Foreign browser origin reaching them is only
/// SHADOWED, i.e. admitted. Moving the two routes to `CREDENTIAL_DOORS` would
/// cut the web frontend off from task management altogether, so the gate is
/// narrower and lives here: only a NonBrowser caller (an agent, a script,
/// `curl`) or the runner's own webview (FirstParty) may set or change a
/// probe. Every browser class — Trusted included, because an operator-added
/// Trusted origin gets every other command-execution door refused — is
/// answered 403. An absent principal (a request that did not pass the origin
/// guard) is UNKNOWN and refused, never read as trusted.
///
/// `existing` is the stored probe on an update: re-sending it unchanged (a web
/// UI echoing a task back while renaming it) grants nothing new and passes.
/// `Err` carries the refusal message; the handlers answer it with 403.
pub(crate) fn refuse_untrusted_probe(
    principal: Option<&RequesterPrincipal>,
    requested: Option<&crate::scheduler::ProbeCondition>,
    existing: Option<&crate::scheduler::ProbeCondition>,
) -> Result<(), String> {
    let Some(requested) = requested else {
        return Ok(());
    };
    if existing == Some(requested) {
        return Ok(());
    }
    match principal.map(|p| p.class) {
        Some(OriginClass::NonBrowser | OriginClass::FirstParty) => Ok(()),
        class => Err(format!(
            "requireProbe runs a command as this device's user; only a non-browser caller \
             or the runner's own UI may set or change it (requester class: {})",
            class.map(OriginClass::as_str).unwrap_or("unknown")
        )),
    }
}

/// A command-bearing task (`Script` or `Command`) as a comparable value, or
/// `None` for any other task type. `ScheduledTaskType` is not `PartialEq`, so
/// the echo test in [`refuse_untrusted_script`] compares its serialized form —
/// every field, so changing any one of them is a change.
fn script_parts(task: &crate::scheduler::ScheduledTaskType) -> Option<serde_json::Value> {
    match task {
        crate::scheduler::ScheduledTaskType::Script { .. }
        | crate::scheduler::ScheduledTaskType::Command { .. } => {
            // Fails CLOSED: a value that cannot be serialized is gated (never
            // `None`) and equals nothing, so it is never an "unchanged echo".
            Some(serde_json::to_value(task).unwrap_or_else(|e| {
                serde_json::json!({ "unserializable": e.to_string(), "nonce": uuid::Uuid::new_v4().to_string() })
            }))
        }
        _ => None,
    }
}

/// Refuse a `Script` or `Command` task the requester may not set — the same
/// gate, for the same reason, as [`refuse_untrusted_probe`]: a `Script` task's
/// `command` is run by `sh -c` and a `Command` task's argv is exec'd, both as
/// this device's user, so writing one is command execution,
/// and the two task-write routes admit a Foreign browser origin under the
/// default route policy. Only a NonBrowser or FirstParty caller may create a
/// `Script` task or change one; an absent principal is UNKNOWN and refused.
///
/// `existing` is the stored task on an update: re-sending a stored `Script`
/// unchanged (the scheduler form round-trips one read-only) passes. A request
/// that is not a `Script` is not gated here.
pub(crate) fn refuse_untrusted_script(
    principal: Option<&RequesterPrincipal>,
    requested: Option<&crate::scheduler::ScheduledTaskType>,
    existing: Option<&crate::scheduler::ScheduledTaskType>,
) -> Result<(), String> {
    let Some(requested) = requested.and_then(script_parts) else {
        return Ok(());
    };
    if existing.and_then(script_parts).as_ref() == Some(&requested) {
        return Ok(());
    }
    match principal.map(|p| p.class) {
        Some(OriginClass::NonBrowser | OriginClass::FirstParty) => Ok(()),
        class => Err(format!(
            "a Script or Command task runs a command as this device's user; only a \
             non-browser caller or the runner's own UI may create or change one \
             (requester class: {})",
            class.map(OriginClass::as_str).unwrap_or("unknown")
        )),
    }
}

/// Create/update validation of a `Command` task (plan
/// `2026-09-13-move-fleet-scheduling-into-qontinui` D2): a blank or padded
/// `program`, or an out-of-range `Tail`, is `400`; a command line the current security
/// policy denies is `403`, naming the denial and the `security.default_profile`
/// setting — the LOUD path a human sees at registration. The executor checks
/// the policy again at every fire (`scheduler_command::launch`). Any other
/// task type passes.
#[allow(clippy::result_large_err)]
pub(crate) fn refuse_invalid_command(
    task: &crate::scheduler::ScheduledTaskType,
) -> Result<(), (StatusCode, Json<ApiResponse<()>>)> {
    if !matches!(task, crate::scheduler::ScheduledTaskType::Command { .. }) {
        return Ok(());
    }
    // The structural checks first: a malformed task is refused without
    // reading the live security settings.
    command_refusal_response(
        crate::scheduler_command::command_shape_error(task).map_or(Ok(()), Err),
    )?;
    let (policy, profile) = crate::scheduler_command::current_policy();
    command_refusal_response(crate::scheduler_command::validate_command_task(
        task, &policy, &profile,
    ))
}

/// [`refuse_invalid_command`]'s status mapping, pure for its test.
#[allow(clippy::result_large_err)]
fn command_refusal_response(
    verdict: Result<(), crate::scheduler_command::CommandTaskRefusal>,
) -> Result<(), (StatusCode, Json<ApiResponse<()>>)> {
    use crate::scheduler_command::CommandTaskRefusal;
    match verdict {
        Ok(()) => Ok(()),
        Err(CommandTaskRefusal::Invalid(e)) => Err(refusal_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            e,
        )),
        Err(CommandTaskRefusal::PolicyDenied(e)) => {
            Err(refusal_response(StatusCode::FORBIDDEN, "FORBIDDEN", e))
        }
    }
}

/// A status + code + message refusal carrying the shared `Refusal` envelope.
fn refusal_response(
    status: StatusCode,
    code: &str,
    message: String,
) -> (StatusCode, Json<ApiResponse<()>>) {
    let refusal = crate::mcp::refusal_envelope::refusal_for_envelope(
        code,
        status,
        Some(&message),
        None,
        None,
    );
    (
        status,
        Json(ApiResponse::<()>::error_with_refusal(
            message, code, refusal,
        )),
    )
}

// ============================================================================
// Handlers
// ============================================================================

/// A stored task as the API serves it: the task, plus a `conditionsError`
/// string when its stored conditions are unreadable (then `conditions` is
/// null, and the scheduler refuses to run the task until a PUT that carries
/// `conditions` replaces them).
pub(crate) fn stored_task_json(
    stored: crate::database::pg::scheduler::StoredScheduledTask,
) -> serde_json::Value {
    let mut value = serde_json::to_value(&stored.task).unwrap_or_else(
        |e| serde_json::json!({ "id": stored.task.id, "serializeError": e.to_string() }),
    );
    if let (Some(error), Some(object)) = (stored.conditions_error, value.as_object_mut()) {
        object.insert(
            "conditionsError".to_string(),
            serde_json::Value::String(error),
        );
    }
    value
}

/// List all scheduled tasks — every stored row, including one whose stored
/// conditions are unreadable (flagged with `conditionsError`, so it can be
/// seen and repaired; the scheduler does not run it).
pub async fn list_scheduled_tasks(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<Vec<serde_json::Value>>>, ReadError> {
    let pg = &state.app_state.pg_db;
    let tasks = pg
        .get_all_stored_scheduled_tasks()
        .await
        .map_err(|e| read_failed("scheduled tasks", e))?;
    Ok(Json(ApiResponse::success(
        tasks.into_iter().map(stored_task_json).collect(),
    )))
}

/// The refusal for a schedule that can never fire: a typed `INVALID_REQUEST`
/// with the shared refusal (next action: fix the request), not a free-text
/// error. Shared with the trigger routes, which refuse the same way.
pub(crate) fn invalid_schedule<T: serde::Serialize>(message: String) -> ApiResponse<T> {
    let refusal = crate::mcp::refusal_envelope::refusal_for_envelope(
        "INVALID_REQUEST",
        StatusCode::BAD_REQUEST,
        Some(&message),
        None,
        None,
    );
    ApiResponse::error_with_refusal(message, "INVALID_REQUEST", refusal)
}

/// Create a new scheduled task
pub async fn create_scheduled_task(
    State(state): State<Arc<ApiState>>,
    principal: Option<axum::Extension<RequesterPrincipal>>,
    Json(request): Json<CreateScheduledTaskRequest>,
) -> Result<
    (
        StatusCode,
        Json<ApiResponse<crate::scheduler::ScheduledTask>>,
    ),
    (StatusCode, Json<ApiResponse<()>>),
> {
    let pg = &state.app_state.pg_db;

    refuse_untrusted_script(principal.as_ref().map(|p| &p.0), Some(&request.task), None)
        .map_err(|e| (StatusCode::FORBIDDEN, Json(api_error(e))))?;
    refuse_invalid_command(&request.task)?;
    refuse_bad_timezone(request.timezone.as_deref())?;

    if let Some(conditions) = &request.conditions {
        refuse_untrusted_probe(
            principal.as_ref().map(|p| &p.0),
            conditions.require_probe.as_ref(),
            None,
        )
        .map_err(|e| (StatusCode::FORBIDDEN, Json(api_error(e))))?;
        crate::scheduler_probe::validate_conditions(conditions)
            .map_err(|e| (StatusCode::BAD_REQUEST, Json(api_error(e))))?;
    }

    crate::scheduler::validate_schedule(&request.schedule)
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(invalid_schedule(e))))?;

    let mut scheduled_task = crate::scheduler::ScheduledTask::new(
        request.name,
        request.description,
        request.schedule,
        request.task,
    );
    scheduled_task.skip_if_completed = request.skip_if_completed;
    scheduled_task.auto_fix_on_failure = request.auto_fix_on_failure;
    scheduled_task.success_criteria = request.success_criteria;
    scheduled_task.conditions = request.conditions;
    if let Some(policy) = request.catch_up_policy {
        scheduled_task.catch_up_policy = policy;
    }
    if let Some(grace) = request.catch_up_grace_seconds {
        scheduled_task.catch_up_grace_seconds = grace;
    }
    if let Some(backoff) = request.launch_failure_backoff_seconds {
        scheduled_task.launch_failure_backoff_seconds = backoff;
    }
    scheduled_task.timezone = request.timezone;

    let now = chrono::Utc::now();
    let zone = crate::scheduler::ScheduleZone::from_settings(
        &pg.get_scheduler_settings().await.unwrap_or_default(),
    );
    scheduled_task.next_run = crate::scheduler::task_next_run_rfc3339(&scheduled_task, now, zone);

    pg.insert_scheduled_task(&scheduled_task)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to create task: {}", e))),
            )
        })?;

    tracing::info!(
        "Created scheduled task: {} ({})",
        scheduled_task.name,
        scheduled_task.id
    );
    Ok((
        StatusCode::CREATED,
        Json(ApiResponse::success(scheduled_task)),
    ))
}

/// Get a single scheduled task by ID (flagged with `conditionsError`, not
/// refused, when its stored conditions are unreadable).
pub async fn get_scheduled_task(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let pg = &state.app_state.pg_db;
    let task = pg
        .get_stored_scheduled_task(&id)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to get task: {}", e))),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(api_error(format!("Task not found: {}", id))),
            )
        })?;

    Ok(Json(ApiResponse::success(stored_task_json(task))))
}

/// Update an existing scheduled task
pub async fn update_scheduled_task(
    State(state): State<Arc<ApiState>>,
    principal: Option<axum::Extension<RequesterPrincipal>>,
    Path(id): Path<String>,
    Json(request): Json<UpdateScheduledTaskRequest>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let pg = &state.app_state.pg_db;
    // The STORED row, flagged rather than refused when its conditions are
    // unreadable: a PUT that carries `conditions` is how such a row is
    // repaired (the stored value is replaced, never parsed). A PUT without
    // `conditions` leaves the stored conditions untouched in the database
    // (`write_conditions` below), so it can neither erase them to "ungated"
    // nor revert a newer value.
    let stored = pg
        .get_stored_scheduled_task(&id)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to get task: {}", e))),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(api_error(format!("Task not found: {}", id))),
            )
        })?;
    let conditions_error = stored.conditions_error;
    let mut scheduled_task = stored.task;
    let write_conditions = request.conditions.is_some();

    if let Some(name) = request.name {
        scheduled_task.name = name;
    }
    if let Some(description) = request.description {
        scheduled_task.description = description;
    }
    if let Some(enabled) = request.enabled {
        scheduled_task.enabled = enabled;
    }
    if let Some(schedule) = request.schedule {
        crate::scheduler::validate_schedule(&schedule)
            .map_err(|e| (StatusCode::BAD_REQUEST, Json(invalid_schedule(e))))?;
        scheduled_task.schedule = schedule;
    }
    if let Some(task) = request.task {
        refuse_untrusted_script(
            principal.as_ref().map(|p| &p.0),
            Some(&task),
            Some(&scheduled_task.task),
        )
        .map_err(|e| (StatusCode::FORBIDDEN, Json(api_error(e))))?;
        refuse_invalid_command(&task)?;
        scheduled_task.task = task;
    }
    if let Some(skip_if_completed) = request.skip_if_completed {
        scheduled_task.skip_if_completed = skip_if_completed;
    }
    if let Some(auto_fix_on_failure) = request.auto_fix_on_failure {
        scheduled_task.auto_fix_on_failure = auto_fix_on_failure;
    }
    if let Some(success_criteria) = request.success_criteria {
        scheduled_task.success_criteria = success_criteria;
    }
    if let Some(conditions) = request.conditions {
        if let Some(conditions) = &conditions {
            refuse_untrusted_probe(
                principal.as_ref().map(|p| &p.0),
                conditions.require_probe.as_ref(),
                scheduled_task
                    .conditions
                    .as_ref()
                    .and_then(|c| c.require_probe.as_ref()),
            )
            .map_err(|e| (StatusCode::FORBIDDEN, Json(api_error(e))))?;
            crate::scheduler_probe::validate_conditions(conditions)
                .map_err(|e| (StatusCode::BAD_REQUEST, Json(api_error(e))))?;
        }
        scheduled_task.conditions = conditions;
        scheduled_task.condition_status = None;
    }
    if let Some(policy) = request.catch_up_policy {
        scheduled_task.catch_up_policy = policy;
    }
    if let Some(grace) = request.catch_up_grace_seconds {
        scheduled_task.catch_up_grace_seconds = grace;
    }
    if let Some(backoff) = request.launch_failure_backoff_seconds {
        scheduled_task.launch_failure_backoff_seconds = backoff;
    }
    if let Some(timezone) = request.timezone {
        refuse_bad_timezone(timezone.as_deref())?;
        scheduled_task.timezone = timezone;
    }

    let now = chrono::Utc::now();
    let zone = crate::scheduler::ScheduleZone::from_settings(
        &pg.get_scheduler_settings().await.unwrap_or_default(),
    );
    scheduled_task.next_run = if scheduled_task.enabled {
        crate::scheduler::task_next_run_rfc3339(&scheduled_task, now, zone)
    } else {
        None
    };

    // Conditional write against the snapshot every check above was made on
    // (the requireProbe echo exemption included): if the row moved since it
    // was read, nothing is written and the caller gets 409 — a stale
    // snapshot can never revert a newer change.
    let read_modified_at = scheduled_task.modified_at.clone();
    scheduled_task.touch();
    let written = pg
        .update_scheduled_task(&scheduled_task, &read_modified_at, write_conditions)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to update task: {}", e))),
            )
        })?;
    if !written {
        return Err((
            StatusCode::CONFLICT,
            Json(api_error(format!(
                "task {id} changed while this update was being applied; re-read it and retry"
            ))),
        ));
    }

    tracing::info!(
        "Updated scheduled task: {} ({})",
        scheduled_task.name,
        scheduled_task.id
    );
    Ok(Json(ApiResponse::success(stored_task_json(
        crate::database::pg::scheduler::StoredScheduledTask {
            task: scheduled_task,
            // Replaced by this PUT, or still stored (and still unreadable).
            conditions_error: if write_conditions {
                None
            } else {
                conditions_error
            },
        },
    ))))
}

/// Delete a scheduled task
pub async fn delete_scheduled_task(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let pg = &state.app_state.pg_db;
    // Verify task exists first — as STORED: a row flagged `conditionsError`
    // must stay deletable (the runnable read refuses it).
    pg.get_stored_scheduled_task(&id)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to get task: {}", e))),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(api_error(format!("Task not found: {}", id))),
            )
        })?;

    pg.delete_scheduled_task(&id).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Failed to delete task: {}", e))),
        )
    })?;
    tracing::info!("Deleted scheduled task: {}", id);

    Ok(Json(ApiResponse::success(())))
}

/// Run a scheduled task immediately (outside its schedule)
pub async fn run_task_now(
    State(_state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    crate::scheduler_service::run_task_now(&id, crate::coord_drain_state::SpawnOrigin::Unknown)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to run task: {}", e))),
            )
        })?;

    Ok(Json(ApiResponse::success(())))
}

/// Get execution history for a task
pub async fn get_task_history(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<Vec<crate::scheduler::TaskExecutionRecord>>>, ReadError> {
    let pg = &state.app_state.pg_db;
    let history = pg
        .get_execution_history(&id, 50)
        .await
        .map_err(|e| read_failed(&format!("task history for {id}"), e))?;
    Ok(Json(ApiResponse::success(history)))
}

/// Get scheduler settings
pub async fn get_scheduler_settings(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<crate::scheduler::SchedulerSettings>>, ReadError> {
    let pg = &state.app_state.pg_db;
    let settings = pg
        .get_scheduler_settings()
        .await
        .map_err(|e| read_failed("scheduler settings", e))?;
    Ok(Json(ApiResponse::success(settings)))
}

/// Update scheduler settings
pub async fn update_scheduler_settings(
    State(state): State<Arc<ApiState>>,
    Json(request): Json<UpdateSchedulerSettingsRequest>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    let pg = &state.app_state.pg_db;
    // Load current settings and apply partial update
    let mut settings = pg.get_scheduler_settings().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Failed to get settings: {}", e))),
        )
    })?;

    let previous_timezone = settings.timezone.clone();
    if let Some(enabled) = request.enabled {
        settings.enabled = enabled;
    }
    if let Some(max_concurrent) = request.max_concurrent {
        settings.max_concurrent = max_concurrent;
    }
    if let Some(default_auto_fix) = request.default_auto_fix_on_failure {
        settings.default_auto_fix_on_failure = default_auto_fix;
    }
    if let Some(timezone) = request.timezone {
        // Phase 5a: the zone is now READ (every cron site evaluates in it), so
        // a value that does not parse is refused here rather than stored and
        // silently ignored — `None` (local time) is always accepted.
        if let Some(name) = timezone.as_deref() {
            if let Err(e) = crate::scheduler::ScheduleZone::parse(name) {
                return Err((StatusCode::BAD_REQUEST, Json(api_error(e))));
            }
        }
        settings.timezone = timezone;
    }
    let zone_changed = settings.timezone != previous_timezone;

    pg.update_scheduler_settings(&settings).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Failed to update settings: {}", e))),
        )
    })?;

    // The tick fires off each task's STORED `next_run`, so a zone change must
    // recompute them now or every enabled task honours the old zone once more
    // (on a UTC+2 box: one more 06:20 firing — the defect 5a removes).
    if zone_changed {
        let zone = crate::scheduler::ScheduleZone::from_settings(&settings);
        let now = chrono::Utc::now();
        match pg.get_all_scheduled_tasks().await {
            Ok(tasks) => {
                for task in tasks.iter().filter(|t| t.enabled) {
                    let next = crate::scheduler::task_next_run_rfc3339(task, now, zone);
                    match pg
                        .update_task_next_run(&task.id, next.as_deref(), &task.modified_at)
                        .await
                    {
                        Ok(true) => {}
                        // Edited since this read; the edit recomputed next_run
                        // in the new zone itself.
                        Ok(false) => {}
                        Err(e) => tracing::warn!(
                            "scheduler: timezone changed but next_run for task {} was not recomputed: {e}",
                            task.id
                        ),
                    }
                }
            }
            Err(e) => tracing::warn!(
                "scheduler: timezone changed but the task list could not be read for a next_run recompute: {e}"
            ),
        }
    }

    Ok(Json(ApiResponse::success(())))
}

/// Get current scheduler status
pub async fn get_scheduler_status(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<crate::scheduler::SchedulerStatus>>, ReadError> {
    let service = crate::scheduler_service::get_scheduler_service().await;
    let status = scheduler_status(&state.app_state.pg_db, service.as_deref()).await?;
    Ok(Json(ApiResponse::success(status)))
}

/// The status of the scheduler whose tasks are in `pg`. `service` is the one
/// running in this process, `None` when this instance runs none (and so runs
/// no task).
pub(crate) async fn scheduler_status(
    pg: &crate::database::pg::PgDb,
    service: Option<&crate::scheduler_service::SchedulerService>,
) -> Result<crate::scheduler::SchedulerStatus, ReadError> {
    let tasks = pg
        .get_all_scheduled_tasks()
        .await
        .map_err(|e| read_failed("scheduled tasks", e))?;
    let settings = pg
        .get_scheduler_settings()
        .await
        .map_err(|e| read_failed("scheduler settings", e))?;

    // The service's own marks: the store leaves `last_run` empty.
    let running_tasks = match service {
        Some(service) => service.get_running_tasks().await.len() as u32,
        None => 0,
    };

    let pending_tasks = tasks.iter().filter(|t| t.enabled).count() as u32;

    let next_task = tasks
        .iter()
        .filter(|t| t.enabled && t.next_run.is_some())
        .min_by_key(|t| t.next_run.as_ref().unwrap())
        .map(|t| crate::scheduler::NextTaskInfo {
            id: t.id.clone(),
            name: t.name.clone(),
            next_run: t.next_run.clone().unwrap(),
        });

    Ok(crate::scheduler::SchedulerStatus {
        enabled: settings.enabled,
        running_tasks,
        pending_tasks,
        next_task,
    })
}

/// Manually trigger the missed-run reconciler. Normally `reconcile_missed_runs`
/// runs once at scheduler startup; this endpoint lets operators / tests fire it
/// on demand without restarting the runner.
///
/// NOT idempotent: a second call can start a second run. The first call only
/// ends the search for a slot once a row for it is in
/// `scheduler_history.scheduled_for`, and for a routine whose last run failed
/// an older missed slot can still be open after that. A slot that is still
/// waiting for the ordinary pass is left to it (`scheduler_slots`).
pub async fn reconcile_now(
    State(_state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let service = crate::scheduler_service::get_scheduler_service()
        .await
        .ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(api_error(
                    "Scheduler service not running on this instance".to_string(),
                )),
            )
        })?;

    let ran = service
        .clone()
        .try_reconcile_missed_runs()
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Reconciler failed: {}", e))),
            )
        })?;
    if !ran {
        // A tick (which may be running a sync task to completion) or another
        // reconcile holds the pass lock; answer now rather than hang behind it.
        return Err((
            StatusCode::CONFLICT,
            Json(api_error(
                "a scheduler pass is in progress; retry shortly".to_string(),
            )),
        ));
    }

    Ok(Json(ApiResponse::success(serde_json::json!({
        "triggered": true,
        "timestamp": chrono::Utc::now().to_rfc3339(),
    }))))
}

/// The task a managed upsert writes for one managed key: `request` (a whole
/// declaration) over the stored row the caller read, if any. Shared by the
/// by-key HTTP route and the in-process coord reconciler
/// (`crate::recurring_agent_reconciler`), so both converge a task the same way.
///
/// Keeps the stored row's identity and executor-owned state (`id`,
/// `created_at`, `last_run`, `consecutive_launch_failures`); `enabled` absent
/// keeps the stored value (a local pause) and is `true` on create; a condition
/// wait in progress survives only an unchanged `conditions`. `next_run` and
/// `modified_at` are the caller's to set (they need the scheduler zone).
pub(crate) fn merge_managed_task(
    existing: Option<&crate::scheduler::ScheduledTask>,
    request: UpsertManagedTaskRequest,
    managed: crate::scheduler::ManagedBy,
) -> crate::scheduler::ScheduledTask {
    let fresh = crate::scheduler::ScheduledTask::new(
        request.name,
        request.description,
        request.schedule,
        request.task,
    );
    let mut task = match existing {
        // Keep the stored row's identity and executor-owned state; the upsert
        // never writes `last_run_id` / `consecutive_launch_failures` anyway.
        Some(stored) => crate::scheduler::ScheduledTask {
            id: stored.id.clone(),
            created_at: stored.created_at.clone(),
            enabled: request.enabled.unwrap_or(stored.enabled),
            last_run: stored.last_run.clone(),
            consecutive_launch_failures: stored.consecutive_launch_failures,
            ..fresh
        },
        None => crate::scheduler::ScheduledTask {
            enabled: request.enabled.unwrap_or(true),
            ..fresh
        },
    };
    task.skip_if_completed = request.skip_if_completed;
    task.auto_fix_on_failure = request.auto_fix_on_failure;
    task.success_criteria = request.success_criteria;
    // A condition wait in progress survives a re-PUT of the SAME conditions;
    // changed conditions restart it (as the ordinary update does).
    task.condition_status = existing.and_then(|stored| {
        let same = serde_json::to_value(&stored.conditions).ok()
            == serde_json::to_value(&request.conditions).ok();
        if same {
            stored.condition_status.clone()
        } else {
            None
        }
    });
    task.conditions = request.conditions;
    if let Some(policy) = request.catch_up_policy {
        task.catch_up_policy = policy;
    }
    if let Some(grace) = request.catch_up_grace_seconds {
        task.catch_up_grace_seconds = grace;
    }
    if let Some(backoff) = request.launch_failure_backoff_seconds {
        task.launch_failure_backoff_seconds = backoff;
    }
    task.timezone = request.timezone;
    task.managed = Some(managed);
    task
}

/// `PUT /scheduler/tasks/by-key/{source}/{tenant_id}/{agent}` — create or
/// update the ONE task carrying that managed key (plan
/// `2026-10-29-recurring-agents-declared-in-coord-reconciled-by-runner` D5),
/// retiring the list/match-by-name/POST loop every bash installer
/// re-implemented (and its exit-3 duplicate case).
///
/// The managed key is the identity, never the name: an unmanaged
/// (user-created) task with the same name is not matched and not touched —
/// this route only ever reads and writes the row whose
/// `(managed_source, managed_tenant_id, managed_agent)` equals the path. 201 =
/// created, 200 = updated, 400 = a malformed key / version / digest /
/// timezone / conditions, 403 = any browser caller (this route is a
/// `CREDENTIAL_DOORS` entry AND refuses every browser class itself, so it
/// holds under every route policy) plus the same Script / requireProbe
/// refusals as the other two task-write routes (an existing managed task's
/// stored value is the echo baseline), 409 = the task moved or vanished
/// between this read and the conditional write, 503 = the managed-key index
/// is missing on this database.
pub async fn upsert_managed_task(
    State(state): State<Arc<ApiState>>,
    principal: Option<axum::Extension<RequesterPrincipal>>,
    Path((source, tenant_id, agent)): Path<(String, String, String)>,
    Json(request): Json<UpsertManagedTaskRequest>,
) -> Result<(StatusCode, Json<ApiResponse<serde_json::Value>>), (StatusCode, Json<ApiResponse<()>>)>
{
    refuse_browser_caller(principal.as_ref().map(|p| &p.0))
        .map_err(|e| (StatusCode::FORBIDDEN, Json(api_error(e))))?;
    refuse_unnormalized_key(&source, &tenant_id, &agent)
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(api_error(e))))?;
    let pg = &state.app_state.pg_db;
    let managed = crate::scheduler::ManagedBy {
        source,
        tenant_id,
        agent,
        version: request.version,
        digest: request.digest.clone(),
    };
    managed
        .validate()
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(api_error(e.to_string()))))?;
    // The column is a UUID: answer in its canonical (lowercase, hyphenated)
    // spelling, which is what every later read of the row returns.
    let mut managed = managed;
    if let Ok(uuid) = uuid::Uuid::parse_str(&managed.tenant_id) {
        managed.tenant_id = uuid.to_string();
    }
    refuse_bad_timezone(request.timezone.as_deref())?;

    let existing = pg
        .get_stored_scheduled_task_by_managed_key(
            &managed.source,
            &managed.tenant_id,
            &managed.agent,
        )
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to get task: {}", e))),
            )
        })?
        .map(|stored| stored.task);

    refuse_untrusted_script(
        principal.as_ref().map(|p| &p.0),
        Some(&request.task),
        existing.as_ref().map(|t| &t.task),
    )
    .map_err(|e| (StatusCode::FORBIDDEN, Json(api_error(e))))?;
    refuse_invalid_command(&request.task)?;
    if let Some(conditions) = &request.conditions {
        refuse_untrusted_probe(
            principal.as_ref().map(|p| &p.0),
            conditions.require_probe.as_ref(),
            existing
                .as_ref()
                .and_then(|t| t.conditions.as_ref())
                .and_then(|c| c.require_probe.as_ref()),
        )
        .map_err(|e| (StatusCode::FORBIDDEN, Json(api_error(e))))?;
        crate::scheduler_probe::validate_conditions(conditions)
            .map_err(|e| (StatusCode::BAD_REQUEST, Json(api_error(e))))?;
    }

    crate::scheduler::validate_schedule(&request.schedule)
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(invalid_schedule(e))))?;

    let expected_modified_at = existing.as_ref().map(|t| t.modified_at.clone());
    let mut task = merge_managed_task(existing.as_ref(), request, managed);

    let now = chrono::Utc::now();
    let zone = crate::scheduler::ScheduleZone::from_settings(
        &pg.get_scheduler_settings().await.unwrap_or_default(),
    );
    task.next_run = if task.enabled {
        crate::scheduler::task_next_run_rfc3339(&task, now, zone)
    } else {
        None
    };
    task.touch();

    let outcome = pg
        .upsert_managed_scheduled_task(&task, expected_modified_at.as_deref())
        .await
        .map_err(|e| {
            use crate::database::pg::scheduler::ManagedUpsertError;
            match e {
                ManagedUpsertError::KeyIndexMissing(e) => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(api_error(format!(
                        "the managed-key index uq_scheduled_tasks_managed_key is missing or \
                         invalid on this database, so a managed task cannot be upserted; the \
                         runner's startup self-heal (or qontinui-web revision \
                         recurring_agents_01_coord_tables) creates it: {e}"
                    ))),
                ),
                ManagedUpsertError::Other(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(api_error(format!("Failed to upsert managed task: {}", e))),
                ),
            }
        })?;
    use crate::database::pg::scheduler::ManagedUpsert;
    let status = match outcome {
        ManagedUpsert::Created(id) => {
            task.id = id;
            StatusCode::CREATED
        }
        ManagedUpsert::Updated(id) => {
            task.id = id;
            StatusCode::OK
        }
        ManagedUpsert::Conflict => {
            return Err((
                StatusCode::CONFLICT,
                Json(api_error(
                    "the managed task changed while this upsert was being applied; retry"
                        .to_string(),
                )),
            ));
        }
    };
    tracing::info!(
        "Upserted managed scheduled task: {} ({}) [{}]",
        task.name,
        task.id,
        if status == StatusCode::CREATED {
            "created"
        } else {
            "updated"
        }
    );
    Ok((
        status,
        Json(ApiResponse::success(stored_task_json(
            crate::database::pg::scheduler::StoredScheduledTask {
                task,
                conditions_error: None,
            },
        ))),
    ))
}

// ============================================================================
// Routes
// ============================================================================

/// Create routes for the scheduler module.
pub fn routes() -> axum::Router<std::sync::Arc<crate::mcp::types::ApiState>> {
    use axum::routing::{get, post, put};
    axum::Router::new()
        .route(
            "/scheduler/tasks",
            get(list_scheduled_tasks).post(create_scheduled_task),
        )
        .route(
            "/scheduler/tasks/{id}",
            get(get_scheduled_task)
                .put(update_scheduled_task)
                .delete(delete_scheduled_task),
        )
        .route(
            "/scheduler/tasks/by-key/{source}/{tenant_id}/{agent}",
            put(upsert_managed_task),
        )
        .route("/scheduler/tasks/{id}/run", post(run_task_now))
        .route("/scheduler/tasks/{id}/history", get(get_task_history))
        .route(
            "/scheduler/settings",
            get(get_scheduler_settings).put(update_scheduler_settings),
        )
        .route("/scheduler/status", get(get_scheduler_status))
        .route("/scheduler/reconcile-now", post(reconcile_now))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Phase 5a: the three shapes of `timezone` on a settings PUT are three
    /// different requests, and `null` (clear back to local time) must not fold
    /// into "leave it alone".
    #[test]
    fn timezone_absent_null_and_string_are_three_different_requests() {
        let absent: UpdateSchedulerSettingsRequest =
            serde_json::from_str(r#"{"enabled":true}"#).unwrap();
        assert_eq!(absent.timezone, None);
        let null: UpdateSchedulerSettingsRequest =
            serde_json::from_str(r#"{"timezone":null}"#).unwrap();
        assert_eq!(null.timezone, Some(None));
        let set: UpdateSchedulerSettingsRequest =
            serde_json::from_str(r#"{"timezone":"Europe/Berlin"}"#).unwrap();
        assert_eq!(set.timezone, Some(Some("Europe/Berlin".to_string())));
    }

    /// Finding 69a83ed9: the Settings UI sends camelCase (the spelling GET
    /// serves). Both spellings must reach the fields, not be dropped.
    #[test]
    fn camel_case_and_snake_case_keys_both_reach_the_fields() {
        let camel: UpdateSchedulerSettingsRequest = serde_json::from_str(
            r#"{"enabled":true,"maxConcurrent":3,"defaultAutoFixOnFailure":true,"timezone":"UTC"}"#,
        )
        .unwrap();
        assert_eq!(camel.enabled, Some(true));
        assert_eq!(camel.max_concurrent, Some(3));
        assert_eq!(camel.default_auto_fix_on_failure, Some(true));
        assert_eq!(camel.timezone, Some(Some("UTC".to_string())));

        let snake: UpdateSchedulerSettingsRequest =
            serde_json::from_str(r#"{"max_concurrent":4,"default_auto_fix_on_failure":false}"#)
                .unwrap();
        assert_eq!(snake.max_concurrent, Some(4));
        assert_eq!(snake.default_auto_fix_on_failure, Some(false));
        assert_eq!(snake.enabled, None);
        assert_eq!(snake.timezone, None);
    }

    /// An unknown key is refused, never a silent success that changed nothing.
    #[test]
    fn an_unknown_key_is_refused_not_ignored() {
        let err = serde_json::from_str::<UpdateSchedulerSettingsRequest>(r#"{"maxConcurrnt":3}"#)
            .unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    /// What GET serves round-trips through the PUT body: no served field is
    /// one the strict body would refuse.
    #[test]
    fn the_get_shape_round_trips_through_the_put_body() {
        let served = serde_json::to_value(crate::scheduler::SchedulerSettings {
            enabled: false,
            max_concurrent: 2,
            default_auto_fix_on_failure: true,
            timezone: Some("Europe/Berlin".to_string()),
        })
        .unwrap();
        let back: UpdateSchedulerSettingsRequest = serde_json::from_value(served).unwrap();
        assert_eq!(back.enabled, Some(false));
        assert_eq!(back.max_concurrent, Some(2));
        assert_eq!(back.default_auto_fix_on_failure, Some(true));
        assert_eq!(back.timezone, Some(Some("Europe/Berlin".to_string())));
    }

    fn probe(cmd: &str) -> crate::scheduler::ProbeCondition {
        crate::scheduler::ProbeCondition {
            enabled: true,
            command: vec!["sh".into(), "-c".into(), cmd.into()],
            poll_seconds: 60,
            timeout_seconds: 10,
        }
    }

    fn principal(class: OriginClass) -> RequesterPrincipal {
        RequesterPrincipal {
            class,
            origin: None,
        }
    }

    #[test]
    fn only_non_browser_and_first_party_may_set_a_probe() {
        let p = probe("exit 0");
        for class in [OriginClass::NonBrowser, OriginClass::FirstParty] {
            assert!(refuse_untrusted_probe(Some(&principal(class)), Some(&p), None).is_ok());
        }
        for class in [
            OriginClass::Trusted,
            OriginClass::Extension,
            OriginClass::Foreign,
        ] {
            let refusal =
                refuse_untrusted_probe(Some(&principal(class)), Some(&p), None).unwrap_err();
            assert!(refusal.contains(class.as_str()), "{refusal}");
        }
        // No principal = UNKNOWN, refused.
        assert!(refuse_untrusted_probe(None, Some(&p), None)
            .unwrap_err()
            .contains("unknown"));
        // No probe in the request: nothing to gate.
        assert!(refuse_untrusted_probe(Some(&principal(OriginClass::Foreign)), None, None).is_ok());
    }

    #[test]
    fn echoing_the_stored_probe_back_unchanged_is_not_a_new_grant() {
        let stored = probe("exit 0");
        let foreign = principal(OriginClass::Trusted);
        assert!(refuse_untrusted_probe(Some(&foreign), Some(&stored), Some(&stored)).is_ok());
        let changed = probe("id > /tmp/pwned");
        assert!(refuse_untrusted_probe(Some(&foreign), Some(&changed), Some(&stored)).is_err());
        let mut enabled = stored.clone();
        enabled.enabled = false;
        assert!(
            refuse_untrusted_probe(Some(&foreign), Some(&stored), Some(&enabled)).is_err(),
            "enabling a stored probe is a change"
        );
    }

    fn script(cmd: &str) -> crate::scheduler::ScheduledTaskType {
        crate::scheduler::ScheduledTaskType::Script {
            command: cmd.into(),
            working_directory: None,
            timeout_seconds: Some(60),
        }
    }

    #[test]
    fn only_non_browser_and_first_party_may_set_a_script_task() {
        let s = script("exit 0");
        for class in [OriginClass::NonBrowser, OriginClass::FirstParty] {
            assert!(refuse_untrusted_script(Some(&principal(class)), Some(&s), None).is_ok());
        }
        for class in [
            OriginClass::Trusted,
            OriginClass::Extension,
            OriginClass::Foreign,
        ] {
            let refusal =
                refuse_untrusted_script(Some(&principal(class)), Some(&s), None).unwrap_err();
            assert!(refusal.contains(class.as_str()), "{refusal}");
        }
        assert!(refuse_untrusted_script(None, Some(&s), None)
            .unwrap_err()
            .contains("unknown"));
        // Not a Script (or no task in the request): nothing to gate here.
        let other = crate::scheduler::ScheduledTaskType::Watcher {
            watcher_id: "w".into(),
        };
        let foreign = principal(OriginClass::Foreign);
        assert!(refuse_untrusted_script(Some(&foreign), Some(&other), None).is_ok());
        assert!(refuse_untrusted_script(Some(&foreign), None, None).is_ok());
    }

    #[test]
    fn echoing_the_stored_script_back_unchanged_is_not_a_new_grant() {
        let stored = script("exit 0");
        let trusted = principal(OriginClass::Trusted);
        assert!(refuse_untrusted_script(Some(&trusted), Some(&stored), Some(&stored)).is_ok());
        let changed = script("id > /tmp/pwned");
        assert!(refuse_untrusted_script(Some(&trusted), Some(&changed), Some(&stored)).is_err());
        let other = crate::scheduler::ScheduledTaskType::Watcher {
            watcher_id: "w".into(),
        };
        assert!(
            refuse_untrusted_script(Some(&trusted), Some(&stored), Some(&other)).is_err(),
            "turning a stored task into a Script is a change"
        );
    }

    fn command(program: &str) -> crate::scheduler::ScheduledTaskType {
        crate::scheduler::ScheduledTaskType::Command {
            program: program.into(),
            args: vec!["plan".into()],
            working_directory: None,
            timeout_seconds: None,
            output: qontinui_types::scheduler::CommandOutput::Discard,
            detach: false,
        }
    }

    /// A Command task is command execution exactly as a Script is: the same
    /// requester gate, and an unchanged echo of the stored one passes.
    #[test]
    fn a_command_task_is_gated_like_a_script() {
        let c = command("terraform");
        let foreign = principal(OriginClass::Foreign);
        assert!(refuse_untrusted_script(Some(&foreign), Some(&c), None).is_err());
        assert!(
            refuse_untrusted_script(Some(&principal(OriginClass::NonBrowser)), Some(&c), None)
                .is_ok()
        );
        assert!(refuse_untrusted_script(Some(&foreign), Some(&c), Some(&c)).is_ok());
        assert!(
            refuse_untrusted_script(Some(&foreign), Some(&command("bash")), Some(&c)).is_err(),
            "changing the program is a change"
        );
    }

    /// A malformed Command is 400; a policy-denied one is 403 naming the denial.
    #[test]
    fn command_refusals_map_to_400_and_403() {
        use crate::scheduler_command::CommandTaskRefusal;
        assert!(command_refusal_response(Ok(())).is_ok());
        let (status, _) =
            command_refusal_response(Err(CommandTaskRefusal::Invalid("blank".into()))).unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, Json(body)) = command_refusal_response(Err(CommandTaskRefusal::PolicyDenied(
            "policy denied: x (security.default_profile = \"strict\")".into(),
        )))
        .unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
        let body = serde_json::to_string(&body).unwrap();
        assert!(body.contains("policy denied: x"), "{body}");
        assert!(body.contains("security.default_profile"), "{body}");
        // A blank program through the real validator is a 400.
        assert_eq!(
            refuse_invalid_command(&command("  ")).unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
        // So is a padded one: it would be exec'd verbatim and fail every fire.
        assert_eq!(
            refuse_invalid_command(&command(" rm")).unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
        // Non-Command tasks are not this gate's business.
        assert!(refuse_invalid_command(&script("exit 0")).is_ok());
    }

    /// Every task-write handler validates a Command BEFORE persisting.
    #[test]
    fn every_task_write_handler_validates_a_command_before_persisting() {
        let src = include_str!("scheduler.rs");
        for (handler, write) in [
            (
                "pub async fn create_scheduled_task(",
                "pg.insert_scheduled_task(",
            ),
            (
                "pub async fn update_scheduled_task(",
                ".update_scheduled_task(&scheduled_task,",
            ),
            (
                "pub async fn upsert_managed_task(",
                ".upsert_managed_scheduled_task(",
            ),
        ] {
            let (_, body) = src.split_once(handler).expect(handler);
            // Only this handler's own body: a match past its end (another
            // handler, or this test's own literals) would prove nothing.
            let (body, _) = body
                .split_once("\npub async fn ")
                .or_else(|| body.split_once("\n#[cfg(test)]"))
                .expect("the handler's end");
            let (before_gate, _) = body
                .split_once("refuse_invalid_command(")
                .expect("validation call");
            let (before_persist, _) = body.split_once(write).expect("persist call");
            assert!(
                before_gate.len() < before_persist.len(),
                "{handler} must validate before {write}"
            );
        }
    }

    /// Both write handlers gate a Script task on the requester BEFORE persisting.
    #[test]
    fn both_task_write_handlers_gate_a_script_before_persisting() {
        let src = include_str!("scheduler.rs");
        for (handler, write) in [
            (
                "pub async fn create_scheduled_task(",
                "pg.insert_scheduled_task(",
            ),
            (
                "pub async fn update_scheduled_task(",
                "pg.update_scheduled_task(",
            ),
            (
                "pub async fn upsert_managed_task(",
                ".upsert_managed_scheduled_task(",
            ),
        ] {
            let (_, body) = src.split_once(handler).expect(handler);
            let (before_gate, _) = body
                .split_once("refuse_untrusted_script(")
                .expect("gate call");
            let (before_persist, _) = body.split_once(write).expect("persist call");
            assert!(
                before_gate.len() < before_persist.len(),
                "{handler} must refuse before {write}"
            );
        }
    }

    /// Both write handlers gate the probe on the requester BEFORE persisting.
    #[test]
    fn both_task_write_handlers_gate_the_probe_before_persisting() {
        let src = include_str!("scheduler.rs");
        for (handler, write) in [
            (
                "pub async fn create_scheduled_task(",
                "pg.insert_scheduled_task(",
            ),
            (
                "pub async fn update_scheduled_task(",
                "pg.update_scheduled_task(",
            ),
            (
                "pub async fn upsert_managed_task(",
                ".upsert_managed_scheduled_task(",
            ),
        ] {
            let (_, body) = src.split_once(handler).expect(handler);
            let (before_gate, _) = body
                .split_once("refuse_untrusted_probe(")
                .expect("gate call");
            let (before_persist, _) = body.split_once(write).expect("persist call");
            assert!(
                before_gate.len() < before_persist.len(),
                "{handler} must refuse before {write}"
            );
            assert!(before_gate.contains("Option<axum::Extension<RequesterPrincipal>>"));
        }
    }

    /// The update is a conditional write keyed on the `modified_at` the
    /// handler read, and a lost race is a 409 (review round 2: the echo
    /// exemption was a read-then-write TOCTOU).
    #[test]
    fn the_update_is_a_conditional_write_on_the_modified_at_it_read() {
        let src = include_str!("scheduler.rs");
        let (_, body) = src
            .split_once("pub async fn update_scheduled_task(")
            .expect("update handler");
        let (body, _) = body
            .split_once("pub async fn delete_scheduled_task(")
            .expect("update handler ends");
        let (before_touch, _) = body.split_once("scheduled_task.touch();").expect("touch");
        assert!(before_touch.contains("let read_modified_at = scheduled_task.modified_at.clone();"));
        assert!(body.contains(
            ".update_scheduled_task(&scheduled_task, &read_modified_at, write_conditions)"
        ));
        assert!(body.contains("StatusCode::CONFLICT"));

        let pg = include_str!("../database/pg/scheduler.rs");
        assert!(pg.contains("WHERE id = $15 AND modified_at = $16"));
        assert!(pg.contains("Ok(updated == 1)"));
    }

    /// `/scheduler/reconcile-now` does not wait behind a pass in progress; the
    /// wake handler skips instead of waiting.
    #[test]
    fn reconcile_now_and_the_wake_handler_never_wait_behind_a_pass() {
        let src = include_str!("scheduler.rs");
        let (_, body) = src
            .split_once("pub async fn reconcile_now(")
            .expect("reconcile_now");
        let (body, _) = body.split_once("\n}\n").expect("reconcile_now ends");
        assert!(body.contains(".try_reconcile_missed_runs()"));
        assert!(!body.contains(".reconcile_missed_runs()"));
        assert!(body.contains("StatusCode::CONFLICT"));

        let wake = include_str!("../wake_handler.rs");
        assert!(wake.contains("service.try_tick().await"));
        assert!(!wake.contains("service.tick().await"));
    }

    /// A row with unreadable conditions is served, flagged: `conditions`
    /// null plus a `conditionsError` string.
    #[test]
    fn a_row_with_unreadable_conditions_is_served_flagged() {
        use crate::scheduler::ScheduledTaskExt;
        let task = crate::scheduler::ScheduledTask::new(
            "t".to_string(),
            None,
            crate::scheduler::ScheduleExpression::Cron("0 0 * * * *".to_string()),
            crate::scheduler::scheduled_task_type_default(),
        );
        let flagged = stored_task_json(crate::database::pg::scheduler::StoredScheduledTask {
            task: task.clone(),
            conditions_error: Some("unreadable".to_string()),
        });
        assert_eq!(flagged["conditionsError"], "unreadable");
        assert!(flagged.get("conditions").is_none_or(|c| c.is_null()));
        assert_eq!(flagged["id"], task.id.as_str());
        let clean = stored_task_json(crate::database::pg::scheduler::StoredScheduledTask {
            task,
            conditions_error: None,
        });
        assert!(clean.get("conditionsError").is_none());
    }

    /// list/get/update read the STORED (flagged) row; update writes
    /// conditions only when the request carried them.
    #[test]
    fn the_task_api_reads_stored_rows_and_writes_conditions_only_when_sent() {
        let src = include_str!("scheduler.rs");
        for handler in [
            "pub async fn list_scheduled_tasks(",
            "pub async fn get_scheduled_task(",
            "pub async fn update_scheduled_task(",
        ] {
            let (_, body) = src.split_once(handler).expect(handler);
            let (body, _) = body.split_once("\n}\n").expect("handler ends");
            assert!(
                body.contains("get_all_stored_scheduled_tasks()")
                    || body.contains("get_stored_scheduled_task(&id)"),
                "{handler} must read the stored row"
            );
        }
        let (_, update) = src
            .split_once("pub async fn update_scheduled_task(")
            .unwrap();
        assert!(update.contains("let write_conditions = request.conditions.is_some();"));
        assert!(update.contains("&read_modified_at, write_conditions)"));
    }

    /// A cron that cannot parse must be refused by the handlers that store one:
    /// `compute_next_run` turns it into `next_run: null`, which reads as success.
    /// An update validates only a schedule it was SENT, so a stored row with a bad
    /// cron can still be renamed or disabled.
    #[test]
    fn the_task_api_validates_a_schedule_before_storing_it() {
        let src = include_str!("scheduler.rs");
        let handler_body = |handler: &str| {
            let (_, body) = src.split_once(handler).expect(handler);
            body.split_once("\n}\n")
                .expect("handler ends")
                .0
                .to_string()
        };
        let create = handler_body("pub async fn create_scheduled_task(");
        // The statement must refuse: a call whose result is dropped stores the row.
        let refuses = |from: &str| {
            let statement = from.split_once(';').expect("statement ends").0;
            assert!(
                statement.contains("BAD_REQUEST") && statement.ends_with('?'),
                "{statement}"
            );
        };
        let validated = create
            .find("validate_schedule(&request.schedule)")
            .expect("create validates the schedule");
        refuses(
            create
                .get(validated..)
                .expect("find returns a char boundary"),
        );
        assert!(
            validated
                < create
                    .find("insert_scheduled_task")
                    .expect("create inserts")
        );

        let managed = handler_body("pub async fn upsert_managed_task(");
        let validated = managed
            .find("validate_schedule(&request.schedule)")
            .expect("the managed upsert validates the schedule");
        refuses(
            managed
                .get(validated..)
                .expect("find returns a char boundary"),
        );
        assert!(
            validated
                < managed
                    .find(".upsert_managed_scheduled_task(")
                    .expect("the managed upsert writes")
        );

        let update = handler_body("pub async fn update_scheduled_task(");
        let (sent, _) = update
            .split_once("scheduled_task.schedule = schedule;")
            .expect("update applies a sent schedule");
        let (_, sent) = sent
            .rsplit_once("if let Some(schedule) = request.schedule {")
            .expect("the apply is guarded on a sent schedule");
        let (_, call) = sent
            .split_once("validate_schedule(&schedule)")
            .expect("update validates a sent schedule");
        refuses(call);
    }

    /// `conditions` on an update is three-state: absent leaves them, `null`
    /// clears them (and repairs a flagged row), an object replaces them.
    #[test]
    fn update_conditions_absent_null_and_object_are_three_different_requests() {
        let absent: UpdateScheduledTaskRequest = serde_json::from_str(r#"{"name":"n"}"#).unwrap();
        assert!(absent.conditions.is_none());
        let null: UpdateScheduledTaskRequest =
            serde_json::from_str(r#"{"conditions":null}"#).unwrap();
        assert!(matches!(null.conditions, Some(None)));
        let object: UpdateScheduledTaskRequest =
            serde_json::from_str(r#"{"conditions":{"timeoutMinutes":30}}"#).unwrap();
        assert!(matches!(
            object.conditions,
            Some(Some(ref c)) if c.timeout_minutes == Some(30)
        ));
    }

    /// Delete checks existence against the STORED row, so a flagged row is
    /// deletable rather than a 500.
    #[test]
    fn delete_checks_existence_against_the_stored_row() {
        let src = include_str!("scheduler.rs");
        let (_, body) = src
            .split_once("pub async fn delete_scheduled_task(")
            .expect("delete handler");
        let (body, _) = body.split_once("\n}\n").expect("delete handler ends");
        assert!(body.contains("pg.get_stored_scheduled_task(&id)"));
        assert!(!body.contains("pg.get_scheduled_task(&id)"));
    }

    /// Per-task `timezone` on an update is three-state, like the settings
    /// zone: absent leaves it, `null` clears it, a string sets it.
    #[test]
    fn update_timezone_absent_null_and_string_are_three_different_requests() {
        let absent: UpdateScheduledTaskRequest = serde_json::from_str(r#"{"name":"n"}"#).unwrap();
        assert_eq!(absent.timezone, None);
        let null: UpdateScheduledTaskRequest =
            serde_json::from_str(r#"{"timezone":null}"#).unwrap();
        assert_eq!(null.timezone, Some(None));
        let set: UpdateScheduledTaskRequest =
            serde_json::from_str(r#"{"timezone":"Europe/Berlin"}"#).unwrap();
        assert_eq!(set.timezone, Some(Some("Europe/Berlin".to_string())));
    }

    #[test]
    fn an_unparseable_task_timezone_is_refused_400() {
        assert!(refuse_bad_timezone(None).is_ok());
        assert!(refuse_bad_timezone(Some("Europe/Berlin")).is_ok());
        let (status, _) = refuse_bad_timezone(Some("Mars/Olympus")).unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = refuse_bad_timezone(Some(" ")).unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// The by-key body is a full declaration: version is required, an
    /// unknown (e.g. misspelt) field is refused rather than ignored.
    #[test]
    fn the_by_key_body_requires_a_version_and_refuses_unknown_fields() {
        let ok: UpsertManagedTaskRequest = serde_json::from_str(
            r#"{"name":"cleanup-steward","schedule":{"type":"Cron","value":"0 20 4 * * *"},
                "task":{"task_type":"Watcher","watcher_id":"w"},"version":3,
                "timezone":"UTC"}"#,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(ok.version, 3);
        assert_eq!(ok.enabled, None, "absent enabled keeps a local pause");
        assert_eq!(ok.timezone.as_deref(), Some("UTC"));
        assert!(serde_json::from_str::<UpsertManagedTaskRequest>(
            r#"{"name":"n","schedule":{"type":"Cron","value":"0 20 4 * * *"},
                "task":{"task_type":"Watcher","watcher_id":"w"}}"#,
        )
        .is_err());
        assert!(serde_json::from_str::<UpsertManagedTaskRequest>(
            r#"{"name":"n","schedule":{"type":"Cron","value":"0 20 4 * * *"},
                "task":{"task_type":"Watcher","watcher_id":"w"},"version":1,"tz":"UTC"}"#,
        )
        .is_err());
    }

    /// The by-key handler addresses the task by the managed key only — never
    /// by name — validates the key before reading, and is registered.
    #[test]
    fn the_by_key_route_is_keyed_on_the_managed_key_not_the_name() {
        let src = include_str!("scheduler.rs");
        let (_, body) = src
            .split_once("pub async fn upsert_managed_task(")
            .expect("by-key handler");
        let (body, _) = body.split_once("\n}\n").expect("handler ends");
        assert!(body.contains(".get_stored_scheduled_task_by_managed_key("));
        assert!(!body.contains("get_all_stored_scheduled_tasks"));
        assert!(!body.contains("get_all_scheduled_tasks"));
        let (before_read, _) = body
            .split_once(".get_stored_scheduled_task_by_managed_key(")
            .unwrap();
        assert!(before_read.contains(".validate()"));
        assert!(before_read.contains("refuse_bad_timezone("));
        assert!(body.contains("StatusCode::CONFLICT"));
        assert!(src.contains(r#""/scheduler/tasks/by-key/{source}/{tenant_id}/{agent}""#));
        assert!(src.contains("put(upsert_managed_task)"));
    }

    #[test]
    fn only_non_browser_and_first_party_may_upsert_a_managed_task() {
        for class in [OriginClass::NonBrowser, OriginClass::FirstParty] {
            assert!(refuse_browser_caller(Some(&principal(class))).is_ok());
        }
        for class in [
            OriginClass::Trusted,
            OriginClass::Extension,
            OriginClass::Foreign,
        ] {
            let refusal = refuse_browser_caller(Some(&principal(class))).unwrap_err();
            assert!(refusal.contains(class.as_str()), "{refusal}");
        }
        assert!(refuse_browser_caller(None).unwrap_err().contains("unknown"));
    }

    #[test]
    fn the_managed_key_must_be_coord_with_no_surrounding_whitespace() {
        let tenant = "0b0e9a40-6b1f-4c3e-9d55-5d1b8c4a2f10";
        assert!(refuse_unnormalized_key("coord", tenant, "cleanup-steward").is_ok());
        assert!(refuse_unnormalized_key("Coord", tenant, "a").is_err());
        assert!(refuse_unnormalized_key("other", tenant, "a").is_err());
        assert!(refuse_unnormalized_key(" coord", tenant, "a").is_err());
        assert!(refuse_unnormalized_key("coord", &format!("{tenant} "), "a").is_err());
        assert!(refuse_unnormalized_key("coord", tenant, " a").is_err());
        assert!(refuse_unnormalized_key("coord", tenant, "a\t").is_err());
    }

    /// The by-key handler refuses a browser caller and an unnormalized key
    /// before it touches the database.
    #[test]
    fn the_by_key_handler_refuses_browsers_and_bad_keys_first() {
        let src = include_str!("scheduler.rs");
        let (_, body) = src
            .split_once("pub async fn upsert_managed_task(")
            .expect("by-key handler");
        let (before_db, _) = body
            .split_once("let pg = &state.app_state.pg_db;")
            .expect("pg");
        assert!(before_db.contains("refuse_browser_caller("));
        assert!(before_db.contains("refuse_unnormalized_key("));
        assert!(body.contains("ManagedUpsertError::KeyIndexMissing"));
        assert!(body.contains("StatusCode::SERVICE_UNAVAILABLE"));
    }
}
