/** Row order of the task run cost table. */

import type { TaskRunCostRow } from "./types";

export type SortField = "cost" | "calls" | "started_at";
export type SortDir = "asc" | "desc";

/**
 * A run of unknown cost is neither the cheapest nor the dearest, so it comes
 * last in both directions.
 */
export function sortTaskRuns(
  rows: TaskRunCostRow[],
  field: SortField,
  dir: SortDir,
): TaskRunCostRow[] {
  const sign = dir === "asc" ? 1 : -1;
  return [...rows].sort((a, b) => {
    switch (field) {
      case "cost":
        if (a.total_cost_usd === null || b.total_cost_usd === null) {
          return Number(a.total_cost_usd === null) - Number(b.total_cost_usd === null);
        }
        return sign * (a.total_cost_usd - b.total_cost_usd);
      case "calls":
        return sign * (a.call_count - b.call_count);
      case "started_at":
        return sign * a.started_at.localeCompare(b.started_at);
    }
  });
}
