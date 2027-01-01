//! Agentic phase executor.
//!
//! Runs the AI with failure context from verification to fix issues.
//! AI session execution is delegated to the `UnifiedAiSessionExecutor`.

use std::sync::Arc;
use tracing::{info, instrument, warn};

use crate::database::pg::ai_sessions::WorkflowAiSessionAttempt;
use crate::database::CreateTaskRunEventInput;
use crate::executor::timeout_helper;
use crate::step_executor::ExecutionStepConfig;
use crate::step_registry::StepEventLogger;
use crate::unified_ai_session::{AiSessionConfig, UnifiedAiSessionExecutor};
use crate::workflow_state::{CheckpointManager, StepCheckpoint};
use crate::AppState;

use super::super::output_parser;
use super::super::types::{AgenticOutcome, LoopConfig};
use super::{
    build_compressed_iteration_history, build_execution_timing_context, build_llm_metrics,
    decode_journalled_ai_output, execute_prompt_response_mode, extract_and_preread_failure_files,
    get_active_sdk_app_name, journalled_step, preread_previously_edited_files,
    record_phase_token_usage, record_phase_token_usage_with_cache, REFLECTION_MODE_PREAMBLE,
};
use crate::step_executor::get_parent_task_id;

// =============================================================================
// Agentic resume account
// =============================================================================

/// Apply a resume decision to this iteration's session config.
///
/// `Ok(account)` means `--resume`, with `account` naming what it runs under
/// for the log: [`ResumeAccount::Pinned`](crate::terminal::transcript::ResumeAccount::Pinned)
/// pins the session to the transcript's account (not the workflow's pick);
/// [`ResumeAccount::Ambient`](crate::terminal::transcript::ResumeAccount::Ambient)
/// clears any account and marks the session to inherit the ambient default.
/// `Err(reason)` means start fresh on the workflow's own pick; the config is
/// left untouched.
pub(crate) fn apply_resume_account(
    ai_config: &mut AiSessionConfig,
    decision: crate::terminal::transcript::ResumeAccount,
) -> Result<String, String> {
    let (account, inherit_ambient_account) = decision.into_session_account()?;
    let label = account.as_ref().map_or_else(
        || "the ambient default account".to_string(),
        |a| a.dir().to_string(),
    );
    ai_config.account = account;
    ai_config.inherit_ambient_account = inherit_ambient_account;
    Ok(label)
}

/// Undo [`apply_resume_account`] after the `--resume` failed: the account it
/// set existed only so `--resume` could find its conversation. A fresh session
/// has no transcript to follow, and the failure may have been that account's
/// own (auth, rate limit), so it goes back to the workflow's own pick.
pub(crate) fn release_resume_account(ai_config: &mut AiSessionConfig) {
    ai_config.account = None;
    ai_config.inherit_ambient_account = false;
}

// =============================================================================
// Agentic Phase Executor
// =============================================================================

/// Executes the AI agentic phase with failure context.
/// AI session execution is delegated to the UnifiedAiSessionExecutor.
pub struct AgenticExecutor {
    pub(crate) app_state: Arc<AppState>,
    app_handle: tauri::AppHandle,
    ai_executor: UnifiedAiSessionExecutor,
    reflection_fix_ctx: Option<crate::mcp::shared::ReflectionFixContext>,
    step_injection_ctx: Option<crate::step_injection::types::StepInjectionContext>,
    cost_trackers: std::sync::Mutex<Option<Arc<crate::cost_management::RunCostTrackers>>>,
    broadcaster: crate::event_system::SharedEventBroadcaster,
}

