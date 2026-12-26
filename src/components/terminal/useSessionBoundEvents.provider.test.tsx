// @vitest-environment jsdom
/**
 * The `session-bound` listener alone: the stamp it puts on the live tab carries
 * the provider the runner recorded for the session.
 */

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const bus = vi.hoisted(() => ({
  handlers: new Map<string, (event: { payload: unknown }) => void>(),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async () => ({})) }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: async (name: string, handler: (event: { payload: unknown }) => void) => {
    bus.handlers.set(name, handler);
    return () => bus.handlers.delete(name);
  },
}));

import { useSessionBoundEvents } from "./useSessionBoundEvents";

const updateTab = vi.fn();
const tabs = [{ id: "term-1", title: "t", pid: 1, isAlive: true, exitCode: null }];

function Harness() {
  useSessionBoundEvents({ tabs, updateTab });
  return null;
}

let root: Root;
beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  root = createRoot(document.createElement("div"));
});
afterEach(() => {
  act(() => root.unmount());
});

it("carries the provider the runner recorded: codex under Codex, not Claude", async () => {
  await act(async () => root.render(<Harness />));
  const emit = bus.handlers.get("session-bound");
  expect(emit).toBeDefined();
  act(() =>
    emit?.({
      payload: {
        terminalId: "term-1",
        sessionId: "sid-codex",
        provider: "codex",
        configDir: "/home/u/.codex",
        origin: "authoritative",
        confirmed: true,
        providerReported: true,
      },
    }),
  );

  expect(updateTab.mock.calls).toEqual([
    [
      "term-1",
      {
        claudeSessionId: "sid-codex",
        claudeConfigDir: "/home/u/.codex",
        sessionProvider: "codex",
      },
    ],
  ]);
});
