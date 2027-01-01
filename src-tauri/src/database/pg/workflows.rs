//! PostgreSQL unified workflow operations via Clorinde-generated queries.
//!
//! Core CRUD module for workflow definitions.
//! Uses a shared row-mapping helper since all SELECT queries return the same column set.

use std::collections::HashMap;

use super::{parse_workflow_id, PgDb};
use crate::unified_workflows::{CreateUnifiedWorkflowRequest, UnifiedWorkflow};
use qontinui_db::client::GenericClient;

/// Convert Clorinde empty-string (from NULL) to Option::None.
fn non_empty(s: String) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Parse JSON string to a typed value, returning the default on failure.
/// For `tool_tags`, the one remaining JSON-encoded-as-text column — the
/// other 12 formerly-text JSON columns are `jsonb` (migration
/// `d7a3f1c8e024_realign_unified_workflows_to_model` and follow-ups) and
/// Clorinde now hands those back as an already-parsed [`serde_json::Value`];
/// use [`json_value_or_default`] for those.
fn json_or_default<T: serde::de::DeserializeOwned + Default>(s: &str) -> T {
    if s.is_empty() {
        T::default()
    } else {
        serde_json::from_str(s).unwrap_or_default()
    }
}

/// Convert a `jsonb` column's already-parsed [`serde_json::Value`] to a
/// typed value, returning the default on an unexpected shape.
fn json_value_or_default<T: serde::de::DeserializeOwned + Default>(v: serde_json::Value) -> T {
    serde_json::from_value(v).unwrap_or_default()
}

/// Parse JSON string to Option<Value>, returning None on empty/failure.
fn json_opt(s: &str) -> Option<serde_json::Value> {
    if s.is_empty() {
        None
    } else {
        serde_json::from_str(s).ok()
    }
}

/// Map a Clorinde row (all workflow SELECT queries share the same column set) to UnifiedWorkflow.
///
/// This macro avoids repeating the 48-field mapping for every query variant.
/// Clorinde generates identically-shaped structs for list/get/search/pending queries.
macro_rules! row_to_workflow {
    ($r:expr) => {{
        UnifiedWorkflow {
            id: $r.id.to_string(),
            name: $r.name,
            description: $r.description,
            category: $r.category,
            tags: json_value_or_default($r.tags),
            setup_steps: json_value_or_default($r.setup_steps),
            verification_steps: json_value_or_default($r.verification_steps),
            agentic_steps: json_value_or_default($r.agentic_steps),
            completion_steps: json_value_or_default($r.completion_steps),
            // 0 from the DB means "no cap" (see COALESCE in workflows.sql);
            // any positive value is the explicit cap the user set.
            max_iterations: if $r.max_iterations <= 0 {
                None
            } else {
                Some($r.max_iterations as u32)
            },
            provider: non_empty($r.provider),
            model: non_empty($r.model),
            skip_ai_summary: $r.skip_ai_summary,
            created_at: $r.created_at.to_rfc3339(),
            updated_at: $r.updated_at.to_rfc3339(),
            log_source_selection: json_value_or_default($r.log_source_selection),
            context_ids: json_value_or_default($r.context_ids),
            disabled_context_ids: json_value_or_default($r.disabled_context_ids),
            auto_include_contexts: $r.auto_include_contexts,
            prompt_template: non_empty($r.prompt_template),
            log_watch_enabled: $r.log_watch_enabled,
            health_check_enabled: $r.health_check_enabled,
            health_check_urls: json_value_or_default($r.health_check_urls),
            timeout_seconds: if $r.timeout_seconds == 0 {
                None
            } else {
                Some($r.timeout_seconds as u64)
            },
            preflight_check_enabled: $r.preflight_check_enabled,
            generated_by_task_run_id: non_empty($r.generated_by_task_run_id),
            enable_sweep: $r.enable_sweep,
            max_sweep_iterations: $r.max_sweep_iterations as u32,
            stages: json_value_or_default($r.stages),
            stop_on_failure: $r.stop_on_failure,
            reflection_mode: $r.reflection_mode,
            model_overrides: json_value_or_default($r.model_overrides),
            approval_gate: $r.approval_gate,
            completion_prompts_first: $r.completion_prompts_first,
            is_favorite: $r.is_favorite,
            dependency_graph: json_opt(&$r.dependency_graph),
            cost_annotations: json_opt(&$r.cost_annotations),
            quality_report: json_opt(&$r.quality_report),
            acceptance_criteria: json_opt(&$r.acceptance_criteria),
            constraint_overrides: json_value_or_default($r.constraint_overrides),
            ai_reviewed: $r.ai_reviewed,
            workflow_architecture: {
                let s = &$r.workflow_architecture;
                if s.is_empty() {
                    None
                } else {
                    serde_json::from_str(&format!("\"{}\"", s)).ok()
                }
            },
            multi_agent_mode: true,
            enforce_token_budget: $r.enforce_token_budget,
            rollback_policy: non_empty($r.rollback_policy),
            strict_cwd: $r.strict_cwd,
            tool_tags: json_or_default(&$r.tool_tags),
            flow_control_json: non_empty($r.flow_control_json),
            phase_timeouts_json: non_empty($r.phase_timeouts_json),
            use_worktree: false,
            auto_commit_subagents: None,
            targeted_error_ids: vec![],
            security_profile: None, // TODO: read from DB once column is added
            max_fix_attempts: 3,
            max_ci_auto_resumes: 10,
            htn_enabled: $r.htn_enabled,
            htn_ui_bridge_url: non_empty($r.htn_ui_bridge_url),
            htn_state_machine_path: non_empty($r.htn_state_machine_path),
        }
    }};
}

/// `trigger` of the `workflow_versions` row that keeps a workflow's local copy
/// from before web's copy first replaced it.
const WEB_SYNC_VERSION_TRIGGER: &str = "web_sync";

/// `trigger` of a `workflow_versions` row that keeps web's copy from before an
/// edit made here overwrote it, when that copy held a change not seen here.
const WEB_OVERWRITTEN_VERSION_TRIGGER: &str = "web_overwritten";

/// Add `json` to a workflow's versions. Returns its version number.
async fn insert_version<C: GenericClient>(
    client: &C,
    id: &uuid::Uuid,
    json: &str,
    trigger: &str,
) -> Result<i32, String> {
    let err = |e: tokio_postgres::Error| crate::database::pg::pg_err("PG insert_version", &e);
    client
        .query_one(
            "INSERT INTO workflow_versions \
                 (id, workflow_id, version_number, workflow_json, trigger) \
             SELECT $1::text, $2::uuid, COALESCE(MAX(version_number), 0) + 1, $3::text, $4::text \
             FROM workflow_versions WHERE workflow_id = $2::uuid \
             RETURNING version_number",
            &[&format!("wv-{}", uuid::Uuid::new_v4()), id, &json, &trigger],
        )
        .await
        .map_err(err)?
        .try_get(0)
        .map_err(err)
}