impl AgenticExecutor {
    pub fn new(
        app_state: Arc<AppState>,
        app_handle: tauri::AppHandle,
        pid_tracker: Arc<std::sync::Mutex<Vec<u32>>>,
    ) -> Self {
        Self {
            app_state: app_state.clone(),
            ai_executor: UnifiedAiSessionExecutor::new(app_state, app_handle.clone(), pid_tracker),
            broadcaster: crate::event_system::shared_broadcaster(app_handle.clone()),
            app_handle,
            reflection_fix_ctx: None,
            step_injection_ctx: None,
            cost_trackers: std::sync::Mutex::new(None),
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

    /// Set the workflow's account pick on the inner AI session executor.
    pub fn set_account(&mut self, account: Option<crate::ai_provider::AccountChoice>) {
        self.ai_executor.account = account;
    }

    /// Set the reflection fix context for parsing [REFLECTION_FIX:...] markers.
    pub fn set_reflection_fix_ctx(&mut self, ctx: crate::mcp::shared::ReflectionFixContext) {
        self.reflection_fix_ctx = Some(ctx);
    }

    /// Set the step injection context for parsing [INJECT_STEP]...[/INJECT_STEP] markers.
    pub fn set_step_injection_ctx(
        &mut self,
        ctx: crate::step_injection::types::StepInjectionContext,
    ) {
        self.step_injection_ctx = Some(ctx);
    }

    /// Set cost trackers for budget tracking and anomaly detection.
    /// Uses interior mutability so it can be called after Arc wrapping.
    pub fn set_cost_trackers(&self, trackers: Arc<crate::cost_management::RunCostTrackers>) {
        *self.cost_trackers.lock().unwrap() = Some(trackers);
    }

    /// Run the AI with the given prompt and failure context.
    ///
    /// This calls Claude directly (no session system, no orchestrator).
    /// The logger is required for consistent step event logging.
    ///
    /// Step checkpointing is integrated for resume capability.
    /// Progress markers from previous sessions are included in the context
    /// to help the AI understand where to resume long operations.
    pub async fn run_agentic(
        &self,
        config: &LoopConfig,
        iteration: u32,
        failure_context: &str,
        has_agentic_steps: bool,
        agentic_steps: &[ExecutionStepConfig],
        logger: &StepEventLogger,
    ) -> (AgenticOutcome, Vec<ExecutionStepConfig>) {
        self.run_agentic_keyed(
            session_phase_for(AgenticRole::Worker),
            config,
            iteration,
            failure_context,
            has_agentic_steps,
            agentic_steps,
            logger,
        )
        .await
    }

    /// [`run_agentic`](Self::run_agentic) with an explicit
    /// `workflow_ai_sessions.phase` key. A caller that runs a SECOND agentic
    /// session for the same (task run, iteration, stage) — the verification
    /// loop's verifier beside its worker — passes its own key
    /// ([`VERIFIER_SESSION_PHASE`]), so restart-resume never hands one role
    /// the other's CLI session.
    #[allow(clippy::too_many_arguments)]
    #[instrument(
        name = "qontinui.workflow.phase.agentic",
        skip(self, config, failure_context, agentic_steps, logger),
        fields(
            execution_id = %config.execution_id,
            iteration = iteration,
            workflow_name = %config.workflow_name,
            has_steps = has_agentic_steps,
            session_phase = session_phase
        )
    )]
    pub async fn run_agentic_keyed(
        &self,
        session_phase: &'static str,
        config: &LoopConfig,
        iteration: u32,
        failure_context: &str,
        has_agentic_steps: bool,
        agentic_steps: &[ExecutionStepConfig],
        logger: &StepEventLogger,
    ) -> (AgenticOutcome, Vec<ExecutionStepConfig>) {
        if !has_agentic_steps && config.base_prompt.is_empty() {
            info!(
                "AGENTIC-PHASE: No agentic steps and no base prompt, skipping (iteration {})",
                iteration
            );
            return (AgenticOutcome::Skipped, Vec::new());
        }

        // Filter out dev_mode_only steps when not in dev mode
        let agentic_steps: Vec<ExecutionStepConfig> = agentic_steps
            .iter()
            .filter(|step| {
                if step.dev_mode_only.unwrap_or(false) && !cfg!(debug_assertions) {
                    info!(
                        "AGENTIC-PHASE: Skipping dev-mode-only step: {:?}",
                        step.name
                    );
                    false
                } else {
                    true
                }
            })
            .cloned()
            .collect();
        let agentic_steps = agentic_steps.as_slice();

        if agentic_steps.is_empty() && config.base_prompt.is_empty() {
            info!(
                "AGENTIC-PHASE: No remaining agentic steps and no base prompt, skipping (iteration {})",
                iteration
            );
            return (AgenticOutcome::Skipped, Vec::new());
        }

        // Check if any agentic step uses response mode (only relevant when steps exist)
        let has_response_mode = !agentic_steps.is_empty()
            && agentic_steps
                .iter()
                .any(|s| s.prompt_mode.as_deref() == Some("response"));

        // If response mode, handle with simple prompt->response instead of full session
        if has_response_mode {
            info!(
                "AGENTIC-PHASE: Using response mode for iteration {}",
                iteration
            );

            // Emit start event for Active Dashboard
            let parent_id = get_parent_task_id(&config.execution_id);
            let resp_action_id = format!("agentic-response-{}-0", parent_id);
            let resp_start_event = CreateTaskRunEventInput {
                task_run_id: parent_id.clone(),
                event_type: "step_execution".to_string(),
                event_subtype: Some("start".to_string()),
                message: format!(
                    "Starting agentic response-mode prompt (iteration {})",
                    iteration
                ),
                data: Some(
                    serde_json::to_string(&serde_json::json!({
                        "step_index": 0,
                        "step_type": "prompt",
                        "step_name": "Agentic Response Prompt",
                        "phase": "agentic",
                        "iteration": iteration,
                    }))
                    .unwrap_or_default(),
                ),
                workflow_name: None,
                state_name: None,
                action_id: Some(resp_action_id.clone()),
                timestamp: chrono::Utc::now().to_rfc3339(),
                duration_ms: None,
            };
            // PG-primary: fire-and-forget async write to PostgreSQL
            {
                let pg = self.app_state.pg_db.clone();
                let event_clone = resp_start_event.clone();
                tokio::spawn(async move {
                    if let Err(e) = pg.create_task_run_event(&event_clone).await {
                        tracing::warn!("PG event write failed: {}", e);
                    }
                });
            }
            if let Err(e) = self
                .app_state
                .pg_db
                .create_task_run_event(&resp_start_event)
                .await
            {
                warn!("Failed to emit agentic response-mode start event: {}", e);
            }
            let resp_mode_start = std::time::Instant::now();

            // Build a temporary step with failure context appended to the prompt
            for step in agentic_steps {
                if step.prompt_mode.as_deref() != Some("response") {
                    continue;
                }

                let step_name = step.name.as_deref().unwrap_or("Agentic Response Prompt");

                let checkpoint_mgr = CheckpointManager::new("unified");

                // Crash-recovery replay: a response-mode agentic prompt already
                // journalled as complete returns its recorded output rather than
                // calling (and paying for) the model again. Token usage is
                // reported as None: this resume spends nothing, and attributing
                // the original call's tokens again would double-bill the run.
                if let Some(output) = journalled_step(
                    &checkpoint_mgr,
                    &config.execution_id,
                    "agentic",
                    Some(iteration),
                    config.stage_index,
                    0,
                    &step.step_type,
                    "prompt",
                    step_name,
                )
                .as_ref()
                .and_then(decode_journalled_ai_output)
                {
                    info!(
                        "AGENTIC-PHASE: Reusing journalled response-mode step '{}' ({} bytes), not re-billing",
                        step_name,
                        output.len()
                    );
                    return (
                        AgenticOutcome::Success {
                            output,
                            parsed: None,
                            input_tokens: None,
                            output_tokens: None,
                            cache_creation_tokens: None,
                            cache_read_tokens: None,
                            reported_cost_usd: None,
                            tools_used: Vec::new(),
                            tools_rejected: Vec::new(),
                        },
                        Vec::new(),
                    );
                }

                // Checkpoint the response-mode agentic step as "running"
                let mut resp_checkpoint = StepCheckpoint::new(
                    &config.execution_id,
                    "unified",
                    "agentic",
                    Some(iteration),
                    0,
                    "prompt",
                )
                .with_step_name(step_name)
                .with_stage_index(config.stage_index);
                resp_checkpoint.mark_started();
                if let Err(e) = checkpoint_mgr.save_step(&resp_checkpoint) {
                    warn!(
                        "Failed to save agentic response-mode step checkpoint: {}",
                        e
                    );
                }

                // Create a modified step with failure context appended to the prompt
                let mut modified_step = step.clone();
                let base_prompt = modified_step.prompt_content.clone().unwrap_or_default();
                let enhanced = if failure_context.is_empty() {
                    base_prompt
                } else {
                    format!(
                        "{}\n\n---\n\nThe following verification checks FAILED. Please fix these issues:\n\n{}\n\nFix the issues above and ensure all checks pass.",
                        base_prompt, failure_context
                    )
                };
                modified_step.prompt_content = Some(enhanced);

                let doctor_handle = self.app_state.doctor_handle.lock().await.clone();
                let start = std::time::Instant::now();
                // Step-level overrides take precedence over phase-level
                let step_model = modified_step
                    .model
                    .clone()
                    .or_else(|| config.resolve_model_for_phase("agentic"));
                let step_provider = modified_step
                    .provider
                    .clone()
                    .or_else(|| config.resolve_provider_for_phase("agentic"));
                match execute_prompt_response_mode(
                    &modified_step,
                    &self.app_state.pg_db,
                    Some(&config.execution_id),
                    doctor_handle,
                    step_model.clone(),
                    step_provider.clone(),
                    config.resolve_temperature_for_phase("agentic"),
                    config.resolve_max_tokens_for_phase("agentic"),
                    config.resolve_fallback_model_for_phase("agentic"),
                    config.resolve_fallback_provider_for_phase("agentic"),
                )
                .await
                {
                    Ok(resp) => {
                        let duration_ms = start.elapsed().as_millis() as u64;
                        {
                            let target_app = get_active_sdk_app_name(&self.app_state);
                            record_phase_token_usage_with_cache(
                                &self.app_state.pg_db,
                                &config.execution_id,
                                "agentic",
                                config.stage_index,
                                Some(iteration),
                                step_model.as_deref(),
                                step_provider.as_deref(),
                                resp.input_tokens,
                                resp.output_tokens,
                                Some(duration_ms),
                                resp.cache_creation_tokens,
                                resp.cache_read_tokens,
                                None,
                                target_app.as_deref(),
                                None,
                            );
                            // Emit realtime cost update event
                            {
                                // No token counts: the cost is UNKNOWN (`None`),
                                // never a fabricated $0 fed to the budget tracker.
                                let cost_usd: Option<f64> = if let (Some(input), Some(output)) =
                                    (resp.input_tokens, resp.output_tokens)
                                {
                                    let cache_create = resp.cache_creation_tokens.unwrap_or(0);
                                    let cache_read = resp.cache_read_tokens.unwrap_or(0);
                                    Some(crate::ai_pricing::calculate_cost_usd_with_cache(
                                        input,
                                        output,
                                        cache_create,
                                        cache_read,
                                        step_model.as_deref().unwrap_or("claude-sonnet-4-20250514"),
                                    ))
                                } else {
                                    None
                                };

                                let cumulative = self
                                    .cost_trackers
                                    .lock()
                                    .unwrap()
                                    .as_ref()
                                    .map(|t| t.budget.snapshot().total_cost_usd)
                                    .unwrap_or(0.0);

                                self.broadcaster.cost_update(
                                    &config.execution_id,
                                    "agentic",
                                    Some(iteration),
                                    resp.input_tokens.unwrap_or(0),
                                    resp.output_tokens.unwrap_or(0),
                                    resp.cache_creation_tokens.unwrap_or(0),
                                    resp.cache_read_tokens.unwrap_or(0),
                                    // Display value only; never recorded against the budget.
                                    cost_usd.unwrap_or(0.0),
                                    cumulative,
                                );

                                if cost_usd.is_none() {
                                    warn!(
                                        "agentic response-mode iteration {}: no token counts — \
                                         cost UNKNOWN, not recorded in the budget tracker",
                                        iteration
                                    );
                                }

                                // Record cost in budget tracker and check safety limits
                                let trackers = self.cost_trackers.lock().unwrap().clone();
                                if let Some(trackers) = trackers.as_ref() {
                                    let total_tokens = resp.input_tokens.unwrap_or(0)
                                        + resp.output_tokens.unwrap_or(0);
                                    // An UNKNOWN cost is not recorded (no fabricated $0).
                                    if let Some(cost_usd) = cost_usd {
                                        let budget_result = trackers.budget.record(
                                            "agentic",
                                            total_tokens,
                                            cost_usd,
                                        );

                                        match budget_result {
                                        crate::cost_management::budget::BudgetResult::Warning { remaining_fraction, message } => {
                                            warn!("Budget warning ({}% remaining): {}", (remaining_fraction * 100.0) as u32, message);
                                            self.broadcaster.budget_warning(
                                                &config.execution_id,
                                                remaining_fraction,
                                                trackers.budget.snapshot().total_cost_usd,
                                                trackers.budget.snapshot().max_cost_usd,
                                                &message,
                                            );
                                        }
                                        crate::cost_management::budget::BudgetResult::Exceeded { ref phase, overage_usd } => {
                                            let reason = format!("Budget exceeded in phase {}: ${:.4} over limit", phase, overage_usd);
                                            tracing::error!(error_of = "child", "{}", reason);
                                            return (AgenticOutcome::BudgetExceeded { reason }, Vec::new());
                                        }
                                        crate::cost_management::budget::BudgetResult::Ok { .. } => {}
                                    }
                                    }

                                    // Check circuit breaker. With an UNKNOWN cost, 0.0
                                    // only consults the tripped flag (0 can neither trip
                                    // nor warn), so a breaker tripped elsewhere still
                                    // stops the run.
                                    let cb_result = trackers
                                        .circuit_breaker
                                        .check_single_call(cost_usd.unwrap_or(0.0));
                                    if let crate::cost_management::circuit_breaker::CircuitBreakerResult::Tripped(reason) = &cb_result {
                                        tracing::error!(error_of = "child", "Cost circuit breaker tripped: {}", reason);
                                        return (AgenticOutcome::BudgetExceeded { reason: reason.clone() }, Vec::new());
                                    }

                                    // Check cache health
                                    let cache_create = resp.cache_creation_tokens.unwrap_or(0);
                                    let cache_read = resp.cache_read_tokens.unwrap_or(0);
                                    let cache_cb = trackers
                                        .circuit_breaker
                                        .record_cache_metrics(cache_create, cache_read);
                                    if let crate::cost_management::circuit_breaker::CircuitBreakerResult::Tripped(reason) = &cache_cb {
                                        tracing::error!(error_of = "child", "Cache circuit breaker tripped: {}", reason);
                                        return (AgenticOutcome::BudgetExceeded { reason: reason.clone() }, Vec::new());
                                    }

                                    // Anomaly detection: only over known costs, so an
                                    // unknown one does not drag the baseline down.
                                    if let (Some(cost_usd), Ok(mut detector)) =
                                        (cost_usd, trackers.anomaly_detector.lock())
                                    {
                                        if let Some(anomaly) = detector.check(cost_usd) {
                                            warn!(
                                                "Cost anomaly detected: ${:.4} (z-score: {:.2})",
                                                anomaly.cost_usd, anomaly.z_score
                                            );
                                            self.broadcaster.cost_anomaly(
                                                &config.execution_id,
                                                anomaly.cost_usd,
                                                anomaly.mean,
                                                anomaly.std_dev,
                                                anomaly.z_score,
                                            );
                                        }
                                        detector.update(cost_usd);
                                    }
                                }
                            }
                        }
                        let resp_llm_metrics = build_llm_metrics(
                            step_model.as_deref(),
                            step_provider.as_deref(),
                            resp.input_tokens,
                            resp.output_tokens,
                        );
                        let output = resp.output;
                        info!(
                            "AGENTIC-PHASE: Response-mode step '{}' completed ({} bytes, {}ms)",
                            step_name,
                            output.len(),
                            duration_ms
                        );
                        // Save completion checkpoint
                        let mut resp_checkpoint = StepCheckpoint::new(
                            &config.execution_id,
                            "unified",
                            "agentic",
                            Some(iteration),
                            0,
                            "prompt",
                        )
                        .with_step_name(step_name)
                        .with_stage_index(config.stage_index);
                        resp_checkpoint.mark_success(Some(output.clone()), duration_ms as i64);
                        if let Err(e) = checkpoint_mgr.save_step(&resp_checkpoint) {
                            warn!("Failed to save agentic response-mode step completion checkpoint: {}", e);
                        }
                        // Emit completion event for Active Dashboard
                        let resp_duration = resp_mode_start.elapsed().as_millis() as i64;
                        let complete_event = CreateTaskRunEventInput {
                            task_run_id: parent_id.clone(),
                            event_type: "step_execution".to_string(),
                            event_subtype: Some("complete".to_string()),
                            message: format!(
                                "Agentic response-mode completed (iteration {}, {}ms)",
                                iteration, resp_duration
                            ),
                            data: Some(
                                serde_json::to_string(&serde_json::json!({
                                    "step_index": 0,
                                    "step_type": "prompt",
                                    "step_name": "Agentic Response Prompt",
                                    "phase": "agentic",
                                    "iteration": iteration,
                                    "success": true,
                                    "llm_metrics": resp_llm_metrics,
                                }))
                                .unwrap_or_default(),
                            ),
                            workflow_name: None,
                            state_name: None,
                            action_id: Some(resp_action_id.clone()),
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            duration_ms: Some(resp_duration),
                        };
                        // PG-primary: fire-and-forget async write to PostgreSQL
                        {
                            let pg = self.app_state.pg_db.clone();
                            let event_clone = complete_event.clone();
                            tokio::spawn(async move {
                                if let Err(e) = pg.create_task_run_event(&event_clone).await {
                                    tracing::warn!("PG event write failed: {}", e);
                                }
                            });
                        }
                        if let Err(e) = self
                            .app_state
                            .pg_db
                            .create_task_run_event(&complete_event)
                            .await
                        {
                            warn!(
                                "Failed to emit agentic response-mode completion event: {}",
                                e
                            );
                        }
                        // Response-mode steps produce raw text output without structured
                        // agentic markers, so there is no AgenticPhaseOutput to parse.
                        // The loop controller handles `parsed: None` gracefully by falling
                        // back to raw marker checks for unfixable errors, etc.
                        return (
                            AgenticOutcome::Success {
                                output,
                                parsed: None,
                                input_tokens: resp.input_tokens,
                                output_tokens: resp.output_tokens,
                                cache_creation_tokens: resp.cache_creation_tokens,
                                cache_read_tokens: resp.cache_read_tokens,
                                reported_cost_usd: None,
                                // API-provider path does not surface per-tool
                                // telemetry (Phase 4); CLI path does.
                                tools_used: Vec::new(),
                                tools_rejected: Vec::new(),
                            },
                            Vec::new(),
                        );
                    }
                    Err(e) => {
                        let duration_ms = start.elapsed().as_millis() as u64;
                        warn!(
                            "AGENTIC-PHASE: Response-mode step '{}' failed ({}ms): {}",
                            step_name, duration_ms, e
                        );
                        // Save failure checkpoint
                        let mut resp_checkpoint = StepCheckpoint::new(
                            &config.execution_id,
                            "unified",
                            "agentic",
                            Some(iteration),
                            0,
                            "prompt",
                        )
                        .with_step_name(step_name)
                        .with_stage_index(config.stage_index);
                        resp_checkpoint.mark_failed(&e, duration_ms as i64);
                        if let Err(e2) = checkpoint_mgr.save_step(&resp_checkpoint) {
                            warn!(
                                "Failed to save agentic response-mode step failure checkpoint: {}",
                                e2
                            );
                        }
                        // Emit error event for Active Dashboard
                        let resp_duration = resp_mode_start.elapsed().as_millis() as i64;
                        let error_event = CreateTaskRunEventInput {
                            task_run_id: parent_id.clone(),
                            event_type: "step_execution".to_string(),
                            event_subtype: Some("error".to_string()),
                            message: format!(
                                "Agentic response-mode failed (iteration {}): {}",
                                iteration, e
                            ),
                            data: Some(
                                serde_json::to_string(&serde_json::json!({
                                    "step_index": 0,
                                    "step_type": "prompt",
                                    "step_name": "Agentic Response Prompt",
                                    "phase": "agentic",
                                    "iteration": iteration,
                                    "success": false,
                                }))
                                .unwrap_or_default(),
                            ),
                            workflow_name: None,
                            state_name: None,
                            action_id: Some(resp_action_id.clone()),
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            duration_ms: Some(resp_duration),
                        };
                        // PG-primary: fire-and-forget async write to PostgreSQL
                        {
                            let pg = self.app_state.pg_db.clone();
                            let event_clone = error_event.clone();
                            tokio::spawn(async move {
                                if let Err(e) = pg.create_task_run_event(&event_clone).await {
                                    tracing::warn!("PG event write failed: {}", e);
                                }
                            });
                        }
                        if let Err(e2) = self
                            .app_state
                            .pg_db
                            .create_task_run_event(&error_event)
                            .await
                        {
                            warn!("Failed to emit agentic response-mode error event: {}", e2);
                        }
                        return (AgenticOutcome::Error { error: e }, Vec::new());
                    }
                }
            }

            // If we get here, no response-mode steps were found (shouldn't happen)
            return (AgenticOutcome::Skipped, Vec::new());
        }

        // Create checkpoint manager for step-level checkpointing
        let checkpoint_mgr = CheckpointManager::new("unified");

        // Crash-recovery replay: the agentic AI session is the single most
        // expensive step in the whole workflow, and it is the one a resume used
        // to re-run and re-bill unconditionally. If it is already journalled as
        // complete, hand back the recorded output instead of running it again.
        //
        // KNOWN LOSS: dynamically injected verification steps
        // (`result.injected_steps`) are produced inside the session executor and
        // are NOT journalled, so a replayed session contributes none. That is a
        // deliberate trade: one iteration without its dynamic steps, against
        // paying for an entire agentic session a second time.
        if let Some(output) = journalled_step(
            &checkpoint_mgr,
            &config.execution_id,
            "agentic",
            Some(iteration),
            config.stage_index,
            0,
            "ai_session",
            "ai_session",
            "AI Fixing Issues",
        )
        .as_ref()
        .and_then(decode_journalled_ai_output)
        {
            info!(
                "AGENTIC-PHASE: Reusing journalled AI session for iteration {} ({} bytes), not re-billing",
                iteration,
                output.len()
            );
            let parsed = Some(output_parser::parse_agentic_output(&output));
            return (
                AgenticOutcome::Success {
                    output,
                    parsed,
                    input_tokens: None,
                    output_tokens: None,
                    cache_creation_tokens: None,
                    cache_read_tokens: None,
                    reported_cost_usd: None,
                    tools_used: Vec::new(),
                    tools_rejected: Vec::new(),
                },
                Vec::new(),
            );
        }

        // Try to get the latest progress marker from previous checkpoints
        // This helps the AI understand where to resume if a previous session was interrupted
        let progress_context = self.get_progress_marker_context(&config.execution_id, iteration);

        // Checkpoint the agentic phase as a single step
        let mut checkpoint = StepCheckpoint::new(
            &config.execution_id,
            "unified",
            "agentic",
            Some(iteration),
            0, // Agentic is a single-step phase
            "ai_session",
        )
        .with_step_name("AI Fixing Issues")
        .with_stage_index(config.stage_index);
        checkpoint.mark_started();
        if let Err(e) = checkpoint_mgr.save_step(&checkpoint) {
            warn!("Failed to save agentic step checkpoint: {}", e);
        }

        // Emit step event so the Active Dashboard timeline shows the agentic phase
        let parent_id = get_parent_task_id(&config.execution_id);
        let action_id = format!("agentic-ai_session-{}-0", parent_id);
        let start_event = CreateTaskRunEventInput {
            task_run_id: parent_id.clone(),
            event_type: "step_execution".to_string(),
            event_subtype: Some("start".to_string()),
            message: format!("Starting agentic AI session (iteration {})", iteration),
            data: Some(
                serde_json::to_string(&serde_json::json!({
                    "step_index": 0,
                    "step_type": "ai_session",
                    "step_name": "AI Fixing Issues",
                    "phase": "agentic",
                    "iteration": iteration,
                }))
                .unwrap_or_default(),
            ),
            workflow_name: None,
            state_name: None,
            action_id: Some(action_id.clone()),
            timestamp: chrono::Utc::now().to_rfc3339(),
            duration_ms: None,
        };
        // PG-primary: fire-and-forget async write to PostgreSQL
        {
            let pg = self.app_state.pg_db.clone();
            let event_clone = start_event.clone();
            tokio::spawn(async move {
                if let Err(e) = pg.create_task_run_event(&event_clone).await {
                    tracing::warn!("PG event write failed: {}", e);
                }
            });
        }
        if let Err(e) = self
            .app_state
            .pg_db
            .create_task_run_event(&start_event)
            .await
        {
            warn!("Failed to emit agentic start event: {}", e);
        }

        let agentic_start = std::time::Instant::now();

        // Build enhanced prompt with failure context and progress marker
        // Note: The UnifiedAiSessionExecutor will handle:
        // - Adding autonomous context (configured in AiSessionConfig::agentic)
        // - Stripping completion markers
        // - Appending finding instructions
        let enhanced_prompt = if failure_context.is_empty() {
            warn!(
                "AGENTIC-PHASE: No failure context provided for iteration {} - AI won't know what to fix!",
                iteration
            );
            // Still include progress context if available
            if let Some(ref progress) = progress_context {
                format!("{}\n\n{}", config.base_prompt, progress)
            } else {
                config.base_prompt.clone()
            }
        } else {
            info!(
                "AGENTIC-PHASE: Building prompt with {} chars of failure context (iteration {})",
                failure_context.len(),
                iteration
            );
            let base = if config.reflection_mode {
                format!(
                    "{}\n\n---\n\n{}\n\nThe following verification checks FAILED:\n\n{}\n\nAfter your investigation, implement fixes that address root causes.",
                    config.base_prompt, REFLECTION_MODE_PREAMBLE, failure_context
                )
            } else {
                format!(
                    "{}\n\n---\n\nThe following verification checks FAILED. Please fix these issues:\n\n{}\n\nFix the issues above and ensure all checks pass.",
                    config.base_prompt, failure_context
                )
            };
            // Append progress context if available
            if let Some(ref progress) = progress_context {
                format!("{}\n\n{}", base, progress)
            } else {
                base
            }
        };

        // Check file registry for conflicts and warn about files under active development
        let enhanced_prompt = {
            let conflicts = self
                .app_state
                .file_registry_manager
                .check_conflicts(&config.execution_id)
                .await;
            if conflicts.is_empty() {
                enhanced_prompt
            } else {
                let mut warning = String::from("\n\n## Active File Conflicts Warning\n\n");
                warning.push_str(
                    "The following files are currently being worked on by other active sessions. \
                     Avoid modifying these files to prevent merge conflicts:\n\n",
                );
                for conflict in &conflicts {
                    let holders: Vec<String> = conflict
                        .other_holders
                        .iter()
                        .map(|h| format!("'{}'", h.holder_name))
                        .collect();
                    warning.push_str(&format!(
                        "- **{}** (active in: {})\n",
                        conflict.file_path,
                        holders.join(", ")
                    ));
                }
                info!(
                    "AGENTIC-PHASE: Injected {} file conflict warning(s) for {}",
                    conflicts.len(),
                    config.execution_id
                );
                format!("{}{}", enhanced_prompt, warning)
            }
        };

        // Append unified memory context (cross-run learnings, knowledge graph, PG memories).
        // Uses MemorySystem::build_context_unified which queries PG + SQLite + graph and
        // falls back gracefully when the unified query returns nothing.
        let enhanced_prompt = {
            let mem = crate::orchestrator::memory::MemorySystem::new();
            let mem_ctx = mem
                .build_context_unified(20, &config.base_prompt, &self.app_state.pg_db)
                .await;
            if mem_ctx.trim().is_empty() {
                enhanced_prompt
            } else {
                info!(
                    "AGENTIC-PHASE: Injecting unified memory context ({} chars)",
                    mem_ctx.len()
                );
                format!("{}\n\n{}", enhanced_prompt, mem_ctx)
            }
        };

        // Append pre-computed working representation (entity profiles, patterns, findings,
        // fixes, skills). Uses an in-memory cache so rebuilds only happen on first access
        // or after consolidation invalidates entries.
        let enhanced_prompt = {
            let wr_cache = &self.app_state.working_representation_cache;
            match wr_cache
                .get_or_build(
                    &config.execution_id,
                    Some(&config.workflow_id),
                    Some(&config.workflow_name),
                    &self.app_state.pg_db,
                )
                .await
            {
                Ok(wr) => {
                    let wr_ctx =
                        crate::memory::working_representation::format_working_representation(&wr);
                    if wr_ctx.is_empty() {
                        enhanced_prompt
                    } else {
                        info!(
                            "AGENTIC-PHASE: Injecting working representation ({} items, {} chars)",
                            wr.total_items,
                            wr_ctx.len()
                        );
                        format!("{}\n\n{}", enhanced_prompt, wr_ctx)
                    }
                }
                Err(e) => {
                    warn!(
                        "AGENTIC-PHASE: Failed to build working representation: {}",
                        e
                    );
                    enhanced_prompt
                }
            }
        };

        // Append execution timing context if available (from iteration 2+ or cross-stage)
        let enhanced_prompt = if iteration > 1 || config.stage_index.is_some_and(|idx| idx > 0) {
            match build_execution_timing_context(&config.execution_id) {
                Some(timing) => {
                    info!(
                        "AGENTIC-PHASE: Appending execution timing context ({} chars)",
                        timing.len()
                    );
                    format!("{}\n\n{}", enhanced_prompt, timing)
                }
                None => enhanced_prompt,
            }
        } else {
            enhanced_prompt
        };

        // Pre-build managed process status summary for iteration context
        let process_status_summary = {
            // ProcessStateExt provides `.as_str()` since ProcessState moved to
            // qontinui_types::process_management (no more Display impl).
            use crate::process_capture::types::ProcessStateExt;
            let mgr_lock = self.app_state.process_capture_manager.lock().await;
            if let Some(ref mgr) = *mgr_lock {
                let statuses = mgr.get_all_status().await;
                if !statuses.is_empty() {
                    let mut lines = vec!["## Managed Process Status".to_string()];
                    lines.push("The following dev processes are being managed:".to_string());
                    for s in &statuses {
                        let health = s
                            .port_healthy
                            .map(|h| {
                                if h {
                                    "port healthy"
                                } else {
                                    "port not responding"
                                }
                            })
                            .unwrap_or("no health check");
                        let uptime = s
                            .uptime_secs
                            .map(|u| format!("uptime {}s", u))
                            .unwrap_or_default();
                        lines.push(format!(
                            "- {} [{}]: {} ({}, {} errors)",
                            s.name,
                            s.category,
                            s.state.as_str(),
                            if uptime.is_empty() {
                                health.to_string()
                            } else {
                                format!("{}, {}", uptime, health)
                            },
                            s.error_count
                        ));
                    }
                    Some(lines.join("\n"))
                } else {
                    None
                }
            } else {
                None
            }
        };

        // Pre-build error monitor summary for iteration context.
        // Only inject when the workflow is specifically targeting errors (error-fix workflows),
        // otherwise it distracts the AI from its actual task.
        let error_monitor_summary = if !config.targeted_error_ids.is_empty() {
            match self.app_state.pg_db.get_unresolved_errors(None, 20).await {
                Ok(errors) if !errors.is_empty() => {
                    let mut lines = vec!["## Recent Errors (Error Monitor)".to_string()];
                    lines.push(format!(
                        "The error monitor has detected {} unresolved error(s):",
                        errors.len()
                    ));
                    for e in errors.iter().take(15) {
                        let occurrence_count = e
                            .get("occurrence_count")
                            .and_then(|v| v.as_i64())
                            .unwrap_or(1);
                        let count_str = if occurrence_count > 1 {
                            format!(" ({} occurrences)", occurrence_count)
                        } else {
                            String::new()
                        };
                        let log_source_name = e
                            .get("log_source_name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown");
                        let message = e.get("message").and_then(|v| v.as_str()).unwrap_or("");
                        lines.push(format!(
                            "- [{}] {}{}",
                            log_source_name,
                            message.chars().take(200).collect::<String>(),
                            count_str
                        ));
                    }
                    if errors.len() > 15 {
                        lines.push(format!("... and {} more", errors.len() - 15));
                    }
                    Some(lines.join("\n"))
                }
                _ => None,
            }
        } else {
            None
        };

        // For iteration 2+, add context from previous iterations (findings + verification results)
        // Also for stage > 0 at iteration 1, inject cross-stage context so the AI
        // has visibility into prior stages' findings and knowledge.
        let needs_iteration_context =
            iteration > 1 || config.stage_index.is_some_and(|idx| idx > 0);
        let enhanced_prompt = if needs_iteration_context {
            match build_compressed_iteration_history(
                &config.execution_id,
                iteration,
                process_status_summary.as_deref(),
                error_monitor_summary.as_deref(),
                Some(&config.workflow_name),
                config.max_context_tokens,
                config.cross_workflow_learning,
                config.project_path.as_deref(),
                &self.app_state.pg_db,
            )
            .await
            {
                Some(ctx) => {
                    let label = if iteration == 1 {
                        format!(
                            "cross-stage context for stage {}",
                            config.stage_index.unwrap_or(0)
                        )
                    } else {
                        format!("iteration context for iteration {}", iteration)
                    };
                    info!("AGENTIC-PHASE: Appending {} ({} chars)", label, ctx.len(),);
                    format!("{}\n\n{}", enhanced_prompt, ctx)
                }
                None => enhanced_prompt,
            }
        } else {
            enhanced_prompt
        };

        // Inject canary prompt overrides for non-pipeline architectures.
        // The multi-agent pipeline injects its own prompt overrides via active_prompt_variants
        // in the pipeline loop, so we skip injection here for pipeline runs to avoid duplication.
        let is_pipeline = matches!(
            config.workflow_architecture,
            Some(crate::agentic_verification::WorkflowArchitecture::MultiAgentPipeline)
        );
        let enhanced_prompt = if !is_pipeline {
            if let Some((_, ref rec_id)) = config.active_canary {
                match crate::meta_optimizer::canary::get_canary_prompt_overrides(
                    &self.app_state.pg_db,
                    rec_id,
                ) {
                    Ok(overrides) => {
                        if let Some(override_prompt) = overrides.get("implementer") {
                            info!(
                                "AGENTIC-PHASE: Canary injecting implementer prompt override ({} chars)",
                                override_prompt.len()
                            );
                            format!(
                                "{}\n\n## Optimized Agent Instructions\n\n{}",
                                enhanced_prompt, override_prompt
                            )
                        } else {
                            enhanced_prompt
                        }
                    }
                    Err(_) => enhanced_prompt,
                }
            } else {
                enhanced_prompt
            }
        } else {
            enhanced_prompt
        };

        // Append safety and focus instructions
        let enhanced_prompt = format!(
            "{}\n\n## Important Constraints\n\n\
            - **STAY FOCUSED**: ONLY work on fixing the failed verification checks listed above. Do NOT investigate, diagnose, or fix unrelated errors, warnings, or issues you find in log files or elsewhere.\n\
            - Do NOT modify the runner's database directly. Configuration changes must go through the runner UI or API.\n\
            - Do NOT modify workflow JSON files in the parent directory. Fix the application code instead.\n\
            - Focus exclusively on the source code that the verification checks are testing. When all checks pass, your work is done.",
            enhanced_prompt
        );

        // === Enrichment #1: Pre-read files referenced in failure context ===
        // Extract file paths from verification failure output and pre-read their contents
        // so the AI has them immediately without needing tool calls.
        let enhanced_prompt = {
            let preread = extract_and_preread_failure_files(
                failure_context,
                config.project_path.as_deref(),
                15,
                300,
                60_000,
            );
            if !preread.is_empty() {
                format!(
                    "{}\n\n## Pre-loaded Source Files\n\nThese files were referenced in the verification failures above. Read them here instead of using tool calls.\n\n{}",
                    enhanced_prompt, preread
                )
            } else {
                enhanced_prompt
            }
        };

        // === Enrichment #2: Pre-read previously edited files ===
        // On iteration 2+, read the current state of files edited in prior iterations
        // so the AI can see the cumulative changes without tool calls.
        let enhanced_prompt = if iteration > 1 {
            let preread = preread_previously_edited_files(
                &config.execution_id,
                iteration,
                config.project_path.as_deref(),
                10,
                300,
                40_000,
            );
            if !preread.is_empty() {
                format!(
                    "{}\n\n## Previously Edited Files (Current State)\n\nThese files were modified in prior iterations. Their current contents are shown below.\n\n{}",
                    enhanced_prompt, preread
                )
            } else {
                enhanced_prompt
            }
        } else {
            enhanced_prompt
        };

        // Record activity heartbeat before AI session spawn
        {
            let persist_id = get_parent_task_id(&config.execution_id);
            let now = chrono::Utc::now().to_rfc3339();
            let ctx_json = serde_json::json!({
                "last_activity": format!("agentic_session_spawn_iter_{}", iteration),
                "last_activity_at": now,
            });
            if let Ok(json) = serde_json::to_string(&ctx_json) {
                // Runtime context persistence removed — all persistence now via PgDb.
                let _ = &persist_id; // suppress unused warning
                let _ = &json;
            }
        }

        // Use the unified AI session executor with timing
        // Step-level model override takes precedence over phase-level
        let agentic_model = agentic_steps
            .first()
            .and_then(|s| s.model.clone())
            .or_else(|| config.resolve_model_for_phase("agentic"));
        // Blueprint tool policy: a DAG agentic node carries a resolved policy
        // (per-node, falling back to workflow blueprint_defaults). Mirror the
        // model-resolution idiom — read it off the first agentic step.
        let agentic_tool_policy = agentic_steps.first().and_then(|s| s.tool_policy.clone());
        let mut ai_config =
            AiSessionConfig::agentic(&config.execution_id, &config.workflow_name, iteration)
                .with_checkpoint_id(&checkpoint.id)
                .with_model_override(agentic_model)
                .with_tool_policy(agentic_tool_policy);

        // CLI session context for restart survival.
        // Check if there's a resumable session for this (task run, iteration,
        // stage) we can resume via `--resume` — see `is_resumable`. If so,
        // reuse its CLI session ID; otherwise generate a fresh one.
        let parent_task_id = get_parent_task_id(&config.execution_id);
        let (cli_session_id, is_resume) = match self
            .app_state
            .pg_db
            .get_workflow_ai_session(
                &parent_task_id,
                iteration as i32,
                session_phase,
                config.stage_index.map(|i| i as i32),
            )
            .await
        {
            Ok(Some((prev_cli_id, prev_status))) if is_resumable(&prev_status) => {
                // A `--resume` finds its conversation only under the account
                // that wrote it, and the inline child pins CLAUDE_CONFIG_DIR to
                // the session's account — so resume under the transcript's
                // account, not the workflow's pick.
                // Blocking (a config-dir sweep, canonicalize, credential reads
                // and, on macOS, the `security` subprocess): off the async
                // worker, as the workflow's own pick is.
                let cwd = crate::unified_ai_session::workspace_root_for_claude();
                let extra = self
                    .ai_executor
                    .account
                    .as_ref()
                    .map(|c| c.dir().to_string());
                let resume_id = prev_cli_id.clone();
                let decision =
                    qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
                        crate::terminal::transcript::resume_account_on_this_machine(
                            extra.as_deref(),
                            &cwd,
                            &resume_id,
                            &crate::settings::get_ai_settings().claude_cli,
                        )
                    })
                    .await
                    .unwrap_or_else(|e| {
                        crate::terminal::transcript::ResumeAccount::NotResumable {
                            reason: format!("the resume-account probe task failed: {e}"),
                        }
                    });
                match apply_resume_account(&mut ai_config, decision) {
                    Ok(account) => {
                        info!(
                            "AGENTIC-PHASE: Found resumable CLI session (status={}) {} for iteration {} — will resume under the account holding its transcript ({})",
                            prev_status, prev_cli_id, iteration, account
                        );
                        (prev_cli_id, true)
                    }
                    Err(reason) => {
                        warn!(
                            "AGENTIC-PHASE: Resumable CLI session {} for iteration {} cannot resume ({}) — starting a fresh session on the workflow's own account pick",
                            prev_cli_id, iteration, reason
                        );
                        (uuid::Uuid::new_v4().to_string(), false)
                    }
                }
            }
            Err(e) => {
                warn!(
                    "AGENTIC-PHASE: Failed to check for a resumable AI session: {} — starting fresh",
                    e
                );
                (uuid::Uuid::new_v4().to_string(), false)
            }
            _ => (uuid::Uuid::new_v4().to_string(), false),
        };

        ai_config.cli_session_ctx = Some(crate::claude_session::runner::CliSessionContext {
            cli_session_id: cli_session_id.clone(),
            is_resume,
        });

        // Record the AI session in the database for restart recovery. The
        // returned attempt marker scopes the guard's abandoned write to THIS
        // attempt (a resume re-uses the CLI id but gets a new marker).
        let attempt = match self
            .app_state
            .pg_db
            .create_workflow_ai_session(
                &parent_task_id,
                iteration as i32,
                session_phase,
                config.stage_index.map(|i| i as i32),
                &cli_session_id,
            )
            .await
        {
            Ok(attempt) => Some(attempt),
            Err(e) => {
                warn!("PG create_workflow_ai_session failed: {}", e);
                None
            }
        };
        // Armed until the terminal write: a cancelled (JoinHandle::abort) or
        // panicking phase drops it armed and it best-effort writes `failed`.
        let mut session_guard = WorkflowAiSessionGuard::arm(
            self.app_state.pg_db.clone(),
            session_phase,
            &parent_task_id,
            iteration as i32,
            config.stage_index.map(|i| i as i32),
            &cli_session_id,
            attempt,
        );

        // Attach DB flush context for periodic output persistence
        ai_config.db_flush_ctx = Some(crate::claude_session::runner::DbFlushContext {
            task_run_id: parent_task_id.clone(),
            iteration: iteration as i32,
        });

        // Attach reflection fix context if this is a reflection workflow
        if let Some(ref ctx) = self.reflection_fix_ctx {
            ai_config = ai_config.with_reflection_fix_ctx(ctx.clone());
        }

        // Attach step injection context if set
        if let Some(ref ctx) = self.step_injection_ctx {
            ai_config = ai_config.with_step_injection_ctx(ctx.clone());
        }

        // When resuming an interrupted CLI session, send a brief continuation message
        // instead of the full prompt. The CLI already has the full conversation history.
        let resume_prompt = if is_resume {
            let resume_msg = format!(
                "The runner was restarted while you were working on iteration {}. \
                 Your previous Claude Code session has been resumed — you have full context \
                 of everything you did before the interruption. \
                 Continue where you left off. Complete the remaining work for this iteration.",
                iteration
            );
            info!(
                "AGENTIC-PHASE: Using resume prompt ({} chars) instead of full prompt ({} chars)",
                resume_msg.len(),
                enhanced_prompt.len()
            );
            Some(resume_msg)
        } else {
            None
        };
        let final_prompt = resume_prompt.as_deref().unwrap_or(&enhanced_prompt);

        let (mut result, duration) = timeout_helper::timed_result_async(self.ai_executor.execute(
            &ai_config,
            final_prompt,
            logger,
        ))
        .await;
        let mut duration_ms = duration as i64;

        // Fallback: if --resume failed, retry with a fresh session.
        // This handles cases where the CLI session was not persisted, expired, or corrupted.
        // We check for failure regardless of output content, since the CLI may emit
        // error text (e.g., "Error: session not found") as non-empty output.
        if is_resume && !result.success {
            warn!(
                "AGENTIC-PHASE: CLI session resume failed (error: {}, output_len: {}). Falling back to fresh session.",
                result.error,
                result.output.len()
            );
            release_resume_account(&mut ai_config);
            // Create a fresh CLI session
            let fresh_cli_id = uuid::Uuid::new_v4().to_string();
            ai_config.cli_session_ctx = Some(crate::claude_session::runner::CliSessionContext {
                cli_session_id: fresh_cli_id.clone(),
                is_resume: false,
            });
            // Update the DB record with the new session ID; the guard follows
            // the new attempt only when that re-create succeeded.
            let created = self
                .app_state
                .pg_db
                .create_workflow_ai_session(
                    &parent_task_id,
                    iteration as i32,
                    session_phase,
                    config.stage_index.map(|i| i as i32),
                    &fresh_cli_id,
                )
                .await;
            rekey_after_fallback_create(&mut session_guard, &fresh_cli_id, created);
            // Retry with the full enhanced prompt
            let (retry_result, retry_duration) = timeout_helper::timed_result_async(
                self.ai_executor
                    .execute(&ai_config, &enhanced_prompt, logger),
            )
            .await;
            result = retry_result;
            duration_ms = retry_duration as i64;
        }

        // Checkpoint completion
        let mut completion_checkpoint = StepCheckpoint::new(
            &config.execution_id,
            "unified",
            "agentic",
            Some(iteration),
            0,
            "ai_session",
        )
        .with_step_name("AI Fixing Issues")
        .with_stage_index(config.stage_index);

        let injected_steps = result.injected_steps;

        // Parse structured output from the AI response
        let parsed_output = if !result.output.is_empty() {
            Some(output_parser::parse_agentic_output(&result.output))
        } else {
            None
        };

        // Blueprint telemetry (Phase 4): capture tool usage before `result` is
        // partially moved into the outcome variant.
        let session_tools_used = result.tools_used.clone();
        let session_tools_rejected = result.tools_rejected.clone();
        // Usage is read from the session, not from the outcome: a failed session
        // with no text becomes `AgenticOutcome::Error`, which has no usage
        // fields, yet its tokens were still billed.
        let (session_input_tokens, session_output_tokens) =
            (result.input_tokens, result.output_tokens);
        let (session_cache_creation, session_cache_read, session_reported_cost_usd) = (
            result.cache_creation_tokens,
            result.cache_read_tokens,
            result.reported_cost_usd,
        );

        let outcome = if result.success {
            completion_checkpoint.mark_success(Some(result.output.clone()), duration_ms);
            AgenticOutcome::Success {
                output: result.output,
                parsed: parsed_output,
                input_tokens: result.input_tokens,
                output_tokens: result.output_tokens,
                cache_creation_tokens: result.cache_creation_tokens,
                cache_read_tokens: result.cache_read_tokens,
                reported_cost_usd: result.reported_cost_usd,
                tools_used: session_tools_used,
                tools_rejected: session_tools_rejected,
            }
        } else if result.output.is_empty() {
            let error_msg = if result.error.is_empty() {
                "AI session failed (no output, no error details)".to_string()
            } else {
                format!("AI session failed: {}", result.error)
            };
            completion_checkpoint.mark_failed(&error_msg, duration_ms);
            AgenticOutcome::Error { error: error_msg }
        } else {
            let error_msg = if result.error.is_empty() {
                "AI reported failure".to_string()
            } else {
                format!("AI reported failure: {}", result.error)
            };
            completion_checkpoint.mark_failed(&error_msg, duration_ms);
            AgenticOutcome::Failed {
                output: result.output,
                error: error_msg,
                parsed: parsed_output,
                input_tokens: result.input_tokens,
                output_tokens: result.output_tokens,
                cache_creation_tokens: result.cache_creation_tokens,
                cache_read_tokens: result.cache_read_tokens,
                reported_cost_usd: result.reported_cost_usd,
                tools_used: session_tools_used,
                tools_rejected: session_tools_rejected,
            }
        };

        if let Err(e) = checkpoint_mgr.save_step(&completion_checkpoint) {
            warn!("Failed to save agentic step completion checkpoint: {}", e);
        }

        // Record token usage for the main AI session and build LLM metrics
        // Set when the budget is exceeded or the cost circuit breaker trips:
        // the phase stops, but only after the terminal status is written below.
        let mut budget_stop: Option<String> = None;
        let session_model = config.resolve_model_for_phase("agentic");
        let session_provider = config.resolve_provider_for_phase("agentic");
        {
            let target_app = get_active_sdk_app_name(&self.app_state);
            record_phase_token_usage_with_cache(
                &self.app_state.pg_db,
                &config.execution_id,
                "agentic",
                config.stage_index,
                Some(iteration),
                session_model.as_deref(),
                session_provider.as_deref(),
                session_input_tokens,
                session_output_tokens,
                Some(duration_ms.max(0) as u64),
                session_cache_creation,
                session_cache_read,
                session_reported_cost_usd,
                target_app.as_deref(),
                None,
            );

            // Emit realtime cost update for the main AI session
            {
                // The CLI's reported cost is its list-price figure (a
                // list-price equivalent, not the user's bill); the cache-aware
                // price table is the fallback when it is absent. With neither
                // a reported cost nor token counts the cost is UNKNOWN: `None`,
                // never a fabricated $0 fed to the budget tracker.
                let cost_usd: Option<f64> = match (
                    session_reported_cost_usd,
                    session_input_tokens,
                    session_output_tokens,
                ) {
                    (Some(reported), _, _) => Some(reported),
                    (None, Some(input), Some(output)) => {
                        Some(crate::ai_pricing::calculate_cost_usd_with_cache(
                            input,
                            output,
                            session_cache_creation.unwrap_or(0),
                            session_cache_read.unwrap_or(0),
                            session_model
                                .as_deref()
                                .unwrap_or("claude-sonnet-4-20250514"),
                        ))
                    }
                    _ => None,
                };

                // Poison-safe: a panic here would unwind past the terminal
                // status write and leave this phase's row `running`.
                let cumulative = self
                    .cost_trackers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .map(|t| t.budget.snapshot().total_cost_usd)
                    .unwrap_or(0.0);

                self.broadcaster.cost_update(
                    &config.execution_id,
                    "agentic",
                    Some(iteration),
                    session_input_tokens.unwrap_or(0),
                    session_output_tokens.unwrap_or(0),
                    session_cache_creation.unwrap_or(0),
                    session_cache_read.unwrap_or(0),
                    // The realtime event's shape has no "unknown"; 0 here is a
                    // display value only, never recorded against the budget.
                    cost_usd.unwrap_or(0.0),
                    cumulative,
                );

                if cost_usd.is_none() {
                    warn!(
                        "agentic iteration {}: no reported cost and no token counts — \
                         cost UNKNOWN, not recorded in the budget tracker",
                        iteration
                    );
                }

                // Record cost in budget tracker and check safety limits
                let trackers = self
                    .cost_trackers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(ref trackers) = trackers {
                    let total_tokens =
                        session_input_tokens.unwrap_or(0) + session_output_tokens.unwrap_or(0);
                    // An UNKNOWN cost is not recorded (no fabricated $0).
                    let budget_result =
                        cost_usd.map(|cost| trackers.budget.record("agentic", total_tokens, cost));

                    if let Some(crate::cost_management::budget::BudgetResult::Warning {
                        remaining_fraction,
                        ref message,
                    }) = budget_result
                    {
                        warn!(
                            "Budget warning ({}% remaining): {}",
                            (remaining_fraction * 100.0) as u32,
                            message
                        );
                        self.broadcaster.budget_warning(
                            &config.execution_id,
                            remaining_fraction,
                            trackers.budget.snapshot().total_cost_usd,
                            trackers.budget.snapshot().max_cost_usd,
                            message,
                        );
                    }

                    // Budget first, then the circuit breaker (only consulted
                    // when the budget did not already stop the phase). This cost
                    // is a whole multi-turn session, so the breaker's per-call
                    // limit does not apply to it: the configured budget bounds
                    // it. A breaker tripped elsewhere still stops the run.
                    budget_stop = budget_stop_decision(budget_result.as_ref(), || {
                        trackers.circuit_breaker.check_tripped()
                    });
                    if let Some(ref reason) = budget_stop {
                        tracing::error!(
                            error_of = "child",
                            "Stopping agentic phase for cost: {}",
                            reason
                        );
                    }

                    // Anomaly detection: only over known costs, so an unknown one
                    // does not drag the baseline down.
                    if budget_stop.is_some() {
                        // Stopping for cost: skip anomaly bookkeeping, as the
                        // early return here always did.
                    } else if let (Some(cost_usd), Ok(mut detector)) =
                        (cost_usd, trackers.anomaly_detector.lock())
                    {
                        if let Some(anomaly) = detector.check(cost_usd) {
                            warn!(
                                "Cost anomaly detected: ${:.4} (z-score: {:.2})",
                                anomaly.cost_usd, anomaly.z_score
                            );
                            self.broadcaster.cost_anomaly(
                                &config.execution_id,
                                anomaly.cost_usd,
                                anomaly.mean,
                                anomaly.std_dev,
                                anomaly.z_score,
                            );
                        }
                        detector.update(cost_usd);
                    }
                }
            }
        }

        // A phase stopped for cost still records a terminal status, so its
        // row is never left `running` (and so never resumed — `is_resumable`).
        // The output length is the REAL session's, not the synthetic stop's.
        if let Some(reason) = budget_stop {
            let (stop, status, output_len) = cost_stop_terminal(&outcome, reason);
            record_workflow_ai_session_terminal(session_guard, status, output_len).await;
            return (stop, Vec::new());
        }

        let session_llm_metrics = build_llm_metrics(
            session_model.as_deref(),
            session_provider.as_deref(),
            session_input_tokens,
            session_output_tokens,
        );

        // Mark the workflow AI session as completed/failed.
        record_workflow_ai_session_terminal(
            session_guard,
            workflow_ai_session_terminal_status(&outcome),
            outcome_output_len(&outcome),
        )
        .await;

        // Emit completion event so the Active Dashboard timeline shows agentic phase result
        let agentic_duration_ms = agentic_start.elapsed().as_millis() as i64;
        let (event_subtype, event_message) = match &outcome {
            AgenticOutcome::Success { .. } => (
                "complete",
                format!(
                    "Agentic AI session completed successfully (iteration {}, {}ms)",
                    iteration, agentic_duration_ms
                ),
            ),
            AgenticOutcome::Failed { error, .. } => (
                "error",
                format!(
                    "Agentic AI session failed (iteration {}): {}",
                    iteration, error
                ),
            ),
            AgenticOutcome::Error { error } => (
                "error",
                format!(
                    "Agentic AI session error (iteration {}): {}",
                    iteration, error
                ),
            ),
            AgenticOutcome::Skipped => ("complete", "Agentic phase skipped".to_string()),
            AgenticOutcome::BudgetExceeded { reason } => (
                "error",
                format!(
                    "Agentic AI session budget exceeded (iteration {}): {}",
                    iteration, reason
                ),
            ),
        };
        let completion_event = CreateTaskRunEventInput {
            task_run_id: parent_id.clone(),
            event_type: "step_execution".to_string(),
            event_subtype: Some(event_subtype.to_string()),
            message: event_message,
            data: Some(
                serde_json::to_string(&serde_json::json!({
                    "step_index": 0,
                    "step_type": "ai_session",
                    "step_name": "AI Fixing Issues",
                    "phase": "agentic",
                    "iteration": iteration,
                    "success": matches!(&outcome, AgenticOutcome::Success { .. }),
                    "llm_metrics": session_llm_metrics,
                }))
                .unwrap_or_default(),
            ),
            workflow_name: None,
            state_name: None,
            action_id: Some(action_id),
            timestamp: chrono::Utc::now().to_rfc3339(),
            duration_ms: Some(agentic_duration_ms),
        };
        // PG-primary: fire-and-forget async write to PostgreSQL
        {
            let pg = self.app_state.pg_db.clone();
            let event_clone = completion_event.clone();
            tokio::spawn(async move {
                if let Err(e) = pg.create_task_run_event(&event_clone).await {
                    tracing::warn!("PG event write failed: {}", e);
                }
            });
        }
        if let Err(e) = self
            .app_state
            .pg_db
            .create_task_run_event(&completion_event)
            .await
        {
            warn!("Failed to emit agentic completion event: {}", e);
        }

        if !injected_steps.is_empty() {
            info!(
                "AGENTIC-PHASE: Collected {} injected verification step(s) from AI output",
                injected_steps.len()
            );
        }

        (outcome, injected_steps)
    }

    /// Run a focused AI session with a custom prompt.
    ///
    /// Unlike `run_agentic()`, this doesn't build the prompt from config.base_prompt.
    /// It runs the provided prompt directly. Used by the multi-agent fixer to spawn
    /// specialized fix agents with narrow, targeted prompts.
    ///
    /// Returns (success, output, duration_ms).
    pub async fn run_focused_session(
        &self,
        execution_id: &str,
        workflow_name: &str,
        iteration: u32,
        agent_label: &str,
        prompt: &str,
        model_override: Option<String>,
        logger: &StepEventLogger,
    ) -> (bool, String, u64) {
        let start = std::time::Instant::now();
        let parent_task_id = get_parent_task_id(execution_id);

        info!(
            "MULTI-AGENT: Running focused session '{}' (iteration {})",
            agent_label, iteration
        );

        let mut ai_config = crate::unified_ai_session::AiSessionConfig::agentic(
            execution_id,
            workflow_name,
            iteration,
        )
        .with_model_override(model_override);

        // Create a fresh CLI session for each focused agent
        let cli_session_id = uuid::Uuid::new_v4().to_string();
        ai_config.cli_session_ctx = Some(crate::claude_session::runner::CliSessionContext {
            cli_session_id,
            is_resume: false,
        });
        ai_config.db_flush_ctx = Some(crate::claude_session::runner::DbFlushContext {
            task_run_id: parent_task_id.clone(),
            iteration: iteration as i32,
        });

        let result = self.ai_executor.execute(&ai_config, prompt, logger).await;

        let duration_ms = start.elapsed().as_millis() as u64;

        info!(
            "MULTI-AGENT: Focused session '{}' completed in {}ms (success={})",
            agent_label, duration_ms, result.success
        );

        (result.success, result.output, duration_ms)
    }

    /// Run a triage prompt in response mode (fast, no session state).
    ///
    /// Used by the multi-agent fixer to classify verification failures
    /// before spawning specialized fix agents.
    pub async fn run_triage_prompt(
        &self,
        prompt: &str,
        model_override: Option<String>,
    ) -> Result<String, String> {
        let step = ExecutionStepConfig {
            step_type: "prompt".to_string(),
            name: Some("Multi-agent triage".to_string()),
            prompt_content: Some(prompt.to_string()),
            prompt_mode: Some("response".to_string()),
            model: model_override.clone(),
            ..Default::default()
        };

        let result = execute_prompt_response_mode(
            &step,
            &self.app_state.pg_db,
            None,
            None,
            model_override,
            None,
            None,
            None,
            None,
            None,
        )
        .await?;

        Ok(result.output)
    }

    /// Get progress marker context from previous checkpoints.
    ///
    /// This queries for the most recent checkpoint from a previous agentic session
    /// and retrieves its latest progress marker. This information helps the AI
    /// understand where to resume long operations.
    ///
    /// Returns a formatted string like:
    /// "Last progress: file_progress 50/100. Continue from where you left off."
    fn get_progress_marker_context(&self, _execution_id: &str, _iteration: u32) -> Option<String> {
        // Progress marker context removed — all persistence now via PgDb.
        None
    }
}

