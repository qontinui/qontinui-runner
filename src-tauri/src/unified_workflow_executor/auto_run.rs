//! Auto-run trigger for generated workflows.
//!
//! After a meta-workflow ("Generate & Run") completes, this module reads the
//! `result_data.generated_workflow_id` from the task run and spawns the
//! generated workflow for execution.
//!
//! This is a separate module (like `reflection/trigger.rs`) to avoid recursive
//! async type cycles in the compiler: `run_multi_stage` → spawn → `LoopController::run`.

use std::sync::Arc;
use tauri::Manager;
use tracing::info;

use crate::config_storage::ConfigStorage;
use crate::database::pg::PgDb;
use crate::unified_workflows::{UnifiedWorkflow, UnifiedWorkflowExt};
use crate::workflow::dag_schema::DagWorkflowDef;
use crate::AppState;

use super::types::LoopConfig;

/// Dependencies required to launch a generated workflow.
pub struct AutoRunDeps {
    pub app_state: Arc<AppState>,
    pub config_storage: Arc<tokio::sync::Mutex<ConfigStorage>>,
    pub app_handle: tauri::AppHandle,
    pub pid_tracker: Arc<std::sync::Mutex<Vec<u32>>>,
}

/// What to start for a generated workflow. Its task run already exists.
enum LaunchPlan {
    /// The workflow was authored as a DAG: run it with the DAG driver.
    Dag {
        execution_id: String,
        dag_def: Box<DagWorkflowDef>,
    },
    /// Every other workflow: run it with the iteration loop.
    Loop {
        execution_id: String,
        workflow: Box<UnifiedWorkflow>,
        loop_config: Box<LoopConfig>,
    },
}

/// Whether a finished meta run starts the workflow it generated: only when it
/// was asked to, its checks passed and nobody stopped it.
pub(super) fn should_launch_generated(requested: bool, passed: bool, stopped: bool) -> bool {
    requested && passed && !stopped
}

/// Run `database_work` to completion from a synchronous caller.
///
/// The launch is called both from a runtime worker (the meta run's own spawned
/// task) and from a blocking thread. A bare `Handle::block_on` panics on a
/// worker; `block_in_place` is right on both.
fn run_database_work<T>(
    database_work: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let handle =
        tokio::runtime::Handle::try_current().map_err(|_| "No tokio runtime".to_string())?;
    tokio::task::block_in_place(|| handle.block_on(database_work))
}

/// The id of the workflow a meta-workflow's task run generated, read from its
/// `result_data`.
fn prepare_generated(pg_db: &Arc<PgDb>, meta_task_run_id: &str) -> Result<String, String> {
    run_database_work(read_generated_workflow_id(pg_db, meta_task_run_id))
}

async fn read_generated_workflow_id(
    pg_db: &PgDb,
    meta_task_run_id: &str,
) -> Result<String, String> {
    // 1. Get the meta-workflow's task run to read result_data
    let task_run = pg_db
        .get_task_run(meta_task_run_id)
        .await
        .map_err(|e| format!("Failed to get task run: {}", e))?
        .ok_or_else(|| format!("Meta task run not found: {}", meta_task_run_id))?;

    // 2. Extract generated_workflow_id from result_data
    let result_data = task_run
        .result_data
        .as_ref()
        .ok_or("No result_data on meta-workflow task run")?;

    let result_json: serde_json::Value = serde_json::from_str(result_data)
        .map_err(|e| format!("Failed to parse result_data: {}", e))?;

    let generated_workflow_id = result_json
        .get("generated_workflow_id")
        .and_then(|v| v.as_str())
        .ok_or("No generated_workflow_id in result_data")?;
    Ok(generated_workflow_id.to_string())
}

/// Create the task run for a stored workflow and say how to start it.
fn prepare_by_id(
    pg_db: &Arc<PgDb>,
    generated_workflow_id: &str,
    parent_task_run_id: Option<&str>,
) -> Result<LaunchPlan, String> {
    run_database_work(create_child_run(
        pg_db,
        generated_workflow_id,
        parent_task_run_id,
    ))
}