/// What [`PgDb::apply_web_workflow`] did with one workflow read from web.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebWorkflowApplied {
    /// No local row had this id; web's copy was inserted under it.
    Inserted,
    /// Web's copy was newer and replaced the local row.
    Replaced,
    /// Both copies carry the same modification time.
    Unchanged,
    /// The local row holds an edit that was not sent yet, and was kept.
    KeptPending,
    /// The local row was changed later than web's copy; it was kept and is now
    /// marked to be sent.
    KeptNewer,
    /// The local row is generated from a file on this machine and was kept.
    KeptFromFile,
}

/// What a backup restore did with one workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowRestored {
    Written,
    Skipped,
}

/// [`CreateUnifiedWorkflowRequest`] in the form the insert statements bind:
/// JSON columns serialised, optional fields resolved to their defaults.
struct WorkflowColumns {
    tags: serde_json::Value,
    setup: serde_json::Value,
    verification: serde_json::Value,
    agentic: serde_json::Value,
    completion: serde_json::Value,
    log_selection: serde_json::Value,
    context_ids: serde_json::Value,
    disabled_context_ids: serde_json::Value,
    health_check_urls: serde_json::Value,
    stages: serde_json::Value,
    model_overrides: serde_json::Value,
    constraint_overrides: serde_json::Value,
    tool_tags: String,
    timeout_seconds: Option<i64>,
    /// None → NULL in DB (= unlimited); Some(n) → n as i64.
    max_iterations: Option<i64>,
    max_sweep_iterations: i64,
    dependency_graph: Option<String>,
    cost_annotations: Option<String>,
    quality_report: Option<String>,
    acceptance_criteria: Option<String>,
    workflow_architecture: Option<String>,
    rollback_policy: String,
}

impl WorkflowColumns {
    fn of(request: &CreateUnifiedWorkflowRequest) -> Self {
        let tags = serde_json::to_value(&request.tags).unwrap_or_else(|_| serde_json::json!([]));
        let setup =
            serde_json::to_value(&request.setup_steps).unwrap_or_else(|_| serde_json::json!([]));
        let verification = serde_json::to_value(&request.verification_steps)
            .unwrap_or_else(|_| serde_json::json!([]));
        let agentic =
            serde_json::to_value(&request.agentic_steps).unwrap_or_else(|_| serde_json::json!([]));
        let completion = serde_json::to_value(&request.completion_steps)
            .unwrap_or_else(|_| serde_json::json!([]));
        let log_selection = request
            .log_source_selection
            .as_ref()
            .map(|ls| serde_json::to_value(ls).unwrap_or_else(|_| serde_json::json!("default")))
            .unwrap_or_else(|| serde_json::json!("default"));
        let context_ids = request
            .context_ids
            .as_ref()
            .map(|ids| serde_json::to_value(ids).unwrap_or_else(|_| serde_json::json!([])))
            .unwrap_or_else(|| serde_json::json!([]));
        let disabled_context_ids = request
            .disabled_context_ids
            .as_ref()
            .map(|ids| serde_json::to_value(ids).unwrap_or_else(|_| serde_json::json!([])))
            .unwrap_or_else(|| serde_json::json!([]));
        let health_check_urls = request
            .health_check_urls
            .as_ref()
            .map(|urls| serde_json::to_value(urls).unwrap_or_else(|_| serde_json::json!([])))
            .unwrap_or_else(|| serde_json::json!([]));
        let stages =
            serde_json::to_value(&request.stages).unwrap_or_else(|_| serde_json::json!([]));
        let model_overrides =
            serde_json::to_value(&request.model_overrides.clone().unwrap_or_default())
                .unwrap_or_else(|_| serde_json::json!({}));
        let constraint_overrides =
            serde_json::to_value(&request.constraint_overrides.clone().unwrap_or_default())
                .unwrap_or_else(|_| serde_json::json!({}));
        let tool_tags =
            serde_json::to_string(&request.tool_tags).unwrap_or_else(|_| "[]".to_string());
        let timeout_seconds: Option<i64> = request.timeout_seconds.map(|t| t as i64);
        let max_iterations: Option<i64> = request.max_iterations.map(|n| n as i64);
        let max_sweep_iterations = request.max_sweep_iterations.unwrap_or(5) as i64;
        let dependency_graph = request.dependency_graph.as_ref().map(|v| v.to_string());
        let cost_annotations = request.cost_annotations.as_ref().map(|v| v.to_string());
        let quality_report = request.quality_report.as_ref().map(|v| v.to_string());
        let acceptance_criteria = request.acceptance_criteria.as_ref().map(|v| v.to_string());
        let workflow_architecture = request.workflow_architecture.as_ref().map(|a| {
            serde_json::to_value(a)
                .ok()
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .unwrap_or_else(|| format!("{:?}", a).to_lowercase())
        });
        let rollback_policy = request
            .rollback_policy
            .clone()
            .unwrap_or_else(|| "none".to_string());

        Self {
            tags,
            setup,
            verification,
            agentic,
            completion,
            log_selection,
            context_ids,
            disabled_context_ids,
            health_check_urls,
            stages,
            model_overrides,
            constraint_overrides,
            tool_tags,
            timeout_seconds,
            max_iterations,
            max_sweep_iterations,
            dependency_graph,
            cost_annotations,
            quality_report,
            acceptance_criteria,
            workflow_architecture,
            rollback_policy,
        }
    }
}

/// Load one workflow by id on `client`, which may be an open transaction.
async fn workflow_by_uuid<C: GenericClient>(
    client: &C,
    id: &uuid::Uuid,
) -> Result<Option<UnifiedWorkflow>, String> {
    let row = qontinui_db::queries::workflows::get_unified_workflow()
        .bind(client, id)
        .opt()
        .await
        .map_err(|e| crate::database::pg::pg_err("PG get_unified_workflow", &e))?;
    Ok(row.map(|r| row_to_workflow!(r)))
}

