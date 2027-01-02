/**
 * Cost Control over calls of unknown cost: the total, the phase chart and the
 * insights say "unknown" and never $0.00. The dashboard query and the chart
 * library are mocked; the chart mock renders the tooltip of every bar.
 */

import { cloneElement, type ReactElement, type ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";

const dashboard = vi.fn<() => CostDashboard>();
vi.mock("@tanstack/react-query", async (original) => ({
  ...(await original<object>()),
  useQuery: ({ queryKey }: { queryKey: string[] }) => ({
    data: queryKey[0] === "cost-dashboard" ? dashboard() : [],
    isLoading: false,
  }),
}));
vi.mock("../../hooks/useCostControl", () => ({
  useCostControl: () => ({
    dashboard: dashboard(),
    activeBudget: null,
    costEvents: [],
    budgetWarnings: [],
    anomalies: [],
    isLoading: false,
    status: { isError: false, errors: [] },
    refresh: () => {},
  }),
}));

let bars: object[] = [];
vi.mock("recharts", () => {
  const Nothing = () => null;
  const Pass = ({ children }: { children?: ReactNode }) => <>{children}</>;
  return {
    ResponsiveContainer: Pass,
    BarChart: ({ data, children }: { data: object[]; children: ReactNode }) => {
      bars = data;
      return <>{children}</>;
    },
    Tooltip: ({ content }: { content: ReactElement<{ active: boolean; payload: object[] }> }) => (
      <>
        {bars.map((bar, i) => (
          <i key={i}>{cloneElement(content, { active: true, payload: [{ payload: bar }] })}</i>
        ))}
      </>
    ),
    XAxis: ({ tickFormatter }: { tickFormatter: (v: number) => string }) => (
      <>tick {tickFormatter(0.0042)}</>
    ),
    YAxis: Nothing,
    Legend: Nothing,
    Bar: Nothing,
  };
});

import CostControlPanel from "./CostControlPanel";
import { CostRecommendations } from "./CostRecommendations";
import { PhaseBreakdownChart } from "./PhaseBreakdownChart";
import type { CostDashboard, PhaseCostBreakdown } from "./types";

const provenance = { reported_rows: 1, estimated_rows: 0, unknown_rows: 0 };
const phase = (name: string, cost_usd: number | null, unpriced_calls = 0): PhaseCostBreakdown => ({
  phase: name,
  input_tokens: 1,
  output_tokens: 1,
  cache_creation_tokens: 0,
  cache_read_tokens: 0,
  cost_usd,
  unpriced_calls,
  cost_provenance: provenance,
});
const over = (
  total_cost_usd: number | null,
  per_phase_breakdown: PhaseCostBreakdown[],
): CostDashboard => ({
  total_cost_usd,
  unpriced_calls: per_phase_breakdown.reduce((n, p) => n + p.unpriced_calls, 0),
  cost_provenance: provenance,
  total_tokens: 1,
  cache_hit_rate: 0.2,
  cache_savings_usd: 0.0042,
  per_phase_breakdown,
  budget_utilization: null,
});
const text = (element: ReactElement) =>
  renderToStaticMarkup(element)
    .replace(/<[^>]+>/g, "|")
    .replace(/&quot;/g, '"');

const onlyUnpriced = over(null, [phase("setup", null, 2), phase("agentic", null, 1)]);
const mixed = over(0.0084, [phase("setup", null, 2), phase("agentic", 0.0084, 1)]);

beforeEach(() => dashboard.mockReset());

describe("Cost Control over unpriced calls", () => {
  it("the total is unknown when no call is priced, and otherwise says what it leaves out", () => {
    dashboard.mockReturnValue(onlyUnpriced);
    expect(text(<CostControlPanel />)).toMatch(/Total Cost\|+unknown\|/);
    dashboard.mockReturnValue(mixed);
    expect(text(<CostControlPanel />)).toMatch(/Total Cost\|+\$0\.0084, 3 calls of unknown cost\|/);
  });

  it("the phase chart puts an unknown phase last and names it in the tooltip", () => {
    const html = text(<PhaseBreakdownChart data={mixed.per_phase_breakdown} />);
    expect(html).toContain("tick $0.0042");
    expect(html).toContain("Cost: $0.0084, 1 call of unknown cost (");
    expect(html).toContain("Cost: unknown|");
    expect(html.indexOf("|agentic|")).toBeLessThan(html.indexOf("|setup|"));
  });

  it("the dominant-phase insight needs a known cost", () => {
    dashboard.mockReturnValue(onlyUnpriced);
    expect(text(<CostRecommendations />)).not.toContain("dominates spending");
    dashboard.mockReturnValue(mixed);
    const html = text(<CostRecommendations />);
    expect(html).toContain('"agentic" phase dominates spending');
    expect(html).toContain("100% of the known cost ($0.0084, ");
  });
});
