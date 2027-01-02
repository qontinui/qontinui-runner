// @vitest-environment jsdom
/**
 * Terminal panes as the operator meets them: the real Terminal page under the real
 * providers, mounted as `App.tsx` mounts them. Stand-ins are the runner behind them, who is
 * signed in with which tenant, and the drawing: the pane's terminal is an xterm that is not
 * drawn.
 */

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import type { Terminal } from "@xterm/xterm";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

/** The box of the pane. */
const COLS = 80;
const ROWS = 24;

const { be } = vi.hoisted(() => ({
  be: {
    /** All that the program printed, and the place before which it is no longer kept. */
    log: "",
    keptFrom: 0,
    sizes: undefined as unknown,
    /** Up to here a pane has read it before. */
    readBefore: undefined as number | undefined,
    ringHangs: false,
    /** The runner's picture of the screen. */
    picture: null as unknown,
    copyHangs: false,
    term: null as unknown as Terminal,
    keys: (_: KeyboardEvent): boolean => true,
    calls: [] as string[],
    /** What the pane typed. */
    typed: "",
    /** When the file locks were read. */
    lockReads: [] as number[],
    listeners: new Map<string, Set<(e: { payload: unknown }) => void>>(),
  },
}));

vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...(await importOriginal<object>()),
  isTauri: () => true,
  invoke: vi.fn(async (cmd: string, args?: Record<string, unknown>) => {
    const ok = (data: unknown) => ({ success: true, message: null, data });
    be.calls.push(cmd);
    await new Promise((r) => setTimeout(r, 5));
    switch (cmd) {
      case "terminal_list":
        return ok({
          terminals: [
            {
              id: "one",
              pageId: "default",
              title: "Terminal 1",
              pid: 1,
              isAlive: true,
              exitCode: null,
              createdAt: 1,
            },
          ],
          sessionIdsByTerminal: {},
          spawnNamesByTerminal: {},
          heldRelaunchesByTerminal: {},
        });
      case "terminal_holder_sweep_status":
      case "terminal_holder_sweep_settled":
        return ok({ settled: true, held: [] });
      case "terminal_session_list_open":
        return ok({ sessions: [], deferredByDrain: null });
      case "terminal_get_bracketed_paste":
        return ok({ bracketedPaste: false });
      case "terminal_get_grid":
        if (!be.picture) break;
        return ok(be.picture);
      case "terminal_write":
        be.typed += atob(args?.data as string);
        return ok(null);
      case "terminal_resize":
      case "terminal_ack":
      case "terminal_flow_reset":
        return ok(null);
      case "get_claude_config_dirs":
        return ok({ dirs: ["/a"] });
      case "get_claude_account_launch_commands":
        return ok({ commands: {} });
      case "clipboard_write_text":
        if (be.copyHangs) await new Promise(() => {});
        return null;
      case "clipboard_read_text":
        return "pasted";
    }
    // The page does without it.
    throw new Error(`not served: ${cmd}`);
  }),
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: async (name: string, fn: (e: { payload: unknown }) => void) => {
    const fns = be.listeners.get(name) ?? new Set();
    be.listeners.set(name, fns.add(fn));
    return () => fns.delete(fn);
  },
  once: async () => () => {},
  emit: async () => {},
}));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    label: "main",
    onCloseRequested: async () => () => {},
    listen: async () => () => {},
    setTitle: async () => {},
    isFocused: async () => true,
    onFocusChanged: async () => () => {},
  }),
  getAllWindows: async () => [],
}));
vi.mock("@/contexts/TenantContext", () => ({
  useTenant: () => ({
    defaultTenantIdForNewSessions: null,
    spawnTenantId: null,
    setSpawnTenantId: () => {},
    candidates: [],
    showSwitcher: false,
  }),
}));
vi.mock("../AuthProvider", () => ({ useAuth: () => ({ authStatus: { authenticated: true } }) }));
vi.mock("./backends", () => ({
  createTerminalBackend: async () => {
    const { Terminal } = await import("@xterm/xterm");
    const term = new Terminal({ cols: 80, rows: 24, scrollback: 500, allowProposedApi: true });
    be.term = term;
    const own: Record<string, unknown> = {
      write: (data: Uint8Array | string, rendered?: () => void) => term.write(data, rendered),
      resize: (cols: number, rows: number) => term.resize(cols, rows),
      fit: () => term.resize(80, 24),
      reset: () => term.reset(),
      onData: (fn: (data: string) => void) => term.onData(fn),
      attachCustomKeyEventHandler: (fn: typeof be.keys) => (be.keys = fn),
      hasSelection: () => true,
      getSelection: () => "copied",
      getBufferLength: () => term.buffer.active.length,
      getBufferLine: (y: number) => term.buffer.active.getLine(y)?.translateToString(true) ?? null,
      readScrollbackRing: async () => {
        await new Promise((r) => setTimeout(r, be.ringHangs ? 1e9 : 5));
        return {
          bytes: new TextEncoder().encode(be.log.slice(be.keptFrom)),
          startOffset: be.keptFrom,
          endOffset: be.log.length,
          sizes: be.sizes,
          parsedThrough: be.readBefore,
        };
      },
      getViewportElement: () => null,
      getInputElement: () => null,
    };
    // Every other method does nothing and can be disposed of.
    return new Proxy(own, {
      get: (_, name: string) => {
        if (name === "then") return undefined;
        if (name === "cols" || name === "rows") return term[name];
        return own[name] ?? (() => ({ dispose: () => {} }));
      },
    });
  },
}));

