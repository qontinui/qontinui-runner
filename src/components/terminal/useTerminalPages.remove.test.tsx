// @vitest-environment jsdom
/** `removePage` drops a page only once its terminals are gone. */

import { act } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock(
  "@tauri-apps/api/window",
  async () => (await import("@/lib/__test-helpers__/tauri-window-bus")).tauriWindowModule,
);
vi.mock(
  "@tauri-apps/api/event",
  async () => (await import("@/lib/__test-helpers__/tauri-window-bus")).tauriEventModule,
);

import { resetBus } from "@/lib/__test-helpers__/tauri-window-bus";
import { mountHookWindow, settle, unmountAllWindows } from "@/lib/__test-helpers__/mount-window";
import { instanceStorage } from "@/lib/instance-storage";
import { setPageBindings } from "@/lib/pageBindings";
import { PAGES_STORAGE_KEY, useTerminalPages } from "./useTerminalPages";

const WORKSPACES = "page:p2:qontinui-workspaces";
/** The runner: terminal id to page id, and the ids that refuse to close. */
let terminals: Record<string, string>;
let stuck: Set<string>;
let listing: "ok" | "refused" | "thrown";

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  localStorage.clear();
  setPageBindings({});
  resetBus();
  terminals = { a: "p2", b: "p2", other: "p1" };
  stuck = new Set();
  listing = "ok";
  invoke.mockImplementation(async (command: string, args?: { terminalId: string }) => {
    if (command === "terminal_list") {
      if (listing === "thrown") throw "no answer";
      if (listing === "refused") return { success: false, message: "busy" };
      const list = Object.entries(terminals).map(([id, pageId]) => ({ id, pageId }));
      return { success: true, data: { terminals: list } };
    }
    if (command === "terminal_close" && args) {
      if (stuck.has(args.terminalId)) throw "it does not answer";
      delete terminals[args.terminalId];
      return { success: true };
    }
    throw new Error("no backend in test");
  });
  instanceStorage.setJSON(PAGES_STORAGE_KEY, [
    { id: "p1", name: "Alpha", createdAt: 1, origin: "operator" },
    { id: "p2", name: "Beta", createdAt: 2, origin: "operator" },
  ]);
  instanceStorage.setJSON(WORKSPACES, [{ name: "Morning" }]);
});
afterEach(() => {
  unmountAllWindows();
  localStorage.clear();
});

/** Removes p2 and answers why it was not removed, or `null`. */
async function removeBeta() {
  const win = await mountHookWindow(useTerminalPages, "main");
  let failure: string | null = null;
  await act(async () => {
    await win
      .hook()
      .removePage("p2")
      .catch((err: Error) => void (failure = err.message));
  });
  await settle();
  const pages = win.hook().allPages.map((p) => p.id);
  return { failure, pages, saved: instanceStorage.getJSON<unknown[]>(WORKSPACES, []).length };
}

describe("removing a terminal page", () => {
  it("closes its terminals, and drops it with what was saved on it", async () => {
    expect(await removeBeta()).toEqual({ failure: null, pages: ["p1"], saved: 0 });
    expect(terminals).toEqual({ other: "p1" });
  });

  it.each([
    ["thrown", "its terminals could not be listed: no answer"],
    ["refused", "its terminals could not be listed: busy"],
  ] as const)("keeps everything when the list is %s", async (how, failure) => {
    listing = how;
    expect(await removeBeta()).toEqual({ failure, pages: ["p1", "p2"], saved: 1 });
    expect(Object.keys(terminals)).toHaveLength(3);
  });

  it("keeps the page when one of its terminals does not close", async () => {
    stuck.add("b");
    expect(await removeBeta()).toEqual({
      failure: "1 of its 2 terminals was not closed: it does not answer",
      pages: ["p1", "p2"],
      saved: 1,
    });
  });

  it("drops the page when a terminal ended by itself before the close", async () => {
    const answer = invoke.getMockImplementation()!;
    invoke.mockImplementation(async (command: string, args?: { terminalId: string }) => {
      if (command === "terminal_close" && args?.terminalId === "b") {
        delete terminals.b;
        throw "Terminal session not found: b";
      }
      return answer(command, args);
    });
    expect(await removeBeta()).toEqual({ failure: null, pages: ["p1"], saved: 0 });
  });
});
