// @vitest-environment jsdom
/** What a pane shows of the session's last terminal when it is mounted, and where. */

import { act, createRef } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const { be } = vi.hoisted(() => ({
  be: { screen: [] as string[], started: () => {} },
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: async () => ({ success: true, data: null }),
  isTauri: () => false,
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => {} }));
vi.mock("./contexts/WindowAssignmentsContext", () => ({
  useWindowAssignments: () => ({ isOwned: () => true }),
}));
vi.mock("./backends", () => ({
  createTerminalBackend: async () => {
    await new Promise<void>((started) => (be.started = started));
    const own: Record<string, unknown> = {
      rows: 3,
      cols: 80,
      write: (data: Uint8Array | string, rendered?: () => void) => {
        const text = typeof data === "string" ? data : new TextDecoder().decode(data);
        if (text) be.screen.push(text);
        rendered?.();
      },
      readScrollbackRing: async () => ({
        bytes: new TextEncoder().encode("own output"),
        startOffset: 0,
        endOffset: 10,
      }),
      getViewportElement: () => null,
      getInputElement: () => null,
    };
    // Every other method does nothing and can be disposed of.
    return new Proxy(own, {
      get: (_, name: string) =>
        name === "then" ? undefined : (own[name] ?? (() => ({ dispose: () => {} }))),
    });
  },
}));

import { keepOutputForPane } from "./earlierOutput";
import { TerminalInstance, type TerminalInstanceHandle } from "./TerminalInstance";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
globalThis.ResizeObserver ??= class {
  observe() {}
  unobserve() {}
  disconnect() {}
} as never;

let root: Root;
const ref = createRef<TerminalInstanceHandle>();
const settle = () => act(() => new Promise<void>((r) => setTimeout(r, 20)));
async function mount(): Promise<void> {
  root = createRoot(document.createElement("div"));
  await act(async () =>
    root.render(<TerminalInstance ref={ref} terminalId="t" pageId="p" visible />),
  );
}

beforeEach(() => {
  be.screen = [];
});
afterEach(async () => {
  await act(async () => root.unmount());
});

it("is above the pane's own output and off its screen, once", async () => {
  keepOutputForPane("t", async (write) => write("earlier"));
  await mount();
  expect(ref.current?.writeToDisplay("too soon")).toBe(false);
  be.started();
  await settle();
  expect(be.screen).toEqual(["earlier\r\n\r\n\r\n\x1b[H", "own output"]);
  expect(ref.current?.writeToDisplay("now")).toBe(true);

  await act(async () => root.unmount());
  be.screen = [];
  await mount();
  be.started();
  await settle();
  expect(be.screen).toEqual(["own output"]);
});

it("goes on waiting when the pane goes while it is being read", async () => {
  let read = () => {};
  keepOutputForPane("t", async (write) => {
    await new Promise<void>((done) => (read = done));
    return write("earlier");
  });
  await mount();
  be.started();
  await settle();
  await act(async () => root.unmount());
  read();
  await settle();
  expect(be.screen).toEqual([]);

  await mount();
  be.started();
  await settle();
  read();
  await settle();
  expect(be.screen[0]).toContain("earlier");
});

it("does not keep a pane from its own output when it cannot be read", async () => {
  const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
  keepOutputForPane("t", async () => {
    throw new Error("disk");
  });
  await mount();
  be.started();
  await settle();
  expect(be.screen).toEqual(["own output"]);
  warn.mockRestore();
});