// Loaded before the first test: no timer of a test waits for a load.
import "@xterm/xterm";
import { ToastProvider } from "@/contexts/ToastContext";
import { TerminalSessionProvider } from "./contexts";
import { WindowAssignmentsProvider } from "./contexts/WindowAssignmentsContext";
import { TerminalPage } from "./TerminalPage";
import { TerminalPageProvider } from "./TerminalPageContext";

let root: Root;
let host: HTMLElement;

/** Mount the window with these terminal pages, the first one selected. */
async function show(pages: string[] = ["default"]): Promise<void> {
  await act(async () => {
    root.render(
      <ToastProvider showToast={(() => {}) as never}>
        <WindowAssignmentsProvider>
          <TerminalSessionProvider
            pages={pages.map((id) => ({ id, name: id }) as never)}
            activePageId="default"
          >
            <TerminalPageProvider value="default">
              <TerminalPage />
            </TerminalPageProvider>
          </TerminalSessionProvider>
        </WindowAssignmentsProvider>
      </ToastProvider>,
    );
  });
  await pass(1_500);
}
async function pass(ms: number): Promise<void> {
  for (let t = 0; t < ms; t += 10) {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10);
    });
  }
}
/** An event of the runner. */
async function tell(name: string, payload: unknown): Promise<void> {
  await act(async () => be.listeners.get(name)?.forEach((fn) => fn({ payload })));
}
const shown = () => {
  const buffer = be.term.buffer.active;
  return Array.from({ length: buffer.length }, (_, y) =>
    (buffer.getLine(y)?.translateToString(true) ?? "").trimEnd(),
  );
};
/** The runner's picture: `line` in the first row, in the colour `fg`. */
function pictureOf(line: string, fg: number) {
  const plain = 0x0100_0000;
  return {
    cols: COLS,
    rows: ROWS,
    cells: Array.from({ length: COLS * ROWS }, (_, i) => ({
      c: line[i] ?? " ",
      fg: i < line.length ? fg : plain,
      bg: plain,
      a: 0,
    })),
    cursor: { row: 1, col: 0, visible: true },
    pen: { row: 1, col: 0, fg: plain, bg: plain, a: 0 },
    region: [0, ROWS - 1],
    stream_offset: be.log.length,
    scrolled_at: [],
  };
}

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  vi.useFakeTimers({
    toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date"],
  });
  vi.stubGlobal(
    "ResizeObserver",
    class {
      observe() {}
      unobserve() {}
      disconnect() {}
    },
  );
  vi.stubGlobal("matchMedia", () => ({
    matches: false,
    addEventListener: () => {},
    removeEventListener: () => {},
  }));
  vi.stubGlobal("fetch", async (address: unknown) => {
    if (!String(address).endsWith("/file-locks/info")) throw new Error("not served");
    be.lockReads.push(Date.now());
    return { ok: true, json: async () => [] };
  });
  vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(1_600);
  vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(900);
  vi.spyOn(console, "warn").mockImplementation(() => {});
  Object.assign(be, { log: "$ ", keptFrom: 0, sizes: undefined, readBefore: undefined });
  Object.assign(be, { ringHangs: false, picture: null, copyHangs: false });
  Object.assign(be, { calls: [], typed: "", lockReads: [] });
  be.listeners.clear();
  localStorage.clear();
  host = document.body.appendChild(document.createElement("div"));
  root = createRoot(host);
});
afterEach(async () => {
  await act(async () => root.unmount());
  await vi.advanceTimersByTimeAsync(31_000);
  host.remove();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

// These come first: what a window reads once, it keeps.
describe("a window with three Terminal pages", () => {
  it("reads the accounts once", async () => {
    await show(["default", "page-2", "page-3"]);
    expect(be.calls.filter((c) => c === "get_claude_config_dirs")).toHaveLength(1);
  });

  it("reads the file locks once at a time", async () => {
    await show(["default", "page-2", "page-3"]);
    await pass(25_000);
    expect(be.lockReads.length).toBeGreaterThan(2);
    expect(new Set(be.lockReads).size).toBe(be.lockReads.length);
  });
});

describe("a pane of the Terminal page", () => {
  it("is filled at the size its output was written for", async () => {
    be.sizes = [{ offset: 0, cols: COLS, rows: 40 }];
    be.log = "\x1b[1;1Htop\x1b[36;1Hbottom";
    await show();
    expect(shown().indexOf("bottom") - shown().indexOf("top")).toBe(35);
  });

  it("does not answer again what its program asked before", async () => {
    be.log = "\x1b[c$ ";
    be.readBefore = be.log.length;
    await show();
    expect(shown()[0]).toBe("$");
    expect(be.typed).toBe("");
  });

  it("shows a long session in the colours of its theme", async () => {
    be.log = "gone\r\nred line\r\n";
    be.keptFrom = be.log.length;
    be.picture = pictureOf("red line", 0x1100_0000);
    await show();
    expect(shown()).toContain("red line");
    const cell = be.term.buffer.active.getLine(shown().indexOf("red line"))?.getCell(0);
    expect([cell?.isFgPalette(), cell?.getFgColor()]).toEqual([true, 1]);
  });

  it("shows the screen again after output was lost", async () => {
    await show();
    be.log += "x".repeat(50) + "\r\x1b[2Jlater";
    be.keptFrom = be.log.length - 1;
    be.picture = pictureOf("the whole later line", 0x0100_0000);
    await tell("terminal-output", {
      terminalId: "one",
      data: btoa("r"),
      offset: be.log.length - 1,
    });
    await pass(2_000);
    expect(shown()).toContain("the whole later line");
  });

  it("says that its program has ended behind the last line of it", async () => {
    await show();
    be.log += "\r\nlast words\r\n";
    await tell("terminal-exit", { terminalId: "one", exitCode: 0, endOffset: be.log.length });
    await pass(1_000);
    const lines = shown().filter(Boolean);
    expect(lines.at(-1)).toContain("exited with code 0");
    expect(lines.at(-2)).toBe("last words");
  });

  it("says that its older text is still loading", async () => {
    be.ringHangs = true;
    await show();
    await pass(5_000);
    expect(host.textContent).toContain("Older text of this session is still loading.");
  });

  it("pastes although a copy before it never ends", async () => {
    be.copyHangs = true;
    await show();
    const press = (key: string) =>
      be.keys(new KeyboardEvent("keydown", { key, ctrlKey: true, cancelable: true }));
    press("c");
    press("v");
    await pass(200);
    expect(be.calls.filter((c) => c.startsWith("clipboard_"))).toEqual([
      "clipboard_write_text",
      "clipboard_read_text",
    ]);
    expect(be.typed).toContain("pasted");
  });
});
