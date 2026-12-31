// @vitest-environment jsdom
/**
 * The active page at boot, through the mounted hook (plan
 * 2026-11-22-runner-terminal-pages-follow-ups, Phase 7): `default` stays active
 * until a COMPLETE occupancy read says it is empty.
 */

import { act } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { invokeMock } = vi.hoisted(() => ({ invokeMock: vi.fn() }));
vi.mock(
  "@tauri-apps/api/window",
  async () => (await import("@/lib/__test-helpers__/tauri-window-bus")).tauriWindowModule,
);
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock(
  "@tauri-apps/api/event",
  async () => (await import("@/lib/__test-helpers__/tauri-window-bus")).tauriEventModule,
);

import { bus, fireLast, resetBus, windowLabel } from "@/lib/__test-helpers__/tauri-window-bus";
import { mountHookWindow, settle, unmountAllWindows } from "@/lib/__test-helpers__/mount-window";
import { instanceStorage } from "@/lib/instance-storage";
import { setPageBindings } from "@/lib/pageBindings";
import { PAGES_STORAGE_KEY, useTerminalPages, type TerminalPageConfig } from "./useTerminalPages";

const ACTIVE_PAGE_KEY = "qontinui-terminal-active-page";
const ROSTER: TerminalPageConfig[] = [
  { id: "op-a", name: "Work", createdAt: 1 },
  { id: "default", name: "Terminal", createdAt: 2 },
];

/** Longer than the hook's own debounce of `terminal-exit`. */
const RECONCILE_DEBOUNCE_WAIT_MS = 450;

/** What the two occupancy sources answer; `null` = that read fails. */
let terminals: string[] | null;
let sessions: string[] | null;
/** Holds every backend answer back until released. */
let gate: Promise<void>;
let release: () => void;

beforeEach(() => {
  resetBus();
  bus.deliverEmits = false;
  windowLabel.current = "main";
  localStorage.clear();
  setPageBindings({});
  instanceStorage.setItem(PAGES_STORAGE_KEY, JSON.stringify(ROSTER));
  instanceStorage.setItem(ACTIVE_PAGE_KEY, "default");
  gate = new Promise((resolve) => (release = resolve));
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd: string) => {
    await gate;
    if (cmd === "terminal_list" && terminals) {
      return {
        success: true,
        data: { terminals: terminals.map((pageId) => ({ id: "t", pageId })) },
      };
    }
    if (cmd === "terminal_session_list_open" && sessions) {
      return { success: true, data: { sessions: sessions.map((pageId) => ({ pageId })) } };
    }
    if (cmd === "terminal_holder_sweep_settled") return { success: true, data: { settled: true } };
    if (cmd === "get_performance_settings") return {};
    throw new Error(`unanswered ${cmd}`);
  });
});

afterEach(() => {
  release();
  unmountAllWindows();
});

const mount = () => mountHookWindow(useTerminalPages, "main");

describe("the active page at boot", () => {
  it("keeps an occupied default page active while occupancy is unknown", async () => {
    terminals = [];
    sessions = ["default"];
    const win = await mount();
    expect(win.hook().activePageId).toBe("default");
    expect(win.hook().visiblePages.map((p) => p.id)).toContain("default");

    release();
    await settle();
    expect(win.hook().activePageId).toBe("default");
    expect(instanceStorage.getItem(ACTIVE_PAGE_KEY)).toBe("default");
  });

  it("leaves an empty default page once a complete read says it is empty", async () => {
    terminals = ["op-a"];
    sessions = [];
    const win = await mount();
    release();
    await settle();
    expect(win.hook().activePageId).toBe("op-a");
    expect(win.hook().visiblePages.map((p) => p.id)).toEqual(["op-a"]);
  });

  it("does not take an incomplete read for an empty page", async () => {
    terminals = ["op-a"];
    sessions = null;
    const win = await mount();
    release();
    await settle();
    expect(win.hook().activePageId).toBe("default");

    // The next read answers, and default hosts nothing.
    sessions = [];
    await act(async () => fireLast("terminal-exit"));
    await act(() => new Promise((r) => setTimeout(r, RECONCILE_DEBOUNCE_WAIT_MS)));
    await settle();
    expect(win.hook().activePageId).toBe("op-a");
  });

  it("still leaves a page that is detached into a pop-out at once", async () => {
    terminals = [];
    sessions = ["default"];
    setPageBindings({ default: "terminal-popout-1" });
    const win = await mount();
    expect(win.hook().activePageId).toBe("op-a");
  });
});
