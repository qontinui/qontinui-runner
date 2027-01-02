/**
 * LLM Observability Dashboard Types
 *
 * TypeScript interfaces for the LLM token usage and cost analytics data
 * returned by Tauri backend commands.
 */

import type { CostProvenance } from "../cost-control/types";

/** What a group of calls cost. Every row below carries one. */
export interface CostTotal {
  /** Sum over the calls of known cost; `null` when there are none. */
  total_cost_usd: number | null;
  /** Calls of unknown cost, which `total_cost_usd` does not include. */
  unpriced_calls: number;
  cost_provenance: CostProvenance;
}

export interface TokenUsageSummary extends CostTotal {
  total_input_tokens: number;
  total_output_tokens: number;
  total_calls: number;
  unique_models: number;
  unique_providers: number;
  /** Averaged over the calls of known cost; `null` when there are none. */
  avg_cost_per_call_usd: number | null;
  avg_duration_ms: number | null;
}

export interface DailyCostRow extends CostTotal {
  date: string;
  total_input_tokens: number;
  total_output_tokens: number;
  call_count: number;
}

export interface ModelCostRow extends CostTotal {
  model_used: string;
  total_input_tokens: number;
  total_output_tokens: number;
  call_count: number;
  avg_duration_ms: number | null;
}

export interface PhaseCostRow extends CostTotal {
  phase: string;
  total_input_tokens: number;
  total_output_tokens: number;
}

export interface ProviderLatencyRow {
  provider_used: string;
  avg_duration_ms: number;
  min_duration_ms: number;
  max_duration_ms: number;
  call_count: number;
}

export interface TaskRunCostRow extends CostTotal {
  task_run_id: string;
  total_input_tokens: number;
  total_output_tokens: number;
  call_count: number;
  started_at: string;
}

export interface TargetAppCostRow extends CostTotal {
  target_app: string;
  total_input_tokens: number;
  total_output_tokens: number;
  call_count: number;
  avg_duration_ms: number | null;
}

/** Time range options for the LLM analytics dashboard */
export type LlmTimeRange = "1d" | "7d" | "30d" | "all";

export const LLM_TIME_RANGE_LABELS: Record<LlmTimeRange, string> = {
  "1d": "Last 24 hours",
  "7d": "Last 7 days",
  "30d": "Last 30 days",
  all: "All time",
};
