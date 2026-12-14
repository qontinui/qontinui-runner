/**
 * `ai_assert_batch` answers the SDK's three-state fold (`foldOutcomes`), not a
 * boolean: any failed -> failed, else any unknown -> unknown, and an EMPTY
 * batch is `unknown(no_results)` -- nothing was checked, so nothing passed.
 */

import { describe, it, expect, vi, beforeEach } from "vitest";

// The hook is a `useCallback`; outside a React render it is the callback itself.
vi.mock("react", async (importOriginal) => ({
  ...(await importOriginal<typeof import("react")>()),
  useCallback: <T>(fn: T) => fn,
}));

// Each assertion's verdict comes from this queue, in order.
const verdicts: Array<{ outcome: "passed" | "failed" | "unknown"; code?: string }> = [];

vi.mock("@qontinui/ui-bridge/ai", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@qontinui/ui-bridge/ai")>()),
  parseNLAssertion: () => ({ target: "t", type: "visible", expected: true }),
  AssertionExecutor: class {
    updateElements(): void {}
    async assert() {
      return {
        target: "t",
        targetDescription: "t",
        expected: true,
        actual: true,
        ...verdicts.shift()!,
      };
    }
  },
}));

// Aliased to a non-hook name: outside a render (see the mock above) it is a
// plain factory, and the alias keeps react-hooks/rules-of-hooks from reading
// these test helpers as hook call sites.
import { useAISearchEvents as createAISearchHandler } from "./useAISearchEvents";
import type { UIBridgeEventContext, UIBridgeRequestPayload } from "./types";

beforeEach(() => {
  verdicts.length = 0;
});

function makeDispatcher() {
  const sendResponse = vi.fn(async () => {});
  const context = {
    bridgeRef: { current: { discover: async () => ({ elements: [] }) } },
    sendResponse,
  } as unknown as Pick<UIBridgeEventContext, "bridgeRef" | "sendResponse">;
  return { handle: createAISearchHandler(context), sendResponse };
}

async function send(params: Record<string, unknown>) {
  const { handle, sendResponse } = makeDispatcher();
  const handled = await handle({
    requestId: "r",
    type: "ai_assert_batch",
    params,
  } as unknown as UIBridgeRequestPayload);
  expect(handled).toBe(true);
  return (
    sendResponse.mock.calls[0] as unknown as [
      { success: boolean; error?: string; data: Record<string, unknown> },
    ]
  )[0];
}

async function batch(assertions: string[], mode?: unknown) {
  const reply = await send(mode === undefined ? { assertions } : { assertions, mode });
  expect(reply.success).toBe(true);
  return reply.data;
}

describe("ai_assert_batch three-state fold", () => {
  it("an empty batch is unknown(no_results), never a pass", async () => {
    const data = await batch([]);
    expect(data.outcome).toBe("unknown");
    expect(data.unknownCodes).toEqual(["no_results"]);
    expect(data).not.toHaveProperty("passed");
  });

  it("a failed assertion decides the batch even beside an unknown one", async () => {
    verdicts.push(
      { outcome: "passed" },
      { outcome: "unknown", code: "input_missing" },
      { outcome: "failed" },
    );
    const data = await batch(["a", "b", "c"]);
    expect(data.outcome).toBe("failed");
    expect(data.outcomeCounts).toEqual({ passed: 1, failed: 1, unknown: 1 });
    expect(data.unknownCodes).toEqual(["input_missing"]);
    expect(data.results).toHaveLength(3);
  });

  it("all passed is passed", async () => {
    verdicts.push({ outcome: "passed" }, { outcome: "passed" });
    const data = await batch(["a", "b"]);
    expect(data.outcome).toBe("passed");
    expect(data.outcomeCounts).toEqual({ passed: 2, failed: 0, unknown: 0 });
  });
});

describe("ai_assert_batch mode", () => {
  it("an 'any' batch passes when one assertion holds", async () => {
    verdicts.push({ outcome: "passed" }, { outcome: "failed" });
    const data = await batch(["a", "b"], "any");
    expect(data.outcome).toBe("passed");
    expect(data.outcomeCounts).toEqual({ passed: 1, failed: 1, unknown: 0 });
  });

  it("the same pair under 'all' (the default) is failed", async () => {
    verdicts.push({ outcome: "passed" }, { outcome: "failed" });
    expect((await batch(["a", "b"])).outcome).toBe("failed");
    verdicts.push({ outcome: "passed" }, { outcome: "failed" });
    expect((await batch(["a", "b"], "all")).outcome).toBe("failed");
  });

  it("an empty 'any' batch is still unknown(no_results)", async () => {
    const data = await batch([], "any");
    expect(data.outcome).toBe("unknown");
    expect(data.unknownCodes).toEqual(["no_results"]);
  });

  it("an unrecognised mode is refused, not folded as 'all'", async () => {
    verdicts.push({ outcome: "passed" });
    const reply = await send({ assertions: ["a"], mode: "some" });
    expect(reply.success).toBe(false);
    expect(reply.error).toContain("mode");
    expect((reply as unknown as { code?: string }).code).toBe("INVALID_REQUEST");
    expect(verdicts).toHaveLength(1);
  });

  it("the reply carries the SDK result's durationMs and timestamp", async () => {
    verdicts.push({ outcome: "passed" });
    const data = await batch(["a"]);
    expect(typeof data.durationMs).toBe("number");
    expect(data.durationMs as number).toBeGreaterThanOrEqual(0);
    expect(typeof data.timestamp).toBe("number");
  });
});
