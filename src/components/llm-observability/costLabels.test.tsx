/**
 * The remaining AI-cost surfaces carry the list-price label beside their
 * figures (served policy production-and-cost
 * `per-task-cost-is-a-labelled-equivalent`). Static renders, as in
 * `cost-control/costLabels.test.tsx`; panels that load through a hook have it
 * mocked. The label sits outside the charts, so it shows without a hover.
 */

import type { ReactElement } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";

vi.mock("@qontinui/ui-bridge", async (original) => ({
  ...(await original<object>()),
  useUIElement: () => ({ ref: () => {} }),
  useUIComponent: () => ({}),
}));

const tokens = { total_input_tokens: 10, total_output_tokens: 5, call_count: 1 };
const allReported = { reported_rows: 1, estimated_rows: 0, unknown_rows: 0 };
const cost = {
  ...tokens,
  total_cost_usd: 1.25,
  unpriced_calls: 0,
  cost_provenance: allReported,
};
/** No call of known cost. */
const unpriced = {
  ...tokens,
  total_cost_usd: null,
  unpriced_calls: 1,
  cost_provenance: { ...allReported, reported_rows: 0, unknown_rows: 1 },
};
/** Four calls of $0.0042 and one of unknown cost. */
const partly = { ...cost, call_count: 5, total_cost_usd: 0.0168, unpriced_calls: 1 };

const trendRows = vi.fn<() => DailyCostRow[]>();
vi.mock("../../hooks/useCostTrends", async (original) => {
  const { buildCostTrends } = await original<typeof import("../../hooks/useCostTrends")>();
  const useCostTrends = () => ({
    ...buildCostTrends(trendRows()),
    loading: false,
    error: null,
    refetch: () => {},
  });
  return { useCostTrends };
});
vi.mock("@/hooks/usePromptVersions", () => ({
  usePromptVersion: () => ({
    data: {
      version_number: 1,
      content: "c",
      created_at: "2026-01-01",
      performance_metrics: { avg_cost: 1.25 },
    },
    isLoading: false,
    error: null,
  }),
  useCreatePromptVersion: () => ({ isPending: false }),
}));

import type { ExperimentResult, ExperimentResultsSummary } from "@/hooks/useEvaluationExperiments";
import { LIST_PRICE_EQUIVALENT } from "../cost-control/costProvenance";
import { ExperimentResults } from "../evaluation/ExperimentResults";
import { ProjectCard } from "../projects/ProjectCard";
import { PromptVersionDetail } from "../prompt-versions/PromptVersionDetail";
import { PerformanceInsights } from "../widgets/trace-viewer/PerformanceInsights";
import { SpanDetailPanel } from "../widgets/trace-viewer/SpanDetailPanel";
import { CostByModelChart } from "./CostByModelChart";
import { CostByPhaseChart } from "./CostByPhaseChart";
import { CostByTargetAppChart } from "./CostByTargetAppChart";
import { CostOverTimeChart } from "./CostOverTimeChart";
import { CostTrendChart } from "./CostTrendChart";
import { SummaryCards } from "./SummaryCards";
import { TaskRunCostTable } from "./TaskRunCostTable";
import { sortTaskRuns } from "./taskRunSort";
import type { DailyCostRow, TaskRunCostRow } from "./types";

const noop = () => {};

const summary = {
  ...cost,
  total_calls: 1,
  unique_models: 1,
  unique_providers: 1,
  avg_cost_per_call_usd: 1.25,
  avg_duration_ms: null,
};

const experiment: ExperimentResult = {
  id: "1",
  experiment_id: "e",
  input: "i",
  output: "o",
  scores: [],
  duration_ms: 1,
  cost_cents: 125,
  tokens_used: 1,
  created_at: "2026-01-01",
};
const experimentSummary: ExperimentResultsSummary = {
  avg_scores: {},
  total_cost_cents: 125,
  total_tokens: 1,
  total_duration_ms: 1,
  result_count: 1,
};

const projectCard = (spend7dUsd: number | undefined, spend7dUnpricedCalls?: number) => (
  <ProjectCard
    project={{ id: "p", name: "P" } as Parameters<typeof ProjectCard>[0]["project"]}
    snapshot={
      { processes: [], questions: [], spend7dUsd, spend7dUnpricedCalls } as unknown as Parameters<
        typeof ProjectCard
      >[0]["snapshot"]
    }
    onOpen={noop}
    onWorkOnIt={noop}
  />
);

/**
 * [name, element, how many times the label must appear, the figure beside it].
 * A chart draws nothing without a measured size, so its figure is `null` here.
 */