/// `workflow_ai_sessions.phase` key of the main agentic session.
pub(crate) const AGENTIC_SESSION_PHASE: &str = "agentic";

/// `workflow_ai_sessions.phase` key of the verification loop's verifier
/// session — distinct from [`AGENTIC_SESSION_PHASE`] so the verifier and the
/// worker of one (task run, iteration, stage) never resume each other's CLI
/// session after a restart.
pub(crate) const VERIFIER_SESSION_PHASE: &str = "agentic_verifier";

/// Which agentic session a caller runs, for its `workflow_ai_sessions` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgenticRole {
    /// The ordinary agentic phase, and the verification loop's worker.
    Worker,
    /// The verification loop's verifier.
    Verifier,
}

/// The `workflow_ai_sessions.phase` key a role's session is recorded under.
/// Distinct per role, so restart-resume never crosses roles.
pub(crate) fn session_phase_for(role: AgenticRole) -> &'static str {
    match role {
        AgenticRole::Worker => AGENTIC_SESSION_PHASE,
        AgenticRole::Verifier => VERIFIER_SESSION_PHASE,
    }
}

/// Whether the agentic phase stops for cost after a session: the budget's
/// verdict first, then — only when the budget did not already stop it — the
/// cost circuit breaker. `Some(reason)` stops the phase (its row is written
/// `failed`); `None` continues.
pub(crate) fn budget_stop_decision(
    budget: Option<&crate::cost_management::budget::BudgetResult>,
    check_breaker: impl FnOnce() -> crate::cost_management::circuit_breaker::CircuitBreakerResult,
) -> Option<String> {
    use crate::cost_management::budget::BudgetResult;
    use crate::cost_management::circuit_breaker::CircuitBreakerResult;
    if let Some(BudgetResult::Exceeded { phase, overage_usd }) = budget {
        return Some(format!(
            "Budget exceeded in phase {}: ${:.4} over limit",
            phase, overage_usd
        ));
    }
    match check_breaker() {
        CircuitBreakerResult::Tripped(reason) => Some(reason),
        CircuitBreakerResult::Ok | CircuitBreakerResult::Warning(_) => None,
    }
}

