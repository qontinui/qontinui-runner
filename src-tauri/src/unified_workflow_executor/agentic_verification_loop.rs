//! Agentic Verification Loop — alternative workflow architecture.
//!
//! Runs a Verification Agent → Worker Agent loop where verification is performed
//! by an AI agent rather than deterministic steps.

use std::ops::ControlFlow;
use std::time::Duration;

use tracing::{debug, info, warn};

use crate::orchestrator::brain_actor::{BrainActorConfig, BrainActorOrchestrator, BrainOutput};
use crate::orchestrator::structured_output::StructuredSignal;
use crate::step_executor::ExecutionStepConfig;
use crate::step_registry::StepEventLogger;
use crate::verification::{
    parse_mode, RefusalRetryTracker, RetryDecision, WorldStateVerifier, WsvMode,
};

use super::cost_stop::{after_paid_session, EndedEarly};
use super::health_monitor::fetch_verifier_ui_context;
use super::loop_controller::LoopController;
use super::types::{AgenticOutcome, LoopConfig, LoopResult};

/// How the agentic verification loop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LoopExit {
    GoalAchieved,
    Unreachable,
    MaxIterations,
    Early(EndedEarly),
}

/// The loop's result for `exit`. The final verdict is the last one recorded;
/// after a user stop there is none.
fn exit_result(
    exit: LoopExit,
    iterations_run: u32,
    iteration_results: Vec<AgenticVerificationIterationResult>,
    (total_tokens, total_cost_usd): (Option<u64>, Option<f64>),
) -> AgenticVerificationResult {
    let was_stopped = exit == LoopExit::Early(EndedEarly::UserStop);
    let final_verdict = if was_stopped {
        None
    } else {
        iteration_results.last().map(|r| r.verdict.clone())
    };
    AgenticVerificationResult {
        iterations_run,
        goal_achieved: exit == LoopExit::GoalAchieved,
        unreachable: exit == LoopExit::Unreachable,
        was_stopped,
        max_iterations_reached: exit == LoopExit::MaxIterations,
        iteration_results,
        final_verdict,
        total_tokens,
        total_cost_usd,
        cost_stop_reason: match exit {
            LoopExit::Early(EndedEarly::CostStop(reason)) => Some(reason),
            _ => None,
        },
    }
}

/// The verdict a finished verifier session gives, or the reason it stopped for
/// cost. A cost stop is not a verdict: nothing was checked.
fn verifier_verdict(outcome: &AgenticOutcome) -> Result<VerificationVerdict, String> {
    let failed = |observations: String, next_priority: &str, issues| VerificationVerdict {
        status: VerificationStatus::Fail,
        confidence: 0.0,
        observations,
        next_priority: Some(next_priority.to_string()),
        issues,
        unreachable: false,
        unreachable_reason: None,
    };
    match outcome {
        AgenticOutcome::Success { output, .. } | AgenticOutcome::Failed { output, .. } => {
            Ok(parse_verification_verdict(output).unwrap_or_else(|| {
                info!("AGENTIC-VERIFICATION: Failed to parse structured verdict, using heuristic");
                heuristic_verdict(output)
            }))
        }
        AgenticOutcome::Error { error } => {
            warn!("AGENTIC-VERIFICATION: Verifier error: {}", error);
            Ok(failed(
                format!("Verification agent error: {}", error),
                "Retry verification",
                vec![VerificationIssue {
                    description: error.clone(),
                    severity: "critical".to_string(),
                    suggestion: None,
                }],
            ))
        }
        AgenticOutcome::BudgetExceeded { reason, .. } => Err(reason.clone()),
        AgenticOutcome::Skipped => Ok(failed(
            "Verification agent was skipped".to_string(),
            "Configure verification agent",
            vec![],
        )),
    }
}

/// Query total tokens consumed across all iterations for a given execution.
fn query_total_tokens(
    pg_db: &std::sync::Arc<crate::database::pg::PgDb>,
    execution_id: &str,
) -> (Option<u64>, Option<f64>) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let pg = pg_db.clone();
        let id = execution_id.to_string();
        let pg_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handle.block_on(async move { pg.get_phase_token_usage(&id).await })
        }));
        if let Ok(Ok(rows)) = pg_result {
            if !rows.is_empty() {
                let total_in: u64 = rows.iter().map(|r| r.input_tokens).sum();
                let total_out: u64 = rows.iter().map(|r| r.output_tokens).sum();
                let total_tokens = total_in + total_out;
                let total_cost = crate::ai_pricing::calculate_cost_usd(
                    total_in,
                    total_out,
                    rows.first()
                        .and_then(|r| r.model_used.as_deref())
                        .unwrap_or("claude-sonnet-4-20250514"),
                );
                return (
                    if total_tokens > 0 {
                        Some(total_tokens)
                    } else {
                        None
                    },
                    if total_cost > 0.0 {
                        Some(total_cost)
                    } else {
                        None
                    },
                );
            }
            return (None, None);
        }
    }

    (None, None)
}

// =============================================================================
// Iteration History — compressed cross-iteration context for agentic loops
// =============================================================================

/// Truncate a string to at most `max_chars` characters, appending "..." if truncated.
/// Safe for multi-byte UTF-8 (uses char boundaries, not byte indices).
fn truncate_with_ellipsis(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let truncated: String = s.chars().take(max_chars.saturating_sub(3)).collect();
    format!("{}...", truncated)
}

/// Summary of a single iteration's approach and outcome.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct IterationSummary {
    /// Iteration number (or range label for merged entries).
    iteration: String,
    /// What was tried (truncated to ~100 chars).
    approach: String,
    /// What happened (truncated to ~100 chars).
    result: String,
    /// Files that were touched during this iteration.
    files_touched: Vec<String>,
    /// Change in confidence from previous iteration.
    confidence_delta: f64,
}

/// Accumulates compressed history across iterations.
///
/// Inspired by bytedance/deer-flow: summarize completed sub-tasks into compressed
/// context so the worker agent knows what was already tried without token bloat.
/// Grows logarithmically by merging oldest entries when over budget.
struct IterationHistory {
    entries: Vec<IterationSummary>,
    max_total_chars: usize,
    compression_mode: crate::orchestrator::compression::IterationCompressionMode,
}