const surfaces: [string, ReactElement, number, string | null][] = [
  ["SummaryCards", <SummaryCards summary={summary} />, 2, "$1.25"],
  [
    "CostByModelChart",
    <CostByModelChart data={[{ ...cost, model_used: "m", avg_duration_ms: null }]} />,
    1,
    null,
  ],
  ["CostByPhaseChart", <CostByPhaseChart data={[{ ...cost, phase: "p" }]} />, 1, null],
  [
    "CostByTargetAppChart",
    <CostByTargetAppChart data={[{ ...cost, target_app: "a", avg_duration_ms: null }]} />,
    1,
    null,
  ],
  ["CostOverTimeChart", <CostOverTimeChart data={[{ ...cost, date: "2026-01-01" }]} />, 1, null],
  ["CostTrendChart", <CostTrendChart />, 1, "$1.25"],
  [
    "TaskRunCostTable",
    <TaskRunCostTable data={[{ ...cost, task_run_id: "run-1", started_at: "2026-01-01" }]} />,
    1,
    "$1.25",
  ],
  [
    "PromptVersionDetail",
    <PromptVersionDetail templateId="t" versionNumber={1} onBack={noop} onRestored={noop} />,
    1,
    "$1.2500",
  ],
  [
    "ExperimentResults",
    <ExperimentResults
      results={[experiment]}
      summary={experimentSummary}
      isLoading={false}
      error={null}
    />,
    2,
    "$1.25",
  ],
  [
    "PerformanceInsights",
    <PerformanceInsights
      insights={
        {
          spanCount: 1,
          totalDurationMs: 1,
          errorCount: 0,
          slowestSpan: null,
          phaseBreakdown: {},
        } as unknown as Parameters<typeof PerformanceInsights>[0]["insights"]
      }
      tokenInsights={
        { totalInputTokens: 1, totalOutputTokens: 1, totalCostCents: 125 } as Parameters<
          typeof PerformanceInsights
        >[0]["tokenInsights"]
      }
    />,
    1,
    "$1.2500",
  ],
  [
    "SpanDetailPanel",
    <SpanDetailPanel
      span={
        {
          span_id: "s",
          name: "qontinui.ai.session",
          success: true,
          start_time: "2026-01-01",
          input_tokens: 1,
          output_tokens: 1,
          cost_cents: 125,
        } as unknown as Parameters<typeof SpanDetailPanel>[0]["span"]
      }
      onClose={noop}
    />,
    1,
    "$1.2500",
  ],
  // Once beside the figure, once in its tooltip.
  ["ProjectCard", projectCard(1.25), 2, "$1.25"],
];

beforeEach(() => trendRows.mockReturnValue([{ ...cost, date: "2026-01-01" }]));

describe("AI cost surfaces are labelled", () => {
  it.each(surfaces)("%s", (_name, element, count, figure) => {
    const html = renderToStaticMarkup(element);
    expect(html.split(LIST_PRICE_EQUIVALENT)).toHaveLength(count + 1);
    if (figure) expect(html).toContain(figure);
  });

  it("ProjectCard shows neither figure nor label when spend was not measured", () => {
    const html = renderToStaticMarkup(projectCard(undefined));
    expect(html).not.toContain("$");
    expect(html).not.toContain(LIST_PRICE_EQUIVALENT);
  });
});

describe("ProjectCard weekly spend", () => {
  it("names the calls a figure leaves out", () => {
    expect(renderToStaticMarkup(projectCard(1.23, 2))).toContain(
      "$1.23 this week, 2 calls of unknown cost",
    );
  });

  it("is unknown, not zero, when no call has a known cost", () => {
    const html = renderToStaticMarkup(projectCard(undefined, 2));
    expect(html).toContain("spend unknown this week");
    expect(html).not.toContain("$");
    expect(html).not.toContain(LIST_PRICE_EQUIVALENT);
  });
});

describe("LLM observability says what is not known", () => {
  const text = (element: ReactElement) => renderToStaticMarkup(element).replace(/<[^>]+>/g, "|");

  it("SummaryCards: an unknown total is not zero", () => {
    const html = text(
      <SummaryCards summary={{ ...summary, ...unpriced, avg_cost_per_call_usd: null }} />,
    );
    expect(html.split("|unknown|")).toHaveLength(3);
    expect(html).toContain("|1 call of unknown cost · recorded calls · ");
    expect(html).toContain("provenance unknown");
    expect(html).not.toContain("$");
  });

  it("SummaryCards: a sub-cent total is not zero, and says what it leaves out", () => {
    const html = text(
      <SummaryCards
        summary={{ ...summary, ...partly, total_calls: 5, avg_cost_per_call_usd: 0.0042 }}
      />,
    );
    expect(html).toContain("|$0.02|");
    expect(html).toContain("|$0.0042|");
    expect(html).toContain("|1 call of unknown cost · recorded calls · ");
    expect(html).toContain(`${LIST_PRICE_EQUIVALENT} · reported`);
  });

  it("TaskRunCostTable: shows unknown costs and sorts them last in both directions", () => {
    const rows: TaskRunCostRow[] = [
      { ...unpriced, task_run_id: "unknown-run", started_at: "2026-01-01" },
      { ...partly, task_run_id: "partly-run", started_at: "2026-01-01" },
      { ...cost, task_run_id: "dear-run", started_at: "2026-01-01" },
    ];
    const html = text(<TaskRunCostTable data={rows} />);
    expect(html).toContain("|unknown|");
    expect(html).toContain("|$0.02, 1 call of unknown cost|");
    expect(html.match(/(unknown|partly|dear)-run/g)).toEqual([
      "dear-run",
      "partly-run",
      "unknown-run",
    ]);
    expect(sortTaskRuns(rows, "cost", "asc").map((r) => r.task_run_id)).toEqual([
      "partly-run",
      "dear-run",
      "unknown-run",
    ]);
  });

  it("CostTrendChart: unknown stats, then a partly priced total", () => {
    trendRows.mockReturnValue([{ ...unpriced, date: "2026-01-01" }]);
    expect(text(<CostTrendChart />).match(/unknown/g)?.length).toBeGreaterThanOrEqual(3);
    expect(text(<CostTrendChart />)).not.toContain("$");
    trendRows.mockReturnValue([{ ...partly, date: "2026-01-01" }]);
    expect(text(<CostTrendChart />)).toContain("$0.02, 1 call of unknown cost");
  });
});
