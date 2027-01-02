// @vitest-environment jsdom
/**
 * Every cost figure outside the Cost Control panel carries the list-price
 * label too (served policy production-and-cost
 * `per-task-cost-is-a-labelled-equivalent`), and a cost nothing measured is
 * never shown as $0. The panels load through `invoke` / hooks, so they are
 * mounted for real with those mocked.
 */

import { act, createElement, type ComponentType } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const responses: Record<string, unknown> = {};
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (command: string) =>
    command in responses
      ? Promise.resolve(responses[command])
      : Promise.reject(new Error(`unexpected command ${command}`)),
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: () => Promise.resolve(() => {}) }));

const canaryList = vi.fn();
vi.mock("../../hooks/usePromptCanary", () => ({
  usePromptCanaryList: () => canaryList(),
  useCreatePromptCanary: () => ({}),
}));
const runCost = vi.fn();
vi.mock("../../hooks/useRunCostSummary", () => ({ useRunCostSummary: () => runCost() }));
const strategies = vi.fn<() => unknown[]>();
vi.mock("@/lib/traced-fetch", () => ({
  tracedFetch: (url: string) =>
    Promise.resolve({
      ok: true,
      json: () =>
        Promise.resolve({ success: true, data: url.endsWith("/strategies") ? strategies() : null }),
    }),
}));

import { LIST_PRICE_EQUIVALENT } from "../cost-control/costProvenance";
import { OnlineLearningDashboard } from "../online-learning/OnlineLearningDashboard";
import { RunCostBreakdown } from "../run-recap/RunCostBreakdown";
import { AgentEffectivenessPanel } from "./AgentEffectivenessPanel";
import { CanaryStatusPanel } from "./CanaryStatusPanel";
import { CostEffectivenessPanel } from "./CostEffectivenessPanel";
import { FailureAnalysisSection } from "./FailureAnalysisSection";
import { ProgressTab } from "./ProgressTab";
import { PromptCanaryPanel } from "./PromptCanaryPanel";
import { PromptOptimizationTab } from "./PromptOptimizationTab";
import { RecommendationsTab } from "./RecommendationsTab";
import { RegressionAlertBanner } from "./RegressionAlertBanner";

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  for (const key of Object.keys(responses)) delete responses[key];
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
  vi.restoreAllMocks();
});

/** Mount, then let the deferred first load (timer + promises) settle. */
async function mount<P extends object>(component: ComponentType<P>, props: P): Promise<string> {
  act(() => root.render(createElement(component, props)));
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 20));
  });
  return container.textContent ?? "";
}

