//! Setup phase executor for unified workflows.
//!
//! Executes the setup phase (runs once at the start). Handles both automation
//! steps (shell commands, workflows) and prompt steps (AI tasks). AI session
//! execution is delegated to the UnifiedAiSessionExecutor.

use std::sync::Arc;
use tokio::sync::Mutex as TokioMutex;
use tracing::{info, instrument, warn};

use crate::config_storage::ConfigStorage;
use crate::executor::{prompt_builder, timeout_helper, ExecutionOutcome, IntoOutcome};
use crate::step_executor::{ExecutionStepConfig, StepExecutionResult, StepExecutor};
use crate::step_metadata::{StepDetails, StepMetadata};
use crate::step_registry::{StepEventKind, StepEventLogger};
use crate::step_types::StepType;
use crate::unified_ai_session::{AiSessionConfig, UnifiedAiSessionExecutor};
use crate::workflow_state::{CheckpointManager, StepCheckpoint};
use crate::AppState;

use super::super::phase_configs::{SetupConfig, SetupResult};
use super::super::phase_helpers::{
    build_llm_metrics, cost_limited_step, execute_prompt_response_mode,
};
use super::super::session_spend::{CallUsage, PaidCall, SessionSpend, SpendAccount, SpendKind};
use super::{decode_journalled_ai_output, decode_journalled_step_result, journalled_step};

/// Executes the setup phase (runs once at the start).
///
/// Handles both automation steps (shell commands, workflows) and prompt steps (AI tasks).
/// AI session execution is delegated to the UnifiedAiSessionExecutor.
pub struct SetupExecutor {
    pub(crate) app_state: Arc<AppState>,
    executor: StepExecutor,
    ai_executor: UnifiedAiSessionExecutor,
    broadcaster: crate::event_system::SharedEventBroadcaster,
}

impl SetupExecutor {
    pub fn new(
        app_state: Arc<AppState>,
        config_storage: Arc<TokioMutex<ConfigStorage>>,
        app_handle: tauri::AppHandle,
        pid_tracker: Arc<std::sync::Mutex<Vec<u32>>>,
    ) -> Self {
        Self {
            app_state: app_state.clone(),
            executor: StepExecutor::with_app_handle(
                app_state.clone(),
                config_storage,
                app_handle.clone(),
            ),
            broadcaster: crate::event_system::shared_broadcaster(app_handle.clone()),
            ai_executor: UnifiedAiSessionExecutor::new(app_state, app_handle, pid_tracker),
        }
    }

    /// Enable interactive sessions via the session manager.
    pub fn set_session_manager(&mut self, sm: Arc<crate::claude_session::SessionManager>) {
        self.ai_executor.session_manager = Some(sm);
    }

    /// Set the middleware chain on the inner AI session executor.
    pub fn set_middleware_chain(
        &mut self,
        chain: crate::ai_provider::middleware::AiMiddlewareChain,
    ) {
        self.ai_executor.middleware_chain = Some(chain);
    }

    /// Set the task run ID on the inner step executor for database logging.
    pub fn set_task_run_id(&mut self, task_run_id: String) {
        self.executor.set_task_run_id(task_run_id);
    }

    /// Set the workflow's account pick, propagated like the task run id.
    pub fn set_account(&mut self, account: Option<crate::ai_provider::AccountChoice>) {
        self.executor.set_account(account.clone());
        self.ai_executor.account = account;
    }

    /// Set the path scope policy on the inner step executor.
    pub fn set_path_scope_policy(&mut self, policy: crate::paths::PathScopePolicy) {
        self.executor.set_path_scope_policy(policy);
    }

    /// Get the shared variable store from the inner step executor.
    ///
    /// After setup phase completes, this contains all variables set by API steps
    /// (e.g., `source_findings`, `source_knowledge`). These need to be substituted
    /// into the agentic prompt before the agentic phase runs.
    pub fn shared_variables(
        &self,
    ) -> &crate::orchestrator::context_propagation::SharedVariableStore {
        self.executor.shared_variables()
    }

