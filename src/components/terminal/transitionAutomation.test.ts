import { describe, it, expect, vi } from "vitest";
import {
  autoRestartZone,
  evaluateTransitions,
  matchesApprovalPattern,
  isRestartable,
  APPROVAL_MATCH_LINES,
  type EvaluateTransitionsInput,
  type TransitionTab,
} from "./transitionAutomation";
import type { SessionState } from "./useZoneLayout";

const TAB = (id: string, over: Partial<TransitionTab> = {}): TransitionTab => ({
  id,
  title: `title-${id}`,
  ...over,
});

function input(over: Partial<EvaluateTransitionsInput> = {}): EvaluateTransitionsInput {
  return {
    prev: {},
    next: {},
    tabs: [],
    assignments: {},
    autoRestart: false,
    ...over,
  };
}

describe("matchesApprovalPattern", () => {
  it("matches case-insensitively", () => {
    expect(matchesApprovalPattern(["Do you want to PROCEED?"], ["proceed"])).toBe(true);
  });

  it("returns false with no patterns", () => {
    expect(matchesApprovalPattern(["proceed?"], [])).toBe(false);
  });

  it("returns false when nothing matches", () => {
    expect(matchesApprovalPattern(["all done"], ["proceed", "continue"])).toBe(false);
  });

  it("swallows an invalid regex instead of throwing, and keeps checking the others", () => {
    // "(" is a syntax error. It must not throw, and must not mask the sibling.
    expect(() => matchesApprovalPattern(["proceed?"], ["("])).not.toThrow();
    expect(matchesApprovalPattern(["proceed?"], ["("])).toBe(false);
    expect(matchesApprovalPattern(["proceed?"], ["(", "proceed"])).toBe(true);
  });

  // The window is pinned to a LITERAL, deliberately. Deriving the fixture from
  // APPROVAL_MATCH_LINES makes the test self-adjusting and therefore blind to
  // the constant's value — a mutation from 5 to 50 survived exactly that way.
  it("pins the match window at 5 lines", () => {
    expect(APPROVAL_MATCH_LINES).toBe(5);
  });

  it("ignores a match that has scrolled out of the 5-line window", () => {
    const lines = ["proceed?", "f1", "f2", "f3", "f4", "f5"]; // 6 lines
    expect(matchesApprovalPattern(lines, ["proceed"])).toBe(false);
  });

  it("matches on the oldest line still INSIDE the 5-line window", () => {
    const lines = ["f0", "proceed?", "f1", "f2", "f3", "f4"]; // "proceed?" is 5th-from-last
    expect(matchesApprovalPattern(lines, ["proceed"])).toBe(true);
  });

  it("joins lines with newline so a pattern can span the window", () => {
    expect(matchesApprovalPattern(["yes", "no"], ["yes\\nno"])).toBe(true);
  });
});

describe("isRestartable", () => {
  it("accepts a clean exit", () => {
    expect(isRestartable(TAB("a", { exitCode: 0 }))).toBe(true);
  });

  it("accepts an unreported exit (null / undefined)", () => {
    expect(isRestartable(TAB("a", { exitCode: null }))).toBe(true);
    expect(isRestartable(TAB("a", { exitCode: undefined }))).toBe(true);
    expect(isRestartable(TAB("a"))).toBe(true);
  });

  it("refuses a non-zero exit — a failure the operator should see", () => {
    expect(isRestartable(TAB("a", { exitCode: 1 }))).toBe(false);
    expect(isRestartable(TAB("a", { exitCode: 130 }))).toBe(false);
  });

  it("refuses a missing tab", () => {
    expect(isRestartable(undefined)).toBe(false);
  });

  it("refuses a remote tab, even after a clean (exit 0) remote exit", () => {
    // RemotePaneIo::wait returns the target's exit code, and the ended tab
    // stays in its zone. A restart would put a LOCAL shell where it was.
    const remote = { deviceId: "d", deviceLabel: "box", sessionId: "s", remoteTerminalId: "t" };
    expect(isRestartable(TAB("a", { exitCode: 0, remote }))).toBe(false);
    expect(isRestartable(TAB("a", { exitCode: null, remote }))).toBe(false);
  });

  it("refuses a tab that ran a Claude session, even after a clean exit", () => {
    // A restart would resume a conversation the operator ended on purpose.
    expect(isRestartable(TAB("a", { exitCode: 0, claudeSessionId: "s" }))).toBe(false);
    expect(isRestartable(TAB("a", { exitCode: null, claudeSessionId: "s" }))).toBe(false);
  });
});

