// @vitest-environment jsdom
/** The window restarts a finished terminal by itself. Nobody asked for the new one. */

import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { instanceStorage } from "@/lib/instance-storage";
import { useStateTransitionEffects } from "./useStateTransitionEffects";
import type { SessionState } from "./useZoneLayout";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const restarted = vi.fn(async (_zoneIdx: number, _startedByPerson?: boolean | null) => ({
  restarted: true,
}));
const history = vi.fn();
const refs = {
  prev: { current: { t1: "working" } as Record<string, SessionState> },
  entered: { current: {} as Record<string, number> },
  spent: { current: { working: 0 } as unknown as Record<SessionState, number> },
};
const TABS = [{ id: "t1", title: "build", exitCode: 0 }];
const ZONES = { 2: "t1" };
const TERMINALS = new Map();
const VERDICTS = {};

function Probe({ state }: { state: SessionState }) {
  useStateTransitionEffects({
    sessionStates: { t1: state },
    prevSessionStatesRef: refs.prev,
    tabs: TABS,
    assignments: ZONES,
    getLastOutputLines: () => [],
    agentVerdicts: VERDICTS,
    terminalRefs: TERMINALS,
    stateEntryTimeRef: refs.entered,
    stateTimeAccumRef: refs.spent,
    setFocusedZone: () => {},
    handleRestartInZone: restarted,
    addHistoryEvent: history,
  });
  return null;
}

let root: Root;
beforeEach(() => {
  vi.useFakeTimers();
  instanceStorage.setItem("zone-auto-restart", "true");
  root = createRoot(document.createElement("div"));
});
afterEach(() => {
  act(() => root.unmount());
  instanceStorage.removeItem("zone-auto-restart");
  vi.useRealTimers();
});

it("asks for the new terminal in the window's own name", async () => {
  act(() => root.render(createElement(Probe, { state: "completed" })));
  await act(() => vi.advanceTimersByTimeAsync(2_000));
  expect(restarted.mock.calls).toEqual([[2, false]]);
  expect(history.mock.calls.map(([event]) => event)).toContain("Auto-restarted");
});
