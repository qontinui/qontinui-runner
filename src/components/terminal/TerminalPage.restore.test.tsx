// @vitest-environment jsdom
/**
 * The restore as the operator meets it: the real Terminal page under the real providers,
 * mounted as `App.tsx` mounts them. Stand-ins are the runner behind them, who is signed in
 * with which tenant, and the component of a single terminal. The tests of the earlier output
 * have the real one, on an xterm that is not drawn.
 */

import { act, forwardRef, useImperativeHandle, type ComponentProps } from "react";
import { createRoot, type Root } from "react-dom/client";
import type { Terminal } from "@xterm/xterm";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const SESSION = "11111111-1111-4111-8111-111111111111";
const LAYOUT = "qontinui-terminal-session-layout";

const { be } = vi.hoisted(() => ({
  be: {
    sessionsUnreadable: false,
    withheld: false,
    /** Terminals created so far in all tests: no id comes twice. */
    created: 0,
    /** How long after its `terminal-created` a new terminal is answered. */
    answersAfter: 5,
    /** The panes are real ones. */
    realPanes: false,
    term: null as unknown as Terminal,
    panes: [] as string[],
    records: [] as Array<Record<string, unknown>>,
    /** Every command that the page sent. */
    calls: [] as string[],
    /** What was written to the panes' screens, beside their own output. */
    shown: [] as string[],
    onClose: new Set<(e: unknown) => unknown>(),
    listeners: new Map<string, Set<(e: { payload: unknown }) => void>>(),
  },
}));