async fn create_child_run(
    pg_db: &Arc<PgDb>,
    generated_workflow_id: &str,
    parent_task_run_id: Option<&str>,
) -> Result<LaunchPlan, String> {
    // 2b. Check for DAG workflow routing
    if let Some(dag_def) =
        crate::workflow::dag_routing::check_dag_routing(generated_workflow_id, pg_db).await
    {
        let execution_id = format!(
            "unified-workflow-{}-{}",
            generated_workflow_id,
            chrono::Utc::now().timestamp_millis()
        );

        let mut input = crate::database::CreateTaskRunInput::new(&execution_id, &dag_def.name)
            .with_prompt(format!("DAG workflow: {}", dag_def.name))
            .with_task_type("ai")
            .with_workflow_name(&dag_def.name)
            .with_workflow_id(generated_workflow_id)
            .with_workflow_type("dag");
        if let Some(parent) = parent_task_run_id {
            input = input.with_parent_task_run_id(parent);
        }
        pg_db
            .create_task_run(&input)
            .await
            .map_err(|e| format!("Failed to create task run: {}", e))?;

        return Ok(LaunchPlan::Dag {
            execution_id,
            dag_def: Box::new(dag_def),
        });
    }

    // 3. Load the generated workflow (via PG)
    let workflow = pg_db
        .get_unified_workflow(generated_workflow_id)
        .await
        .map_err(|e| format!("Failed to load generated workflow: {}", e))?
        .ok_or_else(|| format!("Generated workflow not found: {}", generated_workflow_id))?;

    // 4. Normalize to stages and build config
    let normalized_stages = workflow.normalize_to_stages();
    let total_stages = normalized_stages.len();

    let stages: Vec<crate::step_executor::StageConfig> = normalized_stages
        .iter()
        .enumerate()
        .map(|(idx, stage)| {
            crate::unified_workflows::stage_to_stage_config(
                stage,
                idx,
                total_stages,
                workflow.preflight_check_enabled,
                workflow.log_watch_enabled,
                workflow.health_check_enabled,
                &workflow.health_check_urls,
            )
        })
        .collect();

    let combined_prompt = normalized_stages
        .iter()
        .flat_map(|stage| stage.agentic_steps.iter())
        .filter_map(|step| step.get("content").and_then(|v| v.as_str()))
        .collect::<Vec<_>>()
        .join("\n\n---\n\n");

    // 5. Create task run for the generated workflow
    let execution_id = format!(
        "unified-workflow-{}-{}",
        generated_workflow_id,
        chrono::Utc::now().timestamp_millis()
    );

    let run_agentic_first = !workflow.targeted_error_ids.is_empty();

    let mut input = crate::database::CreateTaskRunInput::new(&execution_id, &workflow.name)
        .with_prompt(&combined_prompt)
        .with_task_type("ai")
        .with_workflow_name(&workflow.name)
        .with_workflow_id(&workflow.id)
        .with_max_sessions(workflow.iter_cap())
        .with_auto_continue(true)
        .with_workflow_type("unified");
    if let Some(parent) = parent_task_run_id {
        input = input.with_parent_task_run_id(parent);
    }

    pg_db
        .create_task_run(&input)
        .await
        .map_err(|e| format!("Failed to create task run: {}", e))?;

    let loop_config = LoopConfig {
        max_iterations: workflow.iter_cap(),
        base_prompt: combined_prompt,
        workflow_name: workflow.name.clone(),
        workflow_id: workflow.id.clone(),
        execution_id: execution_id.clone(),
        targeted_error_ids: workflow.targeted_error_ids.clone(),
        starting_iteration: 0,
        run_agentic_first,
        artifact_dir: None,
        is_dev_mode: cfg!(debug_assertions),
        enable_sweep: workflow.enable_sweep,
        max_sweep_iterations: workflow.max_sweep_iterations,
        stages,
        stop_on_failure: workflow.stop_on_failure,
        constraint_overrides: workflow.constraint_overrides.clone(),
        reflection_mode: workflow.reflection_mode,
        provider_override: None,
        model_override: None,
        model_overrides: workflow.model_overrides.clone(),
        stage_index: None,
        max_sessions: workflow.max_iterations,
        auto_run_generated: false, // Don't cascade auto-run
        approval_gate: workflow.approval_gate,
        blocking_approval: false,
        confidence_threshold: 0.85,
        max_context_tokens: 100_000,
        enforce_token_budget: workflow.enforce_token_budget,
        cross_workflow_learning: true,
        verification_history: std::collections::HashMap::new(),
        routing_context: Default::default(),
        project_path: crate::mcp::shared::current_project_path(),
        acceptance_criteria: workflow.acceptance_criteria.clone(),
        multi_agent_mode: false,
        strict_cwd: false,
        tool_tags: Vec::new(),
        use_worktree: false,
        auto_commit_subagents: None,
        worktree_path: None,
        worktree_branch: None,
        workflow_architecture: None,
        agentic_verification_config: None,
        multi_agent_pipeline_config: None,
        rollback_policy: crate::unified_workflow_executor::RollbackPolicy::None,
        escalation_policy: crate::unified_workflow_executor::blame::EscalationPolicy::default(),
        iteration_diffs: Vec::new(),
        active_canary: None,
        is_canary_run: false,
        phase_timeout_ms: None,
        max_fix_attempts: workflow.max_fix_attempts,
        max_ci_auto_resumes: workflow.max_ci_auto_resumes,
        htn_config: crate::planning_bridge::HtnConfig::default(),
    };

    Ok(LaunchPlan::Loop {
        execution_id,
        workflow: Box::new(workflow),
        loop_config: Box::new(loop_config),
    })
}

