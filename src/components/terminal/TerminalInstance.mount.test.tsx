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

import { act, createRef } from "react";
import { createRoot, type Root } from "react-dom/client";
import { Terminal } from "@xterm/xterm";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { gunzipSync } from "node:zlib";
import type { ITerminalBackend, RingSize } from "./backends";
import { gridOf } from "./gridOfTerminalHelpers";
import { COLOR_DEFAULT, type GridSnapshot } from "./paintGrid";
import type { RemoteHistoryDetail } from "./remoteTabs";
import type { ShellIntegrationEvent } from "./shellIntegrationEvents";
import type { TerminalInstanceHandle } from "./TerminalInstance";

const { pane } = vi.hoisted(() => ({
  pane: {
    invoke: (_cmd: string, _args?: Record<string, unknown>): unknown => null,
    backend: null as unknown,
    /** Why its terminal cannot be built. */
    displayError: null as unknown,
    /** The window hears the output, and what is called once it does after all. */
    listening: true,
    onListening: [] as (() => void)[],
    /** This window has the terminal. */
    owned: true,
    onOutput: null as ((payload: { data: string; offset: number }) => void) | null,
    onExit: null as ((payload: { exitCode: number; endOffset?: number }) => void) | null,
  },
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: async (cmd: string, args?: Record<string, unknown>) => pane.invoke(cmd, args),
}));
vi.mock("./backends", () => ({
  createTerminalBackend: async () => {
    if (pane.displayError) throw pane.displayError;
    return pane.backend;
  },
}));
vi.mock("./backends/webglContextLru", () => ({ setWebglSlotVisible: () => {} }));
vi.mock("./contexts/WindowAssignmentsContext", () => ({
  useWindowAssignments: () => ({ isOwned: () => pane.owned }),
}));
vi.mock("./terminalVisibilityTiers", () => ({
  declarePaneTier: () => ({ update: () => {}, release: () => {} }),
}));
vi.mock("./terminalEventDemux", () => ({
  registerTerminalOutputHandler: (_id: string, handler: typeof pane.onOutput) => {
    pane.onOutput = handler;
    return () => (pane.onOutput = null);
  },
  terminalOutputListening: async () => pane.listening,
  whenTerminalOutputListening: (tell: () => void) => {
    pane.onListening.push(tell);
    return () => {};
  },
  registerTerminalExitHandler: (_id: string, handler: typeof pane.onExit) => {
    pane.onExit = handler;
    return () => (pane.onExit = null);
  },
}));

const { TerminalInstance } = await import("./TerminalInstance");
const { REMOTE_HISTORY_EVENT } = await import("./remoteTabs");

const COLS = 160;
const ROWS = 40;

const write = (t: Terminal, data: string | Uint8Array) =>
  new Promise<void>((resolve) => t.write(data, resolve));
const lineAt = (t: Terminal, y: number) =>
  (t.buffer.active.getLine(y)?.translateToString(true) ?? "").trimEnd();
const screenOf = (t: Terminal) =>
  Array.from({ length: t.rows }, (_, y) => lineAt(t, t.buffer.active.baseY + y));
/** Every line of its buffer, the cursor, and which buffer it is. */
const allOf = (t: Terminal) => {
  const { active } = t.buffer;
  const lines = Array.from({ length: active.length }, (_, y) => lineAt(t, y));
  return { type: active.type, cursor: [active.cursorX, active.cursorY], lines };
};

/** Output around the grid's answer. */
interface Around {
  /** Printed behind the pane's first read of the ring: a reconnecting one does not hear it yet. */
  behindRing?: string;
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

/** A terminal's size. */
interface Size {
  cols: number;
  rows: number;
}

/** The runner's side of one terminal whose program printed `history` before the pane mounted. */
class Runner {
  /** The program's screen: a terminal that is open all along, and has the size it prints for. */
  readonly screen: Terminal;
  readonly sizes: RingSize[];
  /** Output before this place is no longer kept. */
  ringStart = 0;
  /** What the grid's answer says instead of the screen. */
  wrongGrid: Partial<GridSnapshot> = {};
  printed = Buffer.alloc(0);
  /** For each line that left the top of the normal screen, where in the output that was. */
  scrolledAt: number[] = [];
  answered = false;
  ringReads = 0;
  /** What the pane wrote to the program. */
  received = "";
  /** The place up to which a pane has parsed the output. */
  parsedThrough = 0;
  /** The program has ended. */
  ended: { exitCode: number } | null = null;
  /** Changes how the pane's terminal parses. */
  whenParsing: (term: Terminal) => void = () => {};
  /** Shows or hides the pane. */
  show = async (_visible: boolean) => {};

  readonly around: Around;

  constructor(around: Around, { cols, rows }: Size = { cols: COLS, rows: ROWS }) {
    this.around = { ...around };
    this.screen = new Terminal({ cols, rows, scrollback: 5_000, allowProposedApi: true });
    this.sizes = [{ offset: 0, cols, rows }];
  }

  resize(cols: number, rows: number) {
    if (cols === this.screen.cols && rows === this.screen.rows) return;
    // The runner's grid only cuts or pads at a new size; the program corrects
    // that with what it prints next.
    const { cells, cursor, cols: had } = this.snapshot();
    // Rows below the cursor go first, then those at the top.
    const gone = Math.max(0, cursor.row + 1 - rows);
    const blank = { c: " ", fg: COLOR_DEFAULT, bg: COLOR_DEFAULT, a: 0 };
    this.wrongGrid = {
      cells: Array.from({ length: rows * cols }, (_, i) => {
        const col = i % cols;
        return (col < had && cells[(gone + Math.floor(i / cols)) * had + col]) || blank;
      }),
      cursor: {
        row: cursor.row - gone,
        col: Math.min(cursor.col, cols - 1),
        visible: true,
      },
    };
    this.screen.resize(cols, rows);
    this.sizes.push({ offset: this.printed.length, cols, rows });
  }

  /** The program prints: the runner has it at once, the pane when it is delivered. */
  async print(text: string | Uint8Array): Promise<() => void> {
    const offset = this.printed.length;
    if (text.length > 0) this.wrongGrid = {};
    const data = Buffer.from(text as string);
    this.printed = Buffer.concat([this.printed, data]);
    await write(this.screen, data);
    const left = this.screen.buffer.normal.baseY - this.scrolledAt.length;
    this.scrolledAt.push(...Array<number>(Math.max(0, left)).fill(offset));
    return () => {
      if (data.length > 0) pane.onOutput?.({ data: data.toString("base64"), offset });
    };
  }

