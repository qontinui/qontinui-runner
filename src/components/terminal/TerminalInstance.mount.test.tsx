// @vitest-environment jsdom

/**
 * A pane mounting over a program that keeps printing, as every busy pane does
 * when its terminal page is opened: afterwards it must show the program's
 * screen, with each line of its output in the scrollback once.
 *
 * The component, its output stream and xterm are the real ones. `Runner` stands
 * in for the runner's side of one terminal, and places output exactly where it
 * is hard: around the answer to the grid request the mount paints from.
 */

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { Terminal } from "@xterm/xterm";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ITerminalBackend } from "./backends";
import { COLOR_DEFAULT, type GridSnapshot } from "./paintGrid";
import type { ShellIntegrationEvent } from "./shellIntegrationEvents";

const { pane } = vi.hoisted(() => ({
  pane: {
    invoke: (_cmd: string): unknown => null,
    backend: null as unknown,
    onOutput: null as ((payload: { data: string; offset: number }) => void) | null,
    onExit: null as ((payload: { exitCode: number }) => void) | null,
  },
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: async (cmd: string) => pane.invoke(cmd) }));
vi.mock("./backends", () => ({ createTerminalBackend: async () => pane.backend }));
vi.mock("./backends/webglContextLru", () => ({ setWebglSlotVisible: () => {} }));
vi.mock("./contexts/WindowAssignmentsContext", () => ({
  useWindowAssignments: () => ({ isOwned: () => true }),
}));
vi.mock("./terminalVisibilityTiers", () => ({
  declarePaneTier: () => ({ update: () => {}, release: () => {} }),
}));
vi.mock("./terminalEventDemux", () => ({
  registerTerminalOutputHandler: (_id: string, handler: typeof pane.onOutput) => {
    pane.onOutput = handler;
    return () => (pane.onOutput = null);
  },
  terminalOutputListening: async () => true,
  registerTerminalExitHandler: (_id: string, handler: typeof pane.onExit) => {
    pane.onExit = handler;
    return () => (pane.onExit = null);
  },
}));

const { TerminalInstance } = await import("./TerminalInstance");

const COLS = 160;
const ROWS = 40;

const write = (t: Terminal, data: string | Uint8Array) =>
  new Promise<void>((resolve) => t.write(data, resolve));
const lineAt = (t: Terminal, y: number) =>
  (t.buffer.active.getLine(y)?.translateToString(true) ?? "").trimEnd();
const screenOf = (t: Terminal) =>
  Array.from({ length: t.rows }, (_, y) => lineAt(t, t.buffer.active.baseY + y));

/** Output around the grid's answer. */
interface Around {
  /** Printed when the pane resizes its terminal: a reconnecting one does not hear it yet. */
  atResize?: string;
  /** Printed before the grid is read: the snapshot shows it. */
  before: string;
  /** Printed after it. */
  after: string;
  /** Milliseconds from the answer until both arrive, and all later output behind them. */
  late: number;
  /** The program printed faster than the pane rendered: neither is sent. */
  skipped?: boolean;
  /** The program ends behind them. */
  ends?: boolean;
  /** What happens to the pane before it gets the answer. */
  meanwhile?: (show: (visible: boolean) => Promise<void>) => unknown;
  /** The answer is an error. */
  refused?: boolean;
}

/** The runner's side of one terminal whose program printed `history` before the pane mounted. */
class Runner {
  /** The program's screen: what its output draws at the size it prints for. */
  readonly screen = new Terminal({
    cols: COLS,
    rows: ROWS,
    scrollback: 5_000,
    allowProposedApi: true,
  });
  printed = Buffer.alloc(0);
  answered = false;
  ringReads = 0;
  /** Shows or hides the pane. */
  show = async (_visible: boolean) => {};

  constructor(private readonly around: Around) {}

  /** The program prints: the runner has it at once, the pane when it is delivered. */
  async print(text: string): Promise<() => void> {
    const offset = this.printed.length;
    const data = Buffer.from(text);
    this.printed = Buffer.concat([this.printed, data]);
    await write(this.screen, data);
    return () => {
      if (data.length > 0) pane.onOutput?.({ data: data.toString("base64"), offset });
    };
  }