impl IterationHistory {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            max_total_chars: 4000,
            compression_mode: crate::orchestrator::compression::IterationCompressionMode::CharBased,
        }
    }

    fn with_compression_mode(
        mut self,
        mode: crate::orchestrator::compression::IterationCompressionMode,
    ) -> Self {
        self.compression_mode = mode;
        self
    }

    fn add(&mut self, summary: IterationSummary) {
        self.entries.push(summary);
        self.compress_if_needed();
    }

    /// Total estimated character count across all entries.
    fn total_chars(&self) -> usize {
        self.entries
            .iter()
            .map(|e| {
                e.approach.len()
                    + e.result.len()
                    + e.iteration.len()
                    + e.files_touched.iter().map(|f| f.len() + 2).sum::<usize>()
                    + 40 // formatting overhead per entry
            })
            .sum()
    }

    /// Compress entries when over budget, preserving at least 3 entries.
    ///
    /// In CharBased mode: merges oldest two entries by concatenating + truncating.
    /// In LlmSummarized mode: sends oldest entries to an LLM for summarization,
    /// falling back to char-based if the LLM call fails.
    fn compress_if_needed(&mut self) {
        if self.total_chars() <= self.max_total_chars || self.entries.len() <= 3 {
            return;
        }

        // Try LLM summarization first if configured
        if self.compression_mode
            == crate::orchestrator::compression::IterationCompressionMode::LlmSummarized
            && self.entries.len() > 4
        {
            // Collect the oldest entries (all except the last 3)
            let keep_count = 3;
            let entries_to_summarize = self.entries.len() - keep_count;
            let old_entries: Vec<String> = self.entries[..entries_to_summarize]
                .iter()
                .map(|e| format!("Iter {}: {} → {}", e.iteration, e.approach, e.result))
                .collect();

            let summary = crate::orchestrator::compression::summarize_iterations(
                &old_entries,
                self.max_total_chars / 3, // budget ~1/3 of total for compressed history
                self.compression_mode,
            );

            if !summary.is_empty() {
                // Replace all old entries with a single summary entry
                let merged_label = format!(
                    "{}-{}",
                    self.entries[0].iteration,
                    self.entries[entries_to_summarize - 1].iteration
                );
                let merged_files: Vec<String> = self.entries[..entries_to_summarize]
                    .iter()
                    .flat_map(|e| e.files_touched.clone())
                    .collect::<std::collections::HashSet<_>>()
                    .into_iter()
                    .collect();
                let merged_delta: f64 = self.entries[..entries_to_summarize]
                    .iter()
                    .map(|e| e.confidence_delta)
                    .sum();

                let summary_entry = IterationSummary {
                    iteration: merged_label,
                    approach: summary,
                    result: "(LLM summary)".to_string(),
                    files_touched: merged_files,
                    confidence_delta: merged_delta,
                };

                // Remove old entries and insert summary at front
                self.entries.drain(..entries_to_summarize);
                self.entries.insert(0, summary_entry);
                return;
            }
            // If LLM summary returned empty, fall through to char-based
        }

        // Char-based compression: merge oldest two entries
        while self.total_chars() > self.max_total_chars && self.entries.len() > 3 {
            let second = self.entries.remove(1);
            let first = &mut self.entries[0];

            let merged_label = if first.iteration.contains('-') {
                let prefix = first.iteration.split('-').next().unwrap_or("?");
                format!("{}-{}", prefix, second.iteration)
            } else {
                format!("{}-{}", first.iteration, second.iteration)
            };

            let merged_approach = format!("{} | {}", first.approach, second.approach);
            let merged_approach = truncate_with_ellipsis(&merged_approach, 100);

            let merged_result = format!("{} | {}", first.result, second.result);
            let merged_result = truncate_with_ellipsis(&merged_result, 100);

            let mut merged_files = first.files_touched.clone();
            for f in &second.files_touched {
                if !merged_files.contains(f) {
                    merged_files.push(f.clone());
                }
            }

            first.iteration = merged_label;
            first.approach = merged_approach;
            first.result = merged_result;
            first.files_touched = merged_files;
            first.confidence_delta += second.confidence_delta;
        }
    }

    /// Format as compact history for injection into the worker agent prompt.
    fn to_context_string(&self) -> String {
        if self.entries.is_empty() {
            return String::new();
        }

        let mut ctx = String::from("## Previous Attempts\n");
        for entry in &self.entries {
            ctx.push_str(&format!(
                "- Iter {}: {} → {} (confidence: {:+.1})\n",
                entry.iteration, entry.approach, entry.result, entry.confidence_delta
            ));
            if !entry.files_touched.is_empty() {
                ctx.push_str(&format!("  Files: {}\n", entry.files_touched.join(", ")));
            }
        }
        ctx
    }

    /// Serialize entries to JSON for database persistence.
    fn to_json(&self) -> String {
        serde_json::to_string(&self.entries).unwrap_or_else(|_| "[]".to_string())
    }

    /// All distinct file paths touched across iterations so far.
    ///
    /// Used to drive path/glob scoping of project rule-file contexts (Track C):
    /// a subdirectory-scoped rule attaches once the worker touches a file
    /// matching its glob.
    fn all_touched_paths(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for entry in &self.entries {
            for f in &entry.files_touched {
                if seen.insert(f.clone()) {
                    out.push(f.clone());
                }
            }
        }
        out
    }
}

/// Extract an IterationSummary from a worker's output and the verification verdict.
fn extract_iteration_summary(
    iteration: u32,
    worker_summary: Option<&str>,
    verdict: &crate::agentic_verification::VerificationVerdict,
    prev_confidence: f64,
) -> IterationSummary {
    // Extract approach: first two lines of worker summary, truncated to 100 chars
    let approach = match worker_summary {
        Some(s) => {
            let condensed: String = s.lines().take(2).collect::<Vec<_>>().join(" ");
            truncate_with_ellipsis(&condensed, 100)
        }
        None => "(no worker ran)".to_string(),
    };

    // Extract result from verdict
    let obs_truncated = truncate_with_ellipsis(&verdict.observations, 80);
    let result = format!("{}: {}", verdict.status, obs_truncated);

    // Extract file paths from worker output. The verification loop passes
    // `cwd=""` so behavior matches the original private helper that lived
    // here before promotion to `crate::util::path_extraction`.
    let files_touched = worker_summary
        .map(|s| crate::util::path_extraction::extract_candidate_paths(Some(s), ""))
        .unwrap_or_default();

    IterationSummary {
        iteration: iteration.to_string(),
        approach,
        result,
        files_touched,
        confidence_delta: verdict.confidence - prev_confidence,
    }
}

/// Build the project-context section for the agentic loop's pre-LLM prompt
/// assembly (Track C2).
///
/// Reuses the SINGLE resolution model from `context::resolution`:
/// `resolve_contexts_scoped` (auto-detect against the goal text + path/glob
/// scoping against the worker's touched paths) → `format_contexts_for_prompt`.
/// This is the same plumbing the unified-workflow and generator paths use; the
/// agentic loop previously injected NO project contexts at all.
///
/// `project_path`, when set, is passed straight through the resolution API so
/// rule-file ingestion (CLAUDE.md / AGENTS.md / .cursorrules / .mdc +
/// .qontinui/contexts) reads the task's actual workspace. It does NOT mutate
/// the process CWD — the path is threaded as an explicit argument, so
/// concurrent in-process resolutions can't race on a shared global directory.
/// When `None`, resolution falls back to the process CWD.
///
/// Returns `None` when no contexts resolve (no rule files / nothing matches),
/// so callers can cheaply skip injection.
fn build_project_context_section(
    goal: &str,
    touched_paths: &[String],
    project_path: Option<&str>,
) -> Option<String> {
    let resolved = crate::context::resolve_contexts_scoped(
        &[],  // no explicit IDs — agentic loop relies on auto-detect + always-attached rules
        true, // auto_detect against the goal text
        goal, // task_prompt
        &[],  // action_types — n/a for the agentic loop
        &[],  // recent_errors — verifier feeds these separately
        touched_paths,
        project_path, // scope rule-file ingestion to the task workspace, no chdir
    );

    crate::context::format_contexts_for_prompt(&resolved)
}

impl LoopController {
    // =========================================================================
    // Agentic Verification Loop — alternative architecture
    // =========================================================================

