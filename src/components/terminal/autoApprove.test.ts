import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { APPROVAL_LOOKS_MS, newPermissionAsks, watchAsk } from "./autoApprove";
import type { AgentTruthEntry, Verdict } from "./agentTruth";

const entry = (over: Partial<Verdict> = {}): AgentTruthEntry => ({
  verdict: {
    state: "needs_you",
    reason: "permission",
    failureKind: null,
    source: "hook",
    sinceMs: 100,
    askId: 100,
    confidence: "authoritative",
    disagreement: null,
    ...over,
  },
  hookDelivery: { status: "installed" },
});

describe("newPermissionAsks", () => {
  it("names an ask once, and a later ask in the same pane again", () => {
    const first = { a: entry() };
    expect(newPermissionAsks({}, first)).toEqual(["a"]);
    expect(newPermissionAsks(first, { a: entry() })).toEqual([]);
    expect(newPermissionAsks(first, { a: entry({ askId: 200 }) })).toEqual(["a"]);
  });

  it("names an ask that replaces a screen-inferred needs-input", () => {
    const inferred = { a: entry({ source: "regex", confidence: "inferred" }) };
    expect(newPermissionAsks(inferred, { a: entry() })).toEqual(["a"]);
  });

  it("never names an inferred ask, a question, or a pane with no verdict", () => {
    expect(
      newPermissionAsks(
        {},
        {
          a: entry({ source: "regex", confidence: "inferred" }),
          b: entry({ reason: "question" }),
          c: undefined,
        },
      ),
    ).toEqual([]);
  });
});

describe("watchAsk", () => {
  beforeEach(() => void vi.useFakeTimers());
  afterEach(() => void vi.useRealTimers());

  function watch(patterns: string[] = ["proceed\\?"]) {
    const live = {
      verdicts: { a: entry() } as Record<string, AgentTruthEntry | undefined>,
      lines: ["$ npm test"],
    };
    const approve = vi.fn();
    const lines = vi.fn(() => live.lines);
    const cancel = watchAsk({
      tabId: "a",
      verdicts: () => live.verdicts,
      patterns: () => patterns,
      lines,
      approve,
    });
    return { live, approve, lines, cancel };
  }

  it("matches a dialog drawn after the ask was reported, and approves it once", () => {
    const w = watch();
    vi.advanceTimersByTime(APPROVAL_LOOKS_MS[0]);
    expect(w.approve).not.toHaveBeenCalled();
    w.live.lines = ["Do you want to proceed?"];
    vi.advanceTimersByTime(60_000);
    expect(w.approve.mock.calls).toEqual([["a"]]);
  });

  it("stops when the ask closes, even if another one opens", () => {
    const w = watch();
    w.live.verdicts = { a: entry({ askId: 200 }) };
    w.live.lines = ["Do you want to proceed?"];
    vi.advanceTimersByTime(60_000);
    expect(w.approve).not.toHaveBeenCalled();
  });

  it("reads no output without a pattern, and an invalid one approves nothing", () => {
    const none = watch([]);
    vi.advanceTimersByTime(60_000);
    expect(none.lines).not.toHaveBeenCalled();
    const bad = watch(["("]);
    bad.live.lines = ["Do you want to proceed?"];
    vi.advanceTimersByTime(60_000);
    expect(bad.approve).not.toHaveBeenCalled();
  });

  it("does nothing after a cancel", () => {
    const w = watch();
    w.live.lines = ["Do you want to proceed?"];
    w.cancel();
    vi.advanceTimersByTime(60_000);
    expect(w.approve).not.toHaveBeenCalled();
  });
});
