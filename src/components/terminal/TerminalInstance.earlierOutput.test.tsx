// @vitest-environment jsdom
/** What a pane shows of the session's last terminal when it is mounted, and where. */

import { act, createRef } from "react";
import { createRoot, type Root } from "react-dom/client";
import type { Terminal } from "@xterm/xterm";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const { be } = vi.hoisted(() => ({
  be: {
    /** What the runner has of the pane's own output. */
    ring: "",
    term: null as unknown as Terminal,
    started: () => {},
  },
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: async () => ({ success: true, data: null }),
  isTauri: () => false,
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => {} }));
vi.mock("./contexts/WindowAssignmentsContext", () => ({
  useWindowAssignments: () => ({ isOwned: () => true }),
}));
vi.mock("./backends", async () => {
  const { Terminal } = await import("@xterm/xterm");
  return {
    createTerminalBackend: async () => {
      await new Promise<void>((started) => (be.started = started));
      const term = new Terminal({ cols: 30, rows: 5, allowProposedApi: true });
      be.term = term;
      const own: Record<string, unknown> = {
        rows: 5,
        cols: 30,
        write: (data: Uint8Array | string, rendered?: () => void) => term.write(data, rendered),
        onOsc633: (fn: (data: string) => void) =>
          term.parser.registerOscHandler(633, (data) => (fn(data), true)),
        readScrollbackRing: async () => ({
          bytes: new TextEncoder().encode(be.ring),
          startOffset: 0,
          endOffset: be.ring.length,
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
  };
});

import { EARLIER_OUTPUT_WAIT_MS, keepOutputForPane } from "./earlierOutput";
import { leaveSavedScreen } from "./savedScreen";
import { TerminalInstance, type TerminalInstanceHandle } from "./TerminalInstance";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
globalThis.ResizeObserver ??= class {
  observe() {}
  unobserve() {}
  disconnect() {}
} as never;

let root: Root;
const ref = createRef<TerminalInstanceHandle>();
const marks = vi.fn();
const pass = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
/** The pane is mounted and its terminal is there. */
async function mount(): Promise<void> {
  root = createRoot(document.createElement("div"));
  await act(async () =>
    root.render(
      <TerminalInstance ref={ref} terminalId="t" pageId="p" visible onShellIntegration={marks} />,
    ),
  );
}
async function start(): Promise<void> {
  be.started();
  await pass(100);
}
const unmount = () => act(async () => root.unmount());
const lines = () => {
  const buffer = be.term.buffer.active;
  return Array.from(
    { length: buffer.length },
    (_, i) => buffer.getLine(i)?.translateToString(true) ?? "",
  );
};
const screen = () => lines().slice(-5);
const text = () => lines().filter(Boolean);

beforeEach(() => {
  vi.useFakeTimers();
  be.ring = "$ new";
  marks.mockClear();
});
afterEach(async () => {
  await unmount();
  vi.useRealTimers();
});

it("is above the pane's own output and off its screen, also what was below the cursor", async () => {
  const saved = `1\r\n2\r\n3\r\n4\r\n> input\r\nfooter 1\r\nfooter 2\x1b[2A\r`;
  keepOutputForPane("t", async (write) => write(saved + leaveSavedScreen(false)));
  await mount();
  await start();
  expect(text()).toEqual(["1", "2", "3", "4", "> input", "footer 1", "footer 2", "$ new"]);
  expect(screen()).toEqual(["$ new", "", "", "", ""]);

  // It is shown once.
  await unmount();
  await mount();
  await start();
  expect(text()).toEqual(["$ new"]);
});

it("is not taken by a pane that has no screen yet", async () => {
  await mount();
  expect(ref.current?.writeToDisplay("too soon")).toBe(false);
  await start();
  expect(ref.current?.writeToDisplay("")).toBe(true);
});

it("goes on waiting when the pane goes while it is being read", async () => {
  let read = () => {};
  keepOutputForPane("t", async (write) => {
    await new Promise<void>((done) => (read = done));
    return write("earlier");
  });
  await mount();
  await start();
  await unmount();
  read();
  await pass(100);
  expect(text()).toEqual([]);

  await mount();
  await start();
  read();
  await pass(100);
  expect(text()).toEqual(["earlier", "$ new"]);
});

it("does not keep a pane from its own output when it cannot be read", async () => {
  const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
  keepOutputForPane("t", async () => {
    throw new Error("disk");
  });
  await mount();
  await start();
  expect(text()).toEqual(["$ new"]);
  warn.mockRestore();
});

it("does not keep a pane from its own output when the runner does not answer", async () => {
  let read = () => {};
  keepOutputForPane("t", async (write) => {
    await new Promise<void>((done) => (read = done));
    return write("earlier");
  });
  await mount();
  await start();
  expect(text()).toEqual([]);
  await pass(EARLIER_OUTPUT_WAIT_MS);
  expect(text()).toEqual(["$ new"]);
  // An answer that comes now has lost its place, and waits for the next pane.
  read();
  await pass(100);
  expect(text()).toEqual(["$ new"]);
  await unmount();
  await mount();
  await start();
  read();
  await pass(100);
  expect(text()).toEqual(["earlier", "$ new"]);
});

it("says nothing about where the new shell is", async () => {
  const replayed = () =>
    marks.mock.calls.map(([e]) => e).find((e) => e.type === "replayed_marks")?.mark;
  keepOutputForPane("t", async (write) => write("\x1b]633;A\x07$ old"));
  await mount();
  await start();
  expect(replayed()).toBeUndefined();
  expect(marks.mock.calls.map(([e]) => e.type)).toContain("replayed_marks");

  await unmount();
  marks.mockClear();
  be.ring = "\x1b]633;A\x07$ new";
  await mount();
  await start();
  expect(replayed()).toBe("prompt_start");
});
