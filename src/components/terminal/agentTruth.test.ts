/**
 * The webview's mirror of the runner's `agent_state` verdict (plan
 * `2026-09-20-terminal-session-state-comes-from-events-not-screen-scraping`,
 * Phases 4-5): THE keystroke selector, the verdict → chip projection, and the
 * "State source" text the session-info dropdown renders.
 */

import { describe, it, expect, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(() => Promise.reject(new Error("no runner"))),
}));

import {
  admitAgentState,
  describeSkippedInferred,
  fetchTerminalAgentStates,
  isAuthoritativePermissionAsk,
  isEventSourced,
  isInferredVerdict,
  isNewerAgentState,
  isTerminalAgentStateEvent,
  offerAgentObservation,
  partitionPermissionAsks,
  sessionStateToObservation,
  stateSourceText,
  verdictOverridesLocalState,
  verdictToSessionState,
  verdictToEventState,
  type AgentTruthEntry,
  type Verdict,
} from "./agentTruth";

function verdict(over: Partial<Verdict> = {}): Verdict {
  return {
    state: "needs_you",
    reason: "permission",
    source: "hook",
    sinceMs: 1,
    confidence: "authoritative",
    disagreement: null,
    ...over,
  };
}

function entry(
  v: Partial<Verdict> = {},
  hook: AgentTruthEntry["hookDelivery"] = { status: "installed" },
): AgentTruthEntry {
  return { verdict: verdict(v), hookDelivery: hook };
}

describe("isAuthoritativePermissionAsk — the one keystroke gate", () => {
  it("is true only for an authoritative needs_you/permission", () => {
    expect(isAuthoritativePermissionAsk(verdict())).toBe(true);
  });

  it("is false with no verdict at all (runner predates the reducer)", () => {
    expect(isAuthoritativePermissionAsk(undefined)).toBe(false);
    expect(isAuthoritativePermissionAsk(null)).toBe(false);
  });

  it("is false for an inferred or fallback permission ask", () => {
    expect(isAuthoritativePermissionAsk(verdict({ confidence: "inferred", source: "regex" }))).toBe(
      false,
    );
    expect(isAuthoritativePermissionAsk(verdict({ confidence: "fallback" }))).toBe(false);
    expect(isAuthoritativePermissionAsk(verdict({ confidence: null }))).toBe(false);
  });

  it("is false for every other needs_you reason, even authoritative", () => {
    for (const reason of ["question", "elicitation", "idle_prompt", "unspecified"] as const) {
      expect(isAuthoritativePermissionAsk(verdict({ reason }))).toBe(false);
    }
  });

  it("is false for every non-needs_you state", () => {
    const states: Partial<Verdict>[] = [
      { state: "unknown" },
      { state: "starting" },
      { state: "working" },
      { state: "turn_ended" },
      { state: "failed", failureKind: "rate_limited" },
      { state: "ended", reason: "exit" },
    ];
    for (const state of states) {
      expect(isAuthoritativePermissionAsk(verdict(state))).toBe(false);
    }
  });
});

describe("partitionPermissionAsks", () => {
  const tabs = [{ id: "hook" }, { id: "regex" }, { id: "working" }, { id: "none" }];
  const states = {
    hook: "needs-input",
    regex: "needs-input",
    working: "working",
    none: "needs-input",
  };
  const verdicts = {
    hook: entry(),
    regex: entry({ source: "regex", confidence: "inferred" }),
    working: entry({ state: "working" }),
  };

  it("types only into hook-reported asks and lists every inferred needs-input as skipped", () => {
    const { actionable, skippedInferred } = partitionPermissionAsks(tabs, states, verdicts);
    expect(actionable.map((t) => t.id)).toEqual(["hook"]);
    expect(skippedInferred.map((t) => t.id)).toEqual(["regex", "none"]);
  });

  it("names skipped panes with the reason in a bulk result", () => {
    expect(describeSkippedInferred([])).toBe("");
    const text = describeSkippedInferred([{ id: "t1", title: "api" }, { id: "t2" }]);
    expect(text).toContain("skipped 2 (api, t2)");
    expect(text).toContain("no hook reported a permission ask");
  });
});

describe("verdictToSessionState", () => {
  it("keeps unknown as unknown — never idle", () => {
    expect(verdictToSessionState(verdict({ state: "unknown", source: null }))).toBe("unknown");
  });

  it("maps every state onto the chip vocabulary", () => {
    const cases: Array<[Partial<Verdict>, string]> = [
      [{ state: "starting" }, "working"],
      [{ state: "working" }, "working"],
      [{ state: "needs_you", reason: "question" }, "needs-input"],
      [{ state: "turn_ended" }, "idle"],
      [{ state: "failed", failureKind: "quota_exhausted" }, "error"],
      // Its shell is alive; `completed` would let auto-restart close it.
      [{ state: "ended", reason: "exit" }, "idle"],
      [{ state: "needs_you", reason: "idle_prompt" }, "idle"],
    ];
    for (const [state, chip] of cases) {
      expect(verdictToSessionState(verdict(state))).toBe(chip);
    }
  });
});

