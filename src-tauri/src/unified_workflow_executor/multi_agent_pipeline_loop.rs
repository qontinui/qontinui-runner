//! Multi-Agent Pipeline Loop — DAG-structured workflow architecture.
//!
//! Specialized agents in a DAG-structured pipeline instead of a monolithic verify->fix loop.
//!
//! ## PipelineContext
//!
//! Structured inter-agent data that flows through all pipeline phases.
//! Each phase reads from previous phases' outputs and writes its own,
//! replacing the previous pattern of passing failure context as concatenated strings.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::ControlFlow;
use std::sync::Arc;

use tracing::{debug, info, info_span, warn};

use crate::agentic_verification::*;
use crate::orchestrator::contract_validator::ContractValidator;
use crate::orchestrator::contracts::{
    ImplementerOutput, LocatorOutput, SpecAnalystOutput, VerifierOutput,
};
use crate::step_executor::ExecutionStepConfig;
use crate::step_registry::StepEventLogger;

use super::cost_stop::{after_paid_session, EndedEarly, MayEndEarly, UntilEndedEarly};
use super::loop_controller::LoopController;
use super::task_state::read_task_run_blocking;
use super::types::{AgenticOutcome, LoopConfig, LoopResult};

/// Structured inter-agent context that accumulates outputs from each pipeline phase.
///
/// Instead of passing failure context as concatenated strings between agents,
/// each phase reads structured data from previous phases and writes its own.
/// This enables:
/// - Type-safe data flow between agents
/// - Richer context for downstream agents (e.g., locator results inform implementer)
/// - Structured telemetry for per-agent optimization
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct PipelineContext {
    /// Structured acceptance criteria from the Spec Analyst phase.
    pub spec_results: Vec<PipelineAcceptanceCriterion>,

    /// Code location mappings from the Locator Agent phase.
    pub locator_results: Vec<LocatedCriterion>,

    /// Changes made by Implementer agents, tracked per subtree+level.
    pub implementer_changes: Vec<ImplementerChange>,

    /// Verification failures from Verifier agents.
    pub verifier_failures: Vec<VerifierFailure>,

    // ── Typed contract outputs (Phase 5) ─────────────────────────────
    // Optional typed versions of the above fields, populated by ContractValidator.
    // Existing fields are preserved for backward compatibility.
    /// Typed Spec Analyst output validated against the SpecAnalystOutput contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_contract_output: Option<crate::orchestrator::contracts::SpecAnalystOutput>,

    /// Typed Locator output validated against the LocatorOutput contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator_contract_output: Option<crate::orchestrator::contracts::LocatorOutput>,

    /// Typed Implementer output validated against the ImplementerOutput contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub implementer_contract_output: Option<crate::orchestrator::contracts::ImplementerOutput>,

    /// Typed Verifier output validated against the VerifierOutput contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_contract_output: Option<crate::orchestrator::contracts::VerifierOutput>,
}

/// A record of changes made by an implementer agent.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct ImplementerChange {
    /// Subtree this change belongs to.
    pub subtree_id: String,
    /// DAG level within the subtree.
    pub level: usize,
    /// Attempt number (1-indexed).
    pub attempt: u32,
    /// Criteria IDs addressed in this change.
    pub criteria_ids: Vec<String>,
    /// Whether the implementer succeeded.
    pub success: bool,
    /// Token usage for this implementation pass.
    pub tokens_in: u64,
    /// Output tokens for this implementation pass.
    pub tokens_out: u64,
}

/// A verification failure from a verifier agent.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct VerifierFailure {
    /// Criterion that failed verification.
    pub criterion_id: String,
    /// Verification method used.
    pub method: String,
    /// Truncated failure details.
    pub details: String,
    /// Which attempt this failure occurred on.
    pub attempt: u32,
}

impl PipelineContext {
    fn new() -> Self {
        Self {
            spec_results: Vec::new(),
            locator_results: Vec::new(),
            implementer_changes: Vec::new(),
            verifier_failures: Vec::new(),
            spec_contract_output: None,
            locator_contract_output: None,
            implementer_contract_output: None,
            verifier_contract_output: None,
        }
    }

    /// Build implementer context string from structured data for a specific level.
    fn build_implementer_context(
        &self,
        subtree_id: &str,
        level_idx: usize,
        level_criteria: &[&str],
        prior_failure_feedback: Option<&str>,
        attempt: u32,
        max_retries: u32,
    ) -> String {
        let mut context = format!(
            "Multi-Agent Pipeline: Implement criteria at level {} for subtree '{}'. Criteria: {}",
            level_idx,
            subtree_id,
            level_criteria.join(", ")
        );

        // Add prior failure feedback
        if let Some(feedback) = prior_failure_feedback {
            context.push_str(&format!(
                "\n\n## Previous Attempt Failed (attempt {}/{})\n{}",
                attempt - 1,
                max_retries + 1,
                feedback
            ));
        }

        // Add location context from the Locator agent
        if !self.locator_results.is_empty() {
            context.push_str("\n\n## Code Locations (from Locator Agent)\n");
            for lc in &self.locator_results {
                if level_criteria.contains(&lc.criterion.id.as_str()) {
                    context.push_str(&format!(
                        "### {} (confidence: {:.0}%)\n",
                        lc.criterion.id,
                        lc.confidence * 100.0
                    ));
                    if !lc.target_files.is_empty() {
                        context.push_str("Target files:\n");
                        for f in &lc.target_files {
                            context.push_str(&format!("- `{}` ({})\n", f.path, f.relevance));
                        }
                    }
                    if !lc.related_files.is_empty() {
                        context.push_str("Related files:\n");
                        for f in &lc.related_files {
                            context.push_str(&format!("- `{}` ({})\n", f.path, f.relevance));
                        }
                    }
                }
            }
        }

        context
    }
}

/// Collected output from processing a single subtree.
///
/// Returned by `process_subtree` and merged into the pipeline-level accumulators
/// after all parallel subtrees complete.
struct SubtreeOutput {
    result: SubtreeResult,
    traces: Vec<PipelineAgentTrace>,
    implementer_changes: Vec<ImplementerChange>,
    verifier_failures: Vec<VerifierFailure>,
    iterations_used: u32,
    /// Why the subtree ended before all its levels were worked and verified.
    ended_early: Option<EndedEarly>,
}

impl MayEndEarly for SubtreeOutput {
    fn ended_early(&self) -> Option<&EndedEarly> {
        self.ended_early.as_ref()
    }
}

impl SubtreeOutput {
    /// The result a checkpoint may keep as completed work: none when the
    /// subtree ended early.
    fn completed(&self) -> Option<&SubtreeResult> {
        match self.ended_early {
            Some(_) => None,
            None => Some(&self.result),
        }
    }
}

/// What the attempts at one level have shown so far.
#[derive(Default)]
struct LevelProgress {
    passed: bool,
    criterion_results: Vec<PipelineCriterionResult>,
    verifier_trace: Option<PipelineAgentTrace>,
}

impl LevelProgress {
    /// Forget the last verification: an implementer changed the code after it
    /// and nothing checked the change.
    fn discard_verification(&mut self) {
        *self = Self::default();
    }
}

/// Why the pipeline leaves before its integration verification.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EarlyExit {
    /// The context-token guardrail tripped before implementation.
    TokenBudget,
    Ended(EndedEarly),
}

/// The result of a pipeline that leaves early: everything the agents did and
/// spent, and the criteria that passed before it.
fn early_exit_result(
    exit: EarlyExit,
    total_iterations: u32,
    subtree_results: Vec<SubtreeResult>,
    agent_traces: Vec<PipelineAgentTrace>,
    dag: ExecutionDAG,
    total_criteria: u32,
) -> MultiAgentPipelineResult {
    let total_tokens = agent_traces
        .iter()
        .map(|t| t.tokens_in as u64 + t.tokens_out as u64)
        .sum();
    let total_cost_usd = agent_traces.iter().map(|t| t.cost_usd).sum();
    let passed_criteria = passed_level_criteria(&subtree_results);
    MultiAgentPipelineResult {
        total_iterations,
        goal_achieved: false,
        was_stopped: exit == EarlyExit::Ended(EndedEarly::UserStop),
        // An exhausted token budget is conceptually similar.
        max_iterations_reached: exit == EarlyExit::TokenBudget,
        subtree_results,
        integration_result: None,
        agent_traces,
        dag,
        total_criteria,
        passed_criteria,
        total_tokens,
        total_cost_usd,
        cost_stop_reason: match exit {
            EarlyExit::Ended(EndedEarly::CostStop(reason)) => Some(reason),
            _ => None,
        },
    }
}

/// The criteria that passed in the levels' own verification.
fn passed_level_criteria(subtree_results: &[SubtreeResult]) -> u32 {
    subtree_results
        .iter()
        .flat_map(|s| s.level_results.iter())
        .flat_map(|l| l.criterion_results.iter())
        .filter(|c| c.passed)
        .count() as u32
}

/// Record the outcome of every agent type that was A/B split, with its cost,
/// latency and tokens summed from the traces.
fn record_canary_outcomes(
    pg_db: &Arc<crate::database::pg::PgDb>,
    canary_assignments: &HashMap<String, (String, bool)>,
    result: &MultiAgentPipelineResult,
) {
    for (agent_type, (canary_id, used_candidate)) in canary_assignments {
        let mut cost = 0.0_f64;
        let mut latency = 0.0_f64;
        let mut tokens = 0_i64;
        for trace in &result.agent_traces {
            if trace.agent_type == *agent_type {
                cost += trace.cost_usd;
                latency += trace.duration_ms as f64;
                tokens += (trace.tokens_in as i64) + (trace.tokens_out as i64);
            }
        }
        crate::meta_optimizer::canary::record_canary_outcome(
            pg_db,
            canary_id,
            *used_candidate,
            result.goal_achieved,
            cost,
            latency,
            tokens,
        );
    }
}

/// Lightweight, `Clone + Send + Sync` handle that carries only the shared state
/// required by `process_subtree`.  Created once per pipeline invocation from the
/// parent `LoopController` and cheaply cloned into each parallel subtree future
/// so that `buffer_unordered` can satisfy `Send + 'static` bounds.
#[derive(Clone)]
struct PipelineShared {
    pg_db: Arc<crate::database::pg::PgDb>,
    agentic_executor: Arc<super::phases::AgenticExecutor>,
    verification_executor: Arc<super::phases::VerificationExecutor>,
}

impl PipelineShared {
    fn from_controller(ctrl: &LoopController) -> Self {
        Self {
            pg_db: ctrl.app_state.pg_db.clone(),
            agentic_executor: Arc::clone(&ctrl.agentic_executor),
            verification_executor: Arc::clone(&ctrl.verification_executor),
        }
    }

    fn is_task_stopped(&self, execution_id: &str) -> bool {
        run_is_stopped(&self.pg_db, execution_id)
    }
}

/// Whether the run was stopped externally. Unlike
/// `LoopController::is_task_stopped`, a run that is missing or cannot be read
/// counts as not stopped here.
fn run_is_stopped(pg_db: &Arc<crate::database::pg::PgDb>, execution_id: &str) -> bool {
    let task_id = crate::step_executor::get_parent_task_id(execution_id);
    match read_task_run_blocking(pg_db, &task_id) {
        Ok(Some(task)) if task.status == "stopped" => {
            info!(
                "Task {} has been stopped externally - aborting workflow",
                task_id
            );
            true
        }
        Ok(_) => false,
        Err(e) => {
            warn!("Could not read whether task {} was stopped: {}", task_id, e);
            false
        }
    }
}

/// Where a finished locator session says the criteria live, or why it ends the
/// pipeline. Output that cannot be parsed locates nothing.
fn locate_criteria(
    outcome: &AgenticOutcome,
    criteria: &[PipelineAcceptanceCriterion],
    user_stopped: impl FnOnce() -> bool,
) -> ControlFlow<EndedEarly, Vec<LocatedCriterion>> {
    // The AI output schema differs from `LocatedCriterion`, which embeds the
    // full criterion.
    #[derive(serde::Deserialize)]
    struct LocatorOutputEntry {
        criterion_id: String,
        #[serde(default)]
        target_files: Vec<CodeLocation>,
        #[serde(default)]
        related_files: Vec<CodeLocation>,
        #[serde(default)]
        confidence: f64,
    }

    after_paid_session(outcome, user_stopped)?;

    let output = outcome.output().unwrap_or_default();
    let array = output
        .find('[')
        .zip(output.rfind(']'))
        .and_then(|(start, end)| output.get(start..=end));
    let Some(array) = array else {
        return ControlFlow::Continue(Vec::new());
    };
    let entries = serde_json::from_str::<Vec<LocatorOutputEntry>>(array).unwrap_or_else(|e| {
        warn!("MULTI-AGENT-PIPELINE: Failed to parse locator JSON: {}", e);
        Vec::new()
    });
    ControlFlow::Continue(
        entries
            .into_iter()
            .filter_map(|entry| {
                let criterion = criteria.iter().find(|c| c.id == entry.criterion_id)?;
                Some(LocatedCriterion {
                    criterion: criterion.clone(),
                    target_files: entry.target_files,
                    related_files: entry.related_files,
                    confidence: entry.confidence,
                })
            })
            .collect(),
    )
}