describe("autoRestartZone", () => {
  it("reports a restart only when the pane was replaced", async () => {
    const reported = vi.fn();
    await autoRestartZone(1, async () => ({ restarted: false }), reported);
    expect(reported).not.toHaveBeenCalled();
    await autoRestartZone(1, async () => ({ restarted: true }), reported);
    expect(reported).toHaveBeenCalledTimes(1);
  });

  it("does not reject, or report, when the restart throws", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const reported = vi.fn();
    await autoRestartZone(1, () => Promise.reject(new Error("ipc down")), reported);
    expect(reported).not.toHaveBeenCalled();
    expect(warn).toHaveBeenCalledTimes(1);
    warn.mockRestore();
  });
});

describe("evaluateTransitions — purity", () => {
  it("does NOT advance prev — the single-advance invariant depends on it", () => {
    const prev: Record<string, SessionState> = { a: "working" };
    const next: Record<string, SessionState> = { a: "needs-input" };
    const prevSnapshot = { ...prev };

    evaluateTransitions(input({ prev, next }));

    expect(prev).toEqual(prevSnapshot);
    expect(prev.a).toBe("working");
  });

  it("does not mutate next, tabs or assignments", () => {
    const next: Record<string, SessionState> = { a: "completed" };
    const tabs = [TAB("a", { exitCode: 0 })];
    const assignments = { 0: "a" };
    const nextCopy = { ...next };
    const assignmentsCopy = { ...assignments };

    evaluateTransitions(input({ prev: {}, next, tabs, assignments, autoRestart: true }));

    expect(next).toEqual(nextCopy);
    expect(assignments).toEqual(assignmentsCopy);
    expect(tabs).toEqual([TAB("a", { exitCode: 0 })]);
  });

  it("is idempotent across the stateful-looking branches (restart)", () => {
    // Deliberately exercises the restart path —
    // a default-args fixture would make this a restatement of the purity test
    // above rather than an independent check.
    const args = input({
      prev: { a: "working", b: "working" },
      next: { a: "needs-input", b: "completed" },
      tabs: [TAB("a"), TAB("b", { exitCode: 0 })],
      assignments: { 0: "a", 1: "b" },
      autoRestart: true,
    });
    const first = evaluateTransitions(args);
    expect(first.restarts).toHaveLength(1);
    expect(evaluateTransitions(args)).toEqual(first);
  });
});

describe("evaluateTransitions — edge detection", () => {
  it("detects a needs-input edge", () => {
    const out = evaluateTransitions(input({ prev: { a: "working" }, next: { a: "needs-input" } }));
    expect(out.newNeedsInput).toEqual(["a"]);
    expect(out.newErrors).toEqual([]);
    expect(out.newCompleted).toEqual([]);
  });

  it("does NOT re-fire an edge while the state is unchanged", () => {
    const out = evaluateTransitions(
      input({ prev: { a: "needs-input" }, next: { a: "needs-input" } }),
    );
    expect(out.newNeedsInput).toEqual([]);
    expect(out.stateChanges).toEqual([]);
  });

  it("treats a first observation (no prior state) as an edge", () => {
    const out = evaluateTransitions(input({ prev: {}, next: { a: "needs-input" } }));
    expect(out.newNeedsInput).toEqual(["a"]);
    // toStrictEqual, not toEqual: toEqual treats `{from: undefined}` and `{}`
    // as equal, and "the key is present and undefined" is the point here.
    expect(out.stateChanges).toStrictEqual([
      { tabId: "a", from: undefined, to: "needs-input", zoneIdx: undefined, title: "a" },
    ]);
  });

  it("detects error and completed edges independently", () => {
    const out = evaluateTransitions(
      input({
        prev: { a: "working", b: "working" },
        next: { a: "error", b: "completed" },
      }),
    );
    expect(out.newErrors).toEqual(["a"]);
    expect(out.newCompleted).toEqual(["b"]);
    expect(out.newNeedsInput).toEqual([]);
  });

  it("records the zone and title on a state change", () => {
    const out = evaluateTransitions(
      input({
        prev: { a: "working" },
        next: { a: "error" },
        tabs: [TAB("a", { title: "my session" })],
        assignments: { 3: "a" },
      }),
    );
    expect(out.stateChanges).toEqual([
      { tabId: "a", from: "working", to: "error", zoneIdx: 3, title: "my session" },
    ]);
  });

  it("falls back to the tab id when the tab is not in the roster", () => {
    const out = evaluateTransitions(input({ prev: {}, next: { ghost: "error" } }));
    expect(out.stateChanges[0].title).toBe("ghost");
  });

  it("ignores a tab that left `next` entirely", () => {
    const out = evaluateTransitions(input({ prev: { gone: "working" }, next: {} }));
    expect(out.stateChanges).toEqual([]);
    expect(out.newErrors).toEqual([]);
  });
});