    /// Run the agentic verification loop: Verification Agent → Worker Agent → repeat.
    ///
    /// Unlike the traditional loop that uses pre-defined deterministic verification steps,
    /// this architecture uses a verification *agent* that reasons about whether the goal
    /// has been achieved, and a worker agent that takes actions based on the verifier's
    /// feedback.
    ///
    /// Returns a standard LoopResult for compatibility with the existing result pipeline.
    pub(crate) async fn run_agentic_verification_loop(
        &self,
        config: &mut LoopConfig,
        has_agentic_steps: bool,
        agentic_steps: &[ExecutionStepConfig],
        _all_step_results: &mut Vec<crate::step_executor::StepExecutionResult>,
        logger: &StepEventLogger,
    ) -> LoopResult {
        use crate::agentic_verification::*;

        let av_config = config
            .agentic_verification_config
            .clone()
            .unwrap_or_default();

        let goal = if av_config.goal.is_empty() {
            config.base_prompt.clone()
        } else {
            av_config.goal.clone()
        };

        // Stage's agentic_verification_config may specify its own cap;
        // otherwise fall through to the enclosing LoopConfig's cap.
        let max_iterations = av_config.max_iterations.unwrap_or(config.max_iterations);

        info!(
            "AGENTIC-VERIFICATION: Starting loop (max_iterations={}, confidence_threshold={}, consecutive_passes_required={})",
            max_iterations, av_config.confidence_threshold, av_config.required_consecutive_passes
        );

        let mut iteration_results: Vec<AgenticVerificationIterationResult> = Vec::new();
        let mut consecutive_passes: u32 = 0;
        let mut iteration: u32 = 0;
        let mut iteration_history = IterationHistory::new();
        let mut prev_confidence: f64 = 0.0;

        // ── World State Verifier state ─────────────────────────────────────
        // WSM compares pre/post screenshots to judge whether a worker action
        // actually achieved its intent. Gated by QONTINUI_WORLD_STATE_VERIFIER.
        let wsv_mode = parse_mode();
        let wsm: Option<WorldStateVerifier> = if wsv_mode.is_active() {
            info!(
                "AGENTIC-VERIFICATION: World State Verifier active (mode={:?})",
                wsv_mode
            );
            Some(WorldStateVerifier::from_env())
        } else {
            None
        };
        // Pre-worker screenshot from the previous iteration — fed as WSM's
        // "pre" image on the next iteration's verify phase.
        let mut prev_pre_screenshot: Option<String> = None;
        // Intent string describing what the worker attempted in the previous
        // iteration — fed to WSM so it can judge against the declared goal.
        let mut prev_worker_intent: String = goal.clone();
        // Consecutive-refusal tracker with retry cap + backoff.
        let mut refusal_tracker = RefusalRetryTracker::default();

        // Brain/Actor orchestrator (opt-in: enabled via agentic_verification_config)
        let brain_actor_config = BrainActorConfig {
            enabled: av_config.brain_actor_enabled.unwrap_or(false),
            ..Default::default()
        };
        let mut brain_actor = BrainActorOrchestrator::new(brain_actor_config);

        // Save original model/provider overrides so we can restore after each iteration
        let original_model_override = config.model_override.clone();
        let original_provider_override = config.provider_override.clone();

        // ── Track C3: speculative MCP / link pre-hydration ─────────────────
        // Before the first agentic turn, best-effort pre-fetch available MCP
        // tools + any URLs/issue-refs in the goal. Strictly never-blocking:
        // bounded + error-swallowing inside `prehydrate`. The cached summary
        // (timestamp-labeled) is injected ONLY into the first iteration's
        // prompts so the model is primed without paying a tool round-trip.
        let prehydration_summary = crate::unified_workflow_executor::prehydration::prehydrate(
            &self.app_state,
            &config.execution_id,
            &goal,
        )
        .await;

        loop {
            iteration += 1;

            // Check stop signal
            if self.is_task_stopped(&config.execution_id) {
                info!(
                    "AGENTIC-VERIFICATION: Stopped by user at iteration {}",
                    iteration
                );
                return self
                    .finish_agentic_verification(
                        config,
                        &iteration_history,
                        LoopExit::Early(EndedEarly::UserStop),
                        iteration,
                        iteration_results,
                    )
                    .await;
            }

            // Check max iterations
            if iteration > max_iterations {
                info!(
                    "AGENTIC-VERIFICATION: Max iterations ({}) reached",
                    max_iterations
                );
                return self
                    .finish_agentic_verification(
                        config,
                        &iteration_history,
                        LoopExit::MaxIterations,
                        iteration - 1,
                        iteration_results,
                    )
                    .await;
            }

            // Update routing context
            config.set_routing_context(iteration, 0);

            // Record activity
            self.record_activity(
                &config.execution_id,
                &format!("agentic_verification_iteration_{}", iteration),
            );

            // ── STEP 1: Verification Agent ──────────────────────────────
            // The verification agent assesses the current state against the goal.
            // On the first iteration (if verify_first is false), we skip directly
            // to the worker agent.

            let should_verify = iteration > 1 || av_config.verify_first;

            // ── STEP 1a: World State Verifier (VLM judge) ───────────────
            // When enabled and we have a prior-iteration pre-screenshot, call
            // the WSM to judge whether the previous worker action achieved its
            // intent. In Enabled mode, a successful WSM verdict skips the text
            // verifier agent below. In Shadow mode, both run and disagreements
            // are logged for calibration.
            // Hoisted so the iter_result builder below can attach the
            // pre/post pair to the canvas panel when show_screenshot_evidence
            // is on. Captured once per iteration; both are `None` when WSM
            // didn't run this round.
            let mut wsm_pre_for_panel: Option<String> = None;
            let mut wsm_post_for_panel: Option<String> = None;
            let wsm_verdict: Option<(VerificationVerdict, u64)> = if should_verify
                && wsm.is_some()
                && prev_pre_screenshot.is_some()
            {
                let wsm_start = std::time::Instant::now();
                let post_screenshot = self.try_capture_raw_screenshot().await;
                match (post_screenshot, prev_pre_screenshot.as_ref()) {
                    (Some(post), Some(pre)) => {
                        // Stash the pair for the canvas panel builder.
                        wsm_pre_for_panel = Some(pre.clone());
                        wsm_post_for_panel = Some(post.clone());
                        // `terminal_context: None` for now — when an action
                        // targets a terminal/TUI, future code can populate
                        // this from the relevant `Grid::text_snapshot()`
                        // PRE/POST pair to give the WSM judge an authoritative
                        // text view that screenshots can't deliver. See
                        // `verification::TerminalContext`.
                        let result = wsm
                            .as_ref()
                            .unwrap()
                            .verify(pre, &post, &prev_worker_intent, Some(&goal), None)
                            .await;
                        let dur = wsm_start.elapsed().as_millis() as u64;
                        match result {
                            Ok(v) => {
                                info!(
                                    "WSM: status={} confidence={:.2} ({}ms)",
                                    v.status, v.confidence, dur
                                );
                                Some((v, dur))
                            }
                            Err(e) => {
                                warn!("WSM: verify failed ({}); falling back to text verifier", e);
                                None
                            }
                        }
                    }
                    _ => {
                        debug!("WSM: skipping — no POST screenshot available");
                        None
                    }
                }
            } else {
                None
            };

            // In Enabled mode with a valid WSM verdict, skip the text verifier
            // agent entirely. In Shadow mode, always run the text verifier
            // regardless of whether WSM returned something.
            let skip_text_verifier = wsv_mode == WsvMode::Enabled && wsm_verdict.is_some();

            let text_verdict: Option<(VerificationVerdict, u64)> = if should_verify
                && !skip_text_verifier
            {
                info!(
                    "AGENTIC-VERIFICATION: Running verification agent (iteration {})",
                    iteration
                );

                let verifier_start = std::time::Instant::now();

                let verifier_system = AgenticVerificationPrompts::verifier_system_prompt(
                    &goal,
                    av_config.verifier.system_preamble.as_deref(),
                );

                // Build context for the verifier: include previous iteration results
                let mut verifier_context = verifier_system;

                // Track C2: inject resolved project contexts (rule files +
                // .qontinui/contexts), path/glob-scoped to the touched paths.
                if let Some(section) = build_project_context_section(
                    &goal,
                    &iteration_history.all_touched_paths(),
                    config.project_path.as_deref(),
                ) {
                    verifier_context.push_str("\n\n");
                    verifier_context.push_str(&section);
                }

                // Track C3: prime the FIRST verifier turn with pre-hydrated data.
                if iteration == 1 {
                    if let Some(ref summary) = prehydration_summary {
                        verifier_context.push_str("\n\n");
                        verifier_context.push_str(summary);
                    }
                }

                if let Some(last_result) = iteration_results.last() {
                    verifier_context.push_str(&format!(
                        "\n\n## Previous Iteration ({}) Summary\nWorker action: {}\n",
                        last_result.iteration,
                        last_result.worker_summary.as_deref().unwrap_or("(none)"),
                    ));
                }

                // Include compressed iteration history for verifier awareness
                let history_ctx = iteration_history.to_context_string();
                if !history_ctx.is_empty() {
                    verifier_context.push_str(&format!("\n\n{}", history_ctx));
                }

                // Fetch live UI Bridge data for the verifier
                let ui_context = fetch_verifier_ui_context(
                    av_config.verifier.use_screenshots,
                    av_config.verifier.include_console_errors,
                    av_config.verifier.include_app_health,
                )
                .await;
                if !ui_context.is_empty() {
                    verifier_context.push_str(&ui_context.text);
                }

                // Apply verifier model/provider overrides
                config.model_override = av_config
                    .verifier
                    .model
                    .clone()
                    .or_else(|| original_model_override.clone());
                config.provider_override = av_config
                    .verifier
                    .provider
                    .clone()
                    .or_else(|| original_provider_override.clone());

                // Run verifier through the agentic executor with a verification prompt
                let verifier_prompt = ExecutionStepConfig {
                    step_type: "prompt".to_string(),
                    name: Some(format!("Verification Agent (iteration {})", iteration)),
                    prompt_content: Some(verifier_context),
                    ..ExecutionStepConfig::default()
                };

                let (outcome, _injected) = self
                    .agentic_executor
                    .run_agentic_keyed(
                        // Its own workflow_ai_sessions key: never resume the
                        // worker's CLI session as the verifier (or vice versa).
                        super::phases::agentic::session_phase_for(
                            super::phases::agentic::AgenticRole::Verifier,
                        ),
                        config,
                        iteration,
                        "", // No failure context — the verifier generates its own
                        true,
                        &[verifier_prompt],
                        logger,
                    )
                    .await;

                let verifier_duration = verifier_start.elapsed().as_millis() as u64;

                // Parse the verdict from the AI output
                let verdict = match verifier_verdict(&outcome) {
                    Ok(verdict) => verdict,
                    Err(reason) => {
                        // Nothing was verified this iteration, so it adds no result.
                        warn!(
                            "AGENTIC-VERIFICATION: Verifier stopped for cost: {}",
                            reason
                        );
                        if let Err(e) = self
                            .app_state
                            .pg_db
                            .append_task_output_ex(
                                &config.execution_id,
                                &format!(
                                    "\n--- Verification Agent (iteration {}) ---\nStopped for cost: {}\n",
                                    iteration, reason
                                ),
                                false,
                                false,
                            )
                            .await
                        {
                            warn!("PG append_task_output_ex failed: {}", e);
                        }
                        let ended = EndedEarly::at_cost_stop(reason, || {
                            self.is_task_stopped(&config.execution_id)
                        });
                        return self
                            .finish_agentic_verification(
                                config,
                                &iteration_history,
                                LoopExit::Early(ended),
                                iteration,
                                iteration_results,
                            )
                            .await;
                    }
                };

                info!(
                    "AGENTIC-VERIFICATION: Verdict: status={}, confidence={:.0}%, issues={}  ({}ms)",
                    verdict.status,
                    verdict.confidence * 100.0,
                    verdict.issues.len(),
                    verifier_duration,
                );

                // Emit verdict to task output
                let verifier_output = format!(
                    "\n--- Verification Agent (iteration {}) ---\nStatus: {}\nConfidence: {:.0}%\nObservations: {}\n",
                    iteration,
                    verdict.status,
                    verdict.confidence * 100.0,
                    verdict.observations,
                );
                if let Err(e) = self
                    .app_state
                    .pg_db
                    .append_task_output_ex(&config.execution_id, &verifier_output, false, false)
                    .await
                {
                    warn!("PG append_task_output_ex failed: {}", e);
                }

                Some((verdict, verifier_duration))
            } else {
                None
            };

            // ── Merge WSM and text verdicts based on mode ────────────────
            // Shadow mode: log disagreements between WSM and text verifier,
            // and persist them to PG so the calibration UI can aggregate.
            if wsv_mode == WsvMode::Shadow {
                if let (Some((ref wv, _)), Some((ref tv, _))) =
                    (wsm_verdict.as_ref(), text_verdict.as_ref())
                {
                    if wv.status != tv.status {
                        info!(
                            "WSM-SHADOW-DISAGREE: text={} wsm={} intent=\"{}\" wsm_obs=\"{}\"",
                            tv.status,
                            wv.status,
                            prev_worker_intent.chars().take(80).collect::<String>(),
                            wv.observations.chars().take(120).collect::<String>(),
                        );
                        // Fire-and-forget PG insert. Never block the loop
                        // on a telemetry write — log and continue on error.
                        let insert =
                            crate::database::pg::wsv_disagreements::WsvDisagreementInsert {
                                task_run_id: &config.execution_id,
                                iteration: iteration as i32,
                                text_status: &tv.status.to_string(),
                                wsm_status: &wv.status.to_string(),
                                text_confidence: tv.confidence,
                                wsm_confidence: wv.confidence,
                                intent: &prev_worker_intent,
                                wsm_observations: &wv.observations,
                            };
                        if self
                            .app_state
                            .pg_db
                            .insert_wsv_disagreement(insert)
                            .await
                            .is_none()
                        {
                            warn!("WSM-SHADOW-DISAGREE: PG insert failed (telemetry dropped)");
                        }
                    } else {
                        debug!(
                            "WSM-SHADOW-AGREE: status={} (text_conf={:.2} wsm_conf={:.2})",
                            tv.status, tv.confidence, wv.confidence
                        );
                    }
                }
            }

            // Enabled mode: WSM verdict wins when present; otherwise fall
            // through to the text verifier (fallback path).
            // Shadow / Disabled modes: always use the text verdict.
            let mut verdict: Option<(VerificationVerdict, u64)> = match wsv_mode {
                WsvMode::Enabled => wsm_verdict.clone().or_else(|| text_verdict.clone()),
                WsvMode::Shadow | WsvMode::Disabled => text_verdict.clone(),
            };

            // ── Refused-verdict retry policy ─────────────────────────────
            // A Refused verdict means the WSM judged the previous worker
            // action as a no-op on the intended target. Retry with backoff;
            // escalate to Fail if the cap is hit (guards against infinite
            // no-op loops).
            if let Some((ref v, _)) = verdict {
                if v.status == VerificationStatus::Refused {
                    match refusal_tracker.record_refusal() {
                        RetryDecision::Retry { wait_ms } => {
                            info!(
                                "WSM-REFUSED: retry #{} (backoff {}ms) — worker will be reprompted to try a different candidate",
                                refusal_tracker.consecutive(),
                                wait_ms,
                            );
                            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                            // Verdict stays Refused — worker_context_from_verdict
                            // will surface the "try a different candidate"
                            // suggestion from verdict.issues to the worker.
                        }
                        RetryDecision::EscalateToFail => {
                            warn!(
                                "WSM-REFUSED: refusal cap reached ({} consecutive), escalating to Fail",
                                refusal_tracker.cap()
                            );
                            if let Some((ref mut vm, _)) = verdict {
                                vm.status = VerificationStatus::Fail;
                                vm.observations = format!(
                                    "World State Verifier refused {} consecutive actions as no-ops. Escalated to Fail so the worker can try a wholly different approach.",
                                    refusal_tracker.cap()
                                );
                            }
                        }
                    }
                } else {
                    refusal_tracker.record_non_refusal();
                }
            }

            // ── STEP 2: Check if goal achieved ──────────────────────────
            if let Some((ref v, _)) = verdict {
                if v.status == VerificationStatus::Pass
                    && v.confidence >= av_config.confidence_threshold
                {
                    consecutive_passes += 1;
                    if consecutive_passes >= av_config.required_consecutive_passes {
                        info!(
                            "AGENTIC-VERIFICATION: Goal achieved after {} iterations ({} consecutive passes)",
                            iteration, consecutive_passes
                        );
                        iteration_results.push(AgenticVerificationIterationResult {
                            iteration,
                            verdict: v.clone(),
                            worker_ran: false,
                            worker_summary: None,
                            verifier_duration_ms: verdict.as_ref().map(|(_, d)| *d).unwrap_or(0),
                            worker_duration_ms: 0,
                            pre_screenshot_thumb_b64: None,
                            post_screenshot_thumb_b64: None,
                        });
                        // Canvas: emit iteration panel and exit summary
                        {
                            let verifier_ms = verdict.as_ref().map(|(_, d)| *d).unwrap_or(0);
                            self.canvas_manager
                                .lock()
                                .await
                                .on_agentic_verification_iteration(
                                    iteration,
                                    v,
                                    None,
                                    verifier_ms,
                                    0,
                                    None,
                                    None,
                                )
                                .await;
                        }
                        return self
                            .finish_agentic_verification(
                                config,
                                &iteration_history,
                                LoopExit::GoalAchieved,
                                iteration,
                                iteration_results,
                            )
                            .await;
                    }
                } else {
                    consecutive_passes = 0;
                }

                // Check unreachable
                if v.status == VerificationStatus::Unreachable || v.unreachable {
                    info!(
                        "AGENTIC-VERIFICATION: Goal deemed unreachable: {}",
                        v.unreachable_reason
                            .as_deref()
                            .unwrap_or("(no reason given)")
                    );
                    // Canvas: emit iteration panel for unreachable verdict
                    {
                        let verifier_ms = verdict.as_ref().map(|(_, d)| *d).unwrap_or(0);
                        self.canvas_manager
                            .lock()
                            .await
                            .on_agentic_verification_iteration(
                                iteration,
                                v,
                                None,
                                verifier_ms,
                                0,
                                None,
                                None,
                            )
                            .await;
                    }
                    iteration_results.push(AgenticVerificationIterationResult {
                        iteration,
                        verdict: v.clone(),
                        worker_ran: false,
                        worker_summary: None,
                        verifier_duration_ms: verdict.as_ref().map(|(_, d)| *d).unwrap_or(0),
                        worker_duration_ms: 0,
                        pre_screenshot_thumb_b64: None,
                        post_screenshot_thumb_b64: None,
                    });
                    return self
                        .finish_agentic_verification(
                            config,
                            &iteration_history,
                            LoopExit::Unreachable,
                            iteration,
                            iteration_results,
                        )
                        .await;
                }
            }

            // ── STEP 3: Worker Agent ────────────────────────────────────
            // The worker agent receives the verifier's feedback and takes action.

            info!(
                "AGENTIC-VERIFICATION: Running worker agent (iteration {})",
                iteration
            );

            let worker_start = std::time::Instant::now();

            // Apply worker model/provider overrides
            config.model_override = av_config
                .worker
                .model
                .clone()
                .or_else(|| original_model_override.clone());
            config.provider_override = av_config
                .worker
                .provider
                .clone()
                .or_else(|| original_provider_override.clone());

            // Build worker context from the verification verdict
            let mut worker_failure_context = if let Some((ref v, _)) = verdict {
                AgenticVerificationPrompts::worker_context_from_verdict(
                    &goal,
                    v,
                    iteration,
                    max_iterations,
                )
            } else {
                // First iteration without verify_first — just provide the goal
                format!(
                    "## Goal\n{}\n\nThis is the first iteration. Assess the current state and take action toward the goal.\n",
                    goal
                )
            };

            // Track C2: inject resolved project contexts (rule files +
            // .qontinui/contexts) into the WORKER prompt too, path/glob-scoped
            // to whatever files have been touched so far this run.
            if let Some(section) = build_project_context_section(
                &goal,
                &iteration_history.all_touched_paths(),
                config.project_path.as_deref(),
            ) {
                worker_failure_context.push_str("\n\n");
                worker_failure_context.push_str(&section);
            }

            // Track C3: prime the FIRST worker turn with pre-hydrated data.
            if iteration == 1 {
                if let Some(ref summary) = prehydration_summary {
                    worker_failure_context.push_str("\n\n");
                    worker_failure_context.push_str(summary);
                }
            }

            // Inject compressed iteration history so the worker knows what was already tried
            let history_context = iteration_history.to_context_string();
            if !history_context.is_empty() {
                worker_failure_context.push_str(&format!(
                    "\n\n{}\nIMPORTANT: Do NOT repeat approaches that already failed (see Previous Attempts above).\n",
                    history_context
                ));
            }

            // ── Brain/Actor enrichment (when enabled) ──
            // If Brain/Actor mode is active, invoke the Brain for visual analysis
            // and inject its action plan into the worker context.
            if brain_actor.is_enabled() {
                brain_actor.start_iteration();

                if brain_actor.should_invoke_brain(iteration) {
                    // Fetch UI context with elements for the Brain
                    let brain_ui = fetch_verifier_ui_context(true, true, true).await;

                    if !brain_ui.elements.is_empty() {
                        // Build element index text
                        let element_index: String = brain_ui
                            .elements
                            .iter()
                            .map(|e| {
                                format!(
                                    "[{}] \"{}\" {} at ({:.3}, {:.3})",
                                    e.index,
                                    e.label,
                                    e.element_type,
                                    e.normalized_rect.x,
                                    e.normalized_rect.y,
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n");

                        // Try to capture and annotate a screenshot for multimodal Brain call
                        let brain_screenshot = self
                            .try_capture_annotated_screenshot(&brain_ui.elements)
                            .await;

                        // Build Brain prompt
                        let brain_system = format!(
                            "You are a Visual Analysis Brain agent. Analyze the current screen state \
                             and produce an action plan.\n\n\
                             ## Goal\n{}\n\n\
                             ## Element Index\n{}\n\n\
                             ## Current UI State\n{}\n\n\
                             {}\n\n\
                             Respond with JSON:\n\
                             ```json\n{{\n\
                               \"screen_analysis\": \"what you observe on screen\",\n\
                               \"suggested_plan\": [\"step 1\", \"step 2\", ...],\n\
                               \"context_notes\": \"any observations for the Actor\"\n\
                             }}\n```",
                            goal,
                            element_index,
                            brain_ui.text,
                            brain_actor.records_context(),
                        );

                        // Send to Brain model — multimodal if screenshot available, text-only otherwise
                        let brain_response = if let Some(ref screenshot_b64) = brain_screenshot {
                            let prompt = crate::ai_provider::MultimodalPrompt::with_screenshot(
                                &brain_system,
                                screenshot_b64,
                            );
                            crate::ai_provider::run_prompt_with_routing_multimodal(
                                &prompt,
                                &crate::ai_router::TaskContext::from_prompt(&brain_system),
                                self.doctor_handle.as_ref(),
                            )
                        } else {
                            crate::ai_provider::run_prompt_with_routing(
                                &brain_system,
                                &crate::ai_router::TaskContext::from_prompt(&brain_system),
                                self.doctor_handle.as_ref(),
                            )
                        };

                        // Parse Brain response into BrainOutput
                        let brain_output = if brain_response.success {
                            Self::parse_brain_response(
                                &brain_response.output,
                                &element_index,
                                &brain_ui.text,
                                iteration,
                                &brain_actor,
                            )
                        } else {
                            // Fallback: use raw UI context as analysis
                            warn!(
                                "AGENTIC-VERIFICATION: Brain LLM call failed ({}), using UI context fallback",
                                brain_response.error.as_deref().unwrap_or("unknown")
                            );
                            BrainOutput {
                                screen_analysis: brain_ui.text.clone(),
                                element_index: element_index.clone(),
                                suggested_plan: vec![],
                                context_notes: brain_actor.records_context(),
                                iteration_produced: iteration,
                            }
                        };

                        brain_actor.set_brain_output(brain_output);

                        debug!(
                            "AGENTIC-VERIFICATION: Brain analyzed {} elements for iteration {} (multimodal: {})",
                            brain_ui.elements.len(),
                            iteration,
                            brain_screenshot.is_some(),
                        );
                    }
                }

                // Inject Brain context into worker prompt if available
                if let Some(actor_prompt) = brain_actor.build_actor_prompt(&goal) {
                    worker_failure_context.push_str(&format!(
                        "\n\n## Visual Analysis (Brain Agent)\n{}",
                        actor_prompt
                    ));
                }
            }

            // ── Stash pre-worker screenshot for next iteration's WSM ─────
            // WSM needs a "before" image to compare against the "after" it
            // captures on the next verify phase. Skip when WSM is inactive
            // so we don't pay UI-Bridge cost for nothing.
            if wsm.is_some() {
                prev_pre_screenshot = self.try_capture_raw_screenshot().await;
                // Derive intent from the verdict's next_priority when
                // available, else fall back to the overall goal. This is
                // what WSM will be asked to judge against.
                prev_worker_intent = verdict
                    .as_ref()
                    .and_then(|(v, _)| v.next_priority.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| goal.clone());
            }

            let (worker_outcome, _injected_steps) = self
                .agentic_executor
                .run_agentic(
                    config,
                    iteration,
                    &worker_failure_context,
                    has_agentic_steps,
                    agentic_steps,
                    logger,
                )
                .await;

            let worker_duration = worker_start.elapsed().as_millis() as u64;

            let worker_summary = match &worker_outcome {
                AgenticOutcome::Success { output, .. } => {
                    // Extract first 500 chars as summary (char-safe for UTF-8)
                    Some(truncate_with_ellipsis(output, 500))
                }
                AgenticOutcome::Failed { output, error, .. } => {
                    let output_preview: String = output.chars().take(200).collect();
                    Some(format!("Failed: {} (output: {}...)", error, output_preview))
                }
                AgenticOutcome::Error { error } => Some(format!("Error: {}", error)),
                AgenticOutcome::BudgetExceeded { reason, .. } => {
                    Some(format!("Budget exceeded: {}", reason))
                }
                AgenticOutcome::Skipped => None,
            };

            info!(
                "AGENTIC-VERIFICATION: Worker completed in {}ms",
                worker_duration
            );

            // ── Brain/Actor signal processing ──
            // If Brain/Actor is enabled, process any RequestContext or RecordStore
            // signals from the worker output for the next iteration.
            if brain_actor.is_enabled() {
                if let Some(ref summary) = worker_summary {
                    let parsed =
                        crate::orchestrator::structured_output::parse_worker_output(summary);
                    let output = parsed.get_output(iteration);
                    brain_actor.process_signals(&output.signals);
                }

                // Adapt Brain cache TTL based on observed cache efficiency.
                // Use a conservative heuristic: after the first iteration the cache
                // is being reused, so approximate a hit rate based on iteration depth.
                let cache_hit_rate = if iteration > 1 { 0.7 } else { 0.0 };
                brain_actor.adapt_cache_ttl(cache_hit_rate);
            }

            // ── Record iteration result ─────────────────────────────────
            // Build visual-evidence thumbnails only when WSM ran for this
            // iteration AND the user has the show_screenshot_evidence toggle on.
            // Downsampling degrades gracefully to the original string on
            // any error, so we can always unwrap into the optional fields.
            let embed_evidence =
                wsm_verdict.is_some() && crate::verification::mode::show_screenshot_evidence();
            let (pre_thumb, post_thumb) = if embed_evidence {
                use crate::unified_workflow_executor::canvas_panels::screenshot_embed::{
                    downsample_screenshot_for_embed, THUMBNAIL_TARGET_WIDTH,
                };
                // `.and_then`: downsample returns None on failure, and we
                // propagate that so the panel skips the embed entirely
                // rather than ballooning the payload with the full-size
                // original.
                let pre = wsm_pre_for_panel
                    .as_deref()
                    .and_then(|s| downsample_screenshot_for_embed(s, THUMBNAIL_TARGET_WIDTH));
                let post = wsm_post_for_panel
                    .as_deref()
                    .and_then(|s| downsample_screenshot_for_embed(s, THUMBNAIL_TARGET_WIDTH));
                (pre, post)
            } else {
                (None, None)
            };

            let iter_result = AgenticVerificationIterationResult {
                iteration,
                verdict: verdict
                    .as_ref()
                    .map(|(v, _)| v.clone())
                    .unwrap_or(VerificationVerdict {
                        status: VerificationStatus::Partial,
                        confidence: 0.0,
                        observations: "No verification performed (first iteration)".to_string(),
                        next_priority: None,
                        issues: vec![],
                        unreachable: false,
                        unreachable_reason: None,
                    }),
                worker_ran: true,
                worker_summary,
                verifier_duration_ms: verdict.as_ref().map(|(_, d)| *d).unwrap_or(0),
                worker_duration_ms: worker_duration,
                pre_screenshot_thumb_b64: pre_thumb,
                post_screenshot_thumb_b64: post_thumb,
            };
            // Build compressed iteration summary for cross-iteration context
            {
                let summary = extract_iteration_summary(
                    iteration,
                    iter_result.worker_summary.as_deref(),
                    &iter_result.verdict,
                    prev_confidence,
                );
                prev_confidence = iter_result.verdict.confidence;
                iteration_history.add(summary);
            }
            iteration_results.push(iter_result);

            // Canvas: emit iteration panel and update tracker
            {
                let last = iteration_results.last().expect("just pushed");
                let mut cm = self.canvas_manager.lock().await;
                cm.on_agentic_verification_iteration(
                    iteration,
                    &last.verdict,
                    last.worker_summary.as_deref(),
                    last.verifier_duration_ms,
                    last.worker_duration_ms,
                    last.pre_screenshot_thumb_b64.as_deref(),
                    last.post_screenshot_thumb_b64.as_deref(),
                )
                .await;
                cm.on_agentic_verification_tracker(&iteration_results).await;
            }

            // Restore original model/provider overrides for next iteration
            config.model_override = original_model_override.clone();
            config.provider_override = original_provider_override.clone();

            // Increment session count in DB
            if let Err(e) = self
                .app_state
                .pg_db
                .append_task_output_ex(&config.execution_id, "", true, false)
                .await
            {
                warn!("PG append_task_output_ex (session increment) failed: {}", e);
            }

            // A worker over the cost cap ends the loop: its iteration is
            // recorded above, and no further session starts.
            if let ControlFlow::Break(ended) = after_paid_session(&worker_outcome, || {
                self.is_task_stopped(&config.execution_id)
            }) {
                warn!("AGENTIC-VERIFICATION: Worker ended the loop: {:?}", ended);
                return self
                    .finish_agentic_verification(
                        config,
                        &iteration_history,
                        LoopExit::Early(ended),
                        iteration,
                        iteration_results,
                    )
                    .await;
            }
        }
    }

    /// Leave the loop: build its result, announce it, save the iteration
    /// history and convert. Every exit comes through here.
    async fn finish_agentic_verification(
        &self,
        config: &LoopConfig,
        iteration_history: &IterationHistory,
        exit: LoopExit,
        iterations_run: u32,
        iteration_results: Vec<AgenticVerificationIterationResult>,
    ) -> LoopResult {
        let totals = query_total_tokens(&self.app_state.pg_db, &config.execution_id);
        let result = exit_result(exit, iterations_run, iteration_results, totals);
        self.canvas_manager
            .lock()
            .await
            .on_agentic_verification_exit(&result)
            .await;
        self.persist_iteration_history(&config.execution_id, iteration_history);
        result.to_loop_result()
    }

    /// Try to capture a raw (un-annotated) screenshot from UI Bridge.
    ///
    /// Used by the World State Verifier, which needs to compare raw pre/post
    /// visual state without annotation overlays that would confuse the VLM judge.
    /// Returns base64-encoded PNG bytes (no `data:` prefix), or None on failure.
    async fn try_capture_raw_screenshot(&self) -> Option<String> {
        let port = crate::mcp::types::get_mcp_api_port();
        let url = format!("http://127.0.0.1:{}/ui-bridge/sdk/control/screenshot", port);

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .ok()?;

        let resp = client.get(&url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }

        let body: serde_json::Value = resp.json().await.ok()?;
        body.get("data")
            .and_then(|d| d.get("screenshot"))
            .or_else(|| body.get("screenshot"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }

    /// Try to capture a screenshot and annotate it with element markers.
    ///
    /// Returns the annotated screenshot as base64, or None if capture/annotation fails.
    /// Uses the annotation engine to draw numbered boxes on detected elements.
    async fn try_capture_annotated_screenshot(
        &self,
        elements: &[crate::vision::annotator::AnnotatedElement],
    ) -> Option<String> {
        if elements.is_empty() {
            return None;
        }

        // Try to get a screenshot from the UI Bridge
        let port = crate::mcp::types::get_mcp_api_port();
        let url = format!("http://127.0.0.1:{}/ui-bridge/sdk/control/screenshot", port);

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .ok()?;

        let resp = client.get(&url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }

        let body: serde_json::Value = resp.json().await.ok()?;
        let screenshot_b64 = body
            .get("data")
            .and_then(|d| d.get("screenshot"))
            .or_else(|| body.get("screenshot"))
            .and_then(|v| v.as_str())?;

        // Annotate the screenshot
        let max_width = 1024_u32; // Default resize for token efficiency

        match crate::vision::annotator::annotate_screenshot(screenshot_b64, elements, max_width) {
            Ok(result) => {
                debug!(
                    "Annotated screenshot with {} elements (base64: {} bytes)",
                    result.element_count,
                    result.annotated_base64.len()
                );
                Some(result.annotated_base64)
            }
            Err(e) => {
                debug!("Screenshot annotation failed: {}", e);
                None
            }
        }
    }

    /// Parse the Brain LLM response into a BrainOutput struct.
    ///
    /// Tries to extract JSON from the response, falls back to using the raw
    /// response as screen_analysis.
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn parse_brain_response(
        output: &str,
        element_index: &str,
        ui_text: &str,
        iteration: u32,
        brain_actor: &BrainActorOrchestrator,
    ) -> BrainOutput {
        // Try to extract JSON block from the response
        if let Some(json_start) = output.find('{') {
            if let Some(json_end) = output.rfind('}') {
                let json_str = &output[json_start..=json_end];
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(json_str) {
                    let screen_analysis = parsed
                        .get("screen_analysis")
                        .and_then(|v| v.as_str())
                        .unwrap_or(ui_text)
                        .to_string();

                    let suggested_plan = parsed
                        .get("suggested_plan")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                .collect()
                        })
                        .unwrap_or_default();

                    let context_notes = parsed
                        .get("context_notes")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();

                    return BrainOutput {
                        screen_analysis,
                        element_index: element_index.to_string(),
                        suggested_plan,
                        context_notes,
                        iteration_produced: iteration,
                    };
                }
            }
        }

        // Fallback: use the raw output as screen analysis
        BrainOutput {
            screen_analysis: output.to_string(),
            element_index: element_index.to_string(),
            suggested_plan: vec![],
            context_notes: brain_actor.records_context(),
            iteration_produced: iteration,
        }
    }

    /// Persist iteration history to the database for post-analysis by the meta-optimizer.
    fn persist_iteration_history(&self, _execution_id: &str, _history: &IterationHistory) {
        // Iteration history persistence removed — all persistence now via PgDb.
    }
}

#[cfg(test)]
mod tests {
    use super::super::cost_stop::fixtures::{over_budget, succeeded};
    use super::*;

    // ── Cost stops ──────────────────────────────────────────────────

    fn recorded(iteration: u32) -> AgenticVerificationIterationResult {
        AgenticVerificationIterationResult {
            iteration,
            verdict: verifier_verdict(&AgenticOutcome::Skipped).expect("a verdict"),
            worker_ran: true,
            worker_summary: Some(format!("worker {iteration}")),
            verifier_duration_ms: 0,
            worker_duration_ms: 0,
            pre_screenshot_thumb_b64: None,
            post_screenshot_thumb_b64: None,
        }
    }

    #[test]
    fn a_verifier_over_budget_gives_a_reason_and_no_verdict() {
        assert_eq!(verifier_verdict(&over_budget()).unwrap_err(), "over budget");
    }

    #[test]
    fn the_other_verifier_outcomes_still_give_verdicts() {
        let error = verifier_verdict(&AgenticOutcome::Error {
            error: "no CLI".to_string(),
        })
        .expect("a verdict");
        assert_eq!(error.status, VerificationStatus::Fail);
        assert_eq!(error.observations, "Verification agent error: no CLI");
        assert_eq!(error.next_priority.as_deref(), Some("Retry verification"));
        assert_eq!(error.issues[0].description, "no CLI");

        let skipped = verifier_verdict(&AgenticOutcome::Skipped).expect("a verdict");
        assert_eq!(skipped.status, VerificationStatus::Fail);
        assert_eq!(skipped.observations, "Verification agent was skipped");

        let passed = verifier_verdict(&succeeded(
            r#"{"status": "pass", "confidence": 0.9, "observations": "ok", "issues": []}"#,
        ))
        .expect("a verdict");
        assert_eq!(passed.status, VerificationStatus::Pass);
    }

    /// A verifier that stops for cost at iteration 2 of 10 leaves iteration 1
    /// as the last recorded one.
    #[test]
    fn a_cost_stop_keeps_the_recorded_iterations() {
        let reason = verifier_verdict(&over_budget()).unwrap_err();
        let ended = EndedEarly::at_cost_stop(reason, || false);
        let result = exit_result(
            LoopExit::Early(ended),
            2,
            vec![recorded(1)],
            (Some(7), Some(0.5)),
        );
        assert_eq!(result.iterations_run, 2);
        assert_eq!(result.cost_stop_reason.as_deref(), Some("over budget"));
        assert_eq!(result.iteration_results.len(), 1);
        assert!(result.final_verdict.is_some());
        assert!(!result.max_iterations_reached);
        assert!(!result.goal_achieved && !result.unreachable && !result.was_stopped);
        assert_eq!(
            (result.total_tokens, result.total_cost_usd),
            (Some(7), Some(0.5))
        );
    }

    /// A worker that stops for cost ends the loop with its own iteration kept.
    #[test]
    fn a_worker_over_budget_leaves_with_its_iteration_recorded() {
        let ControlFlow::Break(ended) = after_paid_session(&over_budget(), || false) else {
            panic!("the loop went on");
        };
        let result = exit_result(
            LoopExit::Early(ended),
            2,
            vec![recorded(1), recorded(2)],
            (None, None),
        );
        assert_eq!(result.cost_stop_reason.as_deref(), Some("over budget"));
        assert_eq!(
            result.iteration_results[1].worker_summary.as_deref(),
            Some("worker 2")
        );
    }

    #[test]
    fn a_user_stop_beside_a_cost_stop_names_no_cost() {
        let ended = EndedEarly::at_cost_stop("over budget".to_string(), || true);
        let result = exit_result(LoopExit::Early(ended), 2, vec![recorded(1)], (None, None));
        assert!(result.was_stopped);
        assert_eq!(result.cost_stop_reason, None);
        assert!(result.final_verdict.is_none());
    }

    #[test]
    fn the_other_exits_set_only_their_own_flag() {
        for (exit, flags) in [
            (LoopExit::GoalAchieved, (true, false, false)),
            (LoopExit::Unreachable, (false, true, false)),
            (LoopExit::MaxIterations, (false, false, true)),
        ] {
            let result = exit_result(exit, 1, vec![recorded(1)], (None, None));
            assert_eq!(
                (
                    result.goal_achieved,
                    result.unreachable,
                    result.max_iterations_reached
                ),
                flags
            );
            assert!(!result.was_stopped);
            assert_eq!(result.cost_stop_reason, None);
            assert!(result.final_verdict.is_some());
        }
    }

    // ── truncate_with_ellipsis ──────────────────────────────────────

    #[test]
    fn test_truncate_short_string_unchanged() {
        assert_eq!(truncate_with_ellipsis("hello", 10), "hello");
    }

    #[test]
    fn test_truncate_exact_length_unchanged() {
        assert_eq!(truncate_with_ellipsis("hello", 5), "hello");
    }

    #[test]
    fn test_truncate_adds_ellipsis() {
        let result = truncate_with_ellipsis("hello world this is long", 10);
        assert!(result.ends_with("..."));
        assert!(result.chars().count() <= 10);
    }

    #[test]
    fn test_truncate_multibyte_utf8() {
        // Japanese text: each char is 3 bytes
        let s = "こんにちは世界テスト文字列";
        let result = truncate_with_ellipsis(s, 8);
        assert!(result.ends_with("..."));
        assert!(result.chars().count() <= 8);
        // Should not panic — the whole point of this test
    }

    #[test]
    fn test_truncate_empty_string() {
        assert_eq!(truncate_with_ellipsis("", 10), "");
    }

    #[test]
    fn test_truncate_max_zero() {
        // max_chars=0, saturating_sub(3) = 0, so we get just "..."
        let result = truncate_with_ellipsis("hello", 0);
        assert_eq!(result, "...");
    }

    // ── extract_file_paths ──────────────────────────────────────────
    // Promoted to `crate::util::path_extraction::extract_candidate_paths`;
    // tests moved alongside the helper. The verification-loop callsite
    // now invokes the shared helper with `cwd=""` to preserve original
    // behavior.

    // ── IterationHistory ────────────────────────────────────────────

    fn make_summary(iter: u32, approach: &str, result: &str) -> IterationSummary {
        IterationSummary {
            iteration: iter.to_string(),
            approach: approach.to_string(),
            result: result.to_string(),
            files_touched: vec!["src/main.rs".to_string()],
            confidence_delta: 0.1,
        }
    }

    #[test]
    fn test_history_empty_context_string() {
        let history = IterationHistory::new();
        assert!(history.to_context_string().is_empty());
    }

    #[test]
    fn test_history_single_entry() {
        let mut history = IterationHistory::new();
        history.add(make_summary(
            1,
            "Try button click",
            "Fail: button not found",
        ));
        let ctx = history.to_context_string();
        assert!(ctx.contains("## Previous Attempts"));
        assert!(ctx.contains("Iter 1"));
        assert!(ctx.contains("Try button click"));
        assert!(ctx.contains("Fail: button not found"));
        assert!(ctx.contains("src/main.rs"));
    }

    #[test]
    fn test_history_preserves_three_entries() {
        let mut history = IterationHistory::new();
        history.add(make_summary(1, "A", "R1"));
        history.add(make_summary(2, "B", "R2"));
        history.add(make_summary(3, "C", "R3"));
        // Should NOT compress — exactly 3 entries, and total_chars is well under 4000
        assert_eq!(history.entries.len(), 3);
    }

    #[test]
    fn test_history_compression_merges_oldest() {
        let mut history = IterationHistory::new();
        // Use a small budget to force compression
        history.max_total_chars = 200;
        history.add(make_summary(
            1,
            "Approach one with some detail",
            "Result one",
        ));
        history.add(make_summary(
            2,
            "Approach two with some detail",
            "Result two",
        ));
        history.add(make_summary(
            3,
            "Approach three with detail",
            "Result three",
        ));
        history.add(make_summary(4, "Approach four with detail", "Result four"));
        // With small budget, oldest entries should be merged
        assert!(history.entries.len() <= 4);
        // First entry should be a merged range
        if history.entries.len() < 4 {
            assert!(history.entries[0].iteration.contains('-'));
        }
    }

    #[test]
    fn test_history_never_fewer_than_three() {
        let mut history = IterationHistory::new();
        history.max_total_chars = 50; // Very small budget
        for i in 1..=10 {
            history.add(make_summary(
                i,
                &format!("Approach {}", i),
                &format!("Result {}", i),
            ));
        }
        assert!(history.entries.len() >= 3);
    }

    #[test]
    fn test_history_to_json_roundtrip() {
        let mut history = IterationHistory::new();
        history.add(make_summary(1, "Click button", "Pass: button visible"));
        let json = history.to_json();
        let parsed: Vec<IterationSummary> = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].iteration, "1");
        assert_eq!(parsed[0].approach, "Click button");
    }

    #[test]
    fn test_history_empty_json() {
        let history = IterationHistory::new();
        assert_eq!(history.to_json(), "[]");
    }

    #[test]
    fn test_history_confidence_delta_accumulates_on_merge() {
        let mut history = IterationHistory::new();
        history.max_total_chars = 150;
        let mut s1 = make_summary(1, "A", "R");
        s1.confidence_delta = 0.2;
        let mut s2 = make_summary(2, "B", "R");
        s2.confidence_delta = 0.3;
        history.add(s1);
        history.add(s2);
        history.add(make_summary(3, "C", "R"));
        history.add(make_summary(4, "D", "R"));
        // If 1 and 2 were merged, their confidence deltas should be summed
        if history.entries[0].iteration.contains('-') {
            assert!((history.entries[0].confidence_delta - 0.5).abs() < 0.01);
        }
    }

    // ── extract_iteration_summary ───────────────────────────────────

    #[test]
    fn test_extract_iteration_summary_basic() {
        use crate::agentic_verification::*;
        let verdict = VerificationVerdict {
            status: VerificationStatus::Fail,
            confidence: 0.3,
            observations: "Button not clickable".to_string(),
            next_priority: None,
            issues: vec![],
            unreachable: false,
            unreachable_reason: None,
        };
        let summary = extract_iteration_summary(
            1,
            Some("Clicked the submit button\nWaited for response"),
            &verdict,
            0.0,
        );
        assert_eq!(summary.iteration, "1");
        assert!(summary.approach.contains("Clicked the submit button"));
        assert!(summary.result.contains("fail"));
        assert!((summary.confidence_delta - 0.3).abs() < 0.01);
    }

    #[test]
    fn test_extract_iteration_summary_no_worker() {
        use crate::agentic_verification::*;
        let verdict = VerificationVerdict {
            status: VerificationStatus::Pass,
            confidence: 0.9,
            observations: "All checks passed".to_string(),
            next_priority: None,
            issues: vec![],
            unreachable: false,
            unreachable_reason: None,
        };
        let summary = extract_iteration_summary(5, None, &verdict, 0.7);
        assert_eq!(summary.approach, "(no worker ran)");
        assert!((summary.confidence_delta - 0.2).abs() < 0.01);
    }

    #[test]
    fn test_extract_iteration_summary_truncates_long_approach() {
        use crate::agentic_verification::*;
        let verdict = VerificationVerdict {
            status: VerificationStatus::Partial,
            confidence: 0.5,
            observations: "Partial progress".to_string(),
            next_priority: None,
            issues: vec![],
            unreachable: false,
            unreachable_reason: None,
        };
        let long_output = "x".repeat(500);
        let summary = extract_iteration_summary(1, Some(&long_output), &verdict, 0.0);
        assert!(summary.approach.chars().count() <= 100);
        assert!(summary.approach.ends_with("..."));
    }
}