/// Output length recorded with a terminal status.
fn outcome_output_len(outcome: &AgenticOutcome) -> i64 {
    outcome.output().map(|o| o.len() as i64).unwrap_or(0)
}

/// What a phase stopped for cost returns and records: the synthetic
/// `BudgetExceeded` outcome, its terminal status, and the output length of
/// the REAL session (`session_outcome`) -- never the stop's, whose `output()`
/// is its reason string.
fn cost_stop_terminal(
    session_outcome: &AgenticOutcome,
    reason: String,
) -> (AgenticOutcome, &'static str, i64) {
    let stop = AgenticOutcome::BudgetExceeded { reason };
    let status = workflow_ai_session_terminal_status(&stop);
    (stop, status, outcome_output_len(session_outcome))
}

/// Status a [`WorkflowAiSessionGuard`] dropped while armed writes: terminal,
/// so a cancelled or panicked phase is never resumed.
pub(crate) const ABANDONED_SESSION_STATUS: &str = "failed";

/// The armed/disarmed state of a [`WorkflowAiSessionGuard`], with no
/// database attached, so the disarm decision is testable on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionGuardState {
    armed: bool,
    terminal_write_failed: bool,
}

impl SessionGuardState {
    pub(crate) fn armed() -> Self {
        Self {
            armed: true,
            terminal_write_failed: false,
        }
    }