// =============================================================================
// Spec Analysis (deterministic) and the pipeline verdict
// =============================================================================

/// The verification steps a pipeline run will actually execute in this build:
/// the verification phase's own steps (the shared verification fold keeps
/// only `phase == "verification"`), less the `dev_mode_only` steps a build
/// without debug assertions drops (`ExecutionStepConfig::runs_in_build`, the
/// rule `VerificationExecutor::run_verification` applies). Callers pass
/// `cfg!(debug_assertions)`.
fn runnable_verification_steps(
    steps: &[ExecutionStepConfig],
    debug_assertions: bool,
) -> Vec<ExecutionStepConfig> {
    steps
        .iter()
        .filter(|step| {
            step.phase.as_deref() == Some("verification") && step.runs_in_build(debug_assertions)
        })
        .cloned()
        .collect()
}

/// The steps among `steps` whose outcome counts toward the verdict
/// (`ExecutionStepConfig::counts_toward_verdict`: required, `required` absent
/// counting as required, and checking something). An informational step never
/// fails a verification, and a `gate` marker or a contentless AI review checks
/// nothing, so no implementer can make one count and a level made only of them
/// could never pass the shared fold — they are not acceptance criteria. They
/// still run in the integration verification, whose fold ignores them.
fn required_steps(steps: &[ExecutionStepConfig]) -> Vec<ExecutionStepConfig> {
    steps
        .iter()
        .filter(|step| step.counts_toward_verdict())
        .cloned()
        .collect()
}

/// The Spec Analyst's deterministic half: one acceptance criterion per step,
/// in order, so `criterion_{i}` names `criteria_steps[i]` (the subtree levels
/// look their steps up by that index). No step, no criterion: "nothing to
/// verify", which the pipeline never reports as a pass.
fn derive_criteria(criteria_steps: &[ExecutionStepConfig]) -> Vec<PipelineAcceptanceCriterion> {
    criteria_steps
        .iter()
        .enumerate()
        .map(|(i, step)| {
            let step_name = step.name.clone().unwrap_or_else(|| format!("step_{}", i));
            PipelineAcceptanceCriterion {
                id: format!("criterion_{}", i),
                spec_assertion_id: step_name.clone(),
                spec_group_id: step.id.clone().unwrap_or_default(),
                description: step_name,
                criterion_type: "deterministic".to_string(),
                verification_method: step.step_type.clone(),
                depends_on: vec![],
                target_elements: vec![],
                estimated_complexity: "simple".to_string(),
                severity: "critical".to_string(),
                enabled: true,
            }
        })
        .collect()
}

/// True when at least one item was checked and every one passed. The pipeline's
/// subtree and goal verdicts fold with this, never a bare `all()`, which is
/// true over nothing and would read "nothing checked" as a pass.
fn all_of_at_least_one(passes: impl IntoIterator<Item = bool>) -> bool {
    let mut checked_any = false;
    for passed in passes {
        if !passed {
            return false;
        }
        checked_any = true;
    }
    checked_any
}

/// The pipeline's verdict. With an integration verification it is that
/// verification's own `all_passed` — the shared fold, under which a set with
/// no required step is not a pass — never an `all()` recomputed over its step
/// results, which an empty set would satisfy. Without one, every subtree must
/// have passed, and at least one must exist: a pass needs something checked.
fn pipeline_goal_achieved(
    integration_all_passed: Option<bool>,
    subtree_results: &[SubtreeResult],
) -> bool {
    match integration_all_passed {
        Some(all_passed) => all_passed,
        None => all_of_at_least_one(subtree_results.iter().map(|s| s.all_passed)),
    }
}

// =============================================================================
// DAG Construction
// =============================================================================

/// Build a flat DAG: single subtree, all criteria at level 0.
/// Used as the "flat" baseline strategy for A/B comparison.
fn build_flat_dag(criteria: &[PipelineAcceptanceCriterion]) -> ExecutionDAG {
    ExecutionDAG {
        nodes: criteria
            .iter()
            .map(|c| {
                (
                    c.id.clone(),
                    DAGNode {
                        criterion_id: c.id.clone(),
                        dependencies: c.depends_on.clone(),
                        dependents: vec![],
                        level: 0,
                        subtree_id: "subtree_0".to_string(),
                    },
                )
            })
            .collect(),
        roots: criteria.iter().map(|c| c.id.clone()).collect(),
        levels: vec![criteria.iter().map(|c| c.id.clone()).collect()],
        subtrees: vec![DAGSubtree {
            id: "subtree_0".to_string(),
            root_criteria: criteria.iter().map(|c| c.id.clone()).collect(),
            all_criteria: criteria.iter().map(|c| c.id.clone()).collect(),
            max_level: 0,
            estimated_complexity: "moderate".to_string(),
        }],
    }
}

/// Build a dependency-aware DAG with topological sort and independent subtree partitioning.
///
/// 1. Compute levels via Kahn's algorithm (criteria with no deps → level 0, etc.)
/// 2. Partition criteria into independent subtrees using Union-Find on dependency edges
/// 3. Subtrees with no shared dependencies can execute in parallel
fn build_dependency_dag(criteria: &[PipelineAcceptanceCriterion]) -> ExecutionDAG {
    let ids: Vec<&str> = criteria.iter().map(|c| c.id.as_str()).collect();
    let id_set: HashSet<&str> = ids.iter().copied().collect();

    // Build adjacency and in-degree for topological sort
    let mut in_degree: HashMap<&str, usize> = HashMap::new();
    let mut dependents_map: HashMap<&str, Vec<&str>> = HashMap::new();
    for id in &ids {
        in_degree.insert(id, 0);
        dependents_map.insert(id, Vec::new());
    }

    for c in criteria {
        for dep in &c.depends_on {
            if id_set.contains(dep.as_str()) {
                if let Some(deg) = in_degree.get_mut(c.id.as_str()) {
                    *deg += 1;
                }
                if let Some(deps) = dependents_map.get_mut(dep.as_str()) {
                    deps.push(&c.id);
                }
            }
        }
    }

    // Kahn's algorithm: compute levels
    let mut levels: Vec<Vec<String>> = Vec::new();
    let mut node_level: HashMap<&str, usize> = HashMap::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    let mut processed = 0usize;

    for (&id, &deg) in &in_degree {
        if deg == 0 {
            queue.push_back(id);
        }
    }

    while !queue.is_empty() {
        let layer_size = queue.len();
        let mut layer = Vec::with_capacity(layer_size);
        let level_idx = levels.len();

        for _ in 0..layer_size {
            let Some(node) = queue.pop_front() else { break };
            layer.push(node.to_string());
            node_level.insert(node, level_idx);
            processed += 1;

            for &dep in dependents_map.get(node).unwrap_or(&Vec::new()) {
                if let Some(deg) = in_degree.get_mut(dep) {
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push_back(dep);
                    }
                }
            }
        }

        levels.push(layer);
    }

    // Handle cycle (shouldn't happen, but fall back to flat)
    if processed != criteria.len() {
        warn!(
            "MULTI-AGENT-PIPELINE: Dependency cycle detected ({}/{} criteria ordered) — falling back to flat DAG",
            processed,
            criteria.len()
        );
        return build_flat_dag(criteria);
    }

    // Union-Find to partition criteria into independent subtrees.
    // Two criteria share a subtree if they have a dependency relationship (transitively).
    let mut uf_parent: HashMap<&str, &str> = HashMap::new();
    for id in &ids {
        uf_parent.insert(id, id);
    }

    fn uf_find<'a>(parent: &mut HashMap<&'a str, &'a str>, x: &'a str) -> &'a str {
        let p = parent[x];
        if p == x {
            return x;
        }
        let root = uf_find(parent, p);
        parent.insert(x, root);
        root
    }

    fn uf_union<'a>(parent: &mut HashMap<&'a str, &'a str>, a: &'a str, b: &'a str) {
        let ra = uf_find(parent, a);
        let rb = uf_find(parent, b);
        if ra != rb {
            parent.insert(ra, rb);
        }
    }

    for c in criteria {
        for dep in &c.depends_on {
            if id_set.contains(dep.as_str()) {
                uf_union(&mut uf_parent, &c.id, dep);
            }
        }
    }

    // Group criteria by subtree root
    let mut subtree_groups: HashMap<String, Vec<&str>> = HashMap::new();
    for id in &ids {
        let root = uf_find(&mut uf_parent, id).to_string();
        subtree_groups.entry(root).or_default().push(id);
    }

    // Sort subtree groups deterministically by first criterion ID
    let mut sorted_groups: Vec<(String, Vec<&str>)> = subtree_groups.into_iter().collect();
    sorted_groups.sort_by(|a, b| a.0.cmp(&b.0));

    // Build subtrees and nodes
    let mut nodes = HashMap::new();
    let mut subtrees = Vec::new();
    let mut roots = Vec::new();

    for (idx, (_root, group)) in sorted_groups.iter().enumerate() {
        let subtree_id = format!("subtree_{}", idx);
        let mut root_criteria = Vec::new();
        let all_criteria: Vec<String> = group.iter().map(|s| s.to_string()).collect();
        let mut max_level = 0usize;

        for &crit_id in group {
            let level = node_level.get(crit_id).copied().unwrap_or(0);
            if level > max_level {
                max_level = level;
            }

            let Some(c) = criteria.iter().find(|c| c.id == crit_id) else {
                continue;
            };
            let has_internal_dep = c.depends_on.iter().any(|d| group.contains(&d.as_str()));
            if !has_internal_dep {
                root_criteria.push(crit_id.to_string());
                roots.push(crit_id.to_string());
            }

            nodes.insert(
                crit_id.to_string(),
                DAGNode {
                    criterion_id: crit_id.to_string(),
                    dependencies: c.depends_on.clone(),
                    dependents: dependents_map
                        .get(crit_id)
                        .map(|v| v.iter().map(|s| s.to_string()).collect())
                        .unwrap_or_default(),
                    level: level as u32,
                    subtree_id: subtree_id.clone(),
                },
            );
        }

        let complexity = if all_criteria.len() <= 2 {
            "simple"
        } else if all_criteria.len() <= 5 {
            "moderate"
        } else {
            "complex"
        };

        subtrees.push(DAGSubtree {
            id: subtree_id,
            root_criteria,
            all_criteria,
            max_level: max_level as u32,
            estimated_complexity: complexity.to_string(),
        });
    }

    ExecutionDAG {
        nodes,
        roots,
        levels,
        subtrees,
    }
}

/// Query token usage from the database for a specific execution_id and iteration.
/// Uses PG when available, falls back to SQLite.
///
/// Returns (input_tokens, output_tokens). Falls back to (0, 0) on error.
pub(super) fn query_iteration_tokens(
    pg_db: &std::sync::Arc<crate::database::pg::PgDb>,
    execution_id: &str,
    iteration: u32,
) -> (u64, u64) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let pg = pg_db.clone();
        let id = execution_id.to_string();
        let pg_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handle.block_on(async move { pg.get_iteration_token_totals(&id, iteration).await })
        }));
        if let Ok(Ok(totals)) = pg_result {
            return totals;
        }
    }

    (0, 0)
}