/// Launch the generated workflow after a meta-workflow ("Generate & Run") completes.
///
/// Reads `result_data.generated_workflow_id` from the meta-workflow's task run,
/// loads the generated workflow, creates a new task run, and spawns it.
///
/// This is a synchronous function (like `launch_reflection`) to avoid recursive
/// async type cycles.
pub fn launch_generated_workflow(
    deps: AutoRunDeps,
    meta_task_run_id: &str,
) -> Result<String, String> {
    let generated_workflow_id = prepare_generated(&deps.app_state.pg_db, meta_task_run_id)?;
    launch_workflow_by_id(deps, &generated_workflow_id, Some(meta_task_run_id))
}

/// Launch a generated workflow by ID, optionally linked to a parent task run.
///
/// Loads the workflow from PG, builds a `LoopConfig`, and dispatches it via
/// Restate (if enabled) or the legacy executor. Returns the execution ID of
/// the spawned workflow.
///
/// This helper is called from `launch_generated_workflow` (meta-workflow flow)
/// and from the server-mode HTTP dispatch endpoint.
pub fn launch_workflow_by_id(
    deps: AutoRunDeps,
    generated_workflow_id: &str,
    parent_task_run_id: Option<&str>,
) -> Result<String, String> {
    info!(
        "Auto-running generated workflow {} (parent={:?})",
        generated_workflow_id, parent_task_run_id
    );

    let plan = prepare_by_id(
        &deps.app_state.pg_db,
        generated_workflow_id,
        parent_task_run_id,
    )?;

    let (execution_id, workflow, loop_config) = match plan {
        LaunchPlan::Dag {
            execution_id,
            dag_def,
        } => {
            let dag_deps = crate::workflow::dag_driver::DagDriverDeps {
                app_state: deps.app_state.clone(),
                config_storage: deps.config_storage.clone(),
                app_handle: Some(deps.app_handle.clone()),
                execution_id: execution_id.clone(),
                task_run_id: Some(execution_id.clone()),
            };

            let exec_id = execution_id.clone();
            let pg_spawn = deps.app_state.pg_db.clone();
            tokio::spawn(async move {
                let start = std::time::Instant::now();
                let result =
                    crate::workflow::dag_driver::execute_dag_workflow(*dag_def, dag_deps).await;
                let duration = start.elapsed().as_millis() as u64;
                let status = match &result {
                    Ok(r) if r.success => "completed",
                    Ok(_) => "failed",
                    Err(_) => "failed",
                };
                let _ = pg_spawn.update_task_run_status(&exec_id, status).await;
                if let Ok(ref r) = result {
                    if let Ok(metrics_json) = serde_json::to_string(&r.node_metrics) {
                        let _ = pg_spawn
                            .set_task_run_result_data(
                                &exec_id,
                                &serde_json::json!({ "dag_node_metrics": metrics_json })
                                    .to_string(),
                            )
                            .await;
                    }
                }
                tracing::info!(execution_id = %exec_id, ?duration, ?status, "DAG workflow finished");
            });

            return Ok(execution_id);
        }
        LaunchPlan::Loop {
            execution_id,
            workflow,
            loop_config,
        } => (execution_id, workflow, *loop_config),
    };

    // 6. Spawn the workflow
    let wf_name = workflow.name.clone();
    let url_lock = Some(deps.app_state.url_lock_manager.clone());
    let file_registry = Some(deps.app_state.file_registry_manager.clone());
    let file_lock = Some(deps.app_state.file_lock_manager.clone());
    let pg_db_spawn = deps.app_state.pg_db.clone();
    let app_state = deps.app_state;
    let config_storage = deps.config_storage;
    let app_handle = deps.app_handle;
    let pid_tracker = deps.pid_tracker;

    // Check if Restate durable execution should be used
    let mut use_legacy = true;
    let restate_settings = crate::settings::load_settings().restate;
    let restate_workflow_input =
        crate::restate::launch::build_workflow_input_from_loop_config(&loop_config);
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async {
            if crate::restate::launch::should_use_restate(&restate_settings).await {
                match restate_workflow_input {
                    Ok(input) => {
                        if let Err(e) = pg_db_spawn
                            .save_restate_workflow_execution(&execution_id, &execution_id, None)
                            .await
                        {
                            tracing::error!("Failed to record Restate workflow: {}", e);
                        }

                        if let Err(e) = crate::restate::launch::launch_workflow_via_restate(
                            &execution_id,
                            &input,
                            &restate_settings.ingress_url(),
                        )
                        .await
                        {
                            tracing::error!("Restate launch failed, falling back to legacy: {}", e);
                        } else {
                            use_legacy = false;
                        }
                    }
                    Err(e) => {
                        tracing::error!("Failed to build WorkflowInput for Restate: {}", e);
                    }
                }
            }
        })
    });

    // Held, never discarded, while coord's device drain defers autonomous
    // spawns (plan `2026-09-13-drained-runner-never-reaches-idle`).
    let hold_key = format!("auto_run:{generated_workflow_id}");
    if use_legacy {
        super::spawn_workflow_with_panic_guard(
            execution_id.clone(),
            wf_name,
            url_lock,
            file_registry,
            file_lock,
            pg_db_spawn,
            Box::pin(crate::coord_drain_state::held_until_allowed(
                crate::coord_drain_state::SpawnOrigin::Orchestration,
                hold_key,
                async move {
                    let mut controller = super::LoopController::new(
                        app_state,
                        config_storage,
                        app_handle.clone(),
                        pid_tracker,
                    );

                    // Get session manager from app handle for interactive mode
                    let session_manager: Arc<crate::claude_session::SessionManager> = app_handle
                        .state::<Arc<crate::claude_session::SessionManager>>()
                        .inner()
                        .clone();
                    controller = controller.with_session_manager(session_manager);

                    controller
                        .run(
                            loop_config,
                            Vec::new(),
                            Vec::new(),
                            Vec::new(),
                            Vec::new(),
                            Vec::new(),
                            Vec::new(),
                        )
                        .await
                },
            )),
        );
    }

    info!(
        "Auto-run launched: workflow '{}' (task_run: {})",
        workflow.name, execution_id
    );

    Ok(execution_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unified_workflows::CreateUnifiedWorkflowRequest;

    const DAG_YAML: &str = "name: generated-dag\nnodes:\n  a:\n    prompt: Do task A\n";

    /// A stored workflow and a meta task run that names it, as
    /// `save_workflow_artifact` leaves them.
    async fn seed(pg: &Arc<PgDb>, source_yaml: Option<&str>) -> (String, String) {
        let request: CreateUnifiedWorkflowRequest = serde_json::from_value(serde_json::json!({
            "name": "generated",
            "agentic_steps": [{"type": "prompt", "name": "work", "content": "do the work"}],
        }))
        .expect("workflow request");
        let workflow = pg
            .create_unified_workflow(&request)
            .await
            .expect("store workflow");
        if let Some(yaml) = source_yaml {
            pg.upsert_workflow_from_yaml(&workflow.id, "generated", "", yaml, None)
                .await
                .expect("store source_yaml");
        }

        let meta_id = "meta-run".to_string();
        let meta = crate::database::CreateTaskRunInput::new(&meta_id, "meta")
            .with_prompt("generate")
            .with_task_type("ai");
        pg.create_task_run(&meta).await.expect("create meta run");
        let result_data = serde_json::json!({ "generated_workflow_id": workflow.id }).to_string();
        pg.set_task_run_result_data(&meta_id, &result_data)
            .await
            .expect("store result_data");
        (meta_id, workflow.id)
    }

    /// Both database seams, in the order the launch calls them.
    fn prepare(pg: &Arc<PgDb>, meta_id: &str) -> Result<(String, LaunchPlan), String> {
        let workflow_id = prepare_generated(pg, meta_id)?;
        let plan = prepare_by_id(pg, &workflow_id, Some(meta_id))?;
        Ok((workflow_id, plan))
    }

    async fn assert_child_of(pg: &Arc<PgDb>, execution_id: &str, meta_id: &str, kind: &str) {
        let child = pg
            .get_task_run(execution_id)
            .await
            .expect("read child run")
            .expect("the child run exists");
        assert_eq!(child.parent_task_run_id.as_deref(), Some(meta_id));
        assert_eq!(child.workflow_type.as_deref(), Some(kind));
    }

    /// "Generate & Run" calls the launch from the meta run's own
    /// `tokio::spawn`ed task, where a bare `Handle::block_on` panics.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prepares_the_generated_workflow_from_inside_a_task() {
        let pg = PgDb::new_for_test().await;
        let (meta_id, stored_id) = seed(&pg, None).await;

        let (task_pg, task_meta) = (pg.clone(), meta_id.clone());
        let (workflow_id, plan) = tokio::spawn(async move { prepare(&task_pg, &task_meta) })
            .await
            .expect("preparing the launch must not panic inside a task")
            .expect("prepare");

        assert_eq!(workflow_id, stored_id);
        let LaunchPlan::Loop {
            execution_id,
            loop_config,
            ..
        } = plan
        else {
            panic!("a workflow with no source_yaml runs on the loop");
        };
        assert_eq!(loop_config.workflow_id, stored_id);
        assert_eq!(loop_config.execution_id, execution_id);
        assert_eq!(loop_config.base_prompt, "do the work");
        assert_child_of(&pg, &execution_id, &meta_id, "unified").await;
    }

    /// The same for a workflow authored as a DAG.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prepares_a_generated_dag_from_inside_a_task() {
        let pg = PgDb::new_for_test().await;
        let (meta_id, _) = seed(&pg, Some(DAG_YAML)).await;

        let (task_pg, task_meta) = (pg.clone(), meta_id.clone());
        let (_, plan) = tokio::spawn(async move { prepare(&task_pg, &task_meta) })
            .await
            .expect("preparing the launch must not panic inside a task")
            .expect("prepare");

        let LaunchPlan::Dag {
            execution_id,
            dag_def,
        } = plan
        else {
            panic!("a workflow with a DAG source_yaml runs on the DAG driver");
        };
        assert_eq!(dag_def.name, "generated-dag");
        assert_child_of(&pg, &execution_id, &meta_id, "dag").await;
    }

    /// Control: the server-mode dispatch calls the launch from a blocking
    /// thread, which worked before and must keep working.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prepares_the_generated_workflow_from_a_blocking_thread() {
        let pg = PgDb::new_for_test().await;
        let (meta_id, stored_id) = seed(&pg, None).await;

        let (task_pg, task_meta) = (pg.clone(), meta_id.clone());
        let (workflow_id, _) = tokio::task::spawn_blocking(move || prepare(&task_pg, &task_meta))
            .await
            .expect("join")
            .expect("prepare");
        assert_eq!(workflow_id, stored_id);
    }

    #[test]
    fn only_a_passed_run_that_nobody_stopped_starts_its_workflow() {
        assert!(should_launch_generated(true, true, false));
        assert!(!should_launch_generated(true, false, false));
        assert!(!should_launch_generated(true, true, true));
        assert!(!should_launch_generated(false, true, false));
    }

    /// The two halves of "Generate & Run": what the save step records is what
    /// the launch reads.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_launch_reads_the_id_the_save_step_recorded() {
        use crate::step_executor::handlers::save_workflow_artifact::record_generated_workflow;

        let pg = PgDb::new_for_test().await;
        let meta = crate::database::CreateTaskRunInput::new("meta-run", "meta").with_prompt("go");
        pg.create_task_run(&meta).await.expect("create meta run");
        record_generated_workflow(&pg, "meta-run", "wf-1", "Generated").await;

        assert_eq!(prepare_generated(&pg, "meta-run").as_deref(), Ok("wf-1"));
    }
}