  async invoke(cmd: string): Promise<unknown> {
    if (cmd === "terminal_resize") {
      const { atResize = "" } = this.around;
      this.around.atResize = "";
      (await this.print(atResize))();
    }
    if (cmd !== "terminal_get_grid") return null;
    const first = await this.print(this.around.before);
    const data = this.snapshot();
    const second = await this.print(this.around.after);
    if (!this.around.skipped) {
      this.deliver(first);
      this.deliver(second);
    }
    if (this.around.ends) {
      // Told twice: the process ended, and the session is gone.
      this.deliver(() => pane.onExit?.({ exitCode: 3 }));
      this.deliver(() => pane.onExit?.({ exitCode: 3 }));
    }
    await this.around.meanwhile?.(this.show);
    this.answered = true;
    if (this.around.refused) throw new Error("no grid");
    return { success: true, data };
  }

  deliver(event: () => void) {
    if (this.around.late > 0) setTimeout(event, this.around.late);
    else event();
  }

  private snapshot(): GridSnapshot {
    const { active } = this.screen.buffer;
    return {
      cols: COLS,
      rows: ROWS,
      alt_screen: active.type === "alternate",
      stream_offset: this.printed.length,
      cursor: { row: active.cursorY, col: active.cursorX, visible: true },
      cells: Array.from({ length: ROWS * COLS }, (_, i) => ({
        c:
          active
            .getLine(active.baseY + Math.floor(i / COLS))
            ?.getCell(i % COLS)
            ?.getChars() || " ",
        fg: COLOR_DEFAULT,
        bg: COLOR_DEFAULT,
        a: 0,
      })),
    };
  }
}

/** The pane's terminal: a real xterm, at xterm's own size until the pane fits it. */
function backendFor(host: Runner) {
  const term = new Terminal({ scrollback: 5_000, allowProposedApi: true });
  /** The output the pane was given, in order. */
  const output: Uint8Array[] = [];
  /** What the pane adds itself: the paint, notices. */
  const added: string[] = [];
  const nothing = { dispose: () => {} };
  const backend = {
    open: () => {},
    dispose: () => {},
    focus: () => {},
    write: (data: Uint8Array | string, onRendered?: () => void) => {
      if (typeof data === "string") added.push(data);
      else output.push(data);
      term.write(data, onRendered);
    },
    onData: () => nothing,
    onBinary: () => nothing,
    onSelectionChange: () => nothing,
    onSearchResults: () => nothing,
    onOsc633: () => nothing,
    registerLinkProvider: () => nothing,
    attachCustomKeyEventHandler: () => {},
    getInputElement: () => null,
    getViewportElement: () => null,
    setScrollback: () => {},
    fit: () => term.resize(COLS, ROWS),
    get cols() {
      return term.cols;
    },
    get rows() {
      return term.rows;
    },
    // Longer than the pane waits before it looks again whether an exit can be told.
    readScrollbackRing: async () => {
      host.ringReads++;
      const bytes = new Uint8Array(host.printed);
      await new Promise((resolve) => setTimeout(resolve, 25));
      return { bytes, startOffset: 0, endOffset: bytes.length };
    },
  } satisfies Partial<ITerminalBackend>;
  return { backend, term, output, added };
}

interface Program {
  history: string;
  /** The `n`th thing it prints from then on. */
  prints(n: number): string;
}

/** A build log. */
const log: Program = {
  history: Array.from({ length: 60 }, (_, i) => `history ${i}\r\n`).join(""),
  prints: (n) => `step ${n}\r\n`,
};

/** Text with an input box below it whose status line is redrawn in place, as Claude does it. */
const rule = "─".repeat(COLS);
const redrawing: Program = {
  history:
    Array.from({ length: 30 }, (_, i) => `● Message ${i}: ${"word ".repeat(30)}\r\n\r\n`).join("") +
    `* Thinking (0s)\r\n\r\n${rule}\r\n> \r\n${rule}\r\n  status\x1b[2A\r\x1b[2C`,
  prints: (n) => `\x1b[3A\r* Thinking (${n}s)\x1b[K\x1b[3B\r\x1b[2C`,
};