impl LoopController {
    /// Multi-Agent Pipeline architecture: specialized agents in a DAG-structured pipeline.
    ///
    /// Instead of a monolithic verify→fix loop, this architecture:
    /// 1. Analyzes specs into acceptance criteria with dependency ordering (Spec Analyst)
    /// 2. Builds an execution DAG from criteria dependencies (deterministic)
    /// 3. Captures UI state via UI Bridge (Snapshot Agent)
    /// 4. Maps criteria to code locations (Locator Agent)
    /// 5. Assigns independent DAG subtrees to parallel Implementer agents
    /// 6. Verifies each subtree with isolated Verifier agents
    /// 7. Runs integration verification to catch cross-subtree regressions
    ///
    /// Each agent produces a typed, serialized trace (PipelineAgentTrace) that
    /// enables per-agent benchmarking and replay.
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    pub(super) async fn run_multi_agent_pipeline_loop(
        &self,
        config: &mut LoopConfig,
        verification_steps: &[ExecutionStepConfig],
        has_agentic_steps: bool,
        agentic_steps: &[ExecutionStepConfig],
        _all_step_results: &mut Vec<crate::step_executor::StepExecutionResult>,
        logger: &StepEventLogger,
    ) -> LoopResult {
        // NOTE: We deliberately avoid .entered() here because this is an async context.
        // EnteredSpan is !Send and cannot be held across .await points.
        // The span is still recorded for correlation via tracing macros below.
        let _pipeline_span = info_span!("qontinui.agent.pipeline",
            execution_id = %config.execution_id,
        );

        let pipeline_config = config
            .multi_agent_pipeline_config
            .clone()
            .unwrap_or_default();

        // Load active prompt variants from the registry (populated by meta-optimizer).
        // If a variant exists for an agent type, it can be used to customize that agent's behavior.
        // If an active prompt template canary exists for that agent type, traffic is split
        // between baseline and candidate versions automatically.
        //
        // canary_assignments tracks (canary_id, used_candidate) per agent_type so we can
        // record outcomes after execution completes.
        let mut canary_assignments: std::collections::HashMap<String, (String, bool)> =
            std::collections::HashMap::new();
        let mut active_prompt_variants: std::collections::HashMap<String, String> = {
            let mut variants = std::collections::HashMap::new();
            for agent_type in &["spec_analyst", "locator", "implementer", "verifier"] {
                // Use PG prompt registry when available, fall back to SQLite
                let variant_opt = self
                    .app_state
                    .pg_db
                    .get_active_prompt(agent_type)
                    .await
                    .ok()
                    .flatten();
                if let Some(variant) = variant_opt {
                    debug!(
                        "MULTI-AGENT-PIPELINE: Using prompt variant '{}' v{} for {}",
                        variant.variant_name, variant.version, agent_type
                    );
                    // Route through canary A/B split if an active canary exists.
                    // Use PG canary resolution when available, fall back to SQLite.
                    let resolved = crate::meta_optimizer::canary::resolve_prompt_with_canary_pg(
                        &self.app_state.pg_db,
                        agent_type,
                        &variant.prompt_content,
                    )
                    .await;
                    if let Some(ref cid) = resolved.canary_id {
                        info!(
                            "MULTI-AGENT-PIPELINE: Canary {} active for {}, using {} version",
                            cid,
                            agent_type,
                            if resolved.used_candidate {
                                "candidate"
                            } else {
                                "baseline"
                            },
                        );
                        canary_assignments.insert(
                            agent_type.to_string(),
                            (cid.clone(), resolved.used_candidate),
                        );
                    }
                    variants.insert(agent_type.to_string(), resolved.content);
                }
            }
            variants
        };
        if !active_prompt_variants.is_empty() {
            info!(
                "MULTI-AGENT-PIPELINE: {} active prompt variant(s) loaded from registry ({} with canary A/B split)",
                active_prompt_variants.len(),
                canary_assignments.len(),
            );
        }

        // Canary detection, config overrides, recording, and restoration are handled
        // at the loop_controller::run() level (shared across all architectures).
        // Here we only inject prompt overrides, which are pipeline-specific
        // (they target named agent roles like "implementer", "locator").
        if let Some((_, ref rec_id)) = config.active_canary {
            match crate::meta_optimizer::canary::get_canary_prompt_overrides(
                &self.app_state.pg_db,
                rec_id,
            ) {
                Ok(overrides) => {
                    for (agent_type, prompt_content) in overrides {
                        info!(
                            "MULTI-AGENT-PIPELINE: Canary injecting prompt override for {}",
                            agent_type
                        );
                        active_prompt_variants.insert(agent_type, prompt_content);
                    }
                }
                Err(e) => {
                    warn!(
                        "MULTI-AGENT-PIPELINE: Failed to load canary prompt overrides: {}",
                        e
                    );
                }
            }
        }

        info!(
            "MULTI-AGENT-PIPELINE: Starting (max_parallel={}, max_retries={}, dag_strategy={}, level_strategy={}, max_total_iterations={})",
            pipeline_config.max_parallel_implementers,
            pipeline_config.max_retries_per_subtree,
            pipeline_config.dag_strategy,
            pipeline_config.level_strategy,
            pipeline_config.max_total_iterations,
        );

        // ── Check for existing checkpoint (resume support) ────────────────
        let checkpoint = match crate::database::pipeline_traces::get_pipeline_checkpoint(
            &config.execution_id,
        ) {
            Ok(Some(cp)) => {
                info!(
                    "MULTI-AGENT-PIPELINE: Found checkpoint at phase {} ({} subtrees completed, {} iterations consumed)",
                    cp.last_completed_phase,
                    cp.completed_subtrees.len(),
                    cp.total_iterations,
                );
                Some(cp)
            }
            Ok(None) => None,
            Err(e) => {
                warn!(
                    "MULTI-AGENT-PIPELINE: Failed to load checkpoint: {}. Starting fresh.",
                    e
                );
                None
            }
        };

        let mut total_iterations: u32 = 0;
        let mut agent_traces: Vec<PipelineAgentTrace> = Vec::new();
        let mut pipeline_ctx = PipelineContext::new();

        // Create ContractValidator for validating agent outputs at phase boundaries.
        // If schema compilation fails (shouldn't happen), log and continue without validation.
        let contract_validator: Option<ContractValidator> = match ContractValidator::new() {
            Ok(cv) => {
                debug!("MULTI-AGENT-PIPELINE: ContractValidator initialized");
                Some(cv)
            }
            Err(e) => {
                warn!(
                    "MULTI-AGENT-PIPELINE: Failed to create ContractValidator: {}. Proceeding without contract validation.",
                    e
                );
                None
            }
        };

        // If resuming from checkpoint, restore iteration count and reload persisted traces.
        if let Some(ref cp) = checkpoint {
            if cp.last_completed_phase >= 4 {
                total_iterations = cp.total_iterations;
                // Reload agent traces persisted during the previous (crashed) run
                match crate::database::pipeline_traces::get_traces_for_task_run(
                    &config.execution_id,
                ) {
                    Ok(traces) => {
                        info!(
                            "MULTI-AGENT-PIPELINE: Restored {} agent traces from previous run",
                            traces.len()
                        );
                        agent_traces = traces;
                    }
                    Err(e) => {
                        warn!(
                            "MULTI-AGENT-PIPELINE: Failed to reload traces on resume: {}",
                            e
                        );
                    }
                }
            }
        }

        // ── Phase 1: Spec Analysis ──────────────────────────────────────
        // The Spec Analyst agent parses spec files into structured acceptance
        // criteria with dependency metadata. For now, we derive criteria from
        // the verification steps (which are already built from specs).
        let _spec_phase_span = info_span!("qontinui.agent.phase",
            agent.id = "spec_analyst",
            agent.role = "spec_analyst",
            execution_id = %config.execution_id,
        ); // NOTE: not .entered() — EnteredSpan is !Send in async contexts
        info!("MULTI-AGENT-PIPELINE: Phase 1 — Spec Analysis");

        let analyst_start = std::time::Instant::now();
        // Criteria come from the steps the verification phase will actually
        // run in this build, and only the required ones: the subtree levels
        // and the integration verification below run these same lists, so
        // "nothing to verify" can no longer hide behind criteria derived from
        // steps that never execute.
        let runnable_steps =
            runnable_verification_steps(verification_steps, cfg!(debug_assertions));
        let criteria_steps = required_steps(&runnable_steps);
        let criteria = derive_criteria(&criteria_steps);
        let analyst_duration = analyst_start.elapsed().as_millis() as u64;

        // Contract validation for spec_analyst output
        let mut spec_schema_valid = None;
        let mut spec_validation_errors: Option<String> = None;
        if let Some(ref cv) = contract_validator {
            let spec_output = SpecAnalystOutput::from_pipeline_data(
                criteria.clone(),
                crate::workflow_generation::complexity::ComplexityLevel::Moderate,
            );
            if let Ok(spec_json) = serde_json::to_value(&spec_output) {
                let result = cv.validate_output("spec_analyst", &spec_json);
                spec_schema_valid = Some(result.valid);
                if result.valid {
                    debug!("MULTI-AGENT-PIPELINE: Spec analyst output passed contract validation");
                    pipeline_ctx.spec_contract_output = Some(spec_output);
                } else {
                    let errors = result.error_summary();
                    warn!(
                        "MULTI-AGENT-PIPELINE: Spec analyst output failed contract validation: {}",
                        errors
                    );
                    spec_validation_errors = Some(
                        serde_json::to_string(
                            &result
                                .errors
                                .iter()
                                .map(|e| e.to_string())
                                .collect::<Vec<_>>(),
                        )
                        .unwrap_or_default(),
                    );
                }
            }
        }

        let spec_trace = PipelineAgentTrace {
            agent_type: "spec_analyst".to_string(),
            agent_id: "spec_analyst_0".to_string(),
            run_id: config.execution_id.clone(),
            input_snapshot: serde_json::json!({
                "verification_step_count": verification_steps.len(),
            }),
            output_snapshot: serde_json::json!({
                "criteria_count": criteria.len(),
            }),
            config: pipeline_config.spec_analyst.clone(),
            duration_ms: analyst_duration,
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: 0.0,
            downstream_success: None,
            output_quality_score: None,
            parent_span_id: None,
            span_type: "agent".to_string(),
            guardrail_results: vec![],
            handoff_received: None,
            schema_valid_first_attempt: spec_schema_valid,
            validation_retries: Some(0),
            coercions_applied: None,
            validation_error_summary: spec_validation_errors,
        };
        // Persist incrementally so trace survives pipeline crashes
        if let Err(e) = crate::database::pipeline_traces::save_pipeline_agent_trace(
            &config.execution_id,
            &spec_trace,
        ) {
            warn!("Failed to persist spec_analyst trace: {}", e);
        }
        // Span instrumentation: emit object snapshot + reward
        {
            use crate::meta_optimizer::span_instrumentation::{SpanCollector, SpanEventRow};
            let mut collector = SpanCollector::new(&config.execution_id, "spec_analyst");
            let cfg_json =
                serde_json::to_value(&spec_trace.config).unwrap_or(serde_json::Value::Null);
            collector.emit_object("config", cfg_json, 0);
            collector.emit_object("output", spec_trace.output_snapshot.clone(), 0);
            let quality = spec_trace
                .output_quality_score
                .unwrap_or(if criteria.is_empty() { 0.0 } else { 1.0 });
            collector.emit_reward(quality, "quality", 0);
            let events = collector.finalize();
            let trace_id = spec_trace.agent_id.clone();
            let rows: Vec<SpanEventRow> = events
                .iter()
                .map(|e| {
                    SpanEventRow::from_event(e, &config.execution_id, &trace_id, "spec_analyst")
                })
                .collect();
            if let Err(e) = self.app_state.pg_db.save_span_events(&rows).await {
                warn!("Failed to save span events: {}", e);
            }
        }
        agent_traces.push(spec_trace);

        // Store spec results in pipeline context
        pipeline_ctx.spec_results = criteria.clone();

        if criteria.is_empty() {
            // Nothing to verify is not a pass: `to_loop_result` reads a result
            // with no criteria as `no_verification_steps`, never
            // `verification_passed` (served policy
            // verification-and-evidence/silent-empty-is-unknown).
            info!(
                "MULTI-AGENT-PIPELINE: no_criteria_derived — {} verification step(s) given, {} runnable in this build, none required; nothing to verify, which is not a pass",
                verification_steps.len(),
                runnable_steps.len(),
            );
            return MultiAgentPipelineResult {
                total_iterations: 0,
                goal_achieved: false,
                was_stopped: false,
                max_iterations_reached: false,
                subtree_results: Vec::new(),
                integration_result: None,
                agent_traces,
                dag: ExecutionDAG {
                    nodes: HashMap::new(),
                    roots: Vec::new(),
                    levels: Vec::new(),
                    subtrees: Vec::new(),
                },
                total_criteria: 0,
                passed_criteria: 0,
                total_tokens: 0,
                total_cost_usd: 0.0,
                cost_stop_reason: None,
            }
            .to_loop_result();
        }

        info!(
            "MULTI-AGENT-PIPELINE: Spec Analyst produced {} criteria in {}ms",
            criteria.len(),
            analyst_duration
        );

        drop(_spec_phase_span);
        {
            let _msg = info_span!(
                "qontinui.agent.message",
                agent.source_id = "spec_analyst",
                agent.target_id = "locator",
                agent.message_type = "delegation",
            ); // NOTE: not .entered() — EnteredSpan is !Send in async contexts
        }

        // ── Phase 2: DAG Construction (deterministic) ───────────────────
        info!(
            "MULTI-AGENT-PIPELINE: Phase 2 — DAG Construction (strategy={})",
            pipeline_config.dag_strategy
        );

        let dag = if pipeline_config.dag_strategy == "flat" {
            // Flat strategy: single subtree, all at level 0 (baseline for comparison)
            build_flat_dag(&criteria)
        } else {
            // Strict/permissive: topological sort + subtree partitioning
            build_dependency_dag(&criteria)
        };

        info!(
            "MULTI-AGENT-PIPELINE: DAG has {} subtree(s), {} level(s), {} total nodes",
            dag.subtrees.len(),
            dag.levels.len(),
            dag.nodes.len()
        );

        // ── Phase 3: Snapshot ───────────────────────────────────────────
        info!("MULTI-AGENT-PIPELINE: Phase 3 — UI Snapshot (delegated to verification steps)");

        // ── Phase 4: Code Location ─────────────────────────────────────
        // NOTE: Avoiding .entered() because EnteredSpan is !Send and this is async code.
        let _locator_phase_span = info_span!("qontinui.agent.phase",
            agent.id = "locator",
            agent.role = "locator",
            execution_id = %config.execution_id,
        );
        info!("MULTI-AGENT-PIPELINE: Phase 4 — Code Location");

        // If we have a checkpoint with located_criteria from a previous run,
        // skip the expensive AI locator call and reuse the saved results.
        let has_checkpoint_located = checkpoint
            .as_ref()
            .is_some_and(|cp| cp.last_completed_phase >= 4 && cp.located_criteria.is_some());

        let empty_located: Vec<LocatedCriterion> = Vec::new();
        let mut locator_ended: Option<EndedEarly> = None;
        let mut located_criteria: Vec<LocatedCriterion> = if has_checkpoint_located {
            let saved = checkpoint
                .as_ref()
                .and_then(|cp| cp.located_criteria.as_ref())
                .unwrap_or(&empty_located);
            info!(
                "MULTI-AGENT-PIPELINE: Phase 4 — Restoring {} located criteria from checkpoint (skipping AI locator)",
                saved.len()
            );
            saved.clone()
        } else if pipeline_config.locator.max_tokens.unwrap_or(0) > 0 {
            let locator_start = std::time::Instant::now();

            // Get the L0 directory tree (directory structure only) for the locator.
            // The locator can use tool use to list files in specific directories.
            let project_path = config
                .project_path
                .clone()
                .unwrap_or_else(|| ".".to_string());
            let file_tree = get_file_tree_l0(&project_path);

            // Build the locator prompt
            let criteria_text = criteria
                .iter()
                .map(|c| {
                    format!(
                        "- {} (id: {}): {}",
                        c.spec_assertion_id, c.id, c.description
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");

            let mut locator_prompt = format!(
                r#"You are a code locator agent. Given acceptance criteria and a project directory structure, identify which files are most relevant to each criterion.

## Acceptance Criteria
{criteria_text}

## Project Directory Structure (L0 — directories only)
{file_tree}

This shows only the directory tree, not individual files. Use tool use (e.g., `ls` or `find`) to list files within directories that look relevant to the criteria. Focus on directories whose names match the domain of each criterion.

## Instructions
1. Review the directory structure above and identify 2-4 directories most relevant to each criterion.
2. Use tool use to list files within those directories.
3. For each criterion, identify 1-5 files that are most likely to need changes or inspection.
4. Rate your confidence from 0.0 to 1.0 in each mapping.

Output JSON (and nothing else):

```json
[
  {{
    "criterion_id": "<the criterion id>",
    "spec_assertion_id": "<the spec_assertion_id>",
    "description": "<the criterion description>",
    "target_files": [
      {{"path": "src/components/MyComponent.tsx", "relevance": "primary"}}
    ],
    "related_files": [
      {{"path": "src/types/config.ts", "relevance": "type_definition"}}
    ],
    "confidence": 0.8
  }}
]
```

Only output the JSON array, nothing else."#,
                criteria_text = criteria_text,
                file_tree = file_tree,
            );

            // Inject active prompt variant for locator if available
            if let Some(variant_prompt) = active_prompt_variants.get("locator") {
                locator_prompt.push_str(&format!(
                    "\n\n## Additional Instructions\n{}",
                    variant_prompt
                ));
            }

            let locator_step = ExecutionStepConfig {
                step_type: "prompt".to_string(),
                name: Some("Locator: Map criteria to code locations".to_string()),
                prompt_content: Some(locator_prompt.clone()),
                ..Default::default()
            };

            // Run the locator through a single agentic iteration
            let (locator_outcome, _) = self
                .agentic_executor
                .run_agentic(
                    config,
                    0, // iteration
                    &locator_prompt,
                    true,
                    &[locator_step],
                    logger,
                )
                .await;

            // A locator over the cost cap ends the pipeline, once its trace is
            // recorded below.
            let parsed = match locate_criteria(&locator_outcome, &criteria, || {
                self.is_task_stopped(&config.execution_id)
            }) {
                ControlFlow::Continue(located) => located,
                ControlFlow::Break(ended) => {
                    locator_ended = Some(ended);
                    Vec::new()
                }
            };

            info!(
                "MULTI-AGENT-PIPELINE: Locator identified {} criteria locations",
                parsed.len()
            );

            let locator_duration = locator_start.elapsed().as_millis() as u64;

            // Query token usage recorded during the locator's run_agentic call (iteration=0).
            // Fall back to tokens carried on AgenticOutcome when DB has no records.
            let (mut locator_tokens_in, mut locator_tokens_out) =
                query_iteration_tokens(&self.app_state.pg_db, &config.execution_id, 0);
            if locator_tokens_in == 0 && locator_tokens_out == 0 {
                let (ot_in, ot_out) = locator_outcome.token_usage();
                locator_tokens_in = ot_in.unwrap_or(0);
                locator_tokens_out = ot_out.unwrap_or(0);
            }
            let locator_model = config
                .resolve_model_for_phase("agentic")
                .unwrap_or_else(|| "claude-cli".to_string());
            let locator_cost = crate::ai_pricing::calculate_cost_usd(
                locator_tokens_in,
                locator_tokens_out,
                &locator_model,
            );
            if locator_tokens_in > 0 || locator_tokens_out > 0 {
                info!(
                    "MULTI-AGENT-PIPELINE: Locator tokens: in={}, out={}, cost=${:.4}",
                    locator_tokens_in, locator_tokens_out, locator_cost
                );
            }

            // Contract validation for locator output
            let mut locator_schema_valid = None;
            let mut locator_validation_errors: Option<String> = None;
            if let Some(ref cv) = contract_validator {
                let locator_output = LocatorOutput::from_pipeline_data(parsed.clone());
                if let Ok(locator_json) = serde_json::to_value(&locator_output) {
                    let result = cv.validate_output("locator", &locator_json);
                    locator_schema_valid = Some(result.valid);
                    if result.valid {
                        debug!("MULTI-AGENT-PIPELINE: Locator output passed contract validation");
                        pipeline_ctx.locator_contract_output = Some(locator_output);
                    } else {
                        let errors = result.error_summary();
                        warn!(
                            "MULTI-AGENT-PIPELINE: Locator output failed contract validation: {}",
                            errors
                        );
                        locator_validation_errors = Some(
                            serde_json::to_string(
                                &result
                                    .errors
                                    .iter()
                                    .map(|e| e.to_string())
                                    .collect::<Vec<_>>(),
                            )
                            .unwrap_or_default(),
                        );
                    }
                }
            }

            let locator_trace = PipelineAgentTrace {
                agent_type: "locator".to_string(),
                agent_id: "locator_0".to_string(),
                run_id: config.execution_id.clone(),
                input_snapshot: serde_json::json!({
                    "criteria_count": criteria.len(),
                    "file_tree_lines": file_tree.lines().count(),
                    "file_tree_tier": "l0_directories",
                }),
                output_snapshot: serde_json::json!({
                    "located_criteria_count": parsed.len(),
                }),
                config: pipeline_config.locator.clone(),
                duration_ms: locator_duration,
                tokens_in: u32::try_from(locator_tokens_in).unwrap_or(u32::MAX),
                tokens_out: u32::try_from(locator_tokens_out).unwrap_or(u32::MAX),
                cost_usd: locator_cost,
                downstream_success: None,
                output_quality_score: None,
                parent_span_id: None,
                span_type: "agent".to_string(),
                guardrail_results: vec![],
                handoff_received: None,
                schema_valid_first_attempt: locator_schema_valid,
                validation_retries: Some(0),
                coercions_applied: None,
                validation_error_summary: locator_validation_errors,
            };
            if let Err(e) = crate::database::pipeline_traces::save_pipeline_agent_trace(
                &config.execution_id,
                &locator_trace,
            ) {
                warn!("Failed to persist locator trace: {}", e);
            }
            // Span instrumentation: emit object snapshot + reward
            {
                use crate::meta_optimizer::span_instrumentation::{SpanCollector, SpanEventRow};
                let mut collector = SpanCollector::new(&config.execution_id, "locator");
                let cfg_json =
                    serde_json::to_value(&locator_trace.config).unwrap_or(serde_json::Value::Null);
                collector.emit_object("config", cfg_json, 0);
                collector.emit_object("output", locator_trace.output_snapshot.clone(), 0);
                let quality = locator_trace
                    .output_quality_score
                    .unwrap_or(if parsed.is_empty() { 0.0 } else { 1.0 });
                collector.emit_reward(quality, "quality", 0);
                let events = collector.finalize();
                let trace_id = locator_trace.agent_id.clone();
                let rows: Vec<SpanEventRow> = events
                    .iter()
                    .map(|e| {
                        SpanEventRow::from_event(e, &config.execution_id, &trace_id, "locator")
                    })
                    .collect();
                if let Err(e) = self.app_state.pg_db.save_span_events(&rows).await {
                    warn!("Failed to save span events: {}", e);
                }
            }
            agent_traces.push(locator_trace);

            parsed
        } else {
            info!("MULTI-AGENT-PIPELINE: Phase 4 — Code Location (skipped, locator.max_tokens=0)");
            Vec::new()
        };

        if let Some(ended) = locator_ended {
            return self.leave_pipeline_early(
                &canary_assignments,
                early_exit_result(
                    EarlyExit::Ended(ended),
                    total_iterations,
                    Vec::new(),
                    agent_traces,
                    dag,
                    criteria.len() as u32,
                ),
            );
        }

        // Store locator results in pipeline context
        pipeline_ctx.locator_results = located_criteria.clone();

        // Guardrail: check locator output quality before proceeding to implementer
        {
            use crate::agentic_verification::guardrail_locator_output_schema;
            let locator_check = guardrail_locator_output_schema(&serde_json::json!({
                "located_criteria_count": located_criteria.len(),
            }));
            if locator_check.tripwire_triggered {
                info!(
                    "MULTI-AGENT-PIPELINE: Locator guardrail tripped — {}. Skipping locator results; implementer will proceed without location guidance.",
                    locator_check.check_description
                );
                // Clear locator results so downstream agents don't use partial/empty data
                located_criteria = Vec::new();
                pipeline_ctx.locator_results = Vec::new();
            }
        }

        // Guardrail: check token budget before entering implementation loop
        {
            use crate::agentic_verification::guardrail_token_budget;
            let tokens_so_far: u64 = agent_traces
                .iter()
                .map(|t| t.tokens_in as u64 + t.tokens_out as u64)
                .sum();
            let budget_check = guardrail_token_budget(
                tokens_so_far,
                config.max_context_tokens as u64,
                1000, // minimum tokens needed for at least one implementer call
            );
            if budget_check.tripwire_triggered {
                warn!(
                    "MULTI-AGENT-PIPELINE: Token budget guardrail tripped — {}. Returning early before implementation phase.",
                    budget_check.check_description
                );
                return self.leave_pipeline_early(
                    &canary_assignments,
                    early_exit_result(
                        EarlyExit::TokenBudget,
                        total_iterations,
                        Vec::new(),
                        agent_traces,
                        dag,
                        criteria.len() as u32,
                    ),
                );
            }
        }

        // ── Save checkpoint at Phase 4 boundary ──────────────────────────
        // This is the most valuable checkpoint: phases 1-4 are done, Phase 5 (implementation)
        // is the most expensive. Saving here means a crash during implementation doesn't lose
        // the locator's AI-generated results.
        {
            let cp = PipelineCheckpoint {
                last_completed_phase: 4,
                criteria: Some(criteria.clone()),
                located_criteria: Some(located_criteria.clone()),
                completed_subtrees: vec![],
                total_iterations,
                agent_trace_count: agent_traces.len(),
            };
            if let Err(e) = crate::database::pipeline_traces::save_pipeline_checkpoint(
                &config.execution_id,
                &cp,
            ) {
                warn!(
                    "MULTI-AGENT-PIPELINE: Failed to save Phase 4 checkpoint: {}",
                    e
                );
            } else {
                info!("MULTI-AGENT-PIPELINE: Saved checkpoint at Phase 4 boundary");
            }
        }

        drop(_locator_phase_span);
        {
            let _msg = info_span!(
                "qontinui.agent.message",
                agent.source_id = "locator",
                agent.target_id = "implementer",
                agent.message_type = "delegation",
            ); // NOTE: not .entered() — EnteredSpan is !Send in async contexts
        }

        // ── Phase 5: Implementation + Verification per subtree ──────────
        let _impl_phase_span = info_span!("qontinui.agent.phase",
            agent.id = "implementer",
            agent.role = "implementer",
            execution_id = %config.execution_id,
        ); // NOTE: not .entered() — EnteredSpan is !Send in async contexts
        info!("MULTI-AGENT-PIPELINE: Phase 5 — Implementation + Verification");

        let mut subtree_results: Vec<SubtreeResult> = Vec::new();

        // Collect IDs of subtrees already completed in a previous run (from checkpoint).
        let checkpoint_completed_ids: std::collections::HashSet<String> = checkpoint
            .as_ref()
            .map(|cp| {
                cp.completed_subtrees
                    .iter()
                    .map(|s| s.subtree_id.clone())
                    .collect()
            })
            .unwrap_or_default();

        // Pre-populate subtree_results with checkpoint data for already-completed subtrees.
        if let Some(ref cp) = checkpoint {
            for completed in &cp.completed_subtrees {
                subtree_results.push(completed.clone());
            }
            if !cp.completed_subtrees.is_empty() {
                info!(
                    "MULTI-AGENT-PIPELINE: Restored {} completed subtree(s) from checkpoint",
                    cp.completed_subtrees.len()
                );
            }
        }

        // What the checkpoint may restore: a subtree that ended early is
        // reported in `subtree_results`, but it is not completed work.
        let mut completed_subtrees = subtree_results.clone();
        let mut ended_early: Option<EndedEarly> = None;

        // Filter out subtrees already completed in a previous run.
        let pending_subtrees: Vec<&DAGSubtree> = dag
            .subtrees
            .iter()
            .filter(|s| !checkpoint_completed_ids.contains(&s.id))
            .collect();

        // Process subtrees sequentially.
        // NOTE: buffer_unordered was reverted to sequential iteration because it
        // causes `Send` lifetime errors — the futures borrow from the enclosing
        // async fn which must be Send + 'static for tokio::spawn.  A JoinSet-based
        // approach (cloning all data into 'static spawned tasks) could restore
        // parallelism if needed.
        {
            let shared = PipelineShared::from_controller(self);

            let mut all_outputs = UntilEndedEarly::with_capacity(pending_subtrees.len());
            for subtree in &pending_subtrees {
                let output = shared
                    .process_subtree(
                        subtree,
                        config,
                        &pipeline_config,
                        &dag.levels,
                        &located_criteria,
                        &active_prompt_variants,
                        // `criterion_{i}` indexes this list (`derive_criteria`).
                        &criteria_steps,
                        has_agentic_steps,
                        agentic_steps,
                        logger,
                        &pipeline_ctx,
                        &contract_validator,
                    )
                    .await;
                // No later subtree starts once one ended early.
                if let ControlFlow::Break(ended) = all_outputs.push(output) {
                    ended_early = Some(ended);
                    break;
                }
            }

            // Merge results sequentially after all subtrees complete.
            for output in all_outputs.into_outputs() {
                completed_subtrees.extend(output.completed().cloned());
                total_iterations += output.iterations_used;
                agent_traces.extend(output.traces);
                pipeline_ctx
                    .implementer_changes
                    .extend(output.implementer_changes);
                pipeline_ctx
                    .verifier_failures
                    .extend(output.verifier_failures);
                subtree_results.push(output.result);

                // Update checkpoint with the completed subtrees so progress survives crashes.
                let cp = PipelineCheckpoint {
                    last_completed_phase: 5,
                    criteria: Some(criteria.clone()),
                    located_criteria: Some(located_criteria.clone()),
                    completed_subtrees: completed_subtrees.clone(),
                    total_iterations,
                    agent_trace_count: agent_traces.len(),
                };
                if let Err(e) = crate::database::pipeline_traces::save_pipeline_checkpoint(
                    &config.execution_id,
                    &cp,
                ) {
                    warn!("MULTI-AGENT-PIPELINE: Failed to update checkpoint: {}", e);
                }
            }
        }

        // Build aggregated contract outputs for implementer and verifier after all subtrees.
        if contract_validator.is_some() {
            if !pipeline_ctx.implementer_changes.is_empty() {
                pipeline_ctx.implementer_contract_output = Some(
                    ImplementerOutput::from_pipeline_data(pipeline_ctx.implementer_changes.clone()),
                );
                debug!(
                    "MULTI-AGENT-PIPELINE: Populated implementer_contract_output with {} changes",
                    pipeline_ctx.implementer_changes.len()
                );
            }
            if !pipeline_ctx.verifier_failures.is_empty() || !criteria.is_empty() {
                let all_criteria_ids: Vec<String> = criteria.iter().map(|c| c.id.clone()).collect();
                pipeline_ctx.verifier_contract_output = Some(VerifierOutput::from_pipeline_data(
                    &pipeline_ctx.verifier_failures,
                    &all_criteria_ids,
                ));
                debug!(
                    "MULTI-AGENT-PIPELINE: Populated verifier_contract_output ({} failures across {} criteria)",
                    pipeline_ctx.verifier_failures.len(),
                    criteria.len()
                );
            }
        }

        // Leave before the integration verification and the LLM judges when the
        // user stopped the run (theirs wins) or a subtree ended early.
        if self.is_task_stopped(&config.execution_id) {
            ended_early = Some(EndedEarly::UserStop);
        }
        if let Some(ended) = ended_early {
            return self.leave_pipeline_early(
                &canary_assignments,
                early_exit_result(
                    EarlyExit::Ended(ended),
                    total_iterations,
                    subtree_results,
                    agent_traces,
                    dag,
                    criteria.len() as u32,
                ),
            );
        }

        // ── Phase 6: Integration Verification ───────────────────────────
        let (integration_result, integration_all_passed) =
            if pipeline_config.integration_verification {
                info!("MULTI-AGENT-PIPELINE: Phase 6 — Integration Verification (full spec check)");

                let (int_verification_result, _int_step_results) = self
                    .verification_executor
                    .run_verification(
                        &runnable_steps,
                        &config.execution_id,
                        total_iterations + 1, // integration is an extra verification pass
                        &config.workflow_name,
                        logger,
                        config.stage_index,
                    )
                    .await;

                let mut integration_criteria: Vec<PipelineCriterionResult> = Vec::new();
                // One result per criterion: informational steps ran (their output
                // is in the verification phase's own results) but are not criteria,
                // and the verdict below ignores them too.
                for step_result in int_verification_result
                    .step_results
                    .iter()
                    .filter(|r| r.required != Some(false))
                {
                    let details = step_result
                        .verification_details
                        .as_ref()
                        .and_then(|vd| vd.stdout.as_ref())
                        .or(step_result.error.as_ref())
                        .map(|s| s.chars().take(500).collect::<String>())
                        .unwrap_or_default();

                    integration_criteria.push(PipelineCriterionResult {
                        criterion_id: step_result.step_name.clone(),
                        passed: step_result.success,
                        method_used: step_result.step_type.clone(),
                        confidence: if step_result.success { 1.0 } else { 0.0 },
                        details,
                        duration_ms: step_result.duration_ms,
                    });
                }

                let int_passed = int_verification_result.all_passed;
                let int_total = integration_criteria.len();
                let int_ok = integration_criteria.iter().filter(|c| c.passed).count();
                info!(
                    "MULTI-AGENT-PIPELINE: Integration verification — {}/{} passed ({})",
                    int_ok,
                    int_total,
                    if int_passed { "ALL PASS" } else { "FAILURES" },
                );

                (Some(integration_criteria), Some(int_passed))
            } else {
                (None, None)
            };

        // ── Build final result ──────────────────────────────────────────
        let mut goal_achieved = pipeline_goal_achieved(integration_all_passed, &subtree_results);

        let passed_criteria = if let Some(ref int_results) = integration_result {
            int_results.iter().filter(|c| c.passed).count() as u32
        } else {
            passed_level_criteria(&subtree_results)
        };

        // Backfill downstream_success on all traces
        for trace in &mut agent_traces {
            trace.downstream_success = Some(goal_achieved);
        }

        // Sum total tokens and cost across all agent traces
        let total_tokens: u64 = agent_traces
            .iter()
            .map(|t| t.tokens_in as u64 + t.tokens_out as u64)
            .sum();
        let total_cost_usd: f64 = agent_traces.iter().map(|t| t.cost_usd).sum();

        if total_tokens > 0 {
            info!(
                "MULTI-AGENT-PIPELINE: Total tokens={}, total cost=${:.4}",
                total_tokens, total_cost_usd
            );
        }

        // Check token budget
        if total_tokens > config.max_context_tokens as u64 {
            if config.enforce_token_budget {
                warn!(
                    "MULTI-AGENT-PIPELINE: Token budget ENFORCED — exceeded: {} / {} tokens used (cost=${:.4})",
                    total_tokens, config.max_context_tokens, total_cost_usd
                );
                // Mark goal as not achieved when budget is enforced and exceeded
                goal_achieved = false;
            } else {
                warn!(
                    "MULTI-AGENT-PIPELINE: Token budget exceeded: {} / {} tokens used (cost=${:.4})",
                    total_tokens, config.max_context_tokens, total_cost_usd
                );
            }
        }

        let result = MultiAgentPipelineResult {
            total_iterations,
            goal_achieved,
            was_stopped: false,
            max_iterations_reached: total_iterations >= pipeline_config.max_total_iterations,
            subtree_results,
            integration_result,
            agent_traces,
            dag,
            total_criteria: criteria.len() as u32,
            passed_criteria,
            total_tokens,
            total_cost_usd,
            cost_stop_reason: None,
        };

        info!("MULTI-AGENT-PIPELINE: {}", result.summary());

        // Traces were persisted incrementally after each agent phase.
        // Backfill downstream_success on all traces now that final outcome is known.
        if let Err(e) = crate::database::pipeline_traces::backfill_downstream_success(
            &config.execution_id,
            result.goal_achieved,
        ) {
            warn!(
                "Failed to backfill downstream_success on pipeline traces: {}",
                e
            );
        }

        // Store the full pipeline result + context in task run result_data for analytics.
        // PipelineContext provides structured inter-agent data (implementer changes,
        // verifier failures, locator mappings) that downstream analytics can query.
        {
            let result_with_context = serde_json::json!({
                "pipeline_result": serde_json::to_value(&result).unwrap_or_default(),
                "pipeline_context": serde_json::to_value(&pipeline_ctx).unwrap_or_default(),
            });
            if let Ok(result_json) = serde_json::to_string(&result_with_context) {
                // Pipeline result_data persistence removed — all persistence now via PgDb.
            }
        }

        // Run LLM-as-judge evaluations on agent traces if eval specs exist.
        // This evaluates live I/O from each agent against any configured judge
        // assertions (hallucination, relevance, factuality, content safety).
        if !config.is_dev_mode {
            self.run_llm_judge_evaluations(config, &result);
        }

        record_canary_outcomes(&self.app_state.pg_db, &canary_assignments, &result);

        // Clear the checkpoint now that the pipeline completed successfully.
        // This prevents stale checkpoint data from being used on a future re-run.
        if let Err(e) =
            crate::database::pipeline_traces::clear_pipeline_checkpoint(&config.execution_id)
        {
            warn!("Failed to clear pipeline checkpoint: {}", e);
        }

        result.to_loop_result()
    }

    /// Leave the pipeline with `result` before its integration verification.
    /// Canary config restoration is handled at the `loop_controller::run()`
    /// level.
    fn leave_pipeline_early(
        &self,
        canary_assignments: &HashMap<String, (String, bool)>,
        result: MultiAgentPipelineResult,
    ) -> LoopResult {
        warn!("MULTI-AGENT-PIPELINE: {}", result.summary());
        record_canary_outcomes(&self.app_state.pg_db, canary_assignments, &result);
        result.to_loop_result()
    }

    /// Run LLM-as-judge evaluations on agent traces after pipeline completion.
    ///
    /// For each unique agent type in the traces, looks up eval specs that target
    /// that agent. If any spec contains LLM judge assertions, evaluates them
    /// against the agent's actual input/output snapshots.
    fn run_llm_judge_evaluations(&self, _config: &LoopConfig, result: &MultiAgentPipelineResult) {
        // Collect unique agent types that have traces
        let agent_types: HashSet<&str> = result
            .agent_traces
            .iter()
            .map(|t| t.agent_type.as_str())
            .collect();

        for agent_type in agent_types {
            // Look up eval specs for this agent type
            let specs = match crate::meta_optimizer::eval_spec::list_eval_specs(
                &self.app_state.pg_db,
                Some(agent_type),
            ) {
                Ok(specs) => specs,
                Err(e) => {
                    debug!("No eval specs for agent type {}: {}", agent_type, e);
                    continue;
                }
            };

            if specs.is_empty() {
                continue;
            }

            // Check if any spec has LLM judge assertions
            let has_judge_assertions = specs.iter().any(|spec| {
                spec.test_cases.iter().any(|tc| {
                    tc.assertions.iter().any(|a| {
                        matches!(
                            a,
                            crate::meta_optimizer::eval_spec::EvalAssertion::HallucinationCheck { .. }
                                | crate::meta_optimizer::eval_spec::EvalAssertion::AnswerRelevance { .. }
                                | crate::meta_optimizer::eval_spec::EvalAssertion::Factuality { .. }
                                | crate::meta_optimizer::eval_spec::EvalAssertion::ContentSafety { .. }
                        )
                    })
                })
            });

            if !has_judge_assertions {
                continue;
            }

            // Build aggregate metrics for this agent type
            let period_start = (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc3339();
            let period_end = chrono::Utc::now().to_rfc3339();
            let metrics = crate::database::pipeline_traces::get_agent_aggregates_for_period(
                agent_type,
                &period_start,
                &period_end,
            )
            .ok()
            .flatten()
            .map(
                |agg| crate::meta_optimizer::eval_spec::EvalAggregateMetrics {
                    success_rate: if agg.run_count > 0 {
                        agg.success_count as f64 / agg.run_count as f64
                    } else {
                        0.0
                    },
                    mean_duration_ms: agg.avg_duration_ms,
                    mean_iterations: 0.0,
                    mean_cost_cents: agg.avg_cost_usd * 100.0,
                    trial_count: agg.run_count as u32,
                },
            )
            .unwrap_or(crate::meta_optimizer::eval_spec::EvalAggregateMetrics {
                success_rate: 0.0,
                mean_duration_ms: 0.0,
                mean_iterations: 0.0,
                mean_cost_cents: 0.0,
                trial_count: 0,
            });

            // Get traces for this agent type
            let agent_traces: Vec<&PipelineAgentTrace> = result
                .agent_traces
                .iter()
                .filter(|t| t.agent_type == agent_type)
                .collect();

            // Evaluate each spec against each trace
            for spec in &specs {
                for trace in &agent_traces {
                    let input = trace.input_snapshot.to_string();
                    let output = trace.output_snapshot.to_string();

                    for tc in &spec.test_cases {
                        let results =
                            crate::meta_optimizer::eval_runner::evaluate_test_case_with_io(
                                tc, &input, &output, None, &metrics,
                            );

                        let judge_results: Vec<_> = results
                            .iter()
                            .filter(|r| {
                                r.assertion_type != "success_rate"
                                    && r.assertion_type != "max_duration"
                                    && r.assertion_type != "max_cost"
                                    && r.assertion_type != "max_iterations"
                                    && r.assertion_type != "no_regression"
                            })
                            .collect();

                        if !judge_results.is_empty() {
                            let passed = judge_results.iter().all(|r| r.passed);
                            info!(
                                "LLM judge eval for {} (trace {}, spec {}): {} — {}/{} assertions passed",
                                agent_type,
                                trace.agent_id,
                                spec.id,
                                if passed { "PASSED" } else { "FAILED" },
                                judge_results.iter().filter(|r| r.passed).count(),
                                judge_results.len(),
                            );

                            for r in &judge_results {
                                if !r.passed {
                                    warn!("  FAILED: {} — {}", r.assertion_type, r.message);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

impl PipelineShared {
    /// Process a single subtree: iterate through levels, run implementer + verifier
    /// with retries, and return all collected outputs as a `SubtreeOutput`.
    ///
    /// Lives on `PipelineShared` (not `LoopController`) so that an `Arc<PipelineShared>`
    /// can be cheaply cloned into each `buffer_unordered` future, satisfying
    /// `Send + 'static` without wrapping the full controller in an Arc.
    #[allow(clippy::too_many_arguments)]
    async fn process_subtree(
        &self,
        subtree: &DAGSubtree,
        config: &LoopConfig,
        pipeline_config: &MultiAgentPipelineConfig,
        dag_levels: &[Vec<String>],
        located_criteria: &[LocatedCriterion],
        active_prompt_variants: &std::collections::HashMap<String, String>,
        verification_steps: &[ExecutionStepConfig],
        has_agentic_steps: bool,
        agentic_steps: &[ExecutionStepConfig],
        logger: &StepEventLogger,
        pipeline_ctx: &PipelineContext,
        contract_validator: &Option<ContractValidator>,
    ) -> SubtreeOutput {
        // Check stop before starting this subtree
        if self.is_task_stopped(&config.execution_id) {
            return SubtreeOutput {
                result: SubtreeResult {
                    subtree_id: subtree.id.clone(),
                    level_results: vec![],
                    retries_used: 0,
                    all_passed: false,
                    regressions: vec![],
                },
                traces: vec![],
                implementer_changes: vec![],
                verifier_failures: vec![],
                iterations_used: 0,
                ended_early: Some(EndedEarly::UserStop),
            };
        }

        info!(
            "MULTI-AGENT-PIPELINE: Processing subtree '{}' ({} criteria)",
            subtree.id,
            subtree.all_criteria.len()
        );

        let mut subtree_level_results: Vec<SubtreeLevelResult> = Vec::new();
        let mut retries_used: u32 = 0;
        let mut local_iterations: u32 = 0;
        let mut local_traces: Vec<PipelineAgentTrace> = Vec::new();
        let mut local_impl_changes: Vec<ImplementerChange> = Vec::new();
        let mut local_verifier_failures: Vec<VerifierFailure> = Vec::new();

        let mut ended_early: Option<EndedEarly> = None;

        // Process levels within this subtree
        for (level_idx, level_criteria_ids) in dag_levels.iter().enumerate() {
            // Filter to criteria in this subtree
            let level_criteria: Vec<&str> = level_criteria_ids
                .iter()
                .filter(|id| subtree.all_criteria.contains(id))
                .map(|s| s.as_str())
                .collect();

            if level_criteria.is_empty() {
                continue;
            }

            // Retry loop for this level: implementer + verifier, with retries on failure
            let mut level_attempt: u32 = 0;
            let mut progress = LevelProgress::default();
            let mut last_implementer_trace: Option<PipelineAgentTrace> = None;
            let mut prior_failure_feedback: Option<String> = None;

            loop {
                if local_iterations >= pipeline_config.max_total_iterations {
                    info!(
                        "MULTI-AGENT-PIPELINE: Total iteration budget ({}) exhausted for subtree '{}'",
                        pipeline_config.max_total_iterations,
                        subtree.id
                    );
                    break;
                }

                local_iterations += 1;
                level_attempt += 1;

                // Build failure context from structured PipelineContext
                let mut failure_context = pipeline_ctx.build_implementer_context(
                    &subtree.id,
                    level_idx,
                    &level_criteria,
                    prior_failure_feedback.as_deref(),
                    level_attempt,
                    pipeline_config.max_retries_per_subtree,
                );

                // Inject active prompt variant for implementer if available
                if let Some(variant_prompt) = active_prompt_variants.get("implementer") {
                    failure_context.push_str(&format!(
                        "\n\n## Agent Instructions (from optimized prompt)\n{}",
                        variant_prompt
                    ));
                }

                // Build structured handoff context: locator -> implementer
                let mut implementer_handoff = crate::agentic_verification::HandoffContext {
                    from_agent: "locator".to_string(),
                    to_agent: "implementer".to_string(),
                    payload: serde_json::json!({
                        "subtree_id": subtree.id,
                        "level": level_idx,
                        "criteria": &level_criteria,
                        "located_files": located_criteria.iter()
                            .filter(|lc| level_criteria.contains(&lc.criterion.id.as_str()))
                            .map(|lc| &lc.target_files)
                            .collect::<Vec<_>>(),
                    }),
                    forwarded_items: vec![],
                    validated: false,
                };

                // Guardrail: validate handoff payload before passing to implementer
                let handoff_check = crate::agentic_verification::guardrail_handoff_payload_present(
                    &implementer_handoff,
                );
                implementer_handoff.validated = !handoff_check.tripwire_triggered;
                if handoff_check.tripwire_triggered {
                    info!(
                        "MULTI-AGENT-PIPELINE: Handoff guardrail tripped — {}. Continuing with failure_context alone; handoff payload is supplementary.",
                        handoff_check.check_description
                    );
                }

                // ── Implementer phase ────────────────────────────────────
                let implementer_start = std::time::Instant::now();

                let (agentic_outcome, _new_steps) = if has_agentic_steps {
                    self.agentic_executor
                        .run_agentic(
                            config,
                            local_iterations,
                            &failure_context,
                            has_agentic_steps,
                            agentic_steps,
                            logger,
                        )
                        .await
                } else {
                    (AgenticOutcome::Skipped, vec![])
                };

                let implementer_duration = implementer_start.elapsed().as_millis() as u64;

                // Query token usage recorded during the implementer's run_agentic call.
                // PipelineShared doesn't carry pg_db — use SQLite only here.
                // PG data is always available via dual-write.
                let (mut impl_tokens_in, mut impl_tokens_out) =
                    query_iteration_tokens(&self.pg_db, &config.execution_id, local_iterations);
                if impl_tokens_in == 0 && impl_tokens_out == 0 {
                    let (ot_in, ot_out) = agentic_outcome.token_usage();
                    impl_tokens_in = ot_in.unwrap_or(0);
                    impl_tokens_out = ot_out.unwrap_or(0);
                }
                let impl_model = config
                    .resolve_model_for_phase("agentic")
                    .unwrap_or_else(|| "claude-cli".to_string());
                let impl_cost = crate::ai_pricing::calculate_cost_usd(
                    impl_tokens_in,
                    impl_tokens_out,
                    &impl_model,
                );
                if impl_tokens_in > 0 || impl_tokens_out > 0 {
                    info!(
                        "MULTI-AGENT-PIPELINE: Implementer tokens: in={}, out={}, cost=${:.4}",
                        impl_tokens_in, impl_tokens_out, impl_cost
                    );
                }

                // Contract validation for implementer output
                let mut impl_schema_valid = None;
                let mut impl_validation_errors: Option<String> = None;
                if let Some(ref cv) = contract_validator {
                    let impl_change = ImplementerChange {
                        subtree_id: subtree.id.clone(),
                        level: level_idx,
                        attempt: level_attempt,
                        criteria_ids: level_criteria.iter().map(|s| s.to_string()).collect(),
                        success: agentic_outcome.is_success(),
                        tokens_in: impl_tokens_in,
                        tokens_out: impl_tokens_out,
                    };
                    let impl_output = ImplementerOutput::from_pipeline_data(vec![impl_change]);
                    if let Ok(impl_json) = serde_json::to_value(&impl_output) {
                        let result = cv.validate_output("implementer", &impl_json);
                        impl_schema_valid = Some(result.valid);
                        if result.valid {
                            debug!("MULTI-AGENT-PIPELINE: Implementer output passed contract validation");
                        } else {
                            let errors = result.error_summary();
                            warn!(
                                "MULTI-AGENT-PIPELINE: Implementer output failed contract validation: {}",
                                errors
                            );
                            impl_validation_errors = Some(
                                serde_json::to_string(
                                    &result
                                        .errors
                                        .iter()
                                        .map(|e| e.to_string())
                                        .collect::<Vec<_>>(),
                                )
                                .unwrap_or_default(),
                            );
                        }
                    }
                }

                let implementer_trace = PipelineAgentTrace {
                    agent_type: "implementer".to_string(),
                    agent_id: format!("impl_{}_{}_{}", subtree.id, level_idx, level_attempt),
                    run_id: config.execution_id.clone(),
                    input_snapshot: serde_json::json!({
                        "subtree_id": subtree.id,
                        "level": level_idx,
                        "attempt": level_attempt,
                        "criteria": level_criteria,
                        "has_prior_feedback": prior_failure_feedback.is_some(),
                    }),
                    output_snapshot: serde_json::json!({
                        "outcome": format!("{:?}", agentic_outcome),
                    }),
                    config: pipeline_config.implementer.clone(),
                    duration_ms: implementer_duration,
                    tokens_in: u32::try_from(impl_tokens_in).unwrap_or(u32::MAX),
                    tokens_out: u32::try_from(impl_tokens_out).unwrap_or(u32::MAX),
                    cost_usd: impl_cost,
                    downstream_success: None,
                    output_quality_score: None,
                    parent_span_id: None,
                    span_type: "agent".to_string(),
                    guardrail_results: vec![],
                    handoff_received: Some(implementer_handoff.clone()),
                    schema_valid_first_attempt: impl_schema_valid,
                    validation_retries: Some(0),
                    coercions_applied: None,
                    validation_error_summary: impl_validation_errors,
                };
                if let Err(e) = crate::database::pipeline_traces::save_pipeline_agent_trace(
                    &config.execution_id,
                    &implementer_trace,
                ) {
                    warn!("Failed to persist implementer trace: {}", e);
                }
                // Span instrumentation: emit object snapshot + reward
                {
                    use crate::meta_optimizer::span_instrumentation::{
                        SpanCollector, SpanEventRow,
                    };
                    let mut collector = SpanCollector::new(&config.execution_id, "implementer");
                    let cfg_json = serde_json::to_value(&implementer_trace.config)
                        .unwrap_or(serde_json::Value::Null);
                    collector.emit_object("config", cfg_json, 0);
                    collector.emit_object("input", implementer_trace.input_snapshot.clone(), 0);
                    collector.emit_object("output", implementer_trace.output_snapshot.clone(), 0);
                    let quality = implementer_trace.output_quality_score.unwrap_or(
                        if agentic_outcome.is_success() {
                            1.0
                        } else {
                            0.0
                        },
                    );
                    collector.emit_reward(quality, "quality", 0);
                    let events = collector.finalize();
                    let trace_id = implementer_trace.agent_id.clone();
                    let rows: Vec<SpanEventRow> = events
                        .iter()
                        .map(|e| {
                            SpanEventRow::from_event(
                                e,
                                &config.execution_id,
                                &trace_id,
                                "implementer",
                            )
                        })
                        .collect();
                    if let Err(e) = self.pg_db.save_span_events(&rows).await {
                        warn!("Failed to save span events: {}", e);
                    }
                }
                local_traces.push(implementer_trace.clone());
                last_implementer_trace = Some(implementer_trace);

                // Record implementer change
                local_impl_changes.push(ImplementerChange {
                    subtree_id: subtree.id.clone(),
                    level: level_idx,
                    attempt: level_attempt,
                    criteria_ids: level_criteria.iter().map(|s| s.to_string()).collect(),
                    success: agentic_outcome.is_success(),
                    tokens_in: impl_tokens_in,
                    tokens_out: impl_tokens_out,
                });

                // An implementer over the cost cap ends the subtree. Whatever an
                // earlier attempt verified describes the code before this one.
                if let ControlFlow::Break(ended) = after_paid_session(&agentic_outcome, || {
                    self.is_task_stopped(&config.execution_id)
                }) {
                    progress.discard_verification();
                    ended_early = Some(ended);
                    break;
                }

                // ── Verifier phase ───────────────────────────────────────
                let verifier_start = std::time::Instant::now();

                let level_verification_steps: Vec<ExecutionStepConfig> = verification_steps
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| level_criteria.contains(&format!("criterion_{}", i).as_str()))
                    .map(|(_, step)| step.clone())
                    .collect();

                let (verification_result, _step_results) = self
                    .verification_executor
                    .run_verification(
                        &level_verification_steps,
                        &config.execution_id,
                        local_iterations,
                        &config.workflow_name,
                        logger,
                        config.stage_index,
                    )
                    .await;

                progress.criterion_results = Vec::new();
                progress.passed = verification_result.all_passed;

                for step_result in &verification_result.step_results {
                    let details = step_result
                        .verification_details
                        .as_ref()
                        .and_then(|vd| vd.stdout.as_ref())
                        .or(step_result.error.as_ref())
                        .map(|s| s.chars().take(500).collect::<String>())
                        .unwrap_or_default();

                    progress.criterion_results.push(PipelineCriterionResult {
                        criterion_id: step_result.step_name.clone(),
                        passed: step_result.success,
                        method_used: step_result.step_type.clone(),
                        confidence: if step_result.success { 1.0 } else { 0.0 },
                        details,
                        duration_ms: step_result.duration_ms,
                    });
                }

                let verifier_duration = verifier_start.elapsed().as_millis() as u64;

                // Build structured handoff context: implementer -> verifier
                let verifier_handoff = crate::agentic_verification::HandoffContext {
                    from_agent: "implementer".to_string(),
                    to_agent: "verifier".to_string(),
                    payload: serde_json::json!({
                        "subtree_id": subtree.id,
                        "level": level_idx,
                        "attempt": level_attempt,
                        "implementer_success": agentic_outcome.is_success(),
                    }),
                    forwarded_items: vec![],
                    validated: true,
                };

                // Guardrail: check verifier output has a parseable verdict
                let verifier_output_json = serde_json::json!({
                    "passed": progress.passed,
                    "results": progress.criterion_results.len(),
                });
                let verdict_check =
                    crate::agentic_verification::guardrail_verifier_verdict(&verifier_output_json);
                let mut verifier_guardrails = vec![];
                if verdict_check.tripwire_triggered {
                    warn!(
                        "MULTI-AGENT-PIPELINE: Verifier verdict guardrail tripped — {}. Treating level as FAILED; will retry if retries remain.",
                        verdict_check.check_description
                    );
                    progress.passed = false;
                }
                verifier_guardrails.push(verdict_check);

                // Contract validation for verifier output
                let mut verifier_schema_valid = None;
                let mut verifier_validation_errors: Option<String> = None;
                if let Some(ref cv) = contract_validator {
                    let all_criteria_ids: Vec<String> =
                        level_criteria.iter().map(|s| s.to_string()).collect();
                    let verifier_output = VerifierOutput::from_pipeline_data(
                        &local_verifier_failures,
                        &all_criteria_ids,
                    );
                    if let Ok(verifier_json) = serde_json::to_value(&verifier_output) {
                        let result = cv.validate_output("verifier", &verifier_json);
                        verifier_schema_valid = Some(result.valid);
                        if result.valid {
                            debug!(
                                "MULTI-AGENT-PIPELINE: Verifier output passed contract validation"
                            );
                        } else {
                            let errors = result.error_summary();
                            warn!(
                                "MULTI-AGENT-PIPELINE: Verifier output failed contract validation: {}",
                                errors
                            );
                            verifier_validation_errors = Some(
                                serde_json::to_string(
                                    &result
                                        .errors
                                        .iter()
                                        .map(|e| e.to_string())
                                        .collect::<Vec<_>>(),
                                )
                                .unwrap_or_default(),
                            );
                        }
                    }
                }

                let verifier_trace = PipelineAgentTrace {
                    agent_type: "verifier".to_string(),
                    agent_id: format!("verify_{}_{}_{}", subtree.id, level_idx, level_attempt),
                    run_id: config.execution_id.clone(),
                    input_snapshot: serde_json::json!({
                        "subtree_id": subtree.id,
                        "level": level_idx,
                        "attempt": level_attempt,
                        "criteria_count": progress.criterion_results.len(),
                    }),
                    output_snapshot: verifier_output_json,
                    config: pipeline_config.verifier.clone(),
                    duration_ms: verifier_duration,
                    tokens_in: 0,
                    tokens_out: 0,
                    cost_usd: 0.0,
                    downstream_success: Some(progress.passed),
                    output_quality_score: None,
                    parent_span_id: None,
                    span_type: "agent".to_string(),
                    guardrail_results: verifier_guardrails,
                    handoff_received: Some(verifier_handoff),
                    schema_valid_first_attempt: verifier_schema_valid,
                    validation_retries: Some(0),
                    coercions_applied: None,
                    validation_error_summary: verifier_validation_errors,
                };
                if let Err(e) = crate::database::pipeline_traces::save_pipeline_agent_trace(
                    &config.execution_id,
                    &verifier_trace,
                ) {
                    warn!("Failed to persist verifier trace: {}", e);
                }
                // Span instrumentation: emit object snapshot + reward
                {
                    use crate::meta_optimizer::span_instrumentation::{
                        SpanCollector, SpanEventRow,
                    };
                    let mut collector = SpanCollector::new(&config.execution_id, "verifier");
                    let cfg_json = serde_json::to_value(&verifier_trace.config)
                        .unwrap_or(serde_json::Value::Null);
                    collector.emit_object("config", cfg_json, 0);
                    collector.emit_object("output", verifier_trace.output_snapshot.clone(), 0);
                    let quality = verifier_trace
                        .output_quality_score
                        .unwrap_or(if progress.passed { 1.0 } else { 0.0 });
                    collector.emit_reward(quality, "quality", 0);
                    let events = collector.finalize();
                    let trace_id = verifier_trace.agent_id.clone();
                    let rows: Vec<SpanEventRow> = events
                        .iter()
                        .map(|e| {
                            SpanEventRow::from_event(e, &config.execution_id, &trace_id, "verifier")
                        })
                        .collect();
                    if let Err(e) = self.pg_db.save_span_events(&rows).await {
                        warn!("Failed to save span events: {}", e);
                    }
                }
                local_traces.push(verifier_trace.clone());
                progress.verifier_trace = Some(verifier_trace);

                // Record verifier failures
                for cr in &progress.criterion_results {
                    if !cr.passed {
                        local_verifier_failures.push(VerifierFailure {
                            criterion_id: cr.criterion_id.clone(),
                            method: cr.method_used.clone(),
                            details: cr.details.clone(),
                            attempt: level_attempt,
                        });
                    }
                }

                // Canary outcome recording handled at loop_controller::run() level

                info!(
                    "MULTI-AGENT-PIPELINE: Subtree '{}' level {} attempt {} — {} (impl={}ms, verify={}ms, tokens={}+{})",
                    subtree.id,
                    level_idx,
                    level_attempt,
                    if progress.passed { "PASSED" } else { "FAILED" },
                    implementer_duration,
                    verifier_duration,
                    impl_tokens_in,
                    impl_tokens_out,
                );

                // Per-iteration token budget check (local to this subtree)
                let running_total_tokens: u64 = local_traces
                    .iter()
                    .map(|t| t.tokens_in as u64 + t.tokens_out as u64)
                    .sum();
                if running_total_tokens > config.max_context_tokens as u64 {
                    if config.enforce_token_budget {
                        warn!(
                            "MULTI-AGENT-PIPELINE: Token budget ENFORCED — stopping subtree '{}': {} / {} tokens used",
                            subtree.id, running_total_tokens, config.max_context_tokens
                        );
                        break;
                    } else {
                        warn!(
                            "MULTI-AGENT-PIPELINE: Token budget warning: {} / {} tokens used after iteration {}",
                            running_total_tokens, config.max_context_tokens, local_iterations
                        );
                    }
                }

                if progress.passed {
                    break; // Level succeeded, move to next level
                }

                // Check if we have retries remaining
                retries_used += 1;
                if retries_used >= pipeline_config.max_retries_per_subtree {
                    info!(
                        "MULTI-AGENT-PIPELINE: Level {} exhausted retries ({}/{})",
                        level_idx, retries_used, pipeline_config.max_retries_per_subtree
                    );
                    break;
                }

                // Build tiered feedback from failed criteria for the next attempt.
                let failed_criteria: Vec<&PipelineCriterionResult> = progress
                    .criterion_results
                    .iter()
                    .filter(|c| !c.passed)
                    .collect();
                let passed_count = progress
                    .criterion_results
                    .iter()
                    .filter(|c| c.passed)
                    .count();

                prior_failure_feedback = if retries_used == 1 {
                    let failed_ids: Vec<&str> = failed_criteria
                        .iter()
                        .map(|c| c.criterion_id.as_str())
                        .collect();
                    Some(format!(
                        "{}/{} criteria failed: {}\nFix these criteria and re-run verification.",
                        failed_criteria.len(),
                        failed_criteria.len() + passed_count,
                        failed_ids.join(", ")
                    ))
                } else {
                    let detailed: Vec<String> = failed_criteria
                        .iter()
                        .map(|c| format!("- {} ({}): {}", c.criterion_id, c.method_used, c.details))
                        .collect();
                    Some(format!(
                        "{}/{} criteria still failing after {} attempts. Details:\n{}",
                        failed_criteria.len(),
                        failed_criteria.len() + passed_count,
                        retries_used,
                        detailed.join("\n")
                    ))
                };

                info!(
                    "MULTI-AGENT-PIPELINE: Level {} failed, retrying ({}/{} retries used)",
                    level_idx, retries_used, pipeline_config.max_retries_per_subtree
                );
            } // end retry loop

            subtree_level_results.push(SubtreeLevelResult {
                level: level_idx as u32,
                implementer_trace: last_implementer_trace.unwrap_or_else(|| PipelineAgentTrace {
                    agent_type: "implementer".to_string(),
                    agent_id: format!("impl_{}_{}", subtree.id, level_idx),
                    run_id: config.execution_id.clone(),
                    input_snapshot: serde_json::json!(null),
                    output_snapshot: serde_json::json!(null),
                    config: pipeline_config.implementer.clone(),
                    duration_ms: 0,
                    tokens_in: 0,
                    tokens_out: 0,
                    cost_usd: 0.0,
                    downstream_success: None,
                    output_quality_score: None,
                    parent_span_id: None,
                    span_type: "agent".to_string(),
                    guardrail_results: vec![],
                    handoff_received: None,
                    schema_valid_first_attempt: None,
                    validation_retries: None,
                    coercions_applied: None,
                    validation_error_summary: None,
                }),
                verifier_trace: progress
                    .verifier_trace
                    .unwrap_or_else(|| PipelineAgentTrace {
                        agent_type: "verifier".to_string(),
                        agent_id: format!("verify_{}_{}", subtree.id, level_idx),
                        run_id: config.execution_id.clone(),
                        input_snapshot: serde_json::json!(null),
                        output_snapshot: serde_json::json!(null),
                        config: pipeline_config.verifier.clone(),
                        duration_ms: 0,
                        tokens_in: 0,
                        tokens_out: 0,
                        cost_usd: 0.0,
                        downstream_success: None,
                        output_quality_score: None,
                        parent_span_id: None,
                        span_type: "agent".to_string(),
                        guardrail_results: vec![],
                        handoff_received: None,
                        schema_valid_first_attempt: None,
                        validation_retries: None,
                        coercions_applied: None,
                        validation_error_summary: None,
                    }),
                retries: level_attempt.saturating_sub(1),
                passed: progress.passed,
                criterion_results: progress.criterion_results,
            });

            // The interrupted level is reported above; no later one starts.
            if ended_early.is_some() {
                break;
            }
        }

        // Every level this subtree verified passed, and it verified at least
        // one: a subtree none of whose levels held its criteria (each skipped
        // above) checked nothing, so it did not pass.
        let all_passed =
            all_of_at_least_one(subtree_level_results.iter().map(|level| level.passed));

        SubtreeOutput {
            result: SubtreeResult {
                subtree_id: subtree.id.clone(),
                level_results: subtree_level_results,
                retries_used,
                all_passed,
                regressions: vec![],
            },
            traces: local_traces,
            implementer_changes: local_impl_changes,
            verifier_failures: local_verifier_failures,
            iterations_used: local_iterations,
            ended_early,
        }
    }
}

/// L0 file tree: directory structure only (unique directory paths).
/// Much smaller than the full file listing — typically 10-50x fewer lines.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
pub(super) fn get_file_tree_l0(project_path: &str) -> String {
    // Bounded: rebuilt on every pipeline-loop iteration.
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args(["ls-files", "--others", "--cached", "--exclude-standard"])
        .current_dir(project_path);
    let output =
        crate::process_helpers::output_with_timeout(cmd, std::time::Duration::from_secs(60));

    match output {
        Ok(out) if out.status.success() => {
            let files = String::from_utf8_lossy(&out.stdout);
            let total_files = files.lines().count();

            // Extract unique directory paths including parents
            let mut dirs: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            for line in files.lines() {
                if let Some(last_slash) = line.rfind('/') {
                    let dir = &line[..last_slash];
                    let mut current = String::new();
                    for part in dir.split('/') {
                        if !current.is_empty() {
                            current.push('/');
                        }
                        current.push_str(part);
                        dirs.insert(current.clone());
                    }
                }
            }

            let dir_count = dirs.len();
            let mut result = dirs.into_iter().collect::<Vec<_>>().join("\n");
            result.push_str(&format!(
                "\n\n({} directories, {} total files)",
                dir_count, total_files
            ));
            result
        }
        _ => {
            format!("(Could not list files in {})", project_path)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::cost_stop::fixtures::{over_budget, succeeded};
    use super::*;

    fn step(name: &str, phase: Option<&str>) -> ExecutionStepConfig {
        ExecutionStepConfig {
            step_type: "check".to_string(),
            name: Some(name.to_string()),
            phase: phase.map(str::to_string),
            ..Default::default()
        }
    }

    fn names(steps: &[ExecutionStepConfig]) -> Vec<&str> {
        steps.iter().filter_map(|s| s.name.as_deref()).collect()
    }

    fn subtree(id: &str, all_passed: bool) -> SubtreeResult {
        SubtreeResult {
            subtree_id: id.to_string(),
            level_results: Vec::new(),
            retries_used: 0,
            all_passed,
            regressions: Vec::new(),
        }
    }

    #[test]
    fn runnable_steps_are_the_verification_phase_steps_this_build_runs() {
        let mut dev_only = step("dev-only", Some("verification"));
        dev_only.dev_mode_only = Some(true);
        let steps = [
            step("build", Some("verification")),
            dev_only,
            step("seed", Some("setup")),
            step("unphased", None),
        ];

        assert_eq!(
            names(&runnable_verification_steps(&steps, false)),
            vec!["build"]
        );
        assert_eq!(
            names(&runnable_verification_steps(&steps, true)),
            vec!["build", "dev-only"]
        );
        assert!(runnable_verification_steps(&[], true).is_empty());
    }

    /// The census row: a verification made only of `dev_mode_only` steps runs
    /// nothing in a published build, so it derives no criteria there — the
    /// pipeline takes its "nothing to verify" exit instead of an empty `all()`.
    #[test]
    fn an_all_dev_mode_only_verification_derives_no_criteria_in_a_published_build() {
        let mut first = step("dev-a", Some("verification"));
        first.dev_mode_only = Some(true);
        let mut second = step("dev-b", Some("verification"));
        second.dev_mode_only = Some(true);
        let steps = [first, second];

        let published = runnable_verification_steps(&steps, false);
        assert!(derive_criteria(&required_steps(&published)).is_empty());

        let dev_build = runnable_verification_steps(&steps, true);
        assert_eq!(derive_criteria(&required_steps(&dev_build)).len(), 2);
    }

    #[test]
    fn informational_steps_are_not_criteria() {
        let mut lint = step("lint", Some("verification"));
        lint.required = Some(false);
        let mut format = step("format", Some("verification"));
        format.required = Some(false);
        assert!(required_steps(&[lint.clone(), format.clone()]).is_empty());

        let mut build = step("build", Some("verification"));
        build.required = Some(true);
        let test = step("test", Some("verification")); // `required` absent: required
        assert_eq!(
            names(&required_steps(&[lint, build, format, test])),
            vec!["build", "test"]
        );
    }

    #[test]
    fn gates_are_not_criteria() {
        let mut gate = step("all green", Some("verification"));
        gate.step_type = "gate".to_string();
        assert!(required_steps(std::slice::from_ref(&gate)).is_empty());
        let build = step("build", Some("verification"));
        assert_eq!(names(&required_steps(&[gate, build])), vec!["build"]);
    }

    #[test]
    fn contentless_prompts_are_not_criteria() {
        let mut unset = step("review", Some("verification"));
        unset.step_type = "prompt".to_string();
        let mut empty = step("review again", Some("verification"));
        empty.step_type = "prompt".to_string();
        empty.prompt_content = Some(String::new());
        assert!(required_steps(&[unset.clone(), empty.clone()]).is_empty());

        let mut asked = step("asked", Some("verification"));
        asked.step_type = "prompt".to_string();
        asked.prompt_content = Some("Is the save button visible?".to_string());
        assert_eq!(
            names(&required_steps(&[unset, asked, empty])),
            vec!["asked"]
        );
    }

    #[test]
    fn criterion_ids_index_the_steps_their_levels_verify() {
        assert!(derive_criteria(&[]).is_empty());

        let criteria = derive_criteria(&[
            step("build", Some("verification")),
            step("test", Some("verification")),
        ]);
        let ids: Vec<&str> = criteria.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["criterion_0", "criterion_1"]);
        assert_eq!(criteria[0].description, "build");
        assert_eq!(criteria[1].description, "test");
    }

    #[test]
    fn the_integration_verdict_is_the_shared_folds_own() {
        // An integration that checked nothing reports `all_passed: false`
        // from the shared fold; the pipeline takes that, whatever the subtrees.
        assert!(!pipeline_goal_achieved(Some(false), &[subtree("s0", true)]));
        assert!(pipeline_goal_achieved(Some(true), &[subtree("s0", false)]));
    }

    /// Plan 2's census (coord finding 902409b1), its process_subtree row: a
    /// subtree none of whose levels held its criteria
    /// verified nothing, and the subtree fold read that as passed. The pipeline's
    /// folds need at least one checked item, and every one passed.
    #[test]
    fn nothing_checked_is_not_all_passed() {
        assert!(!all_of_at_least_one(Vec::<bool>::new()));
        assert!(all_of_at_least_one([true]));
        assert!(!all_of_at_least_one([false]));
        assert!(all_of_at_least_one([true, true, true]));
        assert!(!all_of_at_least_one([true, false, true]));
    }

    #[test]
    fn without_integration_a_pass_needs_at_least_one_passing_subtree() {
        assert!(!pipeline_goal_achieved(None, &[]));
        assert!(pipeline_goal_achieved(None, &[subtree("s0", true)]));
        assert!(pipeline_goal_achieved(
            None,
            &[
                subtree("s0", true),
                subtree("s1", true),
                subtree("s2", true)
            ]
        ));
        assert!(!pipeline_goal_achieved(
            None,
            &[subtree("s0", true), subtree("s1", false)]
        ));
    }

    // ── Early exits ─────────────────────────────────────────────────────

    fn over_budget_stop() -> EndedEarly {
        EndedEarly::CostStop("over budget".to_string())
    }

    fn trace(
        agent_type: &str,
        tokens_in: u32,
        tokens_out: u32,
        cost_usd: f64,
    ) -> PipelineAgentTrace {
        PipelineAgentTrace {
            agent_type: agent_type.to_string(),
            agent_id: agent_type.to_string(),
            run_id: "run".to_string(),
            input_snapshot: serde_json::Value::Null,
            output_snapshot: serde_json::Value::Null,
            config: PipelineAgentConfig::default(),
            duration_ms: 0,
            tokens_in,
            tokens_out,
            cost_usd,
            downstream_success: None,
            output_quality_score: None,
            parent_span_id: None,
            span_type: "agent".to_string(),
            guardrail_results: vec![],
            handoff_received: None,
            schema_valid_first_attempt: None,
            validation_retries: None,
            coercions_applied: None,
            validation_error_summary: None,
        }
    }

    fn verified(passed: &[bool]) -> LevelProgress {
        LevelProgress {
            passed: passed.iter().all(|p| *p),
            criterion_results: passed
                .iter()
                .enumerate()
                .map(|(i, passed)| PipelineCriterionResult {
                    criterion_id: format!("criterion_{i}"),
                    passed: *passed,
                    method_used: "check".to_string(),
                    confidence: 1.0,
                    details: String::new(),
                    duration_ms: 0,
                })
                .collect(),
            verifier_trace: Some(trace("verifier", 0, 0, 0.0)),
        }
    }

    fn level(level: u32, progress: LevelProgress) -> SubtreeLevelResult {
        SubtreeLevelResult {
            level,
            implementer_trace: trace("implementer", 0, 0, 0.0),
            verifier_trace: trace("verifier", 0, 0, 0.0),
            retries: 0,
            passed: progress.passed,
            criterion_results: progress.criterion_results,
        }
    }

    fn empty_dag() -> ExecutionDAG {
        ExecutionDAG {
            nodes: HashMap::new(),
            roots: Vec::new(),
            levels: Vec::new(),
            subtrees: Vec::new(),
        }
    }

    #[test]
    fn a_cost_stop_exit_sums_the_traces_and_keeps_passed_criteria() {
        let mut worked = subtree("a", false);
        worked.level_results = vec![level(0, verified(&[true, true]))];
        let result = early_exit_result(
            EarlyExit::Ended(over_budget_stop()),
            3,
            vec![worked],
            vec![
                trace("locator", 100, 10, 0.25),
                trace("implementer", 200, 20, 0.5),
            ],
            empty_dag(),
            5,
        );
        assert_eq!(result.cost_stop_reason.as_deref(), Some("over budget"));
        assert_eq!((result.total_tokens, result.total_cost_usd), (330, 0.75));
        assert_eq!((result.passed_criteria, result.total_criteria), (2, 5));
        assert_eq!(result.total_iterations, 3);
        assert!(!result.max_iterations_reached && !result.goal_achieved && !result.was_stopped);
    }

    #[test]
    fn the_other_early_exits_name_no_cost() {
        let exit = |exit| early_exit_result(exit, 0, vec![], vec![], empty_dag(), 1);
        let user = exit(EarlyExit::Ended(EndedEarly::UserStop));
        assert!(user.was_stopped && !user.max_iterations_reached);
        assert_eq!(user.cost_stop_reason, None);
        let tokens = exit(EarlyExit::TokenBudget);
        assert!(!tokens.was_stopped && tokens.max_iterations_reached);
        assert_eq!(tokens.cost_stop_reason, None);
    }

    /// The first attempt at level 1 passed 2 of 3 criteria. The second
    /// attempt's implementer changed the code and stopped for cost, so level 1
    /// adds nothing; level 0 still counts.
    #[test]
    fn a_level_stopped_on_a_later_attempt_adds_no_passed_criteria() {
        let mut interrupted = verified(&[true, true, false]);
        interrupted.discard_verification();
        assert!(interrupted.verifier_trace.is_none());
        let interrupted = level(1, interrupted);
        assert!(!interrupted.passed);
        assert!(interrupted.criterion_results.is_empty());

        let mut stopped = subtree("a", false);
        stopped.level_results = vec![level(0, verified(&[true])), interrupted];
        assert_eq!(passed_level_criteria(&[stopped]), 1);
    }

    #[test]
    fn a_subtree_that_ended_early_is_not_completed_work() {
        let output = |ended_early| SubtreeOutput {
            result: subtree("a", false),
            traces: vec![],
            implementer_changes: vec![],
            verifier_failures: vec![],
            iterations_used: 1,
            ended_early,
        };
        assert!(output(Some(over_budget_stop())).completed().is_none());
        assert!(output(Some(EndedEarly::UserStop)).completed().is_none());
        assert_eq!(output(None).completed().expect("completed").subtree_id, "a");
    }

    #[test]
    fn a_locator_over_budget_leaves_even_when_its_reason_looks_like_locations() {
        let criteria = derive_criteria(&[step("a", None)]);
        let array = r#"[{"criterion_id": "criterion_0", "confidence": 0.8}]"#;
        let outcome = AgenticOutcome::BudgetExceeded {
            reason: array.to_string(),
        };
        let ControlFlow::Break(ended) = locate_criteria(&outcome, &criteria, || false) else {
            panic!("the pipeline went on");
        };
        assert_eq!(ended, EndedEarly::CostStop(array.to_string()));
        assert!(locate_criteria(&over_budget(), &criteria, || true).is_break());

        let ControlFlow::Continue(located) =
            locate_criteria(&succeeded(&format!("Here: {array}.")), &criteria, || false)
        else {
            panic!("a normal locator ended the pipeline");
        };
        assert_eq!(located.len(), 1);
        assert_eq!(located[0].criterion.id, "criterion_0");

        for unparsable in ["no array", "] backwards [", "[not json]"] {
            assert!(matches!(
                locate_criteria(&succeeded(unparsable), &criteria, || false),
                ControlFlow::Continue(located) if located.is_empty()
            ));
        }
    }

    /// The user's stop is seen from inside the async pipeline.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stopped_run_reads_as_stopped_in_the_multi_agent_pipeline() {
        let pg = crate::database::pg::PgDb::new_for_test().await;
        let conn = pg.pool.get().await.expect("PG pool");
        conn.batch_execute(
            "INSERT INTO task_runs (id, task_name, workflow_name, status) VALUES \
             ('stopped-run', 'fixture', 'w', 'stopped'), ('live-run', 'fixture', 'w', 'running')",
        )
        .await
        .expect("insert task_runs fixtures");
        assert!(run_is_stopped(&pg, "stopped-run"));
        assert!(!run_is_stopped(&pg, "live-run"));
        assert!(!run_is_stopped(&pg, "missing-run"));
    }
}