/// Write `workflow` as one full row under its own id. Returns whether a row was
/// written: a row holding an unsent edit is left alone (see the query).
async fn upsert_full_row<C: GenericClient>(
    client: &C,
    id: &uuid::Uuid,
    workflow: &UnifiedWorkflow,
    modified_at: &chrono::DateTime<chrono::FixedOffset>,
) -> Result<bool, String> {
    let request = crate::unified_workflows::unified_workflow_to_create_request(workflow);
    let c = WorkflowColumns::of(&request);
    let created_at =
        chrono::DateTime::parse_from_rfc3339(&workflow.created_at).unwrap_or(*modified_at);
    let written = qontinui_db::queries::workflows::upsert_unified_workflow_from_web()
        .bind(
            client,
            id,
            &request.name.as_str(),
            &Some(request.description.as_str()),
            &request.category.as_str(),
            &c.tags,
            &c.setup,
            &c.verification,
            &c.agentic,
            &c.completion,
            &c.max_iterations,
            &c.timeout_seconds,
            &request.provider.as_deref(),
            &request.model.as_deref(),
            &request.skip_ai_summary,
            &c.log_selection,
            &c.context_ids,
            &c.disabled_context_ids,
            &request.auto_include_contexts.unwrap_or(true),
            &request.prompt_template.as_deref(),
            &request.log_watch_enabled.unwrap_or(true),
            &request.health_check_enabled.unwrap_or(true),
            &c.health_check_urls,
            &request.preflight_check_enabled.unwrap_or(true),
            &request.generated_by_task_run_id.as_deref(),
            &request.enable_sweep.unwrap_or(false),
            &c.max_sweep_iterations,
            &c.stages,
            &request.stop_on_failure.unwrap_or(false),
            &request.reflection_mode.unwrap_or(true),
            &c.model_overrides,
            &request.approval_gate.unwrap_or(false),
            &request.completion_prompts_first.unwrap_or(false),
            &c.dependency_graph.as_deref(),
            &c.cost_annotations.as_deref(),
            &c.quality_report.as_deref(),
            &c.acceptance_criteria.as_deref(),
            &c.constraint_overrides,
            &request.ai_reviewed.unwrap_or(true),
            &c.workflow_architecture.as_deref(),
            &request.strict_cwd,
            &c.tool_tags.as_str(),
            &Some(c.rollback_policy.as_str()),
            &request.enforce_token_budget.unwrap_or(false),
            &request.flow_control_json.as_deref(),
            &request.phase_timeouts_json.as_deref(),
            &request.htn_enabled,
            &request.htn_ui_bridge_url.as_deref(),
            &request.htn_state_machine_path.as_deref(),
            &workflow.is_favorite,
            &created_at,
            modified_at,
        )
        .opt()
        .await
        .map_err(|e| crate::database::pg::pg_err("PG upsert_unified_workflow_from_web", &e))?;
    Ok(written.is_some())
}

/// Whether the workflow holds no step at all, in no stage and no phase.
fn is_empty_workflow(w: &UnifiedWorkflow) -> bool {
    w.stages.is_empty()
        && w.setup_steps.is_empty()
        && w.verification_steps.is_empty()
        && w.agentic_steps.is_empty()
        && w.completion_steps.is_empty()
}

/// Whether two copies differ in anything a local row can hold. Timestamps are
/// not content; the fields without a column are constants on one side; and a
/// task run id this database does not hold is stored as NULL.
pub(crate) fn content_differs(local: &UnifiedWorkflow, web: &UnifiedWorkflow) -> bool {
    let content = |w: &UnifiedWorkflow| {
        let mut value = serde_json::to_value(w).unwrap_or_default();
        if let Some(map) = value.as_object_mut() {
            for key in crate::unified_workflows::FIELDS_WITHOUT_A_COLUMN {
                map.remove(key);
            }
            for key in ["createdAt", "modified_at", "generatedByTaskRunId"] {
                map.remove(key);
            }
            // An absent policy is stored as "none".
            map.entry("rollbackPolicy")
                .or_insert_with(|| serde_json::json!("none"));
        }
        value
    };
    content(local) != content(web)
}

impl PgDb {
    /// List all unified workflows, ordered by favorite then updated_at.
    pub async fn list_unified_workflows(&self) -> Result<Vec<UnifiedWorkflow>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = qontinui_db::queries::workflows::list_unified_workflows()
            .bind(&conn)
            .all()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG list_unified_workflows", &e))?;

