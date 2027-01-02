// @vitest-environment jsdom
/** What a pane shows of the session's last terminal when it is mounted, and where. */

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import type { Terminal } from "@xterm/xterm";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const { be } = vi.hoisted(() => ({
  be: {
    /** What the runner has of the pane's own output. */
    ring: "",
    /** The size that the pane's box has room for; null: it is hidden. */
    box: null as null | [cols: number, rows: number],
    term: null as unknown as Terminal,
    /** What the person types into the pane's terminal. */
    type: (_: string) => {},
    typed: [] as unknown[],
    output: (_: unknown) => {},
    started: () => {},
  },
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: async (cmd: string, args?: { data?: unknown }) => {
    if (cmd === "terminal_write") be.typed.push(args?.data);
    return { success: true, data: null };
  },
  isTauri: () => false,
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: async (event: string, fn: (e: unknown) => void) => {
    if (event === "terminal-output") be.output = (payload) => fn({ payload });
    return () => {};
  },
}));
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
        write: (data: Uint8Array | string, rendered?: () => void) => term.write(data, rendered),
        fit: () => term.resize(...(be.box ?? [1, 1])),
        onData: (fn: (data: string) => void) => {
          be.type = fn;
          return { dispose: () => {} };
        },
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
          name === "then"
            ? undefined
            : name === "rows" || name === "cols"
              ? term[name]
              : (own[name] ?? (() => ({ dispose: () => {} }))),
      });
    },
  };
});

import { createWithOutput, EARLIER_OUTPUT_WAIT_MS, keepOutputForPane } from "./earlierOutput";
import { leaveSavedScreen } from "./savedScreen";
import { TerminalInstance } from "./TerminalInstance";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
globalThis.ResizeObserver ??= class {
  observe() {}
  unobserve() {}
  disconnect() {}
} as never;

let root: Root;
const marks = vi.fn();
const pass = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
/** The pane is mounted and its terminal is there. */
async function mount(): Promise<void> {
  root = createRoot(document.createElement("div"));
  await act(async () =>
    root.render(<TerminalInstance terminalId="t" pageId="p" visible onShellIntegration={marks} />),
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
  be.box = null;
  be.typed = [];
  marks.mockClear();
  vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockImplementation(() => be.box?.[0] ?? 0);
  vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockImplementation(() => be.box?.[1] ?? 0);
});
afterEach(async () => {
  await unmount();
  vi.restoreAllMocks();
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

it("is written at the width of the pane's box, where a redraw covers what it drew before", async () => {
  // Three frames of a program that was 120 columns wide, each drawn over the last one.
  const frame = (n: number) => `step ${n} ${"-".repeat(110)}\r\n${"=".repeat(118)}\r\n`;
  const saved = [1, 2, 3].map(frame).join("\x1b[2A\r");
  const steps = () => text().filter((line) => line.startsWith("step"));
  be.box = [120, 10];
  keepOutputForPane("t", async (write) => write(saved));
  await mount();
  await start();
  expect(steps()).toEqual([frame(3).split("\r")[0]]);

  // A hidden pane has no box. It shows the text at its first size, above its own output.
  await unmount();
  be.box = null;
  keepOutputForPane("t", async (write) => write(saved));
  await mount();
  await start();
  expect(be.term.cols).toBe(30);
  expect(steps()).not.toEqual([]);
  expect(text().at(-1)).toBe("$ new");
});

it("waits for a restore that does not know the new terminal yet, and loses nothing meanwhile", async () => {
  let answer = () => {};
  const restored = createWithOutput("p", new Set(["old"]), async () => {
    await new Promise<void>((done) => (answer = done));
    keepOutputForPane("t", async (write) => write("earlier"));
  });
  await mount();
  await start();
  await pass(3_000);
  expect(text()).toEqual([]);
  be.type("x");
  expect(be.typed).toHaveLength(1);
  // The program answers. The ring has the first of it too by the time it is read.
  const output = (data: string, offset: number) => ({ terminalId: "t", data: btoa(data), offset });
  await act(async () => {
    be.output(output("x", 5));
    be.output(output("y", 6));
  });
  be.ring += "x";
  answer();
  await restored;
  await pass(200);
  expect(text()).toEqual(["earlier", "$ newxy"]);
});

it("does not hold back a pane that was there before, or one of another page", async () => {
  const never = () => new Promise<void>(() => {});
  void createWithOutput("p", new Set(["t"]), never);
  void createWithOutput("other", new Set(), never);
  await mount();
  await start();
  expect(text()).toEqual(["$ new"]);
});

it("does not keep a new pane from its own output when its creation is never answered", async () => {
  void createWithOutput("p", new Set(), () => new Promise<void>(() => {}));
  await mount();
  await start();
  expect(text()).toEqual([]);
  await pass(EARLIER_OUTPUT_WAIT_MS);
  expect(text()).toEqual(["$ new"]);
});