    /// Run setup steps. Returns true if successful.
    ///
    /// Executes automation steps first (shell commands, etc.), then prompt steps (AI tasks).
    /// The logger is required for consistent step event logging.
    ///
    /// Step checkpointing is integrated for resume capability.
    #[instrument(
        name = "qontinui.workflow.phase.setup",
        skip(self, automation_steps, prompt_steps, logger),
        fields(
            execution_id = %execution_id,
            workflow_name = %workflow_name,
            automation_step_count = automation_steps.len(),
            prompt_step_count = prompt_steps.len()
        )
    )]
    pub async fn run_setup(
        &self,
        automation_steps: &[ExecutionStepConfig],
        prompt_steps: &[ExecutionStepConfig],
        execution_id: &str,
        workflow_name: &str,
        logger: &StepEventLogger,
        stage_index: Option<u32>,
        model_override: Option<String>,
        provider_override: Option<String>,
    ) -> (bool, Vec<StepExecutionResult>) {
        // This phase does not end the run for cost; at the run's limit it only
        // starts no more prompts.
        let cost_trackers = self.app_state.get_cost_trackers(execution_id).await;
        let account = SpendAccount {
            pg: &self.app_state.pg_db,
            trackers: cost_trackers.as_deref(),
            broadcaster: Some(&self.broadcaster),
        };
        let mut all_results = Vec::new();
        let mut overall_success = true;

        // Filter out dev_mode_only steps when not in dev mode
        let automation_steps: Vec<ExecutionStepConfig> = automation_steps
            .iter()
            .filter(|step| {
                if step.dev_mode_only.unwrap_or(false) && !cfg!(debug_assertions) {
                    info!(
                        "SETUP-PHASE: Skipping dev-mode-only automation step: {:?}",
                        step.name
                    );
                    false
                } else {
                    true
                }
            })
            .cloned()
            .collect();
        let automation_steps = automation_steps.as_slice();

        // Create checkpoint manager for step-level checkpointing
        let checkpoint_mgr = CheckpointManager::new("unified");

        // Run automation setup steps first
        if !automation_steps.is_empty() {
            info!(
                "SETUP-PHASE: Running {} automation steps",
                automation_steps.len()
            );

            // Crash-recovery replay: any automation step already journalled
            // as complete returns its recorded result instead of running
            // again. Only the remainder is handed to the executor.
            let mut merged: Vec<Option<StepExecutionResult>> = vec![None; automation_steps.len()];
            let mut pending: Vec<ExecutionStepConfig> = Vec::new();
            let mut pending_idx: Vec<usize> = Vec::new();

            for (idx, step) in automation_steps.iter().enumerate() {
                let step_name = step.name.as_deref().unwrap_or(&step.step_type);
                let journal_type =
                    StepType::from_str_compat(&step.step_type).unwrap_or(StepType::Command);
                let replayed = journalled_step(
                    &checkpoint_mgr,
                    execution_id,
                    "setup",
                    Some(0),
                    stage_index,
                    idx,
                    &step.step_type,
                    journal_type.as_str(),
                    step_name,
                )
                .as_ref()
                .and_then(decode_journalled_step_result);

                match replayed {
                    Some(mut result) => {
                        // The journalled index is relative to the run that
                        // wrote it; re-anchor it to this phase ordering.
                        result.step_index = idx;
                        merged[idx] = Some(result);
                    }
                    None => {
                        pending.push(step.clone());
                        pending_idx.push(idx);
                    }
                }
            }

            let replayed_count = automation_steps.len() - pending.len();
            if replayed_count > 0 {
                info!(
                    "SETUP-PHASE: Replayed {} of {} automation steps from the checkpoint journal",
                    replayed_count,
                    automation_steps.len()
                );
            }

            let mut batch_success = true;
            if pending.is_empty() {
                info!("SETUP-PHASE: All automation steps already journalled, nothing to execute");
            } else {
                // Checkpoint each automation step that is actually going to run
                for (pos, step) in pending.iter().enumerate() {
                    let idx = pending_idx[pos];
                    let step_type =
                        StepType::from_str_compat(&step.step_type).unwrap_or(StepType::Command);
                    let step_name = step.name.as_deref().unwrap_or(&step.step_type);

                    // Use Some(0) instead of None for iteration to ensure SQLite
                    // UNIQUE constraint works correctly (NULL != NULL in SQLite)
                    let mut checkpoint = StepCheckpoint::new(
                        execution_id,
                        "unified",
                        "setup",
                        Some(0),
                        idx,
                        step_type.as_str(),
                    )
                    .with_step_name(step_name)
                    .with_stage_index(stage_index);
                    checkpoint.mark_started();
                    if let Err(e) = checkpoint_mgr.save_step(&checkpoint) {
                        warn!("Failed to save setup step checkpoint: {}", e);
                    }
                }

                let (result, _has_gui) = self
                    .executor
                    .execute_setup_phase(&pending, execution_id, &[])
                    .await;

                batch_success = result.success;

                // Checkpoint completion for each step, keyed on the step index
                // in the FULL phase, not its index in the pending slice.
                for (pos, step_result) in result.steps.iter().enumerate() {
                    let idx = match pending_idx.get(pos) {
                        Some(i) => *i,
                        None => {
                            warn!(
                                "SETUP-PHASE: executor returned {} results for {} dispatched steps",
                                result.steps.len(),
                                pending_idx.len()
                            );
                            break;
                        }
                    };
                    let step = &automation_steps[idx];
                    let step_type =
                        StepType::from_str_compat(&step.step_type).unwrap_or(StepType::Command);
                    let step_name = step.name.as_deref().unwrap_or(&step.step_type);

                    // Use Some(0) instead of None for iteration to ensure SQLite
                    // UNIQUE constraint works correctly (NULL != NULL in SQLite)
                    let mut checkpoint = StepCheckpoint::new(
                        execution_id,
                        "unified",
                        "setup",
                        Some(0),
                        idx,
                        step_type.as_str(),
                    )
                    .with_step_name(step_name)
                    .with_stage_index(stage_index);

                    let duration_ms = step_result.duration_ms as i64;
                    if step_result.success {
                        checkpoint
                            .mark_success(serde_json::to_string(step_result).ok(), duration_ms);
                    } else {
                        checkpoint.mark_failed(
                            step_result.error.as_deref().unwrap_or("Unknown error"),
                            duration_ms,
                        );
                    }

                    if let Err(e) = checkpoint_mgr.save_step(&checkpoint) {
                        warn!("Failed to save setup step completion checkpoint: {}", e);
                    }
                }

                for (pos, mut step_result) in result.steps.into_iter().enumerate() {
                    if let Some(&idx) = pending_idx.get(pos) {
                        step_result.step_index = idx;
                        merged[idx] = Some(step_result);
                    }
                }
            }

            overall_success = overall_success && batch_success;
            all_results.extend(merged.into_iter().flatten());

            if !batch_success {
                warn!("SETUP-PHASE: Automation steps failed");
                return (false, all_results);
            }
        }

        // Run prompt setup steps (AI tasks)
        if !prompt_steps.is_empty() {
            info!(
                "SETUP-PHASE: Running {} prompt steps (AI tasks)",
                prompt_steps.len()
            );

            // Separate response-mode steps from session-mode steps
            let mut session_prompt_steps = Vec::new();
            let mut response_step_count = 0usize;
            for step in prompt_steps {
                // Skip dev_mode_only steps when not in dev mode
                if step.dev_mode_only.unwrap_or(false) && !cfg!(debug_assertions) {
                    info!("Skipping dev-mode-only step: {:?}", step.name);
                    continue;
                }

                if step.prompt_mode.as_deref() == Some("response") {
                    let step_name = step.name.as_deref().unwrap_or("Response Prompt");
                    info!(
                        "SETUP-PHASE: Executing response-mode prompt step: {}",
                        step_name
                    );

                    let step_idx = automation_steps.len() + response_step_count;

                    // Crash-recovery replay: a response-mode prompt already
                    // journalled as complete returns its recorded output rather
                    // than calling (and paying for) the model again.
                    if let Some(output) = journalled_step(
                        &checkpoint_mgr,
                        execution_id,
                        "setup",
                        Some(0),
                        stage_index,
                        step_idx,
                        &step.step_type,
                        "prompt",
                        step_name,
                    )
                    .as_ref()
                    .and_then(decode_journalled_ai_output)
                    {
                        info!(
                            "SETUP-PHASE: Reusing journalled response-mode step '{}' ({} bytes), not re-billing",
                            step_name,
                            output.len()
                        );
                        // Deliberately NOT re-appending to the task output
                        // stream: the run that produced this output already
                        // appended it, and `append_task_output_ex` also
                        // increments `sessions_count`, so replaying it would
                        // both duplicate the text and double-count the session.
                        response_step_count += 1;
                        all_results.push(StepExecutionResult {
                            step_index: all_results.len(),
                            step_type: "prompt".to_string(),
                            step_name: step_name.to_string(),
                            step_id: step.id.clone(),
                            success: true,
                            error: None,
                            screenshot_path: None,
                            started_at: None,
                            ended_at: None,
                            duration_ms: 0,
                            config: crate::step_executor::StepExecutionConfig::default(),
                            verification_details: None,
                            output_data: Some(serde_json::json!({
                                "output": output,
                                "replayed_from_checkpoint": true,
                            })),
                            required: step.required,
                            resolved_inputs: None,
                            extracted_values: None,
                            failure_category: None,
                            interrupted: None,
                        });
                        continue;
                    }

                    if let Some(reason) = account.limit_reason() {
                        warn!("SETUP-PHASE: Not starting step '{}': {}", step_name, reason);
                        response_step_count += 1;
                        all_results.push(cost_limited_step(
                            all_results.len(),
                            step_name,
                            step.id.clone(),
                            step.required,
                            &reason,
                        ));
                        if step.required.unwrap_or(true) {
                            return (false, all_results);
                        }
                        continue;
                    }

                    // Checkpoint the response-mode prompt step as "running"
                    let mut resp_checkpoint = StepCheckpoint::new(
                        execution_id,
                        "unified",
                        "setup",
                        Some(0),
                        step_idx,
                        "prompt",
                    )
                    .with_step_name(step_name)
                    .with_stage_index(stage_index);
                    resp_checkpoint.mark_started();
                    if let Err(e) = checkpoint_mgr.save_step(&resp_checkpoint) {
                        warn!("Failed to save setup response-mode step checkpoint: {}", e);
                    }

                    // Log start event for Active Dashboard visibility
                    let metadata =
                        StepMetadata::setup(execution_id, StepType::Prompt, step_name, step_idx);
                    if let Err(e) = logger.log_start(
                        StepEventKind::SetupAiStart,
                        metadata,
                        StepDetails::default(),
                    ) {
                        warn!("Failed to log setup AI step start event: {}", e);
                    }

                    // Step-level overrides take precedence over phase-level
                    let step_model = step.model.clone().or_else(|| model_override.clone());
                    let step_provider = step.provider.clone().or_else(|| provider_override.clone());

                    // Retry loop for interruption resilience.
                    // Uses the step's retry_count if configured, otherwise falls back to default.
                    let mut retry_count = 0u32;
                    let max_retries = step.retry_count.unwrap_or(2);
                    let retry_delay_ms = step.retry_delay_ms.unwrap_or(10_000);
                    let overall_start = std::time::Instant::now();
                    let resp_result = loop {
                        let doctor_handle = self.app_state.doctor_handle.lock().await.clone();
                        let start = std::time::Instant::now();
                        let resp = execute_prompt_response_mode(
                            step,
                            &self.app_state.pg_db,
                            Some(execution_id),
                            doctor_handle,
                            step_model.clone(),
                            step_provider.clone(),
                            None,
                            None,
                            None,
                            None,
                        )
                        .await;
                        let duration_ms = start.elapsed().as_millis() as u64;
                        // Every attempt is accounted for, a failed one included.
                        let mut spend = SessionSpend::default();
                        if let Some(usage) = &resp.usage {
                            spend = account
                                .record(
                                    &PaidCall {
                                        execution_id,
                                        phase: "setup",
                                        stage_index,
                                        iteration: Some(0),
                                        kind: SpendKind::of_response(usage),
                                        step_model: step_model.as_deref(),
                                        phase_model: None,
                                        provider: step_provider.as_deref(),
                                        target_app: None,
                                    },
                                    usage,
                                    duration_ms,
                                )
                                .await
                                .spend;
                        }
                        match resp.output {
                            Ok(output) => break Ok((output, spend, duration_ms)),
                            Err(e) => {
                                if duration_ms < 5000
                                    && retry_count < max_retries
                                    && account.limit_reason().is_none()
                                {
                                    retry_count += 1;
                                    let delay_secs = retry_delay_ms as f64 / 1000.0;
                                    warn!(
                                        "SETUP-PHASE: Step '{}' appears interrupted ({}ms < 5s), retry {}/{} after {}s delay",
                                        step_name, duration_ms, retry_count, max_retries, delay_secs
                                    );
                                    tokio::time::sleep(std::time::Duration::from_millis(
                                        retry_delay_ms,
                                    ))
                                    .await;
                                    continue;
                                }
                                break Err(e);
                            }
                        }
                    };

                    match resp_result {
                        Ok((output, spend, duration_ms)) => {
                            let llm_metrics = build_llm_metrics(
                                step_model.as_deref(),
                                step_provider.as_deref(),
                                spend.input_tokens,
                                spend.output_tokens,
                            );
                            info!(
                                "SETUP-PHASE: Response-mode step '{}' completed successfully ({} bytes)",
                                step_name,
                                output.len()
                            );
                            // Persist AI output to chunks for the /output endpoint
                            // and increment sessions_count: this branch fires when a
                            // response-mode AI prompt step completes successfully, which
                            // is exactly an AI session for accounting purposes. Without
                            // the bump, tasks whose only AI work runs in setup (e.g.
                            // unified-workflow generation: "Define acceptance criteria"
                            // + "Generate workflow from description") sit at
                            // `sessions_count == 0` while idle in the verification phase
                            // and are auto-failed by the zombie sweep's
                            // `ZERO_SESSION_AUTO_STOP` heuristic — see
                            // `proj_issue_zombie_sweep_completed_sessions.md`.
                            if !output.is_empty() {
                                let formatted = format!(
                                    "\n--- AI Setup Output ({}) ---\n{}\n",
                                    step_name, output
                                );
                                if let Err(e) = self
                                    .app_state
                                    .pg_db
                                    .append_task_output_ex(execution_id, &formatted, true, false)
                                    .await
                                {
                                    warn!("PG append_task_output_ex failed: {}", e);
                                }
                            } else {
                                // Even with empty output, the AI session DID run —
                                // increment so the sweep doesn't reap us.
                                if let Err(e) = self
                                    .app_state
                                    .pg_db
                                    .append_task_output_ex(execution_id, "", true, false)
                                    .await
                                {
                                    warn!(
                                        "PG append_task_output_ex (session increment) failed: {}",
                                        e
                                    );
                                }
                            }
                            // Save completion checkpoint
                            let mut resp_checkpoint = StepCheckpoint::new(
                                execution_id,
                                "unified",
                                "setup",
                                Some(0),
                                step_idx,
                                "prompt",
                            )
                            .with_step_name(step_name)
                            .with_stage_index(stage_index);
                            resp_checkpoint.mark_success(Some(output.clone()), duration_ms as i64);
                            if let Err(e) = checkpoint_mgr.save_step(&resp_checkpoint) {
                                warn!("Failed to save setup response-mode step completion checkpoint: {}", e);
                            }

                            // Log complete event for Active Dashboard visibility
                            let metadata = StepMetadata::setup(
                                execution_id,
                                StepType::Prompt,
                                step_name,
                                step_idx,
                            );
                            if let Err(e) = logger.log_complete(
                                StepEventKind::SetupAiComplete,
                                metadata,
                                StepDetails::default(),
                                duration_ms as i64,
                            ) {
                                warn!("Failed to log setup AI step complete event: {}", e);
                            }
                            response_step_count += 1;
                            all_results.push(StepExecutionResult {
                                step_index: all_results.len(),
                                step_type: "prompt".to_string(),
                                step_name: step_name.to_string(),
                                step_id: step.id.clone(),
                                success: true,
                                error: None,
                                screenshot_path: None,
                                started_at: None,
                                ended_at: None,
                                duration_ms,
                                config: crate::step_executor::StepExecutionConfig::default(),
                                verification_details: None,
                                output_data: Some(serde_json::json!({
                                    "output": output,
                                    "llm_metrics": llm_metrics,
                                })),
                                required: step.required,
                                resolved_inputs: None,
                                extracted_values: None,
                                failure_category: None,
                                interrupted: None,
                            });
                        }
                        Err(e) => {
                            let duration_ms = overall_start.elapsed().as_millis() as u64;
                            response_step_count += 1; // Increment to avoid step_index collisions with subsequent steps
                            warn!(
                                "SETUP-PHASE: Response-mode step '{}' failed: {}",
                                step_name, e
                            );
                            // Save failure checkpoint
                            let mut resp_checkpoint = StepCheckpoint::new(
                                execution_id,
                                "unified",
                                "setup",
                                Some(0),
                                step_idx,
                                "prompt",
                            )
                            .with_step_name(step_name)
                            .with_stage_index(stage_index);
                            resp_checkpoint.mark_failed(&e, duration_ms as i64);
                            if let Err(e) = checkpoint_mgr.save_step(&resp_checkpoint) {
                                warn!("Failed to save setup response-mode step failure checkpoint: {}", e);
                            }

                            // Log error event for Active Dashboard visibility
                            let metadata = StepMetadata::setup(
                                execution_id,
                                StepType::Prompt,
                                step_name,
                                step_idx,
                            );
                            if let Err(log_err) = logger.log_error(
                                StepEventKind::SetupAiError,
                                metadata,
                                StepDetails::default(),
                                duration_ms as i64,
                                Some(&e),
                            ) {
                                warn!("Failed to log setup AI step error event: {}", log_err);
                            }

                            let is_required = step.required.unwrap_or(true);
                            all_results.push(StepExecutionResult {
                                step_index: all_results.len(),
                                step_type: "prompt".to_string(),
                                step_name: step_name.to_string(),
                                step_id: step.id.clone(),
                                success: false,
                                error: Some(e),
                                screenshot_path: None,
                                started_at: None,
                                ended_at: None,
                                duration_ms,
                                config: crate::step_executor::StepExecutionConfig::default(),
                                verification_details: None,
                                output_data: None,
                                required: step.required,
                                resolved_inputs: None,
                                extracted_values: None,
                                failure_category: None,
                                interrupted: Some(true),
                            });
                            if is_required {
                                return (false, all_results);
                            } else {
                                warn!(
                                    "SETUP-PHASE: Non-required response-mode step '{}' failed, continuing",
                                    step_name
                                );
                                // Non-required step failure doesn't affect overall_success
                            }
                        }
                    }
                } else {
                    session_prompt_steps.push(step.clone());
                }
            }

            // Run remaining session-mode prompt steps via consolidated AI session
            if !session_prompt_steps.is_empty() {
                // Checkpoint the AI step as a single step (after any response-mode steps)
                let ai_step_idx = automation_steps.len() + response_step_count;
                let step_name = prompt_builder::consolidate_step_names_with_default(
                    &session_prompt_steps,
                    "Setup AI Task",
                );

                // Crash-recovery replay: the consolidated setup AI session is
                // the single most expensive step in the phase. If it is already
                // journalled as complete, skip it outright rather than paying
                // for the same session twice.
                let replayed_ai = journalled_step(
                    &checkpoint_mgr,
                    execution_id,
                    "setup",
                    Some(0),
                    stage_index,
                    ai_step_idx,
                    "ai_session",
                    "ai_session",
                    &step_name,
                )
                .as_ref()
                .and_then(decode_journalled_ai_output);

                if let Some(output) = replayed_ai {
                    info!(
                        "SETUP-PHASE: Reusing journalled AI setup session '{}' ({} bytes), not re-billing",
                        step_name,
                        output.len()
                    );
                } else if let Some(reason) = account.limit_reason() {
                    warn!("SETUP-PHASE: Not starting '{}': {}", step_name, reason);
                    let required = session_prompt_steps
                        .iter()
                        .any(|s| s.required.unwrap_or(true));
                    all_results.push(cost_limited_step(
                        all_results.len(),
                        &step_name,
                        None,
                        Some(required),
                        &reason,
                    ));
                    overall_success = overall_success && !required;
                } else {
                    // Use Some(0) instead of None for iteration to ensure SQLite's
                    // UNIQUE constraint works correctly (NULL != NULL in SQLite)
                    let mut ai_checkpoint = StepCheckpoint::new(
                        execution_id,
                        "unified",
                        "setup",
                        Some(0),
                        ai_step_idx,
                        "ai_session",
                    )
                    .with_step_name(&step_name)
                    .with_stage_index(stage_index);
                    ai_checkpoint.mark_started();
                    if let Err(e) = checkpoint_mgr.save_step(&ai_checkpoint) {
                        warn!("Failed to save setup AI step checkpoint: {}", e);
                    }

                    // Log start event for Active Dashboard visibility
                    {
                        let metadata = StepMetadata::setup(
                            execution_id,
                            StepType::Prompt,
                            &step_name,
                            ai_step_idx,
                        );
                        if let Err(e) = logger.log_start(
                            StepEventKind::SetupAiStart,
                            metadata,
                            StepDetails::default(),
                        ) {
                            warn!("Failed to log setup AI session start event: {}", e);
                        }
                    }

                    // Use structured prompts for granular sub-step tracking
                    let (setup_prompt, sub_step_metadata) =
                        prompt_builder::consolidate_prompts_structured(
                            &session_prompt_steps,
                            "setup",
                        );

                    if !setup_prompt.is_empty() {
                        // Use the unified AI session executor with sub-step metadata
                        let config =
                            AiSessionConfig::setup(execution_id, workflow_name, &step_name)
                                .with_checkpoint_id(&ai_checkpoint.id)
                                .with_sub_step_metadata(sub_step_metadata)
                                .with_model_override(model_override.clone());

                        let (result, duration_ms) = timeout_helper::timed_result_async(
                            self.ai_executor.execute(&config, &setup_prompt, logger),
                        )
                        .await;
                        account
                            .record(
                                &PaidCall {
                                    execution_id,
                                    phase: "setup",
                                    stage_index,
                                    iteration: Some(0),
                                    kind: SpendKind::Session,
                                    step_model: None,
                                    phase_model: model_override.as_deref(),
                                    provider: provider_override.as_deref(),
                                    target_app: None,
                                },
                                &CallUsage::from(&result),
                                duration_ms,
                            )
                            .await;
                        let duration_ms = duration_ms as i64;
                        // Only fail overall setup if at least one session-mode step is required.
                        // Non-required steps failing should not block the setup phase.
                        let any_required = session_prompt_steps
                            .iter()
                            .any(|s| s.required.unwrap_or(true));
                        if any_required {
                            overall_success = overall_success && result.success;
                        }
                        // Use Some(0) instead of None for iteration to ensure SQLite's
                        // UNIQUE constraint works correctly (NULL != NULL in SQLite)
                        let mut ai_checkpoint = StepCheckpoint::new(
                            execution_id,
                            "unified",
                            "setup",
                            Some(0),
                            ai_step_idx,
                            "ai_session",
                        )
                        .with_step_name(&step_name)
                        .with_stage_index(stage_index);

                        if result.success {
                            ai_checkpoint.mark_success(Some(result.output.clone()), duration_ms);
                        } else {
                            ai_checkpoint.mark_failed("AI session failed", duration_ms);
                        }

                        if let Err(e) = checkpoint_mgr.save_step(&ai_checkpoint) {
                            warn!("Failed to save setup AI step completion checkpoint: {}", e);
                        }

                        // Log complete/error event for Active Dashboard visibility
                        {
                            let metadata = StepMetadata::setup(
                                execution_id,
                                StepType::Prompt,
                                &step_name,
                                ai_step_idx,
                            );
                            if result.success {
                                if let Err(e) = logger.log_complete(
                                    StepEventKind::SetupAiComplete,
                                    metadata,
                                    StepDetails::default(),
                                    duration_ms,
                                ) {
                                    warn!("Failed to log setup AI session complete event: {}", e);
                                }
                            } else if let Err(e) = logger.log_error(
                                StepEventKind::SetupAiError,
                                metadata,
                                StepDetails::default(),
                                duration_ms,
                                Some("AI session failed"),
                            ) {
                                warn!("Failed to log setup AI session error event: {}", e);
                            }
                        }

                        if !result.success {
                            warn!("SETUP-PHASE: AI prompt steps failed");
                        }
                    }
                }
            }
        }

        if automation_steps.is_empty() && prompt_steps.is_empty() {
            info!("SETUP-PHASE: No setup steps to execute");
        } else {
            info!("SETUP-PHASE: Completed with success={}", overall_success);
        }

        (overall_success, all_results)
    }

    /// Run setup and return a unified ExecutionOutcome.
    ///
    /// This uses the IntoOutcome trait to convert the SetupResult into a
    /// standardized ExecutionOutcome, which is useful for consistent result handling.
    ///
    /// # Arguments
    /// * `config` - The setup configuration
    /// * `logger` - Logger for step events
    ///
    /// # Returns
    /// An `ExecutionOutcome` summarizing the setup phase execution.
    pub async fn run_setup_to_outcome(
        &self,
        config: &SetupConfig,
        logger: &StepEventLogger,
    ) -> ExecutionOutcome {
        let start = std::time::Instant::now();

        let (success, step_results) = self
            .run_setup(
                &config.automation_steps,
                &config.prompt_steps,
                &config.execution_id,
                &config.workflow_name,
                logger,
                None,
                config.model_override.clone(),
                config.provider_override.clone(),
            )
            .await;

        let duration_ms = start.elapsed().as_millis() as u64;

        // Use the IntoOutcome trait for consistent conversion
        let result = SetupResult {
            success,
            step_results,
        };
        result.into_outcome(duration_ms)
    }
}
