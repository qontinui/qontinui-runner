// @vitest-environment jsdom
/**
 * The listener half of the `session-bound` channel, end to end: a tab the
 * runner binds carries the provider the runner RECORDED for the session, on the
 * live tab, in the last-known store and in the layout saved from either.
 */

import { act, useEffect } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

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

import { instanceStorage } from "@/lib/instance-storage";
import { recallSessionId } from "./lastKnownSessionIds";
import type { SessionBoundPayload } from "./sessionBoundEvent";
import { SESSION_BOUND_EVENT, useSessionBoundEvents } from "./useSessionBoundEvents";
import {
  useSessionPersistence,
  type SavedSessionConfig,
  type SavedSessionLayout,
} from "./useSessionPersistence";
import type { TerminalTab } from "./useTerminalManager";

const PAGE = "bound-test";
const KEY = `page:${PAGE}:qontinui-terminal-session-layout`;

const tab = (over: Partial<TerminalTab> = {}): TerminalTab => ({
  id: "term-1",
  title: "t",
  pid: 1,
  isAlive: true,
  exitCode: null,
  ...over,
});

const hookBind = (over: Partial<SessionBoundPayload> = {}): SessionBoundPayload => ({
  terminalId: "term-1",
  sessionId: "sid-codex",
  provider: "codex",
  configDir: "/home/u/.codex",
  origin: "authoritative",
  confirmed: true,
  providerReported: true,
  ...over,
});

let root: Root;
let persistence: ReturnType<typeof useSessionPersistence>;
const updateTab = vi.fn();

function Harness({ tabs }: { tabs: TerminalTab[] }) {
  useSessionBoundEvents({ tabs, updateTab });
  const p = useSessionPersistence(PAGE);
  useEffect(() => {
    persistence = p;
  });
  return null;
}

async function mount(tabs: TerminalTab[]): Promise<void> {
  await act(async () => root.render(<Harness tabs={tabs} />));
}

/** Save `tabs` through the real debounced writer and read back what it stored. */
function save(tabs: TerminalTab[]): SavedSessionConfig[] {
  vi.useFakeTimers();
  try {
    persistence.saveSessionLayout({
      layoutId: "quad",
      tabs,
      assignments: tabs[0] ? { 0: tabs[0].id } : {},
      zoneLabels: {},
      zoneNotes: {},
      pinnedZones: new Set(),
      focusedZone: 0,
    });
    vi.advanceTimersByTime(1000);
  } finally {
    vi.useRealTimers();
  }
  return instanceStorage.getJSON<SavedSessionLayout | null>(KEY, null)?.sessions ?? [];
}

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  localStorage.clear();
  bus.handlers.clear();
  updateTab.mockReset();
  root = createRoot(document.createElement("div"));
});
afterEach(() => {
  act(() => root.unmount());
});

describe("a tab bound by a session hook", () => {
  it("carries the provider the runner recorded: codex under Codex, not Claude", async () => {
    await mount([tab()]);
    act(() => bus.handlers.get(SESSION_BOUND_EVENT)!({ payload: hookBind() }));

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
    expect(recallSessionId("term-1")).toMatchObject({
      claudeSessionId: "sid-codex",
      sessionProvider: "codex",
    });
  });

  it("is saved with that provider, from the live tab and from the last-known id alike", async () => {
    await mount([tab()]);
    act(() => bus.handlers.get(SESSION_BOUND_EVENT)!({ payload: hookBind() }));
    const [, stamped] = updateTab.mock.calls[0];

    for (const live of [tab(stamped), tab()]) {
      const [saved] = save([live]);
      expect(saved).toMatchObject({ claudeSessionId: "sid-codex", sessionProvider: "codex" });
      expect(saved).not.toHaveProperty("isClaudeSession");
    }
  });
});

describe("the saved layout's provider", () => {
  it("is unknown for an id nothing named one for, and absent for a plain shell", async () => {
    await mount([]);
    const saved = save([tab({ claudeSessionId: "sid-x" }), tab({ id: "shell" })]);
    expect(saved.map((s) => s.sessionProvider)).toEqual(["unknown", undefined]);
    // …and the unknown one is not taken for a pre-provider entry on read.
    expect(persistence.getSavedLayout()?.sessions[0].sessionProvider).toBe("unknown");
  });

  /** The exact shape the build before `sessionProvider` wrote. */
  it("reads a layout saved by an older build as the legacy provider's, losing no tab", async () => {
    await mount([]);
    const old = {
      layoutId: "quad",
      savedAt: Date.now(),
      focusedZone: 1,
      sessions: [
        {
          title: "work",
          zoneIndex: 1,
          savedAt: 1,
          label: "L",
          scrollbackPath: "/sb/1",
          isClaudeSession: true,
          claudeSessionId: "sid-old",
          claudeConfigDir: "/home/u/.claude-x",
        },
        { title: "shell", zoneIndex: 0, savedAt: 1, isClaudeSession: false },
        { title: "plan", zoneIndex: -1, savedAt: 1, type: "plan", planFilePath: "/p.md" },
      ],
    };
    instanceStorage.setJSON(KEY, old);

    expect(persistence.hasSavedLayout()).toBe(true);
    const restored = persistence.getSavedLayout()!;
    expect(restored).toMatchObject({ layoutId: "quad", focusedZone: 1 });
    expect(restored.sessions).toEqual([
      { ...old.sessions[0], sessionProvider: "claude" },
      old.sessions[1],
      old.sessions[2],
    ]);
  });

  it("recalls an id remembered by an older build under the legacy provider", async () => {
    await mount([]);
    instanceStorage.setJSON("qontinui-terminal-last-known-session-ids", {
      "term-1": { claudeSessionId: "sid-old", savedAt: Date.now() },
    });
    expect(save([tab()])[0]).toMatchObject({
      claudeSessionId: "sid-old",
      sessionProvider: "claude",
    });
  });
});
