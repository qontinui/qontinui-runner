/**
 * The remaining AI-cost surfaces carry the list-price label beside their
 * figures (served policy production-and-cost
 * `per-task-cost-is-a-labelled-equivalent`). Static renders, as in
 * `cost-control/costLabels.test.tsx`; panels that load through a hook have it
 * mocked. The label sits outside the charts, so it shows without a hover.
 */

import type { ReactElement } from "react";
import { describe, expect, it, vi } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";

vi.mock("@qontinui/ui-bridge", async (original) => ({
  ...(await original<object>()),
  useUIElement: () => ({ ref: () => {} }),
  useUIComponent: () => ({}),
}));

const tokens = { total_input_tokens: 10, total_output_tokens: 5, call_count: 1 };
const cost = { ...tokens, total_cost_cents: 125 };

const queryRow = {
  task_run_id: "run-1",
  target_page_url: "/p",
  total_cost_cents: 125,
  avg_cost_per_call_cents: 125,
  cost_per_interaction_cents: 125,
  successful_interactions: 1,
  call_count: 1,
};
vi.mock("@tanstack/react-query", async (original) => ({
  ...(await original<object>()),
  useQuery: () => ({ data: [queryRow], isLoading: false }),
}));
vi.mock("../../hooks/useCostTrends", () => ({
  useCostTrends: () => ({
    data: [
      {
        date: "2026-01-01",
        cost: 1.25,
        calls: 1,
        inputTokens: 1,
        outputTokens: 1,
        movingAvg: null,
      },
    ],
    stats: { totalSpend: 1.25, avgDailyCost: 1.25, trendDirection: "flat" },
    loading: false,
    error: null,
    refetch: () => {},
  }),
}));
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
import { CostPerInteractionChart } from "./CostPerInteractionChart";
import { CostTrendChart } from "./CostTrendChart";
import { PageComplexityTable } from "./PageComplexityTable";
import { SummaryCards } from "./SummaryCards";
import { TaskRunCostTable } from "./TaskRunCostTable";

const noop = () => {};

const summary = {
  ...tokens,
  total_cost_cents: 125,
  total_calls: 1,
  unique_models: 1,
  unique_providers: 1,
  avg_cost_per_call_cents: 125,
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

const projectCard = (spend7dUsd: number | undefined) => (
  <ProjectCard
    project={{ id: "p", name: "P" } as Parameters<typeof ProjectCard>[0]["project"]}
    snapshot={
      { processes: [], questions: [], spend7dUsd } as unknown as Parameters<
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
  ["CostPerInteractionChart", <CostPerInteractionChart />, 1, null],
  ["PageComplexityTable", <PageComplexityTable />, 1, "$1.25"],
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
  ["ProjectCard", projectCard(1.25), 1, "$1.25"],
];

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