describe("evaluateTransitions — auto-restart", () => {
  const completed = {
    prev: { a: "working" as SessionState },
    next: { a: "completed" as SessionState },
    assignments: { 2: "a" },
  };

  it("restarts a cleanly-exited tab in its zone", () => {
    const out = evaluateTransitions(
      input({ ...completed, tabs: [TAB("a", { exitCode: 0 })], autoRestart: true }),
    );
    expect(out.restarts).toEqual([{ zoneIdx: 2, tabId: "a", title: "title-a" }]);
  });

  it("never auto-restarts a remote tab", () => {
    const remote = { deviceId: "d", deviceLabel: "box", sessionId: "s", remoteTerminalId: "t" };
    const out = evaluateTransitions(
      input({ ...completed, tabs: [TAB("a", { exitCode: 0, remote })], autoRestart: true }),
    );
    expect(out.restarts).toEqual([]);
    expect(out.newCompleted).toEqual(["a"]);
  });

  it("does nothing when auto-restart is disarmed", () => {
    const out = evaluateTransitions(
      input({ ...completed, tabs: [TAB("a", { exitCode: 0 })], autoRestart: false }),
    );
    expect(out.restarts).toEqual([]);
    // …but the completed EDGE is still reported.
    expect(out.newCompleted).toEqual(["a"]);
  });

  it("refuses a non-zero exit", () => {
    const out = evaluateTransitions(
      input({ ...completed, tabs: [TAB("a", { exitCode: 1 })], autoRestart: true }),
    );
    expect(out.restarts).toEqual([]);
  });

  it("refuses an unassigned tab — a restart is a zone operation", () => {
    const out = evaluateTransitions(
      input({
        prev: { a: "working" },
        next: { a: "completed" },
        assignments: {},
        tabs: [TAB("a", { exitCode: 0 })],
        autoRestart: true,
      }),
    );
    expect(out.restarts).toEqual([]);
  });

  it("does not restart on an error edge", () => {
    const out = evaluateTransitions(
      input({
        prev: { a: "working" },
        next: { a: "error" },
        assignments: { 2: "a" },
        tabs: [TAB("a", { exitCode: 0 })],
        autoRestart: true,
      }),
    );
    expect(out.restarts).toEqual([]);
  });

  it("restarts on an error -> completed transition", () => {
    // The transition through `error` is the case the original nested `else if`
    // chain made non-obvious, so it gets its own test rather than relying on
    // the working -> completed case above.
    const out = evaluateTransitions(
      input({
        prev: { a: "error" },
        next: { a: "completed" },
        assignments: { 2: "a" },
        tabs: [TAB("a", { exitCode: 0 })],
        autoRestart: true,
      }),
    );
    expect(out.restarts).toEqual([{ zoneIdx: 2, tabId: "a", title: "title-a" }]);
    expect(out.newCompleted).toEqual(["a"]);
  });

  it("does not re-restart a tab that was already completed", () => {
    const out = evaluateTransitions(
      input({
        prev: { a: "completed" },
        next: { a: "completed" },
        assignments: { 2: "a" },
        tabs: [TAB("a", { exitCode: 0 })],
        autoRestart: true,
      }),
    );
    expect(out.restarts).toEqual([]);
  });
});

describe("evaluateTransitions — multi-tab", () => {
  it("handles every edge together in one diff", () => {
    const out = evaluateTransitions(
      input({
        prev: { a: "working", b: "working", c: "working" },
        next: { a: "needs-input", b: "completed", c: "error" },
        tabs: [TAB("a"), TAB("b", { exitCode: 0 }), TAB("c")],
        assignments: { 0: "a", 1: "b", 2: "c" },
        autoRestart: true,
      }),
    );
    expect(out.newNeedsInput).toEqual(["a"]);
    expect(out.newCompleted).toEqual(["b"]);
    expect(out.newErrors).toEqual(["c"]);
    expect(out.restarts).toEqual([{ zoneIdx: 1, tabId: "b", title: "title-b" }]);
    expect(out.stateChanges).toHaveLength(3);
  });

  it("preserves observation order in stateChanges — the hook replays it for history", () => {
    const out = evaluateTransitions(
      input({
        prev: { a: "working", b: "working", c: "working" },
        next: { a: "needs-input", b: "error", c: "completed" },
        tabs: [TAB("a"), TAB("b"), TAB("c")],
        assignments: { 0: "a", 1: "b", 2: "c" },
      }),
    );
    expect(out.stateChanges.map((s) => s.tabId)).toEqual(["a", "b", "c"]);
    expect(out.stateChanges.map((s) => s.to)).toEqual(["needs-input", "error", "completed"]);
  });

  it("reports an empty outcome for an empty diff", () => {
    const out = evaluateTransitions(input({ prev: { a: "idle" }, next: { a: "idle" } }));
    expect(out).toEqual({
      newNeedsInput: [],
      newErrors: [],
      newCompleted: [],
      restarts: [],
      stateChanges: [],
    });
  });
});