describe("cost labels outside cost-control", () => {
  it("RunCostBreakdown labels the total and the per-model column", async () => {
    runCost.mockReturnValue({
      loading: false,
      error: null,
      data: {
        run_id: "r",
        total_tokens_input: 10,
        total_tokens_output: 5,
        total_cost_usd: 1.25,
        llm_action_count: 1,
        per_model: [
          {
            model: "m",
            provider: "p",
            tokens_input: 10,
            tokens_output: 5,
            cost_usd: 1.25,
            action_count: 1,
          },
        ],
      },
    });
    const text = await mount(RunCostBreakdown, { runId: "r" });
    expect(text).toContain(`$1.25(${LIST_PRICE_EQUIVALENT})`);
    expect(text).toContain(`Cost${LIST_PRICE_EQUIVALENT}`);
  });

  it("AgentEffectivenessPanel labels the total and each average", async () => {
    responses.get_agent_effectiveness = [
      {
        agent_type: "locator",
        run_count: 2,
        success_count: 2,
        failure_count: 0,
        avg_duration_ms: 1000,
        avg_cost_usd: 0.5,
        avg_tokens_in: 1,
        avg_tokens_out: 1,
      },
    ];
    expect(await mount(AgentEffectivenessPanel, {})).toContain(`$1.00 (${LIST_PRICE_EQUIVALENT})`);
    expect(container.textContent).toContain(`Avg costs: ${LIST_PRICE_EQUIVALENT}`);
    expect(container.textContent).toContain("Avg Cost$0.5000");
  });

  it("CanaryStatusPanel labels the cost delta", async () => {
    responses.get_canary_rollouts = [
      {
        id: "c",
        recommendation_id: "rec",
        percentage: 10,
        baseline_run_count: 1,
        canary_run_count: 1,
        baseline_metrics_json: "{}",
        canary_metrics_json: JSON.stringify({
          success_count: 1,
          failure_count: 0,
          cost_delta_pct: 12.5,
        }),
      },
    ];
    expect(await mount(CanaryStatusPanel, {})).toContain(
      `Cost Delta (${LIST_PRICE_EQUIVALENT})+12.5%`,
    );
  });

  it("CostEffectivenessPanel labels the cost axis and the point tooltip", async () => {
    responses.get_agent_cost_effectiveness = [
      {
        agent_type: "locator",
        period_label: "w1",
        avg_cost_usd: 0.25,
        success_rate: 90,
        run_count: 3,
      },
    ];
    expect(await mount(CostEffectivenessPanel, {})).toContain(
      `Avg Cost (USD, ${LIST_PRICE_EQUIVALENT})`,
    );
    const point = container.querySelector("circle");
    act(() => {
      point?.dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
    });
    const tooltip = container.querySelector("g[pointer-events='none']");
    expect(tooltip?.textContent).toContain("$0.2500");
    expect(tooltip?.textContent).toContain(LIST_PRICE_EQUIVALENT);
  });

  it("FailureAnalysisSection labels the average cost column", async () => {
    responses.get_meta_optimizer_failure_analysis = {
      period_days: 30,
      total_runs: 2,
      failed_runs: 1,
      failure_rate: 50,
      abort_reasons: [],
      verification_failures: [],
      finding_distribution: [],
      severity_distribution: [],
      reflection_fix_effectiveness: [],
      generation_quality: {
        total_feedback: 0,
        edits: 0,
        deletes: 0,
        avg_rating: null,
        most_edited_fields: [],
        delete_reasons: [],
      },
      pipeline_agent_failures: [
        {
          agent_type: "locator",
          total_runs: 2,
          failures: 1,
          failure_rate: 50,
          avg_duration_ms: 10,
          avg_cost_usd: 0.75,
        },
      ],
      recurring_issues: [],
    };
    const text = await mount(FailureAnalysisSection, {});
    expect(text).toContain("$0.75");
    expect(text).toContain(`Avg Cost${LIST_PRICE_EQUIVALENT}`);
  });

  it("PromptCanaryPanel labels its costs and shows no $0 for an arm with no runs", async () => {
    const ran = {
      success_count: 2,
      failure_count: 0,
      total_cost_usd: 1,
      total_duration_ms: 10,
      run_count: 2,
    };
    const canary = {
      id: "c",
      template_id: "t",
      baseline_version: 1,
      candidate_version: 2,
      traffic_pct: 10,
      status: "active",
      baseline_metrics: ran,
      candidate_metrics: { ...ran, success_count: 0, total_cost_usd: 0, run_count: 0 },
      p_value: null,
      verdict: null,
    };
    canaryList.mockReturnValue({ canaries: [canary], loading: false, error: null });
    const text = await mount(PromptCanaryPanel, {});
    expect(text).toContain("$0.5000");
    expect(text).toContain(`Costs: ${LIST_PRICE_EQUIVALENT}`);
    expect(text).not.toContain("$0.0000");
    // The cost delta reads "-"; the -100.0% after it is the latency column.
    expect(text).toContain("Delta-100.0pp--100.0%");
  });

  it("OnlineLearningDashboard labels a strategy's cost, and an unmeasured one is unknown", async () => {
    const strategy = (id: string, stats: object) => ({
      id,
      name: id,
      description: "",
      status: "active",
      components: "{}",
      stats: JSON.stringify(stats),
      provenance: "{}",
    });
    strategies.mockReturnValue([
      strategy("used", { times_selected: 1, times_succeeded: 1, avg_cost_usd: 0.4 }),
      strategy("never-selected", { times_selected: 0, avg_cost_usd: 0 }),
      strategy("no-cost", { times_selected: 1 }),
    ]);
    await mount(OnlineLearningDashboard, {});
    const tab = [...container.querySelectorAll("button")].find(
      (b) => b.textContent === "Strategies",
    );
    act(() => tab?.click());
    const text = container.textContent ?? "";
    expect(text).toContain(`Avg Cost: $0.40 (${LIST_PRICE_EQUIVALENT})`);
    expect(text.match(/Avg Cost: unknown/g)).toHaveLength(2);
    expect(text).not.toContain("$0.00");
  });

  it("ProgressTab labels the average cost, with and without a baseline", async () => {
    const metrics = {
      success_rate: 1,
      avg_duration_secs: 1,
      avg_iterations: 1,
      avg_cost_cents: 125,
      total_runs: 1,
      successful_runs: 1,
      failed_runs: 0,
      partial_runs: 0,
    };
    const summary = {
      baseline: metrics,
      current: metrics,
      delta: { success_rate_delta: 0, duration_delta: 0, iterations_delta: 0, cost_delta: 0 },
      snapshots: [],
      applied_recommendations_count: 0,
    };
    // The tab's nested panels load on their own; their rejected calls are not under test.
    vi.spyOn(console, "error").mockImplementation(() => {});
    responses.get_meta_optimizer_progress = summary;
    expect(await mount(ProgressTab, {})).toContain(`Avg Cost (${LIST_PRICE_EQUIVALENT})$1.25`);
    act(() => root.unmount());
    root = createRoot(container);
    responses.get_meta_optimizer_progress = { ...summary, baseline: null, delta: null };
    expect(await mount(ProgressTab, {})).toContain(`Avg Cost: $1.25 (${LIST_PRICE_EQUIVALENT})`);
  });

  it("ProgressTab shows an average over no runs as unknown, with no delta", async () => {
    const metrics = {
      success_rate: 1,
      avg_duration_secs: 1,
      avg_iterations: 1,
      avg_cost_cents: 125,
      total_runs: 1,
      successful_runs: 1,
      failed_runs: 0,
      partial_runs: 0,
    };
    vi.spyOn(console, "error").mockImplementation(() => {});
    responses.get_meta_optimizer_progress = {
      baseline: { ...metrics, total_runs: 0, avg_cost_cents: 0 },
      current: metrics,
      delta: { success_rate_delta: 0, duration_delta: 0, iterations_delta: 0, cost_delta: 125 },
      snapshots: [],
      applied_recommendations_count: 0,
    };
    const text = await mount(ProgressTab, {});
    expect(text).toContain("$1.25Baseline: unknown--");
    expect(text).not.toContain("$0.00");
  });

  it("ProgressTab shows an unpriced average as unknown, and a sub-cent one exactly", async () => {
    const metrics = {
      success_rate: 1,
      avg_duration_secs: 1,
      avg_iterations: 1,
      avg_cost_cents: null,
      total_runs: 1,
      successful_runs: 1,
      failed_runs: 0,
      partial_runs: 0,
    };
    vi.spyOn(console, "error").mockImplementation(() => {});
    responses.get_meta_optimizer_progress = {
      baseline: metrics,
      current: { ...metrics, avg_cost_cents: 0.42 },
      delta: { success_rate_delta: 0, duration_delta: 0, iterations_delta: 0, cost_delta: null },
      snapshots: [],
      applied_recommendations_count: 0,
    };
    const text = await mount(ProgressTab, {});
    expect(text).toContain("$0.0042Baseline: unknown--");
    expect(text).not.toContain("$0.00B");
  });

  it.each([
    [-0.42, "\u2193 -$0.0042"],
    [-0.001, "\u2193 >-$0.0001"],
    [125, "\u2191 $1.25"],
    [0, "--"],
  ])("ProgressTab shows a cost delta of %s cents in dollars", async (cost_delta, shown) => {
    const metrics = {
      success_rate: 1,
      avg_duration_secs: 1,
      avg_iterations: 1,
      avg_cost_cents: 200,
      total_runs: 1,
      successful_runs: 1,
      failed_runs: 0,
      partial_runs: 0,
    };
    vi.spyOn(console, "error").mockImplementation(() => {});
    responses.get_meta_optimizer_progress = {
      baseline: metrics,
      current: metrics,
      delta: { success_rate_delta: 0, duration_delta: 0, iterations_delta: 0, cost_delta },
      snapshots: [],
      applied_recommendations_count: 0,
    };
    expect(await mount(ProgressTab, {})).toContain(`$2.00Baseline: $2.00${shown}`);
  });

  it("RecommendationsTab labels an applied recommendation's cost delta", async () => {
    responses.get_meta_optimizer_recommendations = [
      {
        id: "rec",
        optimizer_type: "x",
        recommendation_type: "x",
        target_agent: null,
        title: "T",
        description: "",
        confidence: 1,
        status: "applied",
        outcome_after_apply: JSON.stringify({ verdict: "improved", cost_delta_usd: 0.25 }),
        created_at: "2026-01-01",
      },
    ];
    await mount(RecommendationsTab, {});
    const row = [...container.querySelectorAll<HTMLElement>("[role='button']")].find((e) =>
      e.textContent?.includes("T"),
    );
    act(() => row?.click());
    expect(container.textContent).toContain(`Cost: +$0.2500 (${LIST_PRICE_EQUIVALENT})`);
  });

  it("RegressionAlertBanner labels a regressed recommendation's cost delta", async () => {
    responses.get_recommendation_outcomes = [
      {
        id: "rec",
        title: "T",
        target_agent: null,
        outcome_parsed: { verdict: "regressed", cost_delta_usd: 0.25 },
      },
    ];
    await mount(RegressionAlertBanner, {});
    act(() => container.querySelector<HTMLElement>("[role='button']")?.click());
    expect(container.textContent).toContain(`Cost: +$0.2500 (${LIST_PRICE_EQUIVALENT})`);
  });

  it("PromptOptimizationTab labels a prompt group's mean cost, or says it is unknown", async () => {
    responses.get_prompt_optimization_status = {
      prompt_groups: [
        {
          phase: "setup",
          agent_type: "locator",
          sample_count: 1,
          mean_score: 1,
          failure_rate: 0,
          mean_iterations: 1,
          mean_cost: 0.0123,
          latest_prompt_text: "",
        },
        {
          phase: "agentic",
          agent_type: "unpriced",
          sample_count: 1,
          mean_score: 1,
          failure_rate: 0,
          mean_iterations: 1,
          mean_cost: null,
          latest_prompt_text: "",
        },
      ],
      active_canaries: [],
      evolution_history: [],
    };
    await mount(PromptOptimizationTab, {});
    const group = [...container.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("setup/locator"),
    );
    act(() => group?.click());
    expect(container.textContent).toContain(`Mean cost: $0.0123 (${LIST_PRICE_EQUIVALENT})`);
    const unpriced = [...container.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("agentic/unpriced"),
    );
    act(() => unpriced?.click());
    expect(container.textContent).toContain("Mean cost: unknown");
  });
});
