// @vitest-environment jsdom
/** The run's cost: exact, labelled, and "unknown" rather than zero. */

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const totals = vi.fn<() => { cost_usd: number | null; unpriced_calls: number } | null>();
vi.mock("@/lib/runner-api", () => ({
  getApiBase: () => "http://runner",
  tracedFetch: async () => ({
    ok: true,
    json: async () => {
      const cost = totals();
      return {
        task_run_id: "r",
        phases: cost ? [{ phase: "agentic", input_tokens: 1, output_tokens: 1 }] : [],
        totals: { input_tokens: 1, output_tokens: 1, cost_usd: null, unpriced_calls: 0, ...cost },
      };
    },
  }),
}));

import { LIST_PRICE_EQUIVALENT } from "../cost-control/costProvenance";
import { RunDetailsSidebar } from "./RunDetailsSidebar";

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
});

async function render(cost: { cost_usd: number | null; unpriced_calls: number } | null) {
  totals.mockReturnValue(cost);
  await act(async () => {
    root.render(
      <RunDetailsSidebar
        taskRunId="r"
        isFinished={false}
        onContinueRun={() => {}}
        isContinuePending={false}
        additionalSessions={1}
        onAdditionalSessionsChange={() => {}}
      />,
    );
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  return container.textContent ?? "";
}

describe("RunDetailsSidebar cost", () => {
  it("shows a sub-cent total with its label", async () => {
    expect(await render({ cost_usd: 0.0084, unpriced_calls: 0 })).toContain(
      `Cost$0.0084 (${LIST_PRICE_EQUIVALENT})`,
    );
  });

  it("names the calls the total leaves out", async () => {
    expect(await render({ cost_usd: 1.23, unpriced_calls: 2 })).toContain(
      "Cost$1.23, 2 calls of unknown cost",
    );
  });

  it("is unknown, not zero, when no call has a known cost", async () => {
    const text = await render({ cost_usd: null, unpriced_calls: 1 });
    expect(text).toContain("Costunknown");
    expect(text).not.toContain(LIST_PRICE_EQUIVALENT);
    expect(text).not.toContain("$");
  });

  it("is absent for a run that made no calls", async () => {
    expect(await render(null)).not.toContain("Cost");
  });
});