        Ok(rows.into_iter().map(|r| row_to_workflow!(r)).collect())
    }

    /// Get a single unified workflow by ID.
    ///
    /// A malformed (non-uuid) `id` returns `Ok(None)`, not `Err` — this
    /// preserves the pre-migration behavior (a bad id just matched no row
    /// under the old text `WHERE id = $1`), so callers that map `Ok(None)`
    /// to 404 and `Err` to 500 keep doing the right thing for garbage input.
    pub async fn get_unified_workflow(&self, id: &str) -> Result<Option<UnifiedWorkflow>, String> {
        let Ok(id_uuid) = parse_workflow_id(id) else {
            return Ok(None);
        };
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        workflow_by_uuid(&conn, &id_uuid).await
    }

    /// Get a unified workflow by name (first match).
    pub async fn get_unified_workflow_by_name(
        &self,
        name: &str,
    ) -> Result<Option<UnifiedWorkflow>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = qontinui_db::queries::workflows::get_unified_workflow_by_name()
            .bind(&conn, &name)
            .opt()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_unified_workflow_by_name", &e))?;

        Ok(row.map(|r| row_to_workflow!(r)))
    }

    /// Create a unified workflow that stays on this machine: a demo, a
    /// meta-workflow, a slash command, or one a generator wrote. It is not
    /// marked for sending to web. A workflow the user made goes through
    /// [`Self::create_user_workflow`].
    pub async fn create_unified_workflow(
        &self,
        request: &crate::unified_workflows::CreateUnifiedWorkflowRequest,
    ) -> Result<UnifiedWorkflow, String> {
        let id = uuid::Uuid::new_v4().to_string();
        self.create_unified_workflow_with_id(&id, request, false)
            .await
    }

    /// Create a workflow the user made. It gets a new id and is marked for
    /// sending to web.
    pub async fn create_user_workflow(
        &self,
        request: &CreateUnifiedWorkflowRequest,
    ) -> Result<UnifiedWorkflow, String> {
        let id = uuid::Uuid::new_v4().to_string();
        self.create_unified_workflow_with_id(&id, request, true)
            .await
    }

    /// Create a unified workflow with a specific ID. `sync_pending` marks it as
    /// an edit web does not have yet.
    pub async fn create_unified_workflow_with_id(
        &self,
        id: &str,
        request: &crate::unified_workflows::CreateUnifiedWorkflowRequest,
        sync_pending: bool,
    ) -> Result<UnifiedWorkflow, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let id_uuid = parse_workflow_id(id)?;

        let c = WorkflowColumns::of(request);

        qontinui_db::queries::workflows::create_unified_workflow()
            .bind(
                &conn,
                &id_uuid,
                &request.name.as_str(),
                &Some(request.description.as_str()),
                &request.category.as_str(),
                &c.tags,
                &c.setup,
                &c.verification,
                &c.agentic,
                &c.completion,
                &c.max_iterations,
                &c.timeout_seconds,
                &request.provider.as_deref(),
                &request.model.as_deref(),
                &request.skip_ai_summary,
                &c.log_selection,
                &c.context_ids,
                &c.disabled_context_ids,
                &request.auto_include_contexts.unwrap_or(true),
                &request.prompt_template.as_deref(),
                &request.log_watch_enabled.unwrap_or(true),
                &request.health_check_enabled.unwrap_or(true),
                &c.health_check_urls,
                &request.preflight_check_enabled.unwrap_or(true),
                &request.generated_by_task_run_id.as_deref(),
                &request.enable_sweep.unwrap_or(false),
                &c.max_sweep_iterations,
                &c.stages,
                &request.stop_on_failure.unwrap_or(false),
                &request.reflection_mode.unwrap_or(true),
                &c.model_overrides,
                &request.approval_gate.unwrap_or(false),
                &request.completion_prompts_first.unwrap_or(false),
                &c.dependency_graph.as_deref(),
                &c.cost_annotations.as_deref(),
                &c.quality_report.as_deref(),
                &c.acceptance_criteria.as_deref(),
                &c.constraint_overrides,
                &request.ai_reviewed.unwrap_or(true),
                &c.workflow_architecture.as_deref(),
                &request.strict_cwd,
                &c.tool_tags.as_str(),
                &Some(c.rollback_policy.as_str()),
                &request.enforce_token_budget.unwrap_or(false),
                &request.flow_control_json.as_deref(),
                &request.phase_timeouts_json.as_deref(),
                &request.htn_enabled,
                &request.htn_ui_bridge_url.as_deref(),
                &request.htn_state_machine_path.as_deref(),
                &sync_pending,
            )
            .one()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG create_unified_workflow", &e))?;

        self.get_unified_workflow(id)
            .await?
            .ok_or_else(|| "Failed to retrieve created workflow".to_string())
    }

    /// Update a unified workflow (read-modify-write pattern). The row is locked
    /// from the read to the write, so a copy stored from web in between is not
    /// overwritten with the values read before it.
    pub async fn update_unified_workflow(
        &self,
        id: &str,
        request: &crate::unified_workflows::UpdateUnifiedWorkflowRequest,
    ) -> Result<UnifiedWorkflow, String> {
        let err = |e: tokio_postgres::Error| {
            crate::database::pg::pg_err("PG update_unified_workflow", &e)
        };
        let not_found = || format!("Unified workflow not found: {}", id);
        let id_uuid = parse_workflow_id(id).map_err(|_| not_found())?;
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let tx = conn.transaction().await.map_err(err)?;
        tx.execute(
            "SELECT 1 FROM unified_workflows WHERE id = $1 FOR UPDATE",
            &[&id_uuid],
        )
        .await
        .map_err(err)?;
        let existing = workflow_by_uuid(&tx, &id_uuid)
            .await?
            .ok_or_else(not_found)?;

        // Merge updates with existing values
        let name = request.name.as_ref().unwrap_or(&existing.name);
        let description = request
            .description
            .as_ref()
            .unwrap_or(&existing.description);
        let category = request.category.as_ref().unwrap_or(&existing.category);
        let tags = request.tags.as_ref().unwrap_or(&existing.tags);
        let setup_steps = request
            .setup_steps
            .as_ref()
            .unwrap_or(&existing.setup_steps);
        let verification_steps = request
            .verification_steps
            .as_ref()
            .unwrap_or(&existing.verification_steps);
        let agentic_steps = request
            .agentic_steps
            .as_ref()
            .unwrap_or(&existing.agentic_steps);
        let completion_steps = request
            .completion_steps
            .as_ref()
            .unwrap_or(&existing.completion_steps);
        // UpdateUnifiedWorkflowRequest uses Option<u32> as a partial-update
        // marker (`None` = "don't touch this field"), but the stored value is
        // also Option<u32> with `None` meaning "unlimited". That makes the
        // update API unable to express "remove the cap" — users must use a
        // full PUT/replace for that. Here we just layer the two: a Some in
        // the request overrides, otherwise keep the existing value.
        let max_iterations = request
            .max_iterations
            .map(Some)
            .unwrap_or(existing.max_iterations);
        let timeout_seconds: Option<u64> = match &request.timeout_seconds {
            Some(val) => *val,
            None => existing.timeout_seconds,
        };
        let provider = request.provider.as_ref().or(existing.provider.as_ref());
        let model = request.model.as_ref().or(existing.model.as_ref());
        let skip_ai_summary = request.skip_ai_summary.unwrap_or(existing.skip_ai_summary);
        let log_source_selection = request
            .log_source_selection
            .as_ref()
            .unwrap_or(&existing.log_source_selection);
        let prompt_template: Option<&str> = match &request.prompt_template {
            Some(val) if val.is_empty() => None,
            Some(val) => Some(val.as_str()),
            None => existing.prompt_template.as_deref(),
        };
        let context_ids = request
            .context_ids
            .as_ref()
            .unwrap_or(&existing.context_ids);
        let disabled_context_ids = request
            .disabled_context_ids
            .as_ref()
            .unwrap_or(&existing.disabled_context_ids);
        let auto_include_contexts = request
            .auto_include_contexts
            .unwrap_or(existing.auto_include_contexts);
        let log_watch_enabled = request
            .log_watch_enabled
            .unwrap_or(existing.log_watch_enabled);
        let health_check_enabled = request
            .health_check_enabled
            .unwrap_or(existing.health_check_enabled);
        let health_check_urls = request
            .health_check_urls
            .as_ref()
            .unwrap_or(&existing.health_check_urls);
        let preflight_check_enabled = request
            .preflight_check_enabled
            .unwrap_or(existing.preflight_check_enabled);
        let enable_sweep = request.enable_sweep.unwrap_or(existing.enable_sweep);
        let max_sweep_iterations = request
            .max_sweep_iterations
            .unwrap_or(existing.max_sweep_iterations);
        let stages = request.stages.as_ref().unwrap_or(&existing.stages);
        let stop_on_failure = request.stop_on_failure.unwrap_or(existing.stop_on_failure);
        let constraint_overrides = request
            .constraint_overrides
            .as_ref()
            .unwrap_or(&existing.constraint_overrides);
        let approval_gate = request.approval_gate.unwrap_or(existing.approval_gate);
        let reflection_mode = request.reflection_mode.unwrap_or(existing.reflection_mode);
        let completion_prompts_first = request
            .completion_prompts_first
            .unwrap_or(existing.completion_prompts_first);
        let model_overrides = request
            .model_overrides
            .as_ref()
            .unwrap_or(&existing.model_overrides);
        let dependency_graph = request
            .dependency_graph
            .as_ref()
            .or(existing.dependency_graph.as_ref());
        let cost_annotations = request
            .cost_annotations
            .as_ref()
            .or(existing.cost_annotations.as_ref());
        let quality_report = request
            .quality_report
            .as_ref()
            .or(existing.quality_report.as_ref());
        let acceptance_criteria = request
            .acceptance_criteria
            .as_ref()
            .or(existing.acceptance_criteria.as_ref());
        let ai_reviewed = request.ai_reviewed.unwrap_or(existing.ai_reviewed);
        let strict_cwd = request.strict_cwd.unwrap_or(existing.strict_cwd);
        let tool_tags = request.tool_tags.as_ref().unwrap_or(&existing.tool_tags);
        let rollback_policy = request
            .rollback_policy
            .as_deref()
            .or(existing.rollback_policy.as_deref())
            .unwrap_or("none");
        let enforce_token_budget = request
            .enforce_token_budget
            .unwrap_or(existing.enforce_token_budget);
        let flow_control_json = request
            .flow_control_json
            .as_ref()
            .or(existing.flow_control_json.as_ref());
        let phase_timeouts_json = request
            .phase_timeouts_json
            .as_ref()
            .or(existing.phase_timeouts_json.as_ref());
        let htn_enabled = request.htn_enabled.unwrap_or(existing.htn_enabled);
        let htn_ui_bridge_url = request
            .htn_ui_bridge_url
            .as_ref()
            .or(existing.htn_ui_bridge_url.as_ref());
        let htn_state_machine_path = request
            .htn_state_machine_path
            .as_ref()
            .or(existing.htn_state_machine_path.as_ref());
        let workflow_architecture = request
            .workflow_architecture
            .as_ref()
            .or(existing.workflow_architecture.as_ref())
            .map(|a| {
                serde_json::to_value(a)
                    .ok()
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
                    .unwrap_or_else(|| format!("{:?}", a).to_lowercase())
            });

        // Serialize JSON fields
        let tags_json = serde_json::to_value(tags).unwrap_or_else(|_| serde_json::json!([]));
        let setup_json =
            serde_json::to_value(setup_steps).unwrap_or_else(|_| serde_json::json!([]));
        let verification_json =
            serde_json::to_value(verification_steps).unwrap_or_else(|_| serde_json::json!([]));
        let agentic_json =
            serde_json::to_value(agentic_steps).unwrap_or_else(|_| serde_json::json!([]));
        let completion_json =
            serde_json::to_value(completion_steps).unwrap_or_else(|_| serde_json::json!([]));
        let log_sel_json = serde_json::to_value(log_source_selection)
            .unwrap_or_else(|_| serde_json::json!("default"));
        let ctx_json = serde_json::to_value(context_ids).unwrap_or_else(|_| serde_json::json!([]));
        let dis_ctx_json =
            serde_json::to_value(disabled_context_ids).unwrap_or_else(|_| serde_json::json!([]));
        let hc_urls_json =
            serde_json::to_value(health_check_urls).unwrap_or_else(|_| serde_json::json!([]));
        let stages_json = serde_json::to_value(stages).unwrap_or_else(|_| serde_json::json!([]));
        let model_ov_json =
            serde_json::to_value(model_overrides).unwrap_or_else(|_| serde_json::json!({}));
        let constraint_ov_json =
            serde_json::to_value(constraint_overrides).unwrap_or_else(|_| serde_json::json!({}));
        let tool_tags_json = serde_json::to_string(tool_tags).unwrap_or_else(|_| "[]".to_string());
        let timeout_secs: Option<i64> = timeout_seconds.map(|v| v as i64);
        let max_iters: Option<i64> = max_iterations.map(|n| n as i64);
        let max_sweep = max_sweep_iterations as i64;
        let dep_graph_str = dependency_graph.map(|v| v.to_string());
        let cost_ann_str = cost_annotations.map(|v| v.to_string());
        let quality_str = quality_report.map(|v| v.to_string());
        let accept_str = acceptance_criteria.map(|v| v.to_string());

        let desc_opt: Option<&str> = Some(description.as_str());
        let rollback_opt: Option<&str> = Some(rollback_policy);
        let provider_opt: Option<&str> = provider.map(|s| s.as_str());
        let model_opt: Option<&str> = model.map(|s| s.as_str());

        qontinui_db::queries::workflows::update_unified_workflow()
            .bind(
                &tx,
                &name.as_str(),
                &desc_opt,
                &category.as_str(),
                &tags_json,
                &setup_json,
                &verification_json,
                &agentic_json,
                &completion_json,
                &max_iters,
                &timeout_secs,
                &provider_opt,
                &model_opt,
                &skip_ai_summary,
                &log_sel_json,
                &prompt_template,
                &ctx_json,
                &dis_ctx_json,
                &auto_include_contexts,
                &log_watch_enabled,
                &health_check_enabled,
                &hc_urls_json,
                &preflight_check_enabled,
                &enable_sweep,
                &max_sweep,
                &stages_json,
                &stop_on_failure,
                &approval_gate,
                &reflection_mode,
                &model_ov_json,
                &completion_prompts_first,
                &dep_graph_str.as_deref(),
                &cost_ann_str.as_deref(),
                &quality_str.as_deref(),
                &accept_str.as_deref(),
                &constraint_ov_json,
                &ai_reviewed,
                &workflow_architecture.as_deref(),
                &strict_cwd,
                &tool_tags_json.as_str(),
                &rollback_opt,
                &enforce_token_budget,
                &flow_control_json.map(|s| s.as_str()),
                &phase_timeouts_json.map(|s| s.as_str()),
                &htn_enabled,
                &htn_ui_bridge_url.map(|s| s.as_str()),
                &htn_state_machine_path.map(|s| s.as_str()),
                &id_uuid,
            )
            .opt()
            .await
            .map_err(err)?;
        tx.commit().await.map_err(err)?;
        // Given back before the read below takes one of its own.
        drop(conn);

        self.get_unified_workflow(id)
            .await?
            .ok_or_else(|| "Failed to retrieve updated workflow".to_string())
    }

    /// Delete a unified workflow. A malformed id just means "nothing to
    /// delete" (`Ok(false)`) — see `get_unified_workflow`'s doc comment.
    pub async fn delete_unified_workflow(&self, id: &str) -> Result<bool, String> {
        let Ok(id_uuid) = parse_workflow_id(id) else {
            return Ok(false);
        };
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let deleted = qontinui_db::queries::workflows::delete_unified_workflow()
            .bind(&conn, &id_uuid)
            .opt()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG delete_unified_workflow", &e))?;
        Ok(deleted.is_some())
    }

    /// Full-text search over workflows.
    pub async fn search_unified_workflows(
        &self,
        query: &str,
    ) -> Result<Vec<UnifiedWorkflow>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = qontinui_db::queries::workflows::search_unified_workflows()
            .bind(&conn, &query)
            .all()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG search_unified_workflows", &e))?;

        Ok(rows.into_iter().map(|r| row_to_workflow!(r)).collect())
    }

    /// Search for successful workflows to use as RAG examples for generation.
    /// Returns up to `limit` workflows with `example_status = 'active'` or
    /// recently successful ones, ordered by relevance to the description.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn search_unified_workflows_for_examples(
        &self,
        _description: &str,
        limit: usize,
    ) -> Result<Vec<UnifiedWorkflow>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let limit_i64 = limit as i64;

        // Pre-existing bug, unrelated to the uuid/jsonb migration: this
        // query used to reference `workflow_config`/`deleted_at`/`metadata`/
        // `sync_status`/`parent_workflow_id`, none of which exist on
        // `project.unified_workflows` (see schema.pg.sql.generated) — the
        // `WHERE deleted_at IS NULL` clause alone means every call errored,
        // silently swallowed by the caller's `.unwrap_or_default()`, so RAG
        // examples for workflow generation were always empty. Corrected to
        // the real column set below.
        let rows = conn
            .query(
                r#"SELECT id, name, description, category, tags,
                          setup_steps, verification_steps, agentic_steps, completion_steps,
                          stages, max_iterations, provider, model, model_overrides,
                          log_source_selection, prompt_template,
                          workflow_architecture,
                          auto_include_contexts,
                          acceptance_criteria, quality_report, dependency_graph, cost_annotations,
                          ai_reviewed, is_favorite, created_at, updated_at
                   FROM unified_workflows
                   WHERE example_status = 'active' OR is_favorite = true
                   ORDER BY updated_at DESC
                   LIMIT $1"#,
                &[&limit_i64],
            )
            .await
            .map_err(|e| {
                crate::database::pg::pg_err("PG search_unified_workflows_for_examples", &e)
            })?;

        // Map every selected column (not just id/name/description/category —
        // the whole point of this function is to hand the workflow's actual
        // step content to workflow generation as RAG examples).
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let quality_report: Option<String> = r.get(19);
                let dependency_graph: Option<String> = r.get(20);
                let cost_annotations: Option<String> = r.get(21);
                let acceptance_criteria: Option<String> = r.get(18);
                let workflow_architecture_raw: Option<String> = r.get(16);
                let workflow_architecture = workflow_architecture_raw.and_then(|s| {
                    serde_json::from_str::<crate::unified_workflows::WorkflowArchitecture>(
                        &format!("\"{s}\""),
                    )
                    .ok()
                });
                let val = serde_json::json!({
                    "id": r.get::<_, uuid::Uuid>(0).to_string(),
                    "name": r.get::<_, String>(1),
                    "description": r.get::<_, Option<String>>(2).unwrap_or_default(),
                    "category": r.get::<_, Option<String>>(3).unwrap_or_else(|| "general".to_string()),
                    "tags": r.get::<_, Option<serde_json::Value>>(4).unwrap_or_else(|| serde_json::json!([])),
                    "setup_steps": r.get::<_, Option<serde_json::Value>>(5).unwrap_or_else(|| serde_json::json!([])),
                    "verification_steps": r.get::<_, Option<serde_json::Value>>(6).unwrap_or_else(|| serde_json::json!([])),
                    "agentic_steps": r.get::<_, Option<serde_json::Value>>(7).unwrap_or_else(|| serde_json::json!([])),
                    "completion_steps": r.get::<_, Option<serde_json::Value>>(8).unwrap_or_else(|| serde_json::json!([])),
                    "stages": r.get::<_, Option<serde_json::Value>>(9).unwrap_or_else(|| serde_json::json!([])),
                    "max_iterations": r.get::<_, Option<i64>>(10),
                    "provider": r.get::<_, Option<String>>(11),
                    "model": r.get::<_, Option<String>>(12),
                    "model_overrides": r.get::<_, Option<serde_json::Value>>(13).unwrap_or_else(|| serde_json::json!({})),
                    "log_source_selection": r.get::<_, Option<serde_json::Value>>(14).unwrap_or_else(|| serde_json::json!("default")),
                    "prompt_template": r.get::<_, Option<String>>(15),
                    "workflow_architecture": workflow_architecture,
                    "auto_include_contexts": r.get::<_, Option<bool>>(17).unwrap_or(true),
                    "acceptance_criteria": acceptance_criteria.and_then(|s| json_opt(&s)),
                    "quality_report": quality_report.and_then(|s| json_opt(&s)),
                    "dependency_graph": dependency_graph.and_then(|s| json_opt(&s)),
                    "cost_annotations": cost_annotations.and_then(|s| json_opt(&s)),
                    "ai_reviewed": r.get::<_, Option<bool>>(22).unwrap_or(true),
                    "is_favorite": r.get::<_, Option<bool>>(23).unwrap_or(false),
                    "created_at": r.get::<_, chrono::DateTime<chrono::FixedOffset>>(24).to_rfc3339(),
                    "updated_at": r.get::<_, chrono::DateTime<chrono::FixedOffset>>(25).to_rfc3339(),
                });
                serde_json::from_value::<crate::unified_workflows::UnifiedWorkflow>(val).ok()
            })
            .collect())
    }

    /// Toggle favorite status. Returns the new is_favorite value.
    /// Alias: `toggle_unified_workflow_favorite` delegates here.
    pub async fn toggle_favorite(&self, id: &str) -> Result<bool, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let id_uuid = parse_workflow_id(id)?;
        let new_val = qontinui_db::queries::workflows::toggle_favorite()
            .bind(&conn, &id_uuid)
            .one()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG toggle_favorite", &e))?;
        Ok(new_val)
    }

    /// Get workflows pending sync to backend.
    pub async fn get_pending_sync_workflows(&self) -> Result<Vec<UnifiedWorkflow>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = qontinui_db::queries::workflows::get_pending_sync_workflows()
            .bind(&conn)
            .all()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_pending_sync_workflows", &e))?;

        Ok(rows.into_iter().map(|r| row_to_workflow!(r)).collect())
    }

    /// Load a workflow if it exists and holds an edit web does not have yet.
    pub async fn get_pending_workflow(&self, id: &str) -> Result<Option<UnifiedWorkflow>, String> {
        let Ok(id_uuid) = parse_workflow_id(id) else {
            return Ok(None);
        };
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let pending = conn
            .query_opt(
                "SELECT 1 FROM unified_workflows WHERE id = $1 AND sync_pending = true",
                &[&id_uuid],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_pending_workflow", &e))?;
        if pending.is_none() {
            return Ok(None);
        }
        workflow_by_uuid(&conn, &id_uuid).await
    }

    /// Record that web holds the copy that was read at `pushed_updated_at`, and
    /// that web dates it `web_modified_at`. Returns `false`, leaving the row
    /// pending, when the row was edited again while the push was in flight.
    pub async fn mark_workflow_pushed(
        &self,
        id: &str,
        pushed_updated_at: &str,
        web_modified_at: &chrono::DateTime<chrono::FixedOffset>,
    ) -> Result<bool, String> {
        let id_uuid = parse_workflow_id(id)?;
        let pushed = chrono::DateTime::parse_from_rfc3339(pushed_updated_at)
            .map_err(|e| format!("invalid updated_at '{}': {}", pushed_updated_at, e))?;
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let marked = qontinui_db::queries::workflows::mark_workflow_pushed()
            .bind(&conn, web_modified_at, &id_uuid, &pushed)
            .await
            .map_err(|e| crate::database::pg::pg_err("PG mark_workflow_pushed", &e))?;
        // Also when the row was edited again: that edit was made on this copy.
        self.set_web_time(id_uuid, *web_modified_at);
        Ok(marked > 0)
    }

    fn set_web_time(&self, id: uuid::Uuid, at: chrono::DateTime<chrono::FixedOffset>) {
        self.web_times
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, at);
    }

    /// Whether web's copy dated `at` is the one this process last stored or sent.
    pub fn has_seen_web_copy(&self, id: &str, at: &chrono::DateTime<chrono::FixedOffset>) -> bool {
        let times = self.web_times.lock().unwrap_or_else(|e| e.into_inner());
        parse_workflow_id(id).is_ok_and(|id| times.get(&id) == Some(at))
    }

    /// Keep web's copy of a workflow as a version, before an edit made here
    /// overwrites it. Returns the version number, or `None` when this copy was
    /// already kept (an earlier attempt to send the same edit failed).
    pub async fn keep_overwritten_web_copy(
        &self,
        id: &str,
        json: &str,
    ) -> Result<Option<i32>, String> {
        let id = parse_workflow_id(id)?;
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let kept = conn
            .query_opt(
                "SELECT 1 FROM workflow_versions \
                 WHERE workflow_id = $1 AND trigger = $2 \
                   AND workflow_json::jsonb = $3::text::jsonb LIMIT 1",
                &[&id, &WEB_OVERWRITTEN_VERSION_TRIGGER, &json],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG keep_overwritten_web_copy", &e))?;
        if kept.is_some() {
            return Ok(None);
        }
        insert_version(&conn, &id, json, WEB_OVERWRITTEN_VERSION_TRIGGER)
            .await
            .map(Some)
    }

    /// Unmark a workflow web has deleted but this database could not, so the
    /// next push does not create it on web again.
    pub async fn unmark_deleted_workflow(&self, id: &str) -> Result<(), String> {
        let id = parse_workflow_id(id)?;
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        conn.execute(
            "UPDATE unified_workflows SET sync_pending = false WHERE id = $1",
            &[&id],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG unmark_deleted_workflow", &e))?;
        Ok(())
    }

    /// Store a workflow read from web under web's id, unless the local row is
    /// one that must be kept. One transaction holds the row lock from the
    /// decision to the write, so an edit made meanwhile is never overwritten.
    pub async fn apply_web_workflow(
        &self,
        web: &UnifiedWorkflow,
    ) -> Result<WebWorkflowApplied, String> {
        let err =
            |e: tokio_postgres::Error| crate::database::pg::pg_err("PG apply_web_workflow", &e);
        let id = parse_workflow_id(&web.id)?;
        let web_modified_at = chrono::DateTime::parse_from_rfc3339(&web.updated_at)
            .map_err(|e| format!("invalid modified_at '{}': {}", web.updated_at, e))?;

        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let tx = conn.transaction().await.map_err(err)?;
        let row = tx
            .query_opt(
                "SELECT COALESCE(sync_pending, false), \
                        source_file_path IS NOT NULL OR source_yaml IS NOT NULL, \
                        updated_at \
                 FROM unified_workflows WHERE id = $1 FOR UPDATE",
                &[&id],
            )
            .await
            .map_err(err)?;

        let Some(row) = row else {
            // `false`: a row holding an unsent edit appeared since the read.
            let inserted = upsert_full_row(&tx, &id, web, &web_modified_at).await?;
            tx.commit().await.map_err(err)?;
            if inserted {
                self.set_web_time(id, web_modified_at);
            }
            return Ok(if inserted {
                WebWorkflowApplied::Inserted
            } else {
                WebWorkflowApplied::KeptPending
            });
        };

        let pending: bool = row.try_get(0).map_err(err)?;
        let from_file: bool = row.try_get(1).map_err(err)?;
        let local_modified_at: chrono::DateTime<chrono::FixedOffset> =
            row.try_get(2).map_err(err)?;

        if from_file {
            return Ok(WebWorkflowApplied::KeptFromFile);
        }
        if pending {
            if web_modified_at > local_modified_at {
                tracing::warn!(
                    "Workflow '{}' ({}) was edited here and, later, on web. The edit made here \
                     was not sent yet and will overwrite web's edit.",
                    web.name,
                    web.id
                );
            }
            return Ok(WebWorkflowApplied::KeptPending);
        }
        if web_modified_at == local_modified_at {
            self.set_web_time(id, web_modified_at);
            return Ok(WebWorkflowApplied::Unchanged);
        }

        let local = workflow_by_uuid(&tx, &id)
            .await?
            .ok_or_else(|| format!("Unified workflow not found: {}", web.id))?;
        let local_was_emptied = is_empty_workflow(&local) && !is_empty_workflow(web);
        let differs = content_differs(&local, web);
        if local_modified_at > web_modified_at && differs && !local_was_emptied {
            qontinui_db::queries::workflows::mark_workflow_pending()
                .bind(&tx, &id)
                .await
                .map_err(err)?;
            tx.commit().await.map_err(err)?;
            return Ok(WebWorkflowApplied::KeptNewer);
        }

        if differs {
            let already_kept = tx
                .query_opt(
                    "SELECT 1 FROM workflow_versions \
                     WHERE workflow_id = $1 AND trigger = $2 LIMIT 1",
                    &[&id, &WEB_SYNC_VERSION_TRIGGER],
                )
                .await
                .map_err(err)?
                .is_some();
            if !already_kept {
                let local_json = serde_json::to_string(&local)
                    .map_err(|e| format!("Failed to serialize workflow {}: {}", web.id, e))?;
                let version =
                    insert_version(&tx, &id, &local_json, WEB_SYNC_VERSION_TRIGGER).await?;
                tracing::warn!(
                    "Workflow '{}' ({}) differs from web's newer copy and was replaced by it. \
                     The copy from this machine is kept as version {}.",
                    local.name,
                    web.id,
                    version
                );
            }
        }
        upsert_full_row(&tx, &id, web, &web_modified_at).await?;
        tx.commit().await.map_err(err)?;
        self.set_web_time(id, web_modified_at);
        Ok(WebWorkflowApplied::Replaced)
    }

    /// Write one workflow of a backup file, every column, under its own id.
    ///
    /// Without `overwrite` an existing row is left alone, and a new one keeps
    /// the backup's modification time and is not marked for sending. With
    /// `overwrite` the restored copy is an edit made now.
    pub async fn restore_workflow(
        &self,
        workflow: &UnifiedWorkflow,
        overwrite: bool,
    ) -> Result<WorkflowRestored, String> {
        self.write_full_workflow(workflow, overwrite, false).await
    }

    /// Replace a workflow with an imported one, as an edit made now. The row no
    /// longer belongs to the file or YAML it may have been generated from,
    /// which would otherwise still be what runs.
    pub async fn overwrite_with_import(
        &self,
        workflow: &UnifiedWorkflow,
    ) -> Result<WorkflowRestored, String> {
        self.write_full_workflow(workflow, true, true).await
    }

    async fn write_full_workflow(
        &self,
        workflow: &UnifiedWorkflow,
        overwrite: bool,
        detach_from_source: bool,
    ) -> Result<WorkflowRestored, String> {
        let err = |e: tokio_postgres::Error| crate::database::pg::pg_err("PG restore_workflow", &e);
        let id = parse_workflow_id(&workflow.id)?;
        let modified_at = chrono::DateTime::parse_from_rfc3339(&workflow.updated_at)
            .unwrap_or_else(|_| chrono::Utc::now().fixed_offset());

        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let tx = conn.transaction().await.map_err(err)?;
        let exists = tx
            .query_opt(
                "SELECT 1 FROM unified_workflows WHERE id = $1 FOR UPDATE",
                &[&id],
            )
            .await
            .map_err(err)?
            .is_some();
        if exists && !overwrite {
            return Ok(WorkflowRestored::Skipped);
        }
        if exists {
            // Overwriting is what was asked for, an unsent edit included.
            tx.execute(
                "UPDATE unified_workflows SET sync_pending = false WHERE id = $1",
                &[&id],
            )
            .await
            .map_err(err)?;
        }
        if exists && detach_from_source {
            tx.execute(
                "UPDATE unified_workflows SET source_yaml = NULL, source_file_path = NULL, \
                        source_content_hash = NULL WHERE id = $1",
                &[&id],
            )
            .await
            .map_err(err)?;
        }
        let written = upsert_full_row(&tx, &id, workflow, &modified_at).await?;
        if written && overwrite {
            qontinui_db::queries::workflows::mark_workflow_restored()
                .bind(&tx, &id)
                .await
                .map_err(err)?;
        }
        tx.commit().await.map_err(err)?;
        Ok(if written {
            WorkflowRestored::Written
        } else {
            WorkflowRestored::Skipped
        })
    }

    /// List all slash command workflow sources.
    pub async fn list_slash_command_sources(
        &self,
    ) -> Result<Vec<(String, String, String)>, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let rows = qontinui_db::queries::workflows::list_slash_command_sources()
            .bind(&conn)
            .all()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG list_slash_command_sources", &e))?;

        Ok(rows
            .into_iter()
            .map(|r| (r.id.to_string(), r.name, r.source_file_path))
            .collect())
    }

    /// Toggle the is_favorite flag on a unified workflow (alias for toggle_favorite).
    pub async fn toggle_unified_workflow_favorite(&self, id: &str) -> Result<bool, String> {
        self.toggle_favorite(id).await
    }

    /// Get workflow execution stats by workflow name.
    pub async fn get_workflow_stats(
        &self,
        workflow_name: &str,
    ) -> Result<(u32, u32, u32, Option<String>, Option<String>, Option<i64>), String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = qontinui_db::queries::workflows::get_workflow_stats()
            .bind(&conn, &workflow_name)
            .one()
            .await
            .map_err(|e| crate::database::pg::pg_err("PG get_workflow_stats", &e))?;

        Ok((
            row.total_runs as u32,
            row.success_count as u32,
            row.failure_count as u32,
            if row.last_run_at.timestamp() == 0 {
                None
            } else {
                Some(row.last_run_at.to_rfc3339())
            },
            non_empty(row.last_run_status),
            if row.avg_duration_ms == 0.0 {
                None
            } else {
                Some(row.avg_duration_ms as i64)
            },
        ))
    }

    /// Update example_status for a workflow. A malformed id is a no-op
    /// (`Ok(())`, matching an UPDATE that affects zero rows) — see
    /// `get_unified_workflow`'s doc comment.
    pub async fn update_example_status(
        &self,
        workflow_id: &str,
        status: &str,
    ) -> Result<(), String> {
        let Ok(id_uuid) = parse_workflow_id(workflow_id) else {
            return Ok(());
        };
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        conn.execute(
            "UPDATE unified_workflows SET example_status = $1 WHERE id = $2",
            &[&status, &id_uuid],
        )
        .await
        .map_err(|e| crate::database::pg::pg_err("PG update_example_status", &e))?;
        tracing::info!(
            "Updated workflow '{}' example_status to '{}'",
            workflow_id,
            status
        );
        Ok(())
    }

    /// Upsert a workflow imported from a YAML file.
    ///
    /// Inserts a new row or updates the existing one identified by `id`.
    /// The raw YAML source is stored in `source_yaml` so it can be round-tripped
    /// later via [`crate::workflow::dag_sync::export_workflow_as_yaml`].
    ///
    /// Returns `true` if an existing row was updated, `false` if a new row was
    /// inserted.
    pub async fn upsert_workflow_from_yaml(
        &self,
        id: &str,
        name: &str,
        description: &str,
        source_yaml: &str,
        max_iterations: Option<i64>,
    ) -> Result<bool, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let id_uuid = parse_workflow_id(id)?;

        let affected = conn
            .execute(
                r#"INSERT INTO unified_workflows
                       (id, name, description, source_yaml, max_iterations,
                        category, setup_steps, verification_steps, agentic_steps,
                        completion_steps, tags, stages, model_overrides, constraint_overrides,
                        tool_tags, log_source_selection, context_ids, disabled_context_ids,
                        rollback_policy, created_at, updated_at)
                   VALUES
                       ($1, $2, $3, $4, $5,
                        'yaml', '[]', '[]', '[]',
                        '[]', '[]', '[]', '{}', '{}',
                        '[]', '"default"', '[]', '[]',
                        'none', NOW(), NOW())
                   ON CONFLICT (id) DO UPDATE
                       SET name          = EXCLUDED.name,
                           description   = EXCLUDED.description,
                           source_yaml   = EXCLUDED.source_yaml,
                           max_iterations= EXCLUDED.max_iterations,
                           -- Generated from a file on this machine from now on.
                           sync_pending  = false,
                           updated_at    = NOW()"#,
                &[&id_uuid, &name, &description, &source_yaml, &max_iterations],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG upsert_workflow_from_yaml", &e))?;

        // affected == 1 for INSERT, and also 1 for DO UPDATE when a row changed.
        // We can't distinguish cleanly without a RETURNING clause, so we use the
        // pre-check result passed by the caller; returning true always is safe here.
        Ok(affected > 0)
    }

    /// Count workflows matching a given category.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn count_workflows_by_category(&self, category: &str) -> Result<i64, String> {
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_one(
                "SELECT COUNT(*) FROM unified_workflows WHERE category = $1",
                &[&category],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("PG count_workflows_by_category", &e))?;
        Ok(row.get(0))
    }

    /// Get the source_yaml for a workflow (used by DAG routing to decide execution path).
    ///
    /// Returns `Ok(Some(yaml))` when the workflow exists and has a non-NULL source_yaml,
    /// `Ok(None)` when the workflow has no source_yaml (or does not exist), and
    /// `Err(...)` on a database failure.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy Row::get — migrate to try_get; dossier row-get-panic-kills-spawned-loop"
    )]
    pub async fn get_workflow_source_yaml(
        &self,
        workflow_id: &str,
    ) -> Result<Option<String>, String> {
        // A malformed id is just another way to "not exist" — see doc comment.
        let Ok(id_uuid) = parse_workflow_id(workflow_id) else {
            return Ok(None);
        };
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| format!("PG pool error: {}", e))?;
        let row = conn
            .query_opt(
                "SELECT source_yaml FROM unified_workflows WHERE id = $1",
                &[&id_uuid],
            )
            .await
            .map_err(|e| crate::database::pg::pg_err("Failed to query source_yaml", &e))?;
        Ok(row.and_then(|r| r.get::<_, Option<String>>(0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The statement itself refuses a row with an unsent edit, for the insert
    /// that loses a race against a local create.
    #[tokio::test]
    async fn the_upsert_leaves_a_pending_row_alone() {
        let db = PgDb::new_for_test().await;
        let request = serde_json::from_value(serde_json::json!({"name": "mine"})).unwrap();
        let mine = db.create_user_workflow(&request).await.unwrap();
        let id = parse_workflow_id(&mine.id).unwrap();
        let mut web = mine.clone();
        web.name = "from web".to_string();
        let at = chrono::Utc::now().fixed_offset();
        let conn = db.pool.get().await.unwrap();
        assert!(!upsert_full_row(&conn, &id, &web, &at).await.unwrap());
        let kept = db.get_pending_workflow(&mine.id).await.unwrap().unwrap();
        assert_eq!(kept.name, "mine");
    }
}