    /// The status a drop would write now: `Some` only while armed.
    pub(crate) fn drop_write(&self) -> Option<&'static str> {
        self.armed.then_some(ABANDONED_SESSION_STATUS)
    }

    /// Why an armed drop is writing, for its log line.
    pub(crate) fn drop_reason(&self) -> &'static str {
        if std::thread::panicking() {
            "panicked"
        } else if self.terminal_write_failed {
            "had its terminal write fail"
        } else {
            "was cancelled before its terminal write"
        }
    }

    /// Apply the terminal write's result: `Ok` disarms; `Err` stays ARMED (so
    /// the drop retries with the conditional abandoned write) and records
    /// that the write failed.
    pub(crate) fn settle(&mut self, result: Result<(), String>) -> Result<(), String> {
        match result {
            Ok(()) => {
                self.armed = false;
                Ok(())
            }
            Err(e) => {
                self.terminal_write_failed = true;
                Err(e)
            }
        }
    }
}

/// Holds one phase's `workflow_ai_sessions` ATTEMPT -- its key, its CLI
/// session id, and the attempt marker its create returned -- from that create
/// until its terminal write ([`WorkflowAiSessionGuard::write_terminal`]
/// disarms it on success). Dropped while still ARMED -- the phase future was
/// cancelled (`JoinHandle::abort`, `unified_workflow_executor/mod.rs`) or a
/// panic unwound through it, or its terminal write itself failed -- it
/// best-effort spawns a CONDITIONAL [`ABANDONED_SESSION_STATUS`] write
/// (`set_workflow_ai_session_status_if_running_attempt`: only a row still
/// `running` AND still holding this attempt's row id and start stamp
/// changes, so a later attempt -- even a resume under the same CLI id -- is
/// never touched) on the current
/// tokio runtime, the way `WorkflowDropGuard` releases its locks. A guard
/// whose create failed holds no attempt and writes nothing. The spawn cannot
/// run when the runtime is itself shutting down or the process is killed, so
/// those rows stay `running` -- which is exactly the restart case resume
/// exists for.
pub(crate) struct WorkflowAiSessionGuard {
    pg_db: std::sync::Arc<crate::database::pg::PgDb>,
    session_phase: &'static str,
    task_run_id: String,
    iteration: i32,
    stage_index: Option<i32>,
    cli_session_id: String,
    attempt: Option<WorkflowAiSessionAttempt>,
    state: SessionGuardState,
}