function tell(event: string, payload: unknown): void {
  for (const fn of be.listeners.get(event) ?? []) fn({ payload });
}
/** Coord allows the restore. Whether the runner then does is `be.withheld`. */
async function allow(): Promise<void> {
  const state = { state: "clear", agentLaneClosedByRole: false, deferredCount: 0 };
  await act(async () =>
    tell("coord-drain-state-changed", { ...state, autonomousSpawnsAllowed: true }),
  );
  await pass(200);
}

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
          terminals: be.panes.map((id, i) => ({
            id,
            pageId: "default",
            title: `Terminal ${i + 1}`,
            pid: i + 1,
            isAlive: true,
            exitCode: null,
            createdAt: i + 1,
          })),
          sessionIdsByTerminal: {},
          spawnNamesByTerminal: {},
          heldRelaunchesByTerminal: {},
        });
      case "terminal_holder_sweep_status":
      case "terminal_holder_sweep_settled":
        return ok({ settled: true, held: [] });
      case "terminal_session_list_open":
        if (args?.purpose !== "restore") return ok({ sessions: [], deferredByDrain: null });
        if (be.sessionsUnreadable) throw new Error("store locked");
        return ok({
          sessions: be.withheld ? [] : be.records,
          deferredByDrain: be.withheld
            ? { reason: "drain", pages: be.records.map((r) => r.pageId) }
            : null,
        });
      case "terminal_create": {
        const id = `new-${be.created++}`;
        be.panes.push(id);
        const info = { id, title: "Terminal 1", pid: 1, isAlive: true, createdAt: 1 };
        // The runner announces it before it answers.
        tell("terminal-created", { ...info, pageId: args?.pageId ?? "default" });
        await new Promise((r) => setTimeout(r, be.answersAfter));
        return ok(info);
      }
      case "terminal_save_scrollback":
        return ok({ path: `/now/${args?.terminalId}` });
      case "terminal_get_saved_scrollback":
        return ok({ data: btoa("full screen") });
      case "terminal_get_bracketed_paste":
        return ok({ bracketedPaste: true });
      default:
        // The page does without it.
        throw new Error(`not served: ${cmd}`);
    }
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
    onCloseRequested: async (fn: (e: unknown) => unknown) => {
      be.onClose.add(fn);
      return () => be.onClose.delete(fn);
    },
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
vi.mock("./backends", async () => {
  const { Terminal } = await import("@xterm/xterm");
  return {
    createTerminalBackend: async () => {
      const term = new Terminal({ cols: 80, rows: 5, allowProposedApi: true });
      be.term = term;
      const own: Record<string, unknown> = {
        rows: 5,
        cols: 80,
        write: (data: Uint8Array | string, rendered?: () => void) => {
          if (typeof data === "string") be.shown.push(data);
          term.write(data, rendered);
        },
        readScrollbackRing: async () => ({
          bytes: new TextEncoder().encode("$ new"),
          startOffset: 0,
          endOffset: 5,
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
vi.mock("./TerminalInstance", async (importOriginal) => {
  const real = await importOriginal<typeof import("./TerminalInstance")>();
  const StandIn = forwardRef(function StandIn(_props, ref) {
    useImperativeHandle(ref, () => ({
      getSelection: () => "",
      hasSelection: () => false,
      writeToTerminal: async () => ({ ok: true }),
      getScrollback: () => "",
      scrollToBottom: () => {},
      focus: () => {},
    }));
    return null;
  });
  return {
    ...real,
    TerminalInstance: forwardRef<
      TerminalInstanceHandle,
      ComponentProps<typeof real.TerminalInstance>
    >(function TerminalInstance(props, ref) {
      return be.realPanes ? <real.TerminalInstance {...props} ref={ref} /> : <StandIn ref={ref} />;
    }),
  };
});

import { ToastProvider } from "@/contexts/ToastContext";
import { TerminalSessionProvider } from "./contexts";
import { WindowAssignmentsProvider } from "./contexts/WindowAssignmentsContext";
import { TerminalPage } from "./TerminalPage";
import type { TerminalInstanceHandle } from "./TerminalInstance";
import { TerminalPageProvider } from "./TerminalPageContext";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
globalThis.ResizeObserver ??= class {
  observe() {}
  unobserve() {}
  disconnect() {}
} as never;
window.matchMedia ??= (() => ({
  matches: false,
  addEventListener: () => {},
  removeEventListener: () => {},
})) as never;

let root: Root;
let host: HTMLElement;

/** The window with these terminal pages, `page` selected. */
async function show(pages: string[] = ["default"], page = "default", ms = 500): Promise<void> {
  const noop = () => {};
  await act(async () => {
    root.render(
      <ToastProvider showToast={noop as never}>
        <WindowAssignmentsProvider>
          <TerminalSessionProvider
            pages={pages.map((id) => ({ id, name: id }) as never)}
            activePageId={page}
          >
            <TerminalPageProvider value={page}>
              <TerminalPage />
            </TerminalPageProvider>
          </TerminalSessionProvider>
        </WindowAssignmentsProvider>
      </ToastProvider>,
    );
  });
  await pass(ms);
}
async function pass(ms: number): Promise<void> {
  for (let t = 0; t < ms; t += 10) {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10);
    });
  }
}
const restores = () => be.calls.filter((c) => c === "terminal_holder_sweep_status").length;
const storedFiles = () => {
  const key = Object.keys(localStorage).find((k) => k.endsWith(LAYOUT) && !k.includes("page:"));
  const layout = JSON.parse(localStorage.getItem(key ?? "") ?? "null");
  return layout?.sessions.map((s: { scrollbackPath?: string }) => s.scrollbackPath ?? "none");
};

/** The page as the last window left it: one session, whose output is in a file. */
function lastWindowHadASession(): void {
  be.records = [
    {
      claudeSessionId: SESSION,
      title: "s",
      terminalId: "gone",
      zoneIndex: 0,
      pageId: "default",
      provider: "claude",
      state: "open",
    },
  ];
  localStorage.setItem(
    LAYOUT,
    JSON.stringify({
      layoutId: "single",
      savedAt: Date.now(),
      focusedZone: 0,
      sessions: [
        {
          title: "s",
          zoneIndex: 0,
          savedAt: Date.now(),
          claudeSessionId: SESSION,
          scrollbackPath: "/before/s",
        },
      ],
    }),
  );
}

beforeEach(() => {
  vi.useFakeTimers({
    toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date"],
  });
  Object.assign(be, { sessionsUnreadable: false, withheld: false, realPanes: false });
  be.answersAfter = 5;
  Object.assign(be, { panes: [], records: [], calls: [], shown: [] });
  be.onClose.clear();
  localStorage.clear();
  host = document.body.appendChild(document.createElement("div"));
  root = createRoot(host);
});
afterEach(async () => {
  await act(async () => root.unmount());
  await vi.advanceTimersByTimeAsync(31_000);
  host.remove();
  vi.useRealTimers();
});

describe("the Terminal page", () => {
  it("says that the saved sessions could not be read instead of that there are none", async () => {
    be.sessionsUnreadable = true;
    await show();
    expect(host.textContent).toContain("Your saved sessions could not be read. Trying again...");
    expect(host.textContent).not.toContain("No terminals open");
  });

  it.each([
    ["the saved layout", () => (be.records = [])],
    ["the registry", () => localStorage.clear()],
  ])("says that its sessions wait when only %s names them", async (_, forget) => {
    be.withheld = true;
    lastWindowHadASession();
    forget();
    await show();
    expect(host.textContent).toContain("Saved session tabs are not restored for now");
    expect(host.textContent).not.toContain("No terminals open");
    // A new page has none that could wait.
    await show(["default", "page-2"], "page-2");
    expect(host.textContent).toContain("No terminals open. Press Ctrl+Shift+T");
  });

  it("no longer says that its sessions wait when the next answer names none", async () => {
    be.withheld = true;
    lastWindowHadASession();
    localStorage.clear();
    await show();
    expect(host.textContent).toContain("Saved session tabs are not restored for now");
    be.records = [];
    await allow();
    expect(restores()).toBe(2);
    expect(host.textContent).toContain("No terminals open");
  });

  it("does not restore a page again when another page is opened", async () => {
    be.panes = ["one"];
    await show();
    expect(restores()).toBe(1);
    await show(["default", "page-2"], "page-2");
    await show(["default", "page-2"]);
    expect(restores()).toBe(2);
  });

  it("keeps the names of the output files when a layout save is due as the window closes", async () => {
    be.panes = ["one"];
    await show();
    await pass(1_000);
    be.panes = ["one", "two"];
    await act(async () => {
      for (const fn of be.listeners.get("terminal-created") ?? []) {
        fn({ payload: { id: "two", title: "Terminal 2", pid: 2, pageId: "default" } });
      }
    });
    await act(async () => {
      const closed = Promise.all([...be.onClose].map((fn) => fn({})));
      await vi.advanceTimersByTimeAsync(50);
      await closed;
    });
    await pass(1_000);
    expect(storedFiles()).toEqual(["/now/one", "/now/two"]);
  });

  it("leaves the old program's full screen after the earlier output", async () => {
    be.realPanes = true;
    lastWindowHadASession();
    await show();
    await pass(4_000);
    const [earlier, after] = be.shown.join("").split("full screen");
    expect(earlier).toBe("");
    expect(after).toContain("\x1b[?1049l");
  });

  const firstLine = (term: Terminal) => term.buffer.active.getLine(0)?.translateToString(true);

  /** The one line of the last terminal, and under it this pane's own screen. */
  function expectEarlierOutputAboveTheScreen(): void {
    const buffer = be.term.buffer.active;
    const lines = Array.from({ length: buffer.length }, (_, i) =>
      buffer.getLine(i)?.translateToString(true),
    );
    expect(lines.filter(Boolean)).toEqual(["full screen", "$ new"]);
    expect(lines.slice(-5)[0]).toBe("$ new");
    const names = JSON.parse(localStorage.getItem(LAYOUT) ?? "null");
    expect(JSON.stringify(names)).not.toContain("/before/s");
  }

  it("shows the earlier output above the screen of a pane that is mounted at once", async () => {
    be.realPanes = true;
    lastWindowHadASession();
    await show();
    await pass(4_000);
    expectEarlierOutputAboveTheScreen();
  });

  /** The page is on screen, and the restore comes later. */
  async function restoreAgain(answersAfter: number): Promise<void> {
    be.realPanes = true;
    be.withheld = true;
    be.answersAfter = answersAfter;
    lastWindowHadASession();
    await show();
    be.withheld = false;
    await allow();
    await pass(8_000);
    expect(be.panes).toHaveLength(1);
    expectEarlierOutputAboveTheScreen();
  }

  it.each([0, 100])("shows it in a pane that is there %s ms before its id is known", restoreAgain);

  it("shows it in a pane that is there seconds before its id is known", () => restoreAgain(3_000));

  it("does not hold back a terminal that is opened while a restore is not answered", async () => {
    be.realPanes = true;
    be.withheld = true;
    be.answersAfter = 20_000;
    lastWindowHadASession();
    await show();
    be.withheld = false;
    await allow();
    await pass(1_000);
    expect(be.panes).toHaveLength(1);
    const restored = be.term;
    be.answersAfter = 100;
    // Shortcuts are for a page that is visible, which nothing is in jsdom.
    const visible = vi.spyOn(HTMLElement.prototype, "offsetParent", "get");
    visible.mockReturnValue(document.body);
    await act(async () => {
      const keys = { key: "T", code: "KeyT", ctrlKey: true, shiftKey: true, bubbles: true };
      document.body.dispatchEvent(new KeyboardEvent("keydown", keys));
    });
    visible.mockRestore();
    await pass(1_000);
    expect(be.panes).toHaveLength(2);
    expect(be.term).not.toBe(restored);
    expect(firstLine(be.term)).toBe("$ new");
    expect(firstLine(restored)).toBe("");
  });

  it("shows the earlier output above the screen of a pane that is mounted after the restore", async () => {
    be.realPanes = true;
    lastWindowHadASession();
    await show(["default", "page-2"], "default", 10);
    await show(["default", "page-2"], "page-2");
    await pass(4_000);
    expect(be.panes).toHaveLength(1);
    expect(be.calls).not.toContain("terminal_get_saved_scrollback");

    await show(["default", "page-2"]);
    await pass(2_000);
    expectEarlierOutputAboveTheScreen();
  });
});
