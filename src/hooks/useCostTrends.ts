/**
 * useCostTrends
 *
 * Fetches the last 30 days of cost from the runner's own token-usage analytics
 * and computes a 7-day rolling average trend line client-side.
 */

import { useQuery } from "@tanstack/react-query";
import { getApiBase, tracedFetch } from "../lib/runner-api";
import { describeThrown } from "@/lib/utils";
import { sumCostProvenance } from "../components/cost-control/costProvenance";
import type { CostProvenance } from "../components/cost-control/types";
import { fillMissingDays } from "../components/llm-observability/dailySeries";
import type { DailyCostRow } from "../components/llm-observability/types";

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

export type TrendDirection = "up" | "down" | "flat";

/** Each figure uses the days of known cost and is `null` when there are none. */
export interface CostTrendStats {
  totalSpend: number | null;
  avgDailyCost: number | null;
  /** Also `null` when either of the two compared weeks has no known cost. */
  trendDirection: TrendDirection | null;
  /** Calls of unknown cost, missing from every figure above. */
  unpricedCalls: number;
  provenance: CostProvenance;
}

export interface CostTrendChartPoint {
  date: string;
  /** `null` on a day whose calls all have an unknown cost. */
  cost: number | null;
  unpricedCalls: number;
  calls: number;
  inputTokens: number;
  outputTokens: number;
  movingAvg: number | null;
}

export interface UseCostTrendsReturn {
  data: CostTrendChartPoint[];
  stats: CostTrendStats;
  loading: boolean;
  error: string | null;
  refetch: () => void;
}

// ---------------------------------------------------------------------------
// Query keys
// ---------------------------------------------------------------------------

export const costTrendKeys = {
  all: ["cost-trends"] as const,
  list: () => [...costTrendKeys.all, "list"] as const,
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/** The mean over the known values, or `null` when none is known. */
function meanOfKnown(values: (number | null)[]): number | null {
  const known = values.filter((v): v is number => v !== null);
  return known.length > 0 ? known.reduce((sum, v) => sum + v, 0) / known.length : null;
}

function computeMovingAverage(costs: (number | null)[], window: number): (number | null)[] {
  return costs.map((_, i) =>
    i < window - 1 ? null : meanOfKnown(costs.slice(i - window + 1, i + 1)),
  );
}

/** The last 7 days against the 7 before them. */
function computeTrendDirection(costs: (number | null)[]): TrendDirection | null {
  const recent = meanOfKnown(costs.slice(-7));
  const earlier = costs.slice(-14, -7);
  if (recent === null) return null;
  if (earlier.length === 0) return "flat";
  const previous = meanOfKnown(earlier);
  if (previous === null) return null;
  if (previous === 0) return recent > 0 ? "up" : "flat";

  const change = (recent - previous) / previous;
  if (change > 0.05) return "up";
  if (change < -0.05) return "down";
  return "flat";
}

/** The chart series and its stats, from the days the runner returned. */
export function buildCostTrends(rows: DailyCostRow[]): {
  data: CostTrendChartPoint[];
  stats: CostTrendStats;
} {
  const days = fillMissingDays(rows);
  const costs = days.map((d) => d.total_cost_usd);
  const movingAvgs = computeMovingAverage(costs, 7);
  const known = costs.filter((c): c is number => c !== null);

  return {
    data: days.map((d, i) => ({
      date: d.date,
      cost: d.total_cost_usd,
      unpricedCalls: d.unpriced_calls,
      calls: d.call_count,
      inputTokens: d.total_input_tokens,
      outputTokens: d.total_output_tokens,
      movingAvg: movingAvgs[i],
    })),
    stats: {
      totalSpend: known.length > 0 ? known.reduce((sum, c) => sum + c, 0) : null,
      avgDailyCost: meanOfKnown(costs),
      trendDirection: computeTrendDirection(costs),
      unpricedCalls: days.reduce((sum, d) => sum + d.unpriced_calls, 0),
      provenance: sumCostProvenance(days),
    },
  };
}

// ---------------------------------------------------------------------------
// Fetcher
// ---------------------------------------------------------------------------

export async function fetchCostTrends(): Promise<DailyCostRow[]> {
  const res = await tracedFetch(`${getApiBase()}/analytics/token-usage/daily?days=30`);
  if (!res.ok) {
    throw new Error(`Failed to fetch cost trends (HTTP ${res.status})`);
  }
  const body: { data: DailyCostRow[] } = await res.json();
  return body.data;
}

// ---------------------------------------------------------------------------
// Hook
// ---------------------------------------------------------------------------

export function useCostTrends(): UseCostTrendsReturn {
  const query = useQuery({
    queryKey: costTrendKeys.list(),
    queryFn: fetchCostTrends,
    staleTime: 60_000,
    refetchInterval: 120_000,
  });

  return {
    ...buildCostTrends(query.data ?? []),
    loading: query.isLoading,
    error: query.error ? describeThrown(query.error, "Failed to load cost trends") : null,
    refetch: query.refetch,
  };
}