impl WorkflowAiSessionGuard {
    pub(crate) fn arm(
        pg_db: std::sync::Arc<crate::database::pg::PgDb>,
        session_phase: &'static str,
        task_run_id: &str,
        iteration: i32,
        stage_index: Option<i32>,
        cli_session_id: &str,
        attempt: Option<WorkflowAiSessionAttempt>,
    ) -> Self {
        Self {
            pg_db,
            session_phase,
            task_run_id: task_run_id.to_string(),
            iteration,
            stage_index,
            cli_session_id: cli_session_id.to_string(),
            attempt,
            state: SessionGuardState::armed(),
        }
    }

    /// Re-point the guard at the attempt that now owns the row.
    pub(crate) fn rekey(&mut self, cli_session_id: &str, attempt: WorkflowAiSessionAttempt) {
        self.cli_session_id = cli_session_id.to_string();
        self.attempt = Some(attempt);
    }

    /// The status a drop would write now: `Some` only while armed.
    pub(crate) fn drop_write(&self) -> Option<&'static str> {
        self.state.drop_write()
    }

    /// Write the phase's terminal `status` under the guard's key and settle
    /// its state on the result ([`SessionGuardState::settle`]).
    pub(crate) async fn write_terminal(
        &mut self,
        status: &'static str,
        output_len: i64,
    ) -> Result<(), String> {
        let result = self
            .pg_db
            .complete_workflow_ai_session(
                &self.task_run_id,
                self.iteration,
                self.session_phase,
                self.stage_index,
                status,
                output_len,
            )
            .await;
        self.state.settle(result)
    }
}