describe("verdictToEventState (sessionStatusModel's `events`)", () => {
  it("is null unless an event reported the state", () => {
    expect(verdictToEventState(undefined)).toBeNull();
    expect(verdictToEventState(verdict({ source: "registry" }))).toBeNull();
    expect(verdictToEventState(verdict({ source: "regex", confidence: "fallback" }))).toBeNull();
    expect(verdictToEventState(verdict({ state: "unknown", source: null }))).toBeNull();
  });

  it("maps what that model has a word for, and leaves the rest to it", () => {
    expect(verdictToEventState(verdict())).toBe("needs-input");
    expect(verdictToEventState(verdict({ state: "working" }))).toBe("working");
    expect(verdictToEventState(verdict({ state: "turn_ended" }))).toBe("idle");
    expect(verdictToEventState(verdict({ state: "failed" }))).toBeNull();
    expect(verdictToEventState(verdict({ state: "ended" }))).toBeNull();
    expect(verdictToEventState(verdict({ reason: "idle_prompt" }))).toBe("idle");
  });
});

describe("source / confidence predicates", () => {
  it("treats hook and sideband as event-sourced, everything else not", () => {
    expect(isEventSourced(verdict({ source: "hook" }))).toBe(true);
    expect(isEventSourced(verdict({ source: "sideband" }))).toBe(true);
    // Nothing will report what runs in the pane after its agent ended.
    expect(isEventSourced(verdict({ source: "hook", state: "ended" }))).toBe(false);
    for (const source of ["registry", "transcript", "screen_stability", "regex"] as const) {
      expect(isEventSourced(verdict({ source }))).toBe(false);
    }
    expect(isEventSourced(undefined)).toBe(false);
  });

  it("is inferred unless authoritative", () => {
    expect(isInferredVerdict(undefined)).toBe(true);
    expect(isInferredVerdict(verdict({ confidence: "inferred" }))).toBe(true);
    expect(isInferredVerdict(verdict())).toBe(false);
  });
});

describe("observation offers", () => {
  it("maps inferred chip states onto observation states", () => {
    expect(sessionStateToObservation("working")).toBe("working");
    expect(sessionStateToObservation("needs-input", "approval_shaped")).toBe("approval_shaped");
    expect(sessionStateToObservation("needs-input")).toBe("question_shaped");
    expect(sessionStateToObservation("unknown")).toBeNull();
  });

  it("never throws when the runner has no such command", async () => {
    expect(() => offerAgentObservation("t", { source: "regex", state: "working" })).not.toThrow();
    await expect(fetchTerminalAgentStates()).resolves.toEqual([]);
  });

  it("guards the event payload shape", () => {
    expect(
      isTerminalAgentStateEvent({
        terminalId: "t",
        verdict: verdict(),
        hookDelivery: { status: "installed" },
      }),
    ).toBe(true);
    expect(isTerminalAgentStateEvent({ terminalId: "t" })).toBe(false);
    expect(isTerminalAgentStateEvent(null)).toBe(false);
  });
});

describe("stateSourceText (Phase 4, SessionInfoDropdown)", () => {
  it("says hooks when a hook reported the state", () => {
    expect(stateSourceText(entry())).toBe("hooks");
  });

  it("says inferred from screen with the hook-delivery reason otherwise", () => {
    expect(
      stateSourceText(
        entry(
          { source: "regex", confidence: "inferred" },
          { status: "shadowed", by: "disableAllHooks in user settings" },
        ),
      ),
    ).toBe("inferred from screen (hooks not firing: disabled by disableAllHooks in user settings)");
    expect(
      stateSourceText(
        entry({ source: "screen_stability" }, { status: "absent", reason: "observed_silent" }),
      ),
    ).toBe("inferred from screen (hooks not firing: a prompt was sent and none arrived)");
  });

  it("is null (rendered unknown) when the runner has reported nothing", () => {
    expect(stateSourceText(undefined)).toBeNull();
  });
});

describe("isNewerAgentState (M2: a snapshot never overwrites a newer event)", () => {
  it("drops an initial snapshot row older than an event already applied", () => {
    // Event seq 5 applied, then the snapshot read before it resolves (seq 4).
    expect(isNewerAgentState(5, 4, "row")).toBe(false);
  });

  it("applies a row read after the held publish (equal seq: at least as new)", () => {
    expect(isNewerAgentState(5, 5, "row")).toBe(true);
    expect(isNewerAgentState(5, 6, "row")).toBe(true);
  });

  it("applies an event only with a strictly higher seq", () => {
    expect(isNewerAgentState(5, 6, "event")).toBe(true);
    // Equal: a duplicate, or older than a row read after that publish.
    expect(isNewerAgentState(5, 5, "event")).toBe(false);
    expect(isNewerAgentState(5, 4, "event")).toBe(false);
  });

  it("applies anything when nothing is held, or when the runner sends no seq", () => {
    expect(isNewerAgentState(undefined, 1, "row")).toBe(true);
    expect(isNewerAgentState(undefined, 1, "event")).toBe(true);
    expect(isNewerAgentState(5, undefined, "event")).toBe(true);
    expect(isNewerAgentState(5, undefined, "row")).toBe(true);
  });
});