  async invoke(cmd: string, args: Record<string, unknown> = {}): Promise<unknown> {
    if (cmd === "terminal_resize") {
      this.resize(args.cols as number, args.rows as number);
    }
    if (cmd === "terminal_write") {
      this.received += Buffer.from(args.data as string, "base64").toString();
    }
    if (cmd === "terminal_ack") {
      this.parsedThrough = Math.max(this.parsedThrough, (args.parsedThrough as number) ?? 0);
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

  /** The program ends, and the runner says where its output ended. */
  end() {
    this.ended = { exitCode: 0 };
    pane.onExit?.({ exitCode: 0, endOffset: this.printed.length });
  }

  /** The ring as it is now. What the program prints right behind it comes as output. */
  async ring() {
    this.ringReads++;
    const { ringStart: startOffset, printed, parsedThrough, ended } = this;
    const sizes = [...this.sizes];
    const { behindRing = "" } = this.around;
    this.around.behindRing = "";
    (await this.print(behindRing))();
    const bytes = new Uint8Array(printed.subarray(startOffset));
    return { bytes, startOffset, endOffset: printed.length, sizes, parsedThrough, ended };
  }

  deliver(event: () => void) {
    if (this.around.late > 0) setTimeout(event, this.around.late);
    else event();
  }

  private snapshot(): GridSnapshot {
    const { type } = this.screen.buffer.active;
    return {
      ...gridOf(this.screen),
      alt_since: type === "alternate" ? this.printed.lastIndexOf("\x1b[?1049h") : undefined,
      stream_offset: this.printed.length,
      scrolled_at: this.scrolledAt.slice(-this.screen.rows),
      ...this.wrongGrid,
    };
  }
}

/** The pane's terminal: a real xterm, at xterm's own size until the pane sets it. */
function backendFor(host: Runner, box: Size) {
  const term = new Terminal({ scrollback: 5_000, allowProposedApi: true });
  host.whenParsing(term);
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
    onData: (listener: (data: string) => void) => term.onData(listener),
    onBinary: () => nothing,
    onSelectionChange: () => nothing,
    onSearchResults: () => nothing,
    onOsc633: () => nothing,
    registerLinkProvider: () => nothing,
    attachCustomKeyEventHandler: () => {},
    getInputElement: () => null,
    getViewportElement: () => null,
    setScrollback: (lines: number) => void (term.options.scrollback = lines),
    reset: () => term.reset(),
    fit: () => term.resize(box.cols, box.rows),
    resize: (cols: number, rows: number) => term.resize(cols, rows),
    get cols() {
      return term.cols;
    },
    get rows() {
      return term.rows;
    },
    get cursorRow() {
      return term.buffer.active.cursorY;
    },
    getBufferLength: () => term.buffer.active.length,
    getBufferLine: (y: number) => term.buffer.active.getLine(y)?.translateToString(true) ?? null,
    // Longer than the pane waits before it looks again whether an exit can be told.
    readScrollbackRing: async () => {
      const ring = await host.ring();
      await new Promise((resolve) => setTimeout(resolve, 25));
      return ring;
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
/** Who is told about the size of a pane's box. */
const watchers = new Set<() => void>();

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  // A pane learns things while nobody acts, and tells its box.
  const { error } = console;
  vi.spyOn(console, "error").mockImplementation((...args: unknown[]) => {
    if (!String(args[0]).includes("not wrapped in act")) error(...args);
  });
  vi.stubGlobal(
    "ResizeObserver",
    class {
      constructor(readonly tell: () => void) {}
      observe() {
        watchers.add(this.tell);
        setTimeout(() => watchers.has(this.tell) && this.tell());
      }
      disconnect() {
        watchers.delete(this.tell);
      }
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
    /** So many bytes of the history are no longer kept. */
    lost = 0,
    onExit = () => {},
    onShellIntegration = (_event: ShellIntegrationEvent) => {},
  } = {},
) {
  const host = new Runner(around);
  await host.print(program.history);
  host.ringStart = lost;
  const { backend, term, output, added } = backendFor(host, { cols: COLS, rows: ROWS });
  if (!ring) backend.readScrollbackRing = () => Promise.reject(new Error("no ring"));
  pane.backend = backend;
  pane.invoke = (cmd, args) => host.invoke(cmd, args);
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
  const around = { behindRing: "a\r\n", before: "b\r\n", after: "c\r\n", late: 0 };
  const history = log.history.trimEnd().split("\r\n");
  const allLines = [...history, "a", "b", "c", "step 7", "step 8", "step 9"];

  it("keeps each line of a log once", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    for (const isReconnecting of [false, true]) {
      for (const how of [{ late: 20 }, { skipped: true }, { refused: true }]) {
        const { lines, added } = await mountOver(log, { ...around, ...how }, { isReconnecting });
        await vi.waitFor(() => expect(lines()).toEqual(allLines));
        expect(added, "its terminal knows the whole picture").toEqual([]);
        await act(async () => root.render(null));
      }
    }
  });

  it("is painted when the beginning of the output is gone", async () => {
    for (const isReconnecting of [false, true]) {
      for (const [, around] of cases) {
        for (const program of [log, redrawing]) {
          // Cut inside a line: what is left does not say where the cursor was.
          const lost = program.history.indexOf("\n", 500) - 3;
          const { host, term, given, added } = await mountOver(program, around(program), {
            isReconnecting,
            lost,
          });
          expect(screenOf(term)).toEqual(screenOf(host.screen));
          expect(given).toBe(host.printed.subarray(lost).toString());
          expect(added).toHaveLength(1);
          await act(async () => root.render(null));
        }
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
        expect(given).toBe(log.history + (isReconnecting ? "" : around.behindRing));
        expect(added).toEqual([]);
        // One more would reset the counters of the pane that shows it next. A
        // reconnecting pane has sent for the ring by the time it is unmounted.
        expect(host.ringReads).toBe(isReconnecting && behind ? 2 : 1);
      }
    }
  });

  it("writes nothing once it is unmounted, though its history could not be read", async () => {
    const host = new Runner(nothing);
    const { backend, output, added } = backendFor(host, { cols: COLS, rows: ROWS });
    let asked = false;
    backend.readScrollbackRing = async () => {
      (await host.print("late\r\n"))();
      await act(async () => root.render(null));
      asked = true;
      throw new Error("no ring");
    };
    pane.backend = backend;
    pane.invoke = (cmd, args) => host.invoke(cmd, args);
    await act(async () => root.render(<TerminalInstance terminalId="t" visible pageId="page" />));
    await vi.waitFor(() => expect(asked).toBe(true));
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect([...output, ...added]).toEqual([]);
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

describe("a pane without its text", () => {
  const box = { cols: COLS, rows: ROWS };
  const lines = (from: number, to: number) =>
    Array.from({ length: to - from }, (_, i) => `step ${from + i}`);
  const text = (from: number, to: number) =>
    lines(from, to)
      .map((line) => `${line}\r\n`)
      .join("");
  const LATE = "Older text of this session is still loading.";
  const MISSING = "Older text of this session could not be loaded.";
  const SLOW =
    "The text of this session is taking longer than usual to load. Waiting does not stop your session.";
  const DISPLAY = "The text of this session can't be shown here. This does not stop your session.";
  const DEAF =
    "New text does not arrive here. What you see may be old. This does not stop your session.";

  const notice = () => document.querySelector<HTMLElement>("[data-pane-notice]");
  /** The sentence of the box, and its buttons. */
  const says = () => {
    const shown = notice();
    if (!shown) return null;
    return [
      shown.querySelector("span")?.textContent ?? shown.textContent,
      ...[...shown.querySelectorAll("button")].map(
        (b) =>
          (b.textContent || b.getAttribute("aria-label")) +
          (b.ariaDisabled === "true" ? " (off)" : ""),
      ),
    ];
  };
  const press = (label: string) =>
    act(async () => {
      const buttons = [...document.querySelectorAll("button")];
      buttons.find((b) => (b.textContent || b.getAttribute("aria-label")) === label)?.click();
    });
  const pass = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));
  /** The clock has to run for the program's own screen to take it. */
  const print = async (host: Runner, output: string) => {
    const printed = host.print(output);
    await pass(20);
    return printed;
  };
  const filled = (term: Terminal) => allOf(term).lines.filter((line) => line !== "");

  /** Mount a pane whose terminal is new each time. */
  const mount = async (host: Runner, { visible = true, ring = host.ring.bind(host) } = {}) => {
    const shown = { term: null as unknown as Terminal };
    const build = () => {
      const made = backendFor(host, box);
      shown.term = made.term;
      pane.backend = Object.defineProperties(made.backend, {
        readScrollbackRing: { value: () => ring() },
      });
    };
    build();
    pane.invoke = (cmd, args) => {
      // The cleanup of a pane that is built again.
      if (cmd === "terminal_flow_reset") build();
      return host.invoke(cmd, args);
    };
    const show = (on: boolean) =>
      act(async () => root.render(<TerminalInstance terminalId="t" visible={on} pageId="page" />));
    await show(visible);
    return { shown, show };
  };

  beforeEach(() => {
    vi.useFakeTimers({
      toFake: [
        "setTimeout",
        "clearTimeout",
        "setInterval",
        "clearInterval",
        "Date",
        "requestAnimationFrame",
      ],
    });
    vi.setSystemTime(new Date(2027, 0, 2, 14, 2, 0));
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.spyOn(console, "error").mockImplementation(() => {});
  });
  afterEach(() => {
    // First: what a test stubbed was the false clock's own.
    vi.unstubAllGlobals();
    vi.useRealTimers();
    pane.displayError = null;
    pane.listening = true;
    pane.onListening = [];
  });

  it("says that its display could not be started, and is built again", async () => {
    const host = new Runner(nothing);
    await print(host, text(0, 3));
    pane.displayError = new Error("no canvas");
    const { shown } = await mount(host);
    await pass(10);
    expect(says()).toEqual([DISPLAY, "Reload this view"]);
    expect(notice()?.title).toBe("no canvas");
    await press("Reload this view");
    await pass(10);
    expect(says()).toEqual([`Reloading did not help. ${DISPLAY}`, "Reload this view"]);
    pane.displayError = null;
    notice()?.querySelector("button")?.focus();
    await press("Reload this view");
    expect(says()).toEqual([DISPLAY, "Reloading... (off)"]);
    // It keeps the keyboard, and does nothing more.
    expect(document.activeElement?.textContent).toBe("Reloading...");
    expect((document.activeElement as HTMLButtonElement).disabled).toBe(false);
    const built = pane.backend;
    await press("Reloading...");
    expect(pane.backend).toBe(built);
    await pass(200);
    expect(says()).toBeNull();
    expect(filled(shown.term)).toEqual(lines(0, 3));
    expect(host.received).toBe("");
  });

  it("says that it hears no new output, until it does, and then asks for what it missed", async () => {
    const host = new Runner(nothing);
    await print(host, text(0, 3));
    pane.listening = false;
    const { shown } = await mount(host);
    await pass(200);
    expect(says()).toEqual([DEAF, "Reload this view"]);
    // Nobody hears this, nor the end.
    await print(host, text(3, 6));
    host.ended = { exitCode: 0 };
    await act(async () => pane.onListening.forEach((tell) => tell()));
    await pass(500);
    expect(says()).toBeNull();
    expect(filled(shown.term)).toEqual([...lines(0, 6), "[Process exited with code 0]"]);
  });

  it("says that its text takes long while it is on screen, and since when", async () => {
    const host = new Runner(nothing);
    await print(host, text(0, 3));
    const frames: FrameRequestCallback[] = [];
    vi.stubGlobal("requestAnimationFrame", (frame: FrameRequestCallback) => frames.push(frame));
    const { show } = await mount(host, { visible: false });
    await pass(60_000);
    expect(says()).toBeNull();
    const region = document.querySelector('[role="status"]');
    expect(region?.textContent).toBe("");
    await show(true);
    await pass(4_900);
    expect(says()).toBeNull();
    await pass(200);
    expect(says()).toEqual([SLOW]);
    expect(region?.textContent, "a screen reader hears it").toBe(SLOW);
    await pass(56_000);
    expect(says()).toEqual([`${SLOW} Since 14:03.`, "Reload this view"]);
    await press("Reload this view");
    expect(says()).toEqual([`${SLOW} Since 14:03.`, "Reloading... (off)"]);
    await pass(5_100);
    expect(says()).toEqual([`Reloading did not help. ${SLOW} Since 14:03.`, "Reload this view"]);
    await act(async () => frames.forEach((frame) => frame(0)));
    await pass(500);
    expect(says()).toBeNull();
  });

  it("goes on without its history when that is late, and shows all when it comes", async () => {
    const host = new Runner(nothing);
    await print(host, text(0, 60));
    let answer = () => {};
    const slow = new Promise<void>((resolve) => (answer = resolve));
    const { shown } = await mount(host, {
      ring: async () => {
        if (host.ringReads > 0) return host.ring();
        const ring = await host.ring();
        await slow;
        return ring;
      },
    });
    await pass(1_000);
    (await print(host, text(60, 62)))();
    await pass(3_900);
    expect(says()).toBeNull();
    await pass(400);
    expect(says()).toEqual([LATE]);
    (await print(host, text(62, 64)))();
    await pass(100);
    expect(filled(shown.term)).toEqual(lines(60, 64));
    await act(async () => answer());
    await pass(1_000);
    expect(says()).toBeNull();
    expect(filled(shown.term)).toEqual(lines(0, 64));
    (await print(host, text(64, 65)))();
    await pass(100);
    expect(filled(shown.term)).toEqual(lines(0, 65));
  });

  it("repeats a refused read of its history once", async () => {
    const host = new Runner(nothing);
    await print(host, text(0, 3));
    let refused = false;
    const { shown } = await mount(host, {
      ring: async () => {
        if (refused) return host.ring();
        refused = true;
        throw new Error("busy");
      },
    });
    await pass(200);
    expect(says()).toBeNull();
    expect(vi.mocked(console.warn).mock.calls.flat().join()).not.toContain(
      "reading the scrollback",
    );
    expect(filled(shown.term)).toEqual(lines(0, 3));
  });

  it.each([
    ["is refused twice", () => Promise.reject(new Error("busy")), "busy"],
    ["comes without data", async () => null as never, "the runner answered without data"],
  ])("says that its history is missing when it %s", async (_, ring, why) => {
    const host = new Runner(nothing);
    await print(host, text(0, 60));
    const { shown } = await mount(host, { ring });
    await pass(300);
    expect(says()).toEqual([MISSING, "Reload this view", "Close"]);
    expect(notice()?.title).toBe(why);
    (await print(host, text(60, 62)))();
    await pass(300);
    expect(filled(shown.term).slice(-2)).toEqual(lines(60, 62));
    await press("Close");
    expect(says()).toEqual(["Older text is missing"]);
  });

  it("knows after a reload too that its program has ended", async () => {
    const host = new Runner(nothing);
    await print(host, text(0, 3));
    let broken = true;
    const ring = async () => {
      if (broken) throw new Error("busy");
      // As an older runner answers.
      return { ...(await host.ring()), ended: null };
    };
    const { shown } = await mount(host, { ring });
    await pass(300);
    await act(async () => host.end());
    await pass(300);
    broken = false;
    await press("Reload this view");
    await pass(500);
    expect(says()).toBeNull();
    expect(filled(shown.term)).toEqual([...lines(0, 3), "[Process exited with code 0]"]);
  });

  it("says nothing when its program has printed nothing", async () => {
    await mount(new Runner(nothing));
    await pass(70_000);
    expect(says()).toBeNull();
  });
});

/** Mount a pane with this box over `host`, and wait until it has settled. */
async function openPane(
  host: Runner,
  box: Size,
  { shownLater = false, onExit = (_code: number | null) => {} } = {},
) {
  const { backend, term, added } = backendFor(host, box);
  pane.backend = backend;
  pane.invoke = (cmd, args) => host.invoke(cmd, args);
  const show = (visible: boolean) => {
    vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(visible ? 1_600 : 0);
    return act(async () => {
      root.render(
        <TerminalInstance terminalId="t" visible={visible} pageId="page" onExit={onExit} />,
      );
    });
  };
  await show(!shownLater);
  if (shownLater) {
    // It looks for a box for a second.
    await new Promise((resolve) => setTimeout(resolve, 1_200));
    await show(true);
  }
  await vi.waitFor(() => expect([term.cols, term.rows]).toEqual([box.cols, box.rows]));
  await new Promise((resolve) => setTimeout(resolve, 60));
  await write(term, "");
  return { term, added, show };
}

describe("the end of a program", () => {
  const box = { cols: COLS, rows: ROWS };
  const END = "[Process exited with code 0]";
  const steps = (from: number, to: number) =>
    Array.from({ length: to - from }, (_, i) => `step ${from + i}`);
  const text = (lines: string[]) => lines.map((line) => `${line}\r\n`).join("");
  const linesOf = (term: Terminal) => allOf(term).lines.filter((line) => line !== "");
  const settled = () => new Promise((resolve) => setTimeout(resolve, 120));

  it.each([10, 2_540])(
    "stands behind the %i lines it printed while its pane was hidden",
    async (count) => {
      const host = new Runner(nothing);
      const { term, show } = await openPane(host, box);
      await show(false);
      (await host.print(text(steps(0, count))))();
      host.end();
      await settled();
      await show(true);
      await settled();
      const lines = linesOf(term);
      expect(lines.slice(-11)).toEqual([...steps(count - 10, count), END]);
      expect(lines.filter((line) => line === END)).toHaveLength(1);
      expect(host.ringReads, "once to mount, once for the rest").toBe(2);
    },
  );

  it("stands behind a burst that the runner sent only in part", async () => {
    const host = new Runner(nothing);
    const { term } = await openPane(host, box);
    (await host.print(text(steps(0, 50))))();
    await host.print(text(steps(50, 500)));
    host.end();
    await settled();
    expect(linesOf(term)).toEqual([...steps(0, 500), END]);
  });

  it("does not read the ring for a pane that has everything", async () => {
    const host = new Runner(nothing);
    const { term } = await openPane(host, box);
    (await host.print(text(steps(0, 50))))();
    host.end();
    await settled();
    expect(linesOf(term)).toEqual([...steps(0, 50), END]);
    expect(host.ringReads).toBe(1);
  });

  it.each([false, true])(
    "is behind the picture when output is lost that a hidden pane missed (mounted hidden: %s)",
    async (shownLater) => {
      vi.spyOn(console, "warn").mockImplementation(() => {});
      const host = new Runner(nothing);
      await host.print(text(steps(0, 60)));
      if (shownLater) {
        host.ringStart = host.printed.length - 30;
        host.end();
      }
      const { term, show } = await openPane(host, box, { shownLater });
      if (!shownLater) {
        await show(false);
        (await host.print(text(steps(60, 160))))();
        host.ringStart = host.printed.length - 30;
        host.end();
        await settled();
        await show(true);
      }
      await settled();
      const count = shownLater ? 60 : 160;
      const lines = linesOf(term);
      expect(lines.slice(-31)).toEqual([...steps(count - 30, count), END]);
      expect(lines.filter((line) => line === END)).toHaveLength(1);
    },
  );

  it("is told by a pane that is mounted after it, which then takes no input", async () => {
    const host = new Runner(nothing);
    await host.print(text(steps(0, 5)));
    host.end();
    for (let mount = 0; mount < 2; mount++) {
      const onExit = vi.fn();
      const { term } = await openPane(host, box, { onExit });
      await settled();
      expect(linesOf(term)).toEqual([...steps(0, 5), END]);
      expect(onExit.mock.calls).toEqual([[0]]);
      await act(async () => root.render(null));
    }
    const pane = createRef<TerminalInstanceHandle>();
    await act(async () =>
      root.render(<TerminalInstance ref={pane} terminalId="t" visible pageId="page" />),
    );
    await settled();
    const answer = await pane.current?.writeToTerminal("x", "keyboard");
    expect(answer).toMatchObject({ success: false });
    expect(host.received).toBe("");
  });

  describe("and the earlier output of a remote tab", () => {
    const earlier = (report: RemoteHistoryDetail["report"]) =>
      window.dispatchEvent(
        new CustomEvent(REMOTE_HISTORY_EVENT, {
          detail: { terminalId: "t", bytes: Buffer.from("earlier\r\n"), report },
        }),
      );

    it("is shown with the last lines, which are printed while the ring is read", async () => {
      const host = new Runner(nothing);
      await host.print(text(steps(0, 60)));
      const { term } = await openPane(host, box);
      // Cut in two: what is open when the pane is emptied does not take from what follows.
      const [first, second] = [`${text(steps(60, 70))}\x1b[3`, "1mend\r\n"];
      host.around.behindRing = first;
      const report = vi.fn();
      earlier(report);
      await vi.waitFor(() => expect(report).toHaveBeenCalled());
      expect(report.mock.calls[0][0]).toMatchObject({ rendered: true });
      await settled();
      expect(linesOf(term)).toEqual(["earlier", ...steps(0, 70)]);
      (await host.print(second))();
      host.end();
      await settled();
      expect(linesOf(term)).toEqual(["earlier", ...steps(0, 70), "end", END]);
      // Once more, now that it has ended.
      earlier(report);
      await settled();
      expect(linesOf(term)).toEqual(["earlier", ...steps(0, 70), "end", END]);
    });

    it("is not shown while the pane is being filled", async () => {
      const report = vi.fn();
      const host = new Runner({ ...nothing, meanwhile: () => earlier(report) });
      await host.print(text(steps(0, 60)));
      const { term } = await openPane(host, box);
      expect(report.mock.calls[0][0]).toMatchObject({ rendered: false });
      expect(linesOf(term)).toEqual(steps(0, 60));
    });
  });
});

describe("what a program asked its terminal", () => {
  const QUESTION = "\x1b[c";
  const ANSWER = "\x1b[?1;2c";
  const box = { cols: COLS, rows: ROWS };

  it("is answered once, however often its pane is mounted", async () => {
    const host = new Runner(nothing);
    await host.print(`$ ask\r\n${QUESTION}`);
    for (let mount = 0; mount < 3; mount++) {
      await openPane(host, box);
      expect(host.received).toBe(ANSWER);
      await act(async () => root.render(null));
    }
    // The program asks again while no pane shows it.
    await host.print(QUESTION);
    await openPane(host, box);
    expect(host.received).toBe(ANSWER + ANSWER);
  });

  it("is answered when it asks while its pane is mounted", async () => {
    for (const around of [{ behindRing: QUESTION }, { before: QUESTION }, { after: QUESTION }]) {
      const host = new Runner({ ...nothing, ...around });
      await host.print("$ ask\r\n");
      await openPane(host, box);
      expect(host.received).toBe(ANSWER);
      await act(async () => root.render(null));
      host.around.before = host.around.after = "";
      await openPane(host, box);
      expect(host.received).toBe(ANSWER);
      await act(async () => root.render(null));
    }
  });

  it("is answered only by the window that has the terminal", async () => {
    const host = new Runner(nothing);
    await host.print(QUESTION);
    pane.owned = false;
    await openPane(host, box);
    expect(host.received).toBe("");
    await act(async () => root.render(null));
    pane.owned = true;
    await openPane(host, box);
    expect(host.received).toBe(ANSWER);
  });

  it("does not keep a key from the program that is pressed during the replay", async () => {
    const host = new Runner(nothing);
    await host.print(`${QUESTION}\x1b]777;\x07${QUESTION}$ `);
    host.parsedThrough = host.printed.length;
    host.whenParsing = (term) =>
      term.parser.registerOscHandler(777, () => {
        term.input("y");
        return true;
      });
    await openPane(host, box);
    expect(host.received).toBe("y");
  });
});

describe("a pane shows what a terminal shows that was open all along", () => {
  const wide = (n: number) => `row ${n} `.padEnd(150, "=");

  it("when a full-screen program never draws again", async () => {
    for (const shownLater of [false, true]) {
      const host = new Runner(nothing);
      const rows = Array.from({ length: ROWS }, (_, n) => `\x1b[${n + 1}H${wide(n)}`);
      await host.print(`$ view\r\n\x1b[?1049h${rows.join("")}`);
      const { term, added } = await openPane(host, { cols: COLS, rows: ROWS }, { shownLater });
      expect(screenOf(term)).toEqual(Array.from({ length: ROWS }, (_, n) => wide(n)));
      expect(added).toEqual([]);
      await act(async () => root.render(null));
    }
  });

  it("when a full-screen program set a scroll region before its size changed", async () => {
    const host = new Runner(nothing, { cols: 80, rows: 24 });
    await host.print("$ vi\r\n\x1b[?1049h\x1b[1;24r");
    host.resize(120, 40);
    const lines = Array.from({ length: 39 }, (_, n) => `line ${n + 1}`);
    await host.print(`\x1b[H\x1b[2J${lines.join("\r\n")}`);
    const { term } = await openPane(host, { cols: 120, rows: 40 });
    expect(screenOf(term)).toEqual([...lines, ""]);
  });

  it("when a log's pane has other rows or columns than its terminal had", async () => {
    for (const box of [
      { cols: 120, rows: 50 },
      { cols: 120, rows: 30 },
      { cols: 60, rows: 40 },
    ]) {
      const host = new Runner(nothing, { cols: 120, rows: 40 });
      const lines = Array.from({ length: 100 }, (_, n) => `entry ${n} `.padEnd(50, "."));
      await host.print(lines.map((line) => `${line}\r\n`).join(""));
      const { term } = await openPane(host, box);
      expect(allOf(term)).toEqual(allOf(host.screen));
      expect(allOf(term).lines.filter((line) => line !== "")).toEqual(lines);
      await act(async () => root.render(null));
    }
  });

  it("whatever the runner's own picture says", async () => {
    const host = new Runner(nothing);
    await host.print("1\r\n2\r\n3\r\n\x1b[?1049h\x1b[Hpage\x1b[?1049lback\r\n$ ");
    host.wrongGrid = {
      cells: Array.from({ length: COLS * ROWS }, () => ({
        c: "x",
        fg: COLOR_DEFAULT,
        bg: COLOR_DEFAULT,
        a: 0,
      })),
    };
    const { term } = await openPane(host, { cols: COLS, rows: ROWS });
    expect(screenOf(term).slice(0, 6)).toEqual(["1", "2", "3", "back", "$", ""]);
  });

  it("when the output since a full-screen program began is still there", async () => {
    const host = new Runner(nothing);
    await host.print("$ old\r\n$ view\r\n");
    host.ringStart = 7;
    await host.print(`\x1b[?1049h\x1b[H${wide(0)}`);
    const { term, added } = await openPane(host, { cols: COLS, rows: ROWS });
    expect(screenOf(term)).toEqual(screenOf(host.screen));
    expect(added).toEqual([]);
  });

  const dir = join(__dirname, "../../../src-tauri/src/terminal/fixtures/idle-chrome");
  const recordings = readdirSync(dir)
    .filter((file) => file.endsWith(".vt.gz"))
    .map((name) => {
      const [, cols, rows] = /-(\d+)x(\d+)\.vt\.gz$/.exec(name)!.map(Number);
      return { name, cols, rows, recorded: gunzipSync(readFileSync(join(dir, name))) };
    });
  /** Numbers from `low` to below `high`, the same in every run. */
  const randoms = (seed: number) => (low: number, high: number) => {
    seed = (seed * 48_271) % 2_147_483_647;
    return low + (seed % (high - low));
  };

  it("when the beginning of the output is gone", { timeout: 60_000 }, async () => {
    const random = randoms(11);
    for (const { name, cols, rows, recorded } of recordings) {
      for (const fullScreen of [false, true]) {
        const host = new Runner(nothing, { cols, rows });
        const shell = "one\r\n\x1b[31mtwo\x1b[m\r\n$ claude\r\n";
        await host.print(fullScreen ? `${shell}\x1b[?1049h` : shell);
        const cut = random(1, recorded.length);
        await host.print(recorded.subarray(0, cut));
        host.ringStart = random(shell.length + 1, host.printed.length);
        const { term, added } = await openPane(host, { cols, rows });
        const where = `${name} at ${host.ringStart}, ${cut}`;
        expect(added, where).toHaveLength(1);
        expect(gridOf(term), where).toEqual(gridOf(host.screen));
        (await host.print("\x1b[?1049l\x1b[31m$ "))();
        await vi.waitFor(() => expect(gridOf(term), where).toEqual(gridOf(host.screen)));
        if (fullScreen) expect(screenOf(term).slice(0, 4)).toEqual(["one", "two", "$ claude", "$"]);
        await act(async () => root.render(null));
      }
    }
  });

  describe("when output was lost while it was hidden", () => {
    const shell = "one\r\ntwo\r\n$ view\r\n";
    const page = `\x1b[?1049h\x1b[2;38r${wide(0)}\x1b[9;1H${wide(8)}`;
    const back = "\x1b[?1049lback\r\n$ ";

    /** A pane that is hidden while `hidden` is printed, of which the ring keeps the end. */
    async function reveal(history: string, hidden: string) {
      const host = new Runner(nothing);
      await host.print(history);
      const { term, added, show } = await openPane(host, { cols: COLS, rows: ROWS });
      await show(false);
      (await host.print(hidden))();
      host.ringStart = host.printed.length - 30;
      await show(true);
      return { host, term, added };
    }

    it.each([
      ["on the normal screen", shell, `${log.history}\x1b[4;5H\x1b[31mhere`],
      ["in a full-screen program", shell + page, `${log.history}\x1b[2J\x1b[4;5H\x1b[31mhere`],
      ["in one that began meanwhile", shell, `${page}${log.history}\x1b[4;5H\x1b[31mhere`],
    ])("%s", async (_, history, hidden) => {
      const { host, term } = await reveal(history, hidden);
      await vi.waitFor(() => expect(gridOf(term)).toEqual(gridOf(host.screen)));
      (await host.print(`.${back}`))();
      await vi.waitFor(() => expect(gridOf(term)).toEqual(gridOf(host.screen)));
    });

    /** The lines it has, without the notice. */
    const linesOf = (term: Terminal) =>
      allOf(term).lines.filter((line) => line !== "" && !line.includes("[qontinui]"));
    const steps = (from: number, to: number) =>
      Array.from({ length: to - from }, (_, i) => `step ${from + i}`);
    const print = (lines: string[]) => lines.map((line) => `${line}\r\n`).join("");

    it.each([
      // The pane had 40 rows, 39 of them lines: none that left the screen is missing.
      ["few lines, and the screen was full", 60, 12, 0],
      ["few lines, and the screen was not", 20, 30, 0],
      ["a screen and more", 60, 100, 100 - 39],
      ["more than the rest of the screen", 5, 60, 60 - 39],
    ])("keeps each line once: %s", async (_, before, hidden, gone) => {
      const { host, term, added } = await reveal(
        print(steps(0, before)),
        print(steps(before, before + hidden)),
      );
      const kept = [...steps(0, before), ...steps(before + gone, before + hidden)];
      await vi.waitFor(() => expect(linesOf(term)).toEqual(kept));
      expect(added.join("").includes("bytes of output were lost")).toBe(gone > 0);
      // It goes on in step: each later line leaves the screen once.
      const more = steps(200, 250);
      (await host.print(print(more)))();
      await vi.waitFor(() => expect(linesOf(term)).toEqual([...kept, ...more]));
      expect(gridOf(term)).toEqual(gridOf(host.screen));
    });

    it("keeps what the ring still had when the pane asked for it", async () => {
      const host = new Runner(nothing);
      await host.print(print(steps(0, 60)));
      const { term, show } = await openPane(host, { cols: COLS, rows: ROWS });
      await show(false);
      (await host.print(print(steps(60, 160))))();
      // It still has the last ten lines. By the time the grid answers, it has others.
      host.ringStart = host.printed.length - print(steps(150, 160)).length;
      host.around.before = print(steps(160, 260));
      host.around.meanwhile = () => {
        host.around.before = "";
        host.ringStart = host.printed.length - 30;
      };
      await show(true);
      await vi.waitFor(() => expect(linesOf(term)).toEqual([...steps(0, 60), ...steps(150, 260)]));
    });

    it.each([
      ["a pane that was filled", false, false],
      ["a pane that was mounted hidden", true, false],
      ["a pane that gets no picture", false, true],
    ])("ends at the size its box got meanwhile: %s", async (_, shownLater, refused) => {
      const host = new Runner({ ...nothing, refused });
      const box = { cols: COLS, rows: ROWS };
      const resized = { cols: 120, rows: 30 };
      let asked = false;
      const losesOutput = () => {
        host.ringStart = host.printed.length - 30;
        // Behind the answer's picture, and long enough for a fit.
        host.around.meanwhile = async () => {
          asked = true;
          Object.assign(box, resized);
          watchers.forEach((tell) => tell());
          await new Promise((resolve) => setTimeout(resolve, 90));
        };
      };
      await host.print(print(steps(0, 60)));
      if (shownLater) losesOutput();
      const { term, show } = await openPane(host, box, { shownLater });
      if (!shownLater) {
        await show(false);
        (await host.print(print(steps(60, 160))))();
        losesOutput();
        await show(true);
      }
      await vi.waitFor(() => expect(asked).toBe(true));
      await new Promise((resolve) => setTimeout(resolve, 250));
      expect([term, host.screen].map(sizeOf)).toEqual([resized, resized]);
    });

    const sizeOf = ({ cols, rows }: Terminal) => ({ cols, rows });
    const pause = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

    /**
     * A filled pane is hidden, loses output, and is shown with `resized` as its box.
     * `slow` waits in front of the answer to its next reads of the ring.
     */
    async function revealResized(resized: Size, slow: () => Promise<unknown>) {
      const host = new Runner(nothing);
      const box = { cols: COLS, rows: ROWS };
      await host.print(print(steps(0, 60)));
      const { term, added, show } = await openPane(host, box);
      await show(false);
      (await host.print(print(steps(60, 72))))();
      host.ringStart = host.printed.length - 30;
      Object.assign(box, resized);
      const ring = host.ring.bind(host);
      let waited = false;
      host.ring = async () => {
        const read = await ring();
        if (!waited) await slow();
        waited = true;
        return read;
      };
      await show(true);
      watchers.forEach((tell) => tell());
      return { host, term, added };
    }

    it.each([
      ["more rows", { cols: COLS, rows: ROWS + 20 }],
      ["fewer rows", { cols: COLS, rows: ROWS - 12 }],
      ["fewer columns", { cols: 60, rows: ROWS }],
    ])("keeps each line once when its box has %s and the ring comes late", async (_, resized) => {
      const { host, term } = await revealResized(resized, () => pause(120));
      await pause(70);
      expect([term, host.screen].map(sizeOf), "no fit yet").toEqual(
        Array(2).fill({ cols: COLS, rows: ROWS }),
      );
      await vi.waitFor(() => expect([term, host.screen].map(sizeOf)).toEqual([resized, resized]));
      expect(linesOf(term)).toEqual(steps(0, 72));
    });

    it.each([
      ["no ring comes", () => Promise.reject(new Error("no ring"))],
      ["the ring never comes", () => new Promise(() => {})],
    ])("gets the size of its box when %s", { timeout: 15_000 }, async (_, slow) => {
      vi.spyOn(console, "warn").mockImplementation(() => {});
      const resized = { cols: 120, rows: 30 };
      const { host, term } = await revealResized(resized, slow);
      await vi.waitFor(() => expect([term, host.screen].map(sizeOf)).toEqual([resized, resized]), {
        timeout: 8_000,
      });
    });

    it.each([
      ["first", 1, 2],
      ["first", 9, 2],
      ["next", 1, 2],
      ["next", 9, 2],
    ])(
      "sends its %s size again when the runner refuses it %i times, %i times in all",
      async (which, refusals, sends) => {
        vi.spyOn(console, "warn").mockImplementation(() => {});
        const host = new Runner(nothing);
        const box = { cols: COLS, rows: ROWS };
        const resized = { cols: 120, rows: 30 };
        await host.print(print(steps(0, 5)));
        const { backend, term } = backendFor(host, box);
        pane.backend = backend;
        let left = 0;
        let sent = 0;
        pane.invoke = async (cmd, args) => {
          if (cmd === "terminal_resize") {
            sent += 1;
            if (left-- > 0) throw new Error("refused");
          }
          return host.invoke(cmd, args);
        };
        const refuse = () => {
          Object.assign(box, resized);
          left = refusals;
          sent = 0;
        };
        if (which === "first") refuse();
        await act(async () =>
          root.render(<TerminalInstance terminalId="t" visible pageId="page" />),
        );
        await vi.waitFor(() => expect(screenOf(term).join("")).not.toBe(""));
        await pause(150);
        if (which === "next") {
          refuse();
          watchers.forEach((tell) => tell());
        }
        await pause(400);
        expect(sent).toBe(sends);
        expect(sizeOf(term)).toEqual(resized);
        expect(sizeOf(host.screen)).toEqual(
          refusals < sends ? resized : { cols: COLS, rows: ROWS },
        );
      },
    );

    it("lets a fit wait for a picture that is on its way", async () => {
      const host = new Runner(nothing);
      const box = { cols: COLS, rows: ROWS };
      const resized = { cols: 120, rows: 30 };
      await host.print(print(steps(0, 60)));
      host.ringStart = print(steps(0, 40)).length;
      const { backend, term } = backendFor(host, box);
      pane.backend = backend;
      pane.invoke = (cmd, args) => host.invoke(cmd, args);
      const show = (visible: boolean) =>
        act(async () =>
          root.render(<TerminalInstance terminalId="t" visible={visible} pageId="page" />),
        );
      await show(false);
      await vi.waitFor(() => expect(screenOf(term).join("")).not.toBe(""));
      await pause(100);
      // Nothing was missed, so it asks for the picture alone.
      const { ringReads } = host;
      const seen: Size[] = [];
      host.around.meanwhile = async () => {
        Object.assign(box, resized);
        watchers.forEach((tell) => tell());
        await pause(90);
        seen.push(sizeOf(term), sizeOf(host.screen));
      };
      await show(true);
      await vi.waitFor(() => expect(sizeOf(term)).toEqual(resized));
      expect(seen).toEqual(Array(2).fill({ cols: COLS, rows: ROWS }));
      expect(host.ringReads).toBe(ringReads);
    });

    it("lets the first fit wait for output that it had to ask for again", async () => {
      const host = new Runner({
        ...nothing,
        before: print(steps(60, 65)),
        after: print(steps(65, 70)),
        skipped: true,
      });
      await host.print(print(steps(0, 60)));
      const resized = { cols: 120, rows: 30 };
      const { backend, term } = backendFor(host, resized);
      pane.backend = backend;
      pane.invoke = (cmd, args) => host.invoke(cmd, args);
      const ring = host.ring.bind(host);
      const seen: Size[] = [];
      host.ring = async () => {
        const read = await ring();
        // The mount's own, the one in front of the picture, and the one behind it.
        if (host.ringReads === 3) {
          await pause(90);
          seen.push(sizeOf(term), sizeOf(host.screen));
        }
        return read;
      };
      await act(async () => root.render(<TerminalInstance terminalId="t" visible pageId="page" />));
      await vi.waitFor(() => expect([term, host.screen].map(sizeOf)).toEqual([resized, resized]));
      expect(seen).toEqual(Array(2).fill({ cols: COLS, rows: ROWS }));
      expect(linesOf(term)).toEqual(steps(0, 70));
    });

    it(
      "goes on, and says what is lost, when the picture never comes",
      { timeout: 15_000 },
      async () => {
        vi.spyOn(console, "warn").mockImplementation(() => {});
        const host = new Runner(nothing);
        const box = { cols: COLS, rows: ROWS };
        const resized = { cols: 120, rows: 30 };
        await host.print(print(steps(0, 60)));
        const { term, added, show } = await openPane(host, box);
        await show(false);
        (await host.print(print(steps(60, 160))))();
        host.ringStart = host.printed.length - 30;
        let answer = () => {};
        host.around.meanwhile = () => new Promise<void>((resolve) => (answer = resolve));
        await show(true);
        Object.assign(box, resized);
        watchers.forEach((tell) => tell());
        (await host.print("here"))();
        await vi.waitFor(() => expect(linesOf(term).at(-1)).toBe("here"), { timeout: 8_000 });
        expect(added.join("")).toContain("bytes of output were lost");
        await vi.waitFor(() => expect([term, host.screen].map(sizeOf)).toEqual([resized, resized]));
        // The answer comes after all.
        const shown = allOf(term);
        answer();
        await pause(100);
        expect(allOf(term)).toEqual(shown);
      },
    );

    /** Mount a pane that stays hidden, and has a box. */
    async function mountHidden(host: Runner) {
      const { backend, term, added } = backendFor(host, { cols: COLS, rows: ROWS });
      pane.backend = backend;
      pane.invoke = (cmd, args) => host.invoke(cmd, args);
      const show = (visible: boolean) =>
        act(async () => {
          root.render(<TerminalInstance terminalId="t" visible={visible} pageId="page" />);
        });
      await show(false);
      await vi.waitFor(() => expect(screenOf(term).join("")).not.toBe(""));
      return { term, added, show };
    }

    it("when it was mounted hidden, and the beginning of the output is gone", async () => {
      const host = new Runner(nothing);
      await host.print(`${shell}${page}\x1b[20;5Hhere`);
      host.ringStart = host.printed.length - 10;
      const { term } = await openPane(host, { cols: COLS, rows: ROWS }, { shownLater: true });
      await vi.waitFor(() => expect(gridOf(term)).toEqual(gridOf(host.screen)));
      (await host.print(`.${back}`))();
      await vi.waitFor(() => expect(gridOf(term)).toEqual(gridOf(host.screen)));
    });

    it.each([
      [25, 0],
      // More than a screen: what the pane did not get is gone.
      [100, 100 - 39],
    ])("keeps each line of a pane that began in the middle: %i", async (hidden, gone) => {
      const host = new Runner(nothing);
      await host.print(print(steps(0, 60)));
      host.ringStart = print(steps(0, 40)).length;
      const { term, added, show } = await mountHidden(host);
      await new Promise((resolve) => setTimeout(resolve, 100));
      (await host.print(print(steps(60, 60 + hidden))))();
      host.ringStart = host.printed.length - 30;
      await show(true);
      const kept = [...steps(40, 60), ...steps(60 + gone, 60 + hidden)];
      await vi.waitFor(() => expect(linesOf(term)).toEqual(kept));
      expect(added.join("").includes("bytes of output were lost")).toBe(gone > 0);
    });

    it("keeps each line once that is printed while the picture is on its way", async () => {
      const host = new Runner(nothing);
      await host.print(print(steps(0, 60)));
      host.ringStart = print(steps(0, 40)).length;
      const { term, added, show } = await mountHidden(host);
      await new Promise((resolve) => setTimeout(resolve, 100));
      host.around.after = print(steps(60, 100));
      host.around.meanwhile = () => new Promise((resolve) => setTimeout(resolve, 30));
      await show(true);
      // The picture brings back what had been on the screen: 39 lines.
      await vi.waitFor(() => expect(linesOf(term)).toEqual(steps(21, 100)));
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(linesOf(term)).toEqual(steps(21, 100));
      expect(added.join(""), "painted").toContain("\x1b[?7l");
    });

    it("paints once when it is shown before it is ready", async () => {
      const host = new Runner(nothing);
      await host.print(print(steps(0, 60)));
      host.ringStart = print(steps(0, 40)).length;
      const box = vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(0);
      const { term, added, show } = await mountHidden(host);
      let ready: (() => void) | undefined;
      let asked = 0;
      pane.invoke = async (cmd, args) => {
        if (cmd === "terminal_resize" && !ready) {
          await new Promise<void>((resolve) => (ready = resolve));
        }
        const answer = await host.invoke(cmd, args);
        if (cmd === "terminal_get_grid") {
          asked++;
          ready?.();
          await new Promise((resolve) => setTimeout(resolve, 40));
        }
        return answer;
      };
      // It drops this. So it is not painted when it gets its box, but later.
      (await host.print(print(steps(60, 85))))();
      box.mockReturnValue(1_600);
      await show(true);
      await vi.waitFor(() => expect(ready).toBeDefined(), { timeout: 2_000 });
      host.ringStart = host.printed.length - 30;
      (await host.print("here"))();
      await vi.waitFor(() => expect(linesOf(term)).toEqual([...steps(40, 85), "here"]));
      await new Promise((resolve) => setTimeout(resolve, 120));
      expect(asked).toBe(1);
      expect(added.join("").split("\x1b[?7l")).toHaveLength(2);
    });

    it("when it has no box yet", async () => {
      const host = new Runner(nothing);
      await host.print(print(steps(0, 60)));
      vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(0);
      const { backend, term } = backendFor(host, { cols: COLS, rows: ROWS });
      pane.backend = backend;
      pane.invoke = (cmd, args) => host.invoke(cmd, args);
      await act(async () => root.render(<TerminalInstance terminalId="t" visible pageId="page" />));
      await vi.waitFor(() => expect(screenOf(term).join("")).not.toBe(""));
      await new Promise((resolve) => setTimeout(resolve, 60));
      await host.print(print(steps(60, 160)));
      host.ringStart = host.printed.length - 30;
      (await host.print("here"))();
      await new Promise((resolve) => setTimeout(resolve, 100));
      vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(1_600);
      const kept = [...steps(0, 60), ...steps(121, 160), "here"];
      await vi.waitFor(() => expect(linesOf(term)).toEqual(kept), { timeout: 2_000 });
      expect(allOf(term).lines.join(" ")).toContain("bytes of output were lost");
    });

    it("when the first it could read of the output began in the middle", async () => {
      const host = new Runner({ ...nothing, before: print(steps(0, 100)), skipped: true });
      host.around.meanwhile = () => {
        host.around.before = "";
        host.ringStart = host.printed.length - 30;
      };
      const { term, added } = await openPane(host, { cols: COLS, rows: ROWS });
      await vi.waitFor(() => expect(gridOf(term)).toEqual(gridOf(host.screen)));
      // It had nothing that could be lost.
      expect(added.join("")).not.toContain("bytes of output were lost");
    });

    it("when it was hidden again before it was painted", async () => {
      const host = new Runner(nothing);
      await host.print(print(steps(0, 60)));
      const { term, added, show } = await openPane(host, { cols: COLS, rows: ROWS });
      await show(false);
      (await host.print(print(steps(60, 160))))();
      host.ringStart = host.printed.length - 30;
      host.around.meanwhile = async () => {
        host.around.meanwhile = undefined;
        await show(false);
        (await host.print(print(steps(160, 260))))();
        host.ringStart = host.printed.length - 30;
      };
      await show(true);
      await new Promise((resolve) => setTimeout(resolve, 120));
      const notices = () => added.join("").split("bytes of output were lost").length - 1;
      expect(notices()).toBe(1);
      await show(true);
      await vi.waitFor(() => expect(gridOf(term)).toEqual(gridOf(host.screen)));
      expect(linesOf(term).slice(-39)).toEqual(steps(221, 260));
      expect(new Set(linesOf(term)).size).toBe(linesOf(term).length);
    });

    it("in a program whose whole output is still there, which is not painted", async () => {
      const next = `${back}${log.history}\x1b[?1049h\x1b[3Hnext`;
      const { host, term, added } = await reveal(shell + page, next);
      await vi.waitFor(() => expect(screenOf(term)).toEqual(screenOf(host.screen)));
      await new Promise((resolve) => setTimeout(resolve, 60));
      expect(added.join("").split("bytes of output were lost")).toHaveLength(2);
      expect(added.join(""), "no paint").not.toContain("\x1b[?7l");
    });
  });

  it("over recordings of Claude Code, wherever it is mounted", { timeout: 60_000 }, async () => {
    const random = randoms(7);
    for (const { name, cols, rows, recorded } of recordings) {
      for (const fullScreen of [false, true]) {
        const host = new Runner(nothing, { cols, rows });
        const cut = random(1, recorded.length);
        const resized = random(0, cut);
        await host.print(fullScreen ? "$ claude\r\n\x1b[?1049h" : "$ claude\r\n");
        await host.print(recorded.subarray(0, resized));
        host.resize(random(40, 140), random(12, 50));
        await host.print(recorded.subarray(resized, cut));
        const box = { cols: random(40, 140), rows: random(12, 50) };
        const { term } = await openPane(host, box);
        expect(allOf(term), `${name} at ${resized}, ${cut}`).toEqual(allOf(host.screen));
        await act(async () => root.render(null));
      }
    }
  });
});