/// The resume-failed fallback re-creates the row under `fresh_cli_id`: on
/// success the guard follows the NEW attempt; on failure the row keeps the
/// attempt the guard already holds.
pub(crate) fn rekey_after_fallback_create(
    guard: &mut WorkflowAiSessionGuard,
    fresh_cli_id: &str,
    created: Result<WorkflowAiSessionAttempt, String>,
) {
    match created {
        Ok(attempt) => guard.rekey(fresh_cli_id, attempt),
        Err(e) => warn!("PG create fallback workflow AI session failed: {}", e),
    }
}

impl Drop for WorkflowAiSessionGuard {
    fn drop(&mut self) {
        let Some(status) = self.state.drop_write() else {
            return;
        };
        let Some(attempt) = self.attempt else {
            warn!(
                "AGENTIC-PHASE: {} session {} for task {} iteration {} {} -- no attempt marker (its create failed), so no row is written",
                self.session_phase,
                self.cli_session_id,
                self.task_run_id,
                self.iteration,
                self.state.drop_reason()
            );
            return;
        };
        warn!(
            "AGENTIC-PHASE: {} session {} for task {} iteration {} {} -- recording {} if this attempt is still running",
            self.session_phase,
            self.cli_session_id,
            self.task_run_id,
            self.iteration,
            self.state.drop_reason(),
            status
        );
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            warn!("AGENTIC-PHASE: no tokio runtime on drop; the row stays running");
            return;
        };
        let pg = self.pg_db.clone();
        handle.spawn(async move {
            if let Err(e) = pg
                .set_workflow_ai_session_status_if_running_attempt(attempt, status)
                .await
            {
                warn!(
                    "PG set_workflow_ai_session_status_if_running_attempt (abandoned) failed: {}",
                    e
                );
            }
        });
    }
}

/// Write the phase's terminal `status` and settle the guard (see
/// [`WorkflowAiSessionGuard::write_terminal`]). Every normal exit after
/// `create_workflow_ai_session` goes through here; a phase that does not
/// reach it drops its guard armed (see [`WorkflowAiSessionGuard`]). When the
/// terminal write itself fails the guard stays ARMED, so its drop retries
/// once with the conditional abandoned write. A row left `running` therefore
/// means the phase did not finish normally -- the process died, or the
/// terminal write itself failed and the drop's retry could not run or failed
/// too.
pub(crate) async fn record_workflow_ai_session_terminal(
    mut guard: WorkflowAiSessionGuard,
    status: &'static str,
    output_len: i64,
) {
    if let Err(e) = guard.write_terminal(status, output_len).await {
        warn!("PG complete_workflow_ai_session failed: {}", e);
    }
}

/// Status written to `workflow_ai_sessions` when the agentic phase exits with
/// `outcome`. Every exit is terminal: nothing here is `running`, so a stopped
/// phase (including one stopped for cost) is never resumed.
pub(crate) fn workflow_ai_session_terminal_status(outcome: &AgenticOutcome) -> &'static str {
    match outcome {
        AgenticOutcome::Success { .. } => "completed",
        AgenticOutcome::Failed { .. } => "failed",
        AgenticOutcome::Error { .. } => "failed",
        AgenticOutcome::Skipped => "completed",
        AgenticOutcome::BudgetExceeded { .. } => "failed",
    }
}

/// Whether a prior `workflow_ai_sessions` row for the same
/// `(task_run_id, iteration, stage, session_phase)`, read at the START of the
/// phase, names a CLI session to `--resume`. Every normal exit writes a
/// terminal status (`workflow_ai_session_terminal_status`), and a cancelled
/// or panicking phase best-effort writes `failed` from its
/// [`WorkflowAiSessionGuard`]; so a row still `running` at phase start means
/// the phase did not finish normally (the process died or was shut down, or
/// the terminal write itself failed, or that best-effort write did not run).
/// `interrupted` is kept for any writer
/// that records it explicitly.
/// Residual: a row a pre-change build left `running` through its old
/// budget/circuit-breaker early return also reads as resumable (production
/// held 0 rows in this table when this changed — plan `## Measurements`,
/// 2026-11-20 — and the `--resume` failure fallback still starts fresh when
/// the transcript is gone).
pub(crate) fn is_resumable(status: &str) -> bool {
    matches!(status, "running" | "interrupted")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_resumable_running_resumes() {
        // Fails against the old `== "interrupted"` predicate.
        assert!(is_resumable("running"));
    }

    #[test]
    fn is_resumable_interrupted_resumes() {
        assert!(is_resumable("interrupted"));
    }

    #[test]
    fn is_resumable_terminal_or_unknown_starts_fresh() {
        for status in ["completed", "failed", "", "unknown", "RUNNING"] {
            assert!(!is_resumable(status), "status {status:?} must not resume");
        }
    }

    #[test]
    fn budget_exceeded_exit_writes_failed() {
        let outcome = AgenticOutcome::BudgetExceeded {
            reason: "Budget exceeded in phase agentic: $0.5000 over limit".to_string(),
        };
        assert_eq!(workflow_ai_session_terminal_status(&outcome), "failed");
        // And a `failed` row is never resumed.
        assert!(!is_resumable(workflow_ai_session_terminal_status(&outcome)));
    }

    #[test]
    fn every_exit_writes_a_non_resumable_terminal_status() {
        let outcomes = [
            AgenticOutcome::Success {
                output: String::new(),
                parsed: None,
                input_tokens: None,
                output_tokens: None,
                cache_creation_tokens: None,
                cache_read_tokens: None,
                reported_cost_usd: None,
                tools_used: Vec::new(),
                tools_rejected: Vec::new(),
            },
            AgenticOutcome::Failed {
                output: String::new(),
                error: "x".to_string(),
                parsed: None,
                input_tokens: None,
                output_tokens: None,
                cache_creation_tokens: None,
                cache_read_tokens: None,
                reported_cost_usd: None,
                tools_used: Vec::new(),
                tools_rejected: Vec::new(),
            },
            AgenticOutcome::Error {
                error: "x".to_string(),
            },
            AgenticOutcome::Skipped,
            AgenticOutcome::BudgetExceeded {
                reason: "x".to_string(),
            },
        ];
        for outcome in &outcomes {
            let status = workflow_ai_session_terminal_status(outcome);
            assert!(matches!(status, "completed" | "failed"), "{outcome:?}");
            assert!(!is_resumable(status), "{outcome:?} would be resumed");
        }
    }

    #[test]
    fn budget_exceeded_stops_without_consulting_the_breaker() {
        use crate::cost_management::budget::BudgetResult;
        let budget = BudgetResult::Exceeded {
            phase: "agentic".to_string(),
            overage_usd: 0.25,
        };
        let stop = budget_stop_decision(Some(&budget), || {
            panic!("the breaker must not be consulted once the budget stopped the phase")
        });
        let reason = stop.expect("an exceeded budget stops the phase");
        assert!(
            reason.contains("Budget exceeded in phase agentic"),
            "{reason}"
        );
        // The stop is written `failed`, never resumed.
        let status =
            workflow_ai_session_terminal_status(&AgenticOutcome::BudgetExceeded { reason });
        assert_eq!(status, "failed");
    }

    #[test]
    fn tripped_breaker_stops_when_budget_is_within_limits() {
        use crate::cost_management::budget::BudgetResult;
        use crate::cost_management::circuit_breaker::CircuitBreakerResult;
        for budget in [
            BudgetResult::Ok {
                remaining_fraction: 0.9,
            },
            BudgetResult::Warning {
                remaining_fraction: 0.1,
                message: "close".to_string(),
            },
        ] {
            let stop = budget_stop_decision(Some(&budget), || {
                CircuitBreakerResult::Tripped("single call too expensive".to_string())
            });
            assert_eq!(stop.as_deref(), Some("single call too expensive"));
        }
    }

    /// An UNKNOWN cost has no budget result, but still consults the breaker.
    #[test]
    fn unknown_cost_still_stops_on_a_tripped_breaker() {
        use crate::cost_management::circuit_breaker::CircuitBreakerResult;
        let stop = budget_stop_decision(None, || {
            CircuitBreakerResult::Tripped("Circuit breaker already tripped".to_string())
        });
        assert_eq!(stop.as_deref(), Some("Circuit breaker already tripped"));
        assert_eq!(
            budget_stop_decision(None, || CircuitBreakerResult::Ok),
            None
        );
    }

    #[test]
    fn no_stop_when_budget_and_breaker_allow() {
        use crate::cost_management::budget::BudgetResult;
        use crate::cost_management::circuit_breaker::CircuitBreakerResult;
        let ok = BudgetResult::Ok {
            remaining_fraction: 0.5,
        };
        assert_eq!(
            budget_stop_decision(Some(&ok), || CircuitBreakerResult::Ok),
            None
        );
        let warn = BudgetResult::Warning {
            remaining_fraction: 0.1,
            message: "close".to_string(),
        };
        assert_eq!(
            budget_stop_decision(Some(&warn), || CircuitBreakerResult::Warning(
                "elevated".to_string()
            )),
            None
        );
    }

    /// A cost stop records the REAL session's output length: the synthetic
    /// `BudgetExceeded` outcome carries no output, so measuring it would
    /// record 0.
    #[test]
    fn cost_stop_terminal_records_the_real_sessions_output_length() {
        let real = AgenticOutcome::Failed {
            output: "x".repeat(37),
            error: "e".to_string(),
            parsed: None,
            input_tokens: None,
            output_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            reported_cost_usd: None,
            tools_used: Vec::new(),
            tools_rejected: Vec::new(),
        };
        let (stop, status, output_len) = cost_stop_terminal(&real, "over".to_string());
        assert!(matches!(&stop, AgenticOutcome::BudgetExceeded { reason } if reason == "over"));
        assert_eq!(status, "failed");
        // 37 is the real session's output; measuring the stop instead would
        // give 4, the length of its reason string.
        assert_eq!(output_len, 37);
        assert_eq!(outcome_output_len(&stop), 4);
    }

    /// A FAILED terminal write leaves the guard armed, so its drop still
    /// retries with the conditional abandoned write, and the drop's log names
    /// the failed write rather than a cancellation; an Ok write disarms.
    #[test]
    fn failed_terminal_write_leaves_the_guard_armed() {
        let mut state = SessionGuardState::armed();
        assert_eq!(
            state.drop_reason(),
            "was cancelled before its terminal write"
        );
        assert!(state
            .settle(Err("PG pool error: boom".to_string()))
            .is_err());
        assert_eq!(
            state.drop_write(),
            Some(ABANDONED_SESSION_STATUS),
            "an Err terminal write must leave the guard armed"
        );
        assert_eq!(state.drop_reason(), "had its terminal write fail");
        state.settle(Ok(())).expect("ok");
        assert_eq!(state.drop_write(), None, "an Ok terminal write must disarm");
    }

    #[test]
    fn verifier_and_worker_sessions_have_distinct_keys() {
        assert_eq!(session_phase_for(AgenticRole::Worker), "agentic");
        assert_eq!(session_phase_for(AgenticRole::Verifier), "agentic_verifier");
        assert_ne!(
            session_phase_for(AgenticRole::Worker),
            session_phase_for(AgenticRole::Verifier)
        );
    }
}

