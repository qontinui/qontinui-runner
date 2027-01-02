import { afterEach, describe, expect, it, vi } from "vitest";

const tracedFetch = vi.fn();
vi.mock("../lib/runner-api", () => ({
  getApiBase: () => "http://runner",
  tracedFetch: (url: string) => tracedFetch(url),
}));

import type { DailyCostRow } from "../components/llm-observability/types";
import { buildCostTrends, fetchCostTrends } from "./useCostTrends";

const day = (date: string, total_cost_usd: number | null, unpriced_calls = 0): DailyCostRow => ({
  date,
  total_cost_usd,
  unpriced_calls,
  cost_provenance: { reported_rows: 1, estimated_rows: 0, unknown_rows: 0 },
  total_input_tokens: 1,
  total_output_tokens: 1,
  call_count: 1,
});
/** `count` consecutive days of one cost, starting on the given day of January. */
const days = (from: number, count: number, cost: number | null) =>
  Array.from({ length: count }, (_, i) =>
    day(`2026-01-${String(from + i).padStart(2, "0")}`, cost, cost === null ? 1 : 0),
  );

afterEach(() => tracedFetch.mockReset());

describe("fetchCostTrends", () => {
  it("reads the runner's daily token usage and unwraps its data", async () => {
    const rows = [day("2026-01-01", 1)];
    tracedFetch.mockResolvedValue({ ok: true, json: async () => ({ success: true, data: rows }) });
    expect(await fetchCostTrends()).toEqual(rows);
    expect(tracedFetch).toHaveBeenCalledWith("http://runner/analytics/token-usage/daily?days=30");
  });
});

describe("buildCostTrends", () => {
  it("gives no figure when no day has a known cost", () => {
    const { data, stats } = buildCostTrends(days(1, 14, null));
    expect(data.every((d) => d.cost === null && d.movingAvg === null)).toBe(true);
    expect(stats).toMatchObject({
      totalSpend: null,
      avgDailyCost: null,
      trendDirection: null,
      unpricedCalls: 14,
    });
  });

  it("leaves an unknown day out of every figure and plots a day without calls as 0", () => {
    const { data, stats } = buildCostTrends([
      day("2026-01-01", 0.0042),
      day("2026-01-02", null, 2),
      // No calls on the 3rd.
      day("2026-01-04", 0.0126, 1),
    ]);
    expect(data.map((d) => [d.date, d.cost])).toEqual([
      ["2026-01-01", 0.0042],
      ["2026-01-02", null],
      ["2026-01-03", 0],
      ["2026-01-04", 0.0126],
    ]);
    expect(stats.totalSpend).toBeCloseTo(0.0168, 10);
    expect(stats.avgDailyCost).toBeCloseTo(0.0056, 10);
    expect(stats.unpricedCalls).toBe(3);
  });

  it("averages a week over its known days", () => {
    const { data } = buildCostTrends([...days(1, 6, null), ...days(7, 1, 2)]);
    expect(data.map((d) => d.movingAvg)).toEqual([null, null, null, null, null, null, 2]);
  });

  it("compares two weeks only when both have a known cost", () => {
    const direction = (earlier: number | null, recent: number | null) =>
      buildCostTrends([...days(1, 7, earlier), ...days(8, 7, recent)]).stats.trendDirection;
    expect(direction(1, 2)).toBe("up");
    expect(direction(2, 1)).toBe("down");
    expect(direction(1, 1)).toBe("flat");
    expect(direction(null, 1)).toBeNull();
    expect(direction(1, null)).toBeNull();
  });
});