describe("publish epoch (N2: a restarted runner's seq restarts at 0)", () => {
  it("lets a different epoch win whatever the seqs say, for events and rows", () => {
    expect(isNewerAgentState(500, 1, "event", "boot-a", "boot-b")).toBe(true);
    expect(isNewerAgentState(500, 1, "row", "boot-a", "boot-b")).toBe(true);
    // Held from a runner build with no epoch: the first epoch'd verdict wins.
    expect(isNewerAgentState(500, 1, "event", undefined, "boot-b")).toBe(true);
  });

  it("orders seqs as before within one epoch", () => {
    expect(isNewerAgentState(5, 4, "event", "boot-a", "boot-a")).toBe(false);
    expect(isNewerAgentState(5, 6, "event", "boot-a", "boot-a")).toBe(true);
    expect(isNewerAgentState(5, 4, "row", "boot-a", "boot-a")).toBe(false);
  });

  it("resets the held seq on a new epoch, so the new runner's next event applies", () => {
    let held = admitAgentState(undefined, { seq: 500, epoch: "boot-a" }, "event");
    expect(held).toEqual({ seq: 500, epoch: "boot-a" });
    // Runner restarted: seq 1 in a new epoch replaces seq 500.
    held = admitAgentState(held!, { seq: 1, epoch: "boot-b" }, "event");
    expect(held).toEqual({ seq: 1, epoch: "boot-b" });
    // ...and the new epoch's seq 2 is newer, while a duplicate is not.
    expect(admitAgentState(held!, { seq: 2, epoch: "boot-b" }, "event")).toEqual({
      seq: 2,
      epoch: "boot-b",
    });
    expect(admitAgentState(held!, { seq: 1, epoch: "boot-b" }, "event")).toBeNull();
  });

  it("keeps the held epoch for a runner build that sends none", () => {
    expect(admitAgentState({ seq: 3, epoch: "boot-a" }, { seq: 4 }, "event")).toEqual({
      seq: 4,
      epoch: "boot-a",
    });
  });
});

describe("verdictOverridesLocalState after PROCESS EXIT (L6 leftover)", () => {
  it("never lets a hook verdict replace a pane's exit-derived state", () => {
    for (const state of [
      { state: "working" },
      { state: "turn_ended" },
      { state: "needs_you", reason: "permission" },
      { state: "failed", failureKind: "rate_limited" },
      { state: "ended", reason: "x" },
    ] as Partial<Verdict>[]) {
      for (const source of ["hook", "sideband", "registry", "transcript"] as const) {
        for (const local of ["completed", "error"] as const) {
          expect(verdictOverridesLocalState(verdict({ ...state, source }), local, true)).toBe(
            false,
          );
        }
      }
    }
  });

  it("lets a new session start (`starting`) replace it", () => {
    const start = verdict({ state: "starting", source: "hook" });
    expect(verdictOverridesLocalState(start, "completed", true)).toBe(true);
    expect(verdictOverridesLocalState(start, "error", true)).toBe(true);
  });

  it("is unchanged for a live pane", () => {
    expect(verdictOverridesLocalState(verdict({ source: "hook" }), "completed", false)).toBe(true);
  });
});

describe("verdictOverridesLocalState (L6: an echo of the webview's own offer)", () => {
  const echo = (source: "regex" | "screen_stability") =>
    verdict({ state: "working", source, confidence: "fallback" });

  it("never lets a regex / screen-stability echo overwrite a locally derived state", () => {
    for (const source of ["regex", "screen_stability"] as const) {
      for (const local of ["completed", "error", "idle", "working", "needs-input"] as const) {
        expect(verdictOverridesLocalState(echo(source), local)).toBe(false);
      }
    }
  });

  it("lets an echo seed a tab with no local state yet", () => {
    expect(verdictOverridesLocalState(echo("regex"), undefined)).toBe(true);
    expect(verdictOverridesLocalState(echo("screen_stability"), "unknown")).toBe(true);
  });

  it("always lets a hook / sideband / runner-side verdict override", () => {
    for (const source of ["hook", "sideband", "registry", "transcript"] as const) {
      expect(verdictOverridesLocalState(verdict({ source }), "completed")).toBe(true);
    }
  });
});