#[cfg(test)]
mod session_key_tests {
    //! The verifier's `workflow_ai_sessions` key never reads the worker's row,
    //! against a FRESH database from `PgDb::new_for_test()`.

    use super::{
        is_resumable, rekey_after_fallback_create, WorkflowAiSessionGuard,
        ABANDONED_SESSION_STATUS, AGENTIC_SESSION_PHASE, VERIFIER_SESSION_PHASE,
    };
    use crate::database::pg::PgDb;
    use std::sync::Arc;

    /// A fresh database holding the `task_runs` parent row `task`
    /// (`workflow_ai_sessions.task_run_id` is FK'd to it).
    async fn db_with_task_run(task: &str) -> Arc<PgDb> {
        let pg = PgDb::new_for_test().await;
        pg.pool()
            .get()
            .await
            .expect("PG pool")
            .execute(
                "INSERT INTO task_runs (id, task_name) VALUES ($1, $2)",
                &[&task, &"agentic session guard test"],
            )
            .await
            .expect("insert task_run fixture");
        pg
    }

    async fn status_of(pg: &PgDb, task: &str) -> String {
        pg.get_workflow_ai_session(task, 1, AGENTIC_SESSION_PHASE, Some(0))
            .await
            .expect("get")
            .expect("row")
            .1
    }

    /// A phase cancelled or panicking between create and its terminal write
    /// drops its guard ARMED; the drop schedules a `failed` write, so the row
    /// is not left resumable.
    #[tokio::test]
    async fn guard_dropped_armed_writes_failed() {
        let task = "task-run-guard-dropped";
        let pg = db_with_task_run(task).await;
        let attempt = pg
            .create_workflow_ai_session(task, 1, AGENTIC_SESSION_PHASE, Some(0), "cli-x")
            .await
            .expect("create");
        let guard = WorkflowAiSessionGuard::arm(
            pg.clone(),
            AGENTIC_SESSION_PHASE,
            task,
            1,
            Some(0),
            "cli-x",
            Some(attempt),
        );
        assert_eq!(guard.drop_write(), Some(ABANDONED_SESSION_STATUS));
        assert_eq!(ABANDONED_SESSION_STATUS, "failed");
        assert!(!is_resumable(ABANDONED_SESSION_STATUS));
        drop(guard);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let status = status_of(&pg, task).await;
            if status == "failed" {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "dropped-armed guard never wrote failed (status still {status})"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// A successful terminal write disarms the guard: observed on the guard
    /// itself, since the conditional drop write could not change a finished
    /// row anyway.
    #[tokio::test]
    async fn terminal_write_disarms_the_guard() {
        let task = "task-run-guard-disarmed";
        let pg = db_with_task_run(task).await;
        let attempt = pg
            .create_workflow_ai_session(task, 1, AGENTIC_SESSION_PHASE, Some(0), "cli-y")
            .await
            .expect("create");
        let mut guard = WorkflowAiSessionGuard::arm(
            pg.clone(),
            AGENTIC_SESSION_PHASE,
            task,
            1,
            Some(0),
            "cli-y",
            Some(attempt),
        );
        assert_eq!(guard.drop_write(), Some(ABANDONED_SESSION_STATUS));
        guard
            .write_terminal("completed", 42)
            .await
            .expect("terminal write");
        assert_eq!(guard.drop_write(), None, "an Ok terminal write must disarm");
        assert_eq!(status_of(&pg, task).await, "completed");
    }

    /// The resume-failed fallback re-creates the row under a fresh CLI id;
    /// `rekey_after_fallback_create` (what the fallback calls) moves the
    /// guard onto that new attempt, so its armed drop fails the FRESH
    /// session. Without the rekey the guard still holds the resumed attempt,
    /// whose marker no longer matches, and the row stays `running`.
    #[tokio::test]
    async fn fallback_rekey_moves_the_guard_onto_the_fresh_attempt() {
        let task = "task-run-guard-rekeyed";
        let pg = db_with_task_run(task).await;
        let resumed = pg
            .create_workflow_ai_session(task, 1, AGENTIC_SESSION_PHASE, Some(0), "cli-resumed")
            .await
            .expect("create");
        let mut guard = WorkflowAiSessionGuard::arm(
            pg.clone(),
            AGENTIC_SESSION_PHASE,
            task,
            1,
            Some(0),
            "cli-resumed",
            Some(resumed),
        );
        let created = pg
            .create_workflow_ai_session(task, 1, AGENTIC_SESSION_PHASE, Some(0), "cli-fresh")
            .await;
        let fresh = *created.as_ref().expect("fallback re-create");
        rekey_after_fallback_create(&mut guard, "cli-fresh", created);
        assert_eq!(guard.attempt, Some(fresh));
        assert_eq!(guard.cli_session_id, "cli-fresh");
        drop(guard);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let status = status_of(&pg, task).await;
            if status == "failed" {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "re-keyed guard never failed the fresh session (status still {status})"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// A failed fallback re-create leaves the guard on the attempt it holds.
    #[tokio::test]
    async fn failed_fallback_create_keeps_the_guards_attempt() {
        let task = "task-run-guard-rekey-err";
        let pg = db_with_task_run(task).await;
        let resumed = pg
            .create_workflow_ai_session(task, 1, AGENTIC_SESSION_PHASE, Some(0), "cli-resumed")
            .await
            .expect("create");
        let mut guard = WorkflowAiSessionGuard::arm(
            pg.clone(),
            AGENTIC_SESSION_PHASE,
            task,
            1,
            Some(0),
            "cli-resumed",
            Some(resumed),
        );
        rekey_after_fallback_create(&mut guard, "cli-fresh", Err("PG pool error".to_string()));
        assert_eq!(guard.attempt, Some(resumed));
        assert_eq!(guard.cli_session_id, "cli-resumed");
        guard
            .write_terminal("completed", 0)
            .await
            .expect("terminal write");
    }

    #[tokio::test]
    async fn verifier_key_never_returns_the_workers_row() {
        let pg = PgDb::new_for_test().await;
        let task = "task-run-verifier-key";
        // `workflow_ai_sessions.task_run_id` is FK'd to `task_runs(id)`.
        pg.pool()
            .get()
            .await
            .expect("PG pool")
            .execute(
                "INSERT INTO task_runs (id, task_name) VALUES ($1, $2)",
                &[&task, &"verifier session key test"],
            )
            .await
            .expect("insert task_run fixture");

        // The worker's session is mid-phase (`running`, i.e. resumable).
        pg.create_workflow_ai_session(task, 1, AGENTIC_SESSION_PHASE, Some(0), "cli-worker")
            .await
            .expect("create worker");
        let verifier = pg
            .get_workflow_ai_session(task, 1, VERIFIER_SESSION_PHASE, Some(0))
            .await
            .expect("get verifier");
        assert_eq!(verifier, None, "verifier must not see the worker's session");

        // Once the verifier has its own row, each key reads its own.
        pg.create_workflow_ai_session(task, 1, VERIFIER_SESSION_PHASE, Some(0), "cli-verifier")
            .await
            .expect("create verifier");
        let worker = pg
            .get_workflow_ai_session(task, 1, AGENTIC_SESSION_PHASE, Some(0))
            .await
            .expect("get worker")
            .expect("worker row");
        assert_eq!(worker.0, "cli-worker");
        assert!(is_resumable(&worker.1));
        let verifier = pg
            .get_workflow_ai_session(task, 1, VERIFIER_SESSION_PHASE, Some(0))
            .await
            .expect("get verifier")
            .expect("verifier row");
        assert_eq!(verifier.0, "cli-verifier");
    }
}

#[cfg(test)]
mod resume_account_tests {
    use super::*;
    use crate::ai_provider::AccountChoice;
    use crate::terminal::transcript::ResumeAccount;

    fn config() -> AiSessionConfig {
        AiSessionConfig::agentic("exec-1", "Workflow", 1)
    }

    /// **The agentic resume arm sets this session's account and the fallback
    /// clears it.** A pinned resume carries `AccountChoice::Pinned(<transcript
    /// dir>)`; an ambient resume carries no account and inherits the ambient
    /// default; not-resumable leaves the config on the workflow's own pick;
    /// the post-failure fallback returns it to the workflow's own pick.
    #[test]
    fn the_resume_arm_sets_the_account_and_the_fallback_clears_it() {
        let mut pinned = config();
        assert_eq!(
            apply_resume_account(&mut pinned, ResumeAccount::Pinned("/acct/owner".into())),
            Ok("/acct/owner".to_string())
        );
        assert_eq!(
            pinned.account,
            Some(AccountChoice::Pinned("/acct/owner".into()))
        );
        assert!(!pinned.inherit_ambient_account);
        release_resume_account(&mut pinned);
        assert_eq!(pinned.account, None);
        assert!(!pinned.inherit_ambient_account);

        let mut ambient = config();
        assert!(apply_resume_account(&mut ambient, ResumeAccount::Ambient).is_ok());
        assert_eq!(ambient.account, None);
        assert!(ambient.inherit_ambient_account);
        release_resume_account(&mut ambient);
        assert!(!ambient.inherit_ambient_account);

        let mut fresh = config();
        assert_eq!(
            apply_resume_account(
                &mut fresh,
                ResumeAccount::NotResumable {
                    reason: "no transcript".into()
                }
            ),
            Err("no transcript".to_string())
        );
        assert_eq!(fresh.account, None);
        assert!(!fresh.inherit_ambient_account);
    }
}