let root: Root;

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  vi.stubGlobal(
    "ResizeObserver",
    class {
      observe() {}
      disconnect() {}
    },
  );
  vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(1_600);
  vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(900);
  root = createRoot(document.body.appendChild(document.createElement("div")));
});

afterEach(async () => {
  await act(async () => root.unmount());
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

/**
 * Mount a pane over `program` with this output around the grid's answer, then
 * let it print on, unless it has ended.
 */
async function mountOver(
  program: Program,
  around: Around,
  {
    isReconnecting = false,
    ring = true,
    onExit = () => {},
    onShellIntegration = (_event: ShellIntegrationEvent) => {},
  } = {},
) {
  const host = new Runner(around);
  await host.print(program.history);
  const { backend, term, output, added } = backendFor(host);
  pane.backend = ring
    ? backend
    : { ...backend, readScrollbackRing: () => Promise.reject(new Error("no ring")) };
  pane.invoke = (cmd) => host.invoke(cmd);
  host.show = (visible) =>
    act(async () => {
      root.render(
        <TerminalInstance
          terminalId="t"
          visible={visible}
          pageId="page"
          isReconnecting={isReconnecting}
          onExit={onExit}
          onShellIntegration={onShellIntegration}
        />,
      );
    });
  await host.show(true);
  await vi.waitFor(() => expect(host.answered).toBe(true));
  for (const n of around.ends ? [] : [7, 8, 9]) {
    await new Promise((resolve) => setTimeout(resolve, 30));
    host.deliver(await host.print(program.prints(n)));
  }
  const settling = around.skipped ? 250 : 30;
  await new Promise((resolve) => setTimeout(resolve, around.late + settling));
  await write(term, "");
  const lines = () => {
    const all = Array.from({ length: term.buffer.active.length }, (_, y) => lineAt(term, y));
    return all.filter((line) => line !== "");
  };
  return { host, term, given: Buffer.concat(output).toString(), added, lines };
}

const nothing: Around = { before: "", after: "", late: 0 };
const cases: [string, (program: Program) => Around][] = [
  ["nothing", () => nothing],
  ["output the snapshot shows", (p) => ({ ...nothing, before: p.prints(1) })],
  ["output it does not show", (p) => ({ ...nothing, after: p.prints(1) })],
  ["both", (p) => ({ before: p.prints(1), after: p.prints(2) + p.prints(3), late: 0 })],
  ["both, overtaken by the answer", (p) => ({ before: p.prints(1), after: p.prints(2), late: 20 })],
  [
    "both, and none of it is sent",
    (p) => ({ before: p.prints(1), after: p.prints(2), late: 0, skipped: true }),
  ],
];

describe("a pane mounted over a program that prints around the grid's answer", () => {
  for (const [name, around] of cases) {
    it(`shows the program's screen: ${name}`, async () => {
      for (const program of [log, redrawing]) {
        const { host, term, given } = await mountOver(program, around(program));
        expect(screenOf(term)).toEqual(screenOf(host.screen));
        expect(given, "every byte once, in order").toBe(host.printed.toString());
        // The ring can be a megabyte: it is read again only for what never comes.
        expect(host.ringReads).toBe(around(program).skipped ? 3 : 1);
        await act(async () => root.render(null));
      }
    });
  }

  /** A log's lines once more: printed around the answer, then the steps behind them. */
  const around = { atResize: "a\r\n", before: "b\r\n", after: "c\r\n", late: 0 };
  const history = log.history.trimEnd().split("\r\n");
  const allLines = [...history, "a", "b", "c", "step 7", "step 8", "step 9"];

  it("keeps each line of a log once", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    for (const isReconnecting of [false, true]) {
      for (const how of [{ late: 20 }, { skipped: true }, { refused: true }]) {
        const { lines, added } = await mountOver(log, { ...around, ...how }, { isReconnecting });
        await vi.waitFor(() => expect(lines()).toEqual(allLines));
        expect(added).toHaveLength("refused" in how ? 0 : 1);
        await act(async () => root.render(null));
      }
    }
  });

  it("keeps each line when it is hidden meanwhile and shown again later", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    for (const isReconnecting of [false, true]) {
      const meanwhile = (show: Runner["show"]) => show(false);
      const { host, lines, added } = await mountOver(
        log,
        { ...around, meanwhile },
        { isReconnecting },
      );
      await host.show(true);
      await vi.waitFor(() => expect(lines()).toEqual(allLines));
      expect(added, "a hidden pane is not painted").toEqual([]);
      await act(async () => root.render(null));
    }
  });

  it("does nothing more once it is unmounted, before the answer or right behind it", async () => {
    for (const isReconnecting of [false, true]) {
      for (const behind of [false, true]) {
        const unmount = () => act(() => root.render(null));
        const meanwhile = () => (behind ? void setTimeout(unmount, 10) : unmount());
        const { host, given, added } = await mountOver(
          log,
          { ...around, late: 60, meanwhile },
          { isReconnecting },
        );
        expect([pane.onOutput, pane.onExit]).toEqual([null, null]);
        expect(given).toBe(log.history + (isReconnecting ? "" : around.atResize));
        expect(added).toEqual([]);
        // One more would reset the counters of the pane that shows it next. A
        // reconnecting pane has sent for the ring by the time it is unmounted.
        expect(host.ringReads).toBe(isReconnecting && behind ? 2 : 1);
      }
    }
  });

  it("tells that the program ended behind the last it printed", async () => {
    for (const skipped of [false, true]) {
      const onExit = vi.fn();
      const { lines } = await mountOver(log, { ...around, skipped, ends: true }, { onExit });
      const end = ["b", "c", "[Process exited with code 3]"];
      await vi.waitFor(() => expect(lines().slice(-3)).toEqual(end));
      expect(onExit.mock.calls).toEqual([[3]]);
      await act(async () => root.render(null));
    }
  });

  it("tells the page that the program ended even if the pane is never filled", async () => {
    const gone = () => act(async () => root.render(null));
    const unanswered = () => new Promise(() => {});
    for (const [meanwhile, within] of [
      [gone, 1_000],
      [unanswered, 11_000],
    ] as const) {
      const onExit = vi.fn();
      vi.useFakeTimers();
      try {
        // It waits for an answer, and in vain when there is none.
        mountOver(log, { ...around, ends: true, meanwhile }, { onExit }).catch(() => {});
        await vi.advanceTimersByTimeAsync(within);
        expect(onExit.mock.calls).toEqual([[3]]);
      } finally {
        vi.useRealTimers();
      }
    }
  });

  it("gives it a full-screen program's output without a paint", async () => {
    const program: Program = {
      history: "$ top\r\n\x1b[?1049h\x1b[H\x1b[2Jframe 0",
      prints: (n) => `\x1b[H\x1b[2Jframe ${n}`,
    };
    const { host, term, given, added } = await mountOver(program, {
      before: program.prints(1),
      after: program.prints(2),
      late: 20,
    });
    expect(given).toBe(host.printed.toString());
    expect(added).toEqual([]);
    expect(screenOf(term)[0]).toBe("frame 9");
  });

  it("shows the program's screen when the output comes too late to wait for", async () => {
    const { host, term } = await mountOver(redrawing, {
      before: redrawing.prints(1),
      after: redrawing.prints(2),
      late: 600,
    });
    expect(screenOf(term)).toEqual(screenOf(host.screen));
  });

  it("shows the program's screen when its history cannot be read", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const onShellIntegration = vi.fn();
    const { host, term } = await mountOver(redrawing, nothing, {
      ring: false,
      onShellIntegration,
    });
    expect(screenOf(term)).toEqual(screenOf(host.screen));
    // Whether a command runs there is unknown: that part was never parsed.
    expect(onShellIntegration).toHaveBeenCalledWith({ type: "unobserved" });
  });

  it("shows the program's screen when it reconnects", async () => {
    for (const [, around] of cases) {
      const { host, term } = await mountOver(redrawing, around(redrawing), {
        isReconnecting: true,
      });
      expect(screenOf(term)).toEqual(screenOf(host.screen));
      await act(async () => root.render(null));
    }
  });
});
