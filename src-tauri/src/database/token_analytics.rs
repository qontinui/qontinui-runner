//! Token usage analytics queries.
//!
//! Provides aggregated analytics on AI token usage and costs from the
//! `phase_token_usage` table. Used by the LLM Observability dashboard.

use crate::commands::cost_dashboard::CostProvenance;
use serde::{Deserialize, Serialize};

/// What a group of `phase_token_usage` rows cost, flattened into each row type
/// below.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CostTotal {
    /// The sum over the priced calls, at micro-USD precision. `None` when no
    /// call in the group has a known cost: unknown, which is not zero.
    pub total_cost_usd: Option<f64>,
    /// Calls whose cost nothing recorded. They are missing from
    /// `total_cost_usd`, so a non-zero count means that figure is incomplete.
    pub unpriced_calls: u64,
    /// Where the recorded costs came from, counted in rows.
    pub cost_provenance: CostProvenance,
}

/// Daily cost aggregation row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyCostRow {
    pub date: String,
    #[serde(flatten)]
    pub cost: CostTotal,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub call_count: u64,
}

/// Cost aggregation by model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelCostRow {
    pub model_used: String,
    #[serde(flatten)]
    pub cost: CostTotal,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub call_count: u64,
    pub avg_duration_ms: Option<u64>,
}

/// Cost aggregation by workflow phase.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhaseCostRow {
    pub phase: String,
    #[serde(flatten)]
    pub cost: CostTotal,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
}

/// Latency stats by provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderLatencyRow {
    pub provider_used: String,
    pub avg_duration_ms: u64,
    pub min_duration_ms: u64,
    pub max_duration_ms: u64,
    pub call_count: u64,
}

/// Per-task-run cost aggregation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRunCostRow {
    pub task_run_id: String,
    #[serde(flatten)]
    pub cost: CostTotal,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub call_count: u64,
    pub started_at: String,
}

/// Cost aggregation by target app (UI Bridge automation target).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetAppCostRow {
    pub target_app: String,
    #[serde(flatten)]
    pub cost: CostTotal,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub call_count: u64,
    pub avg_duration_ms: Option<u64>,
}

/// Cost aggregation by target page URL.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetPageCostRow {
    pub target_page_url: String,
    #[serde(flatten)]
    pub cost: CostTotal,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub call_count: u64,
}

/// Overall token usage summary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenUsageSummary {
    #[serde(flatten)]
    pub cost: CostTotal,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_calls: u64,
    pub unique_models: u64,
    pub unique_providers: u64,
    /// Averaged over the priced calls only; `None` when there are none.
    pub avg_cost_per_call_usd: Option<f64>,
    pub avg_duration_ms: Option<f64>,
}
