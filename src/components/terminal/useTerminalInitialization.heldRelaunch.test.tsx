// @vitest-environment jsdom
/**
 * Two PTY holders lost together (coord finding 8f4fb0b5), through the REAL
 * `useTerminalManager` + `useTerminalInitialization` over a mocked runner.
 *
 * The runner decides each lost holder's session on its own clock and reports
 * the panes it still owns in `terminal_list`'s `heldRelaunchesByTerminal`;
 * `terminal_close` cancels the decision (Rust `holder_relaunch`). The first
 * session's relaunch re-runs the page's restore, which closes dead panes — it
 * must not close the second's.
 */

import { act, useLayoutEffect, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HeldRelaunch } from "./useTerminalManager";

interface Pane {
  id: string;
  title: string;
  pid: number;
  isAlive: boolean;
  exitCode: number | null;
  createdAt: number;
  pageId: string;
}

const PAGE = "default";
const SID = {
  a: "aaaaaaaa-1111-4111-8111-111111111111",
  b: "bbbbbbbb-2222-4222-8222-222222222222",
  c: "cccccccc-3333-4333-8333-333333333333",
} as const;

const { be } = vi.hoisted(() => ({
  be: {
    panes: [] as unknown[],
    held: {} as Record<string, unknown>,
    records: [] as unknown[],
    live: [] as string[],
    closed: [] as string[],
    created: 0,
    drained: false,
    listeners: new Map<string, Set<(e: { payload: unknown }) => void>>(),
  },
}));
const panes = () => be.panes as Pane[];
const held = () => be.held as Record<string, HeldRelaunch>;

function emit(event: string, payload: unknown) {
  for (const fn of be.listeners.get(event) ?? []) fn({ payload });
}

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string, args?: Record<string, unknown>) => {
    const ok = (data: unknown) => ({ success: true, message: null, data });
    // Real IPC takes a macrotask, and React commits between two calls.
    await new Promise((r) => setTimeout(r, 5));
    switch (cmd) {
      case "terminal_list":
        return ok({
          terminals: panes().map((p) => ({ ...p })),
          sessionIdsByTerminal: {},
          spawnNamesByTerminal: {},
          heldRelaunchesByTerminal: { ...be.held },
        });
      case "terminal_close": {
        const id = args?.terminalId as string;
        be.closed.push(id);
        be.panes = panes().filter((p) => p.id !== id);
        delete be.held[id];
        emit("terminal-exit", { terminalId: id, exitCode: null });
        return ok({});
      }
      case "terminal_create": {
        const id = `new-${++be.created}`;
        const pane: Pane = {
          id,
          title: (args?.title as string) ?? id,
          pid: 100 + be.created,
          isAlive: true,
          exitCode: null,
          createdAt: Date.now(),
          pageId: (args?.pageId as string | null) ?? PAGE,
        };
        be.panes = [...be.panes, pane];
        return ok(pane);
      }
      case "terminal_holder_sweep_status":
        return ok({ settled: true, held: [] });
      case "terminal_holder_sweep_settled":
        return ok({ settled: true });
      case "terminal_session_list_open":
        return be.drained
          ? ok({ sessions: [], deferredByDrain: { reason: "drain" } })
          : ok({ sessions: be.records, deferredByDrain: null });
      case "coord_drain_state_get":
        return { state: "clear", autonomousSpawnsAllowed: true, deferredCount: 0 };
      case "terminal_claude_session_list_live": {
        return ok({ sessions: be.live.map((sessionId) => ({ sessionId, pid: 1 })) });
      }
      default:
        return ok({});
    }
  }),
  convertFileSrc: (s: string) => s,
  transformCallback: () => 0,
  isTauri: () => false,
  Channel: class {},
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: async (event: string, fn: (e: { payload: unknown }) => void) => {
    const set = be.listeners.get(event) ?? new Set();
    be.listeners.set(event, set.add(fn));
    return () => set.delete(fn);
  },
  once: async () => () => {},
  emit: async () => {},
  emitTo: async () => {},
}));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    label: "main",
    onCloseRequested: async () => () => {},
    listen: async () => () => {},
  }),
  getAllWindows: async () => [],
}));

import { ToastProvider } from "@/contexts/ToastContext";
import { useTerminalInitialization } from "./useTerminalInitialization";
import { useTerminalManager } from "./useTerminalManager";
import served from "../../../src-tauri/tests/fixtures/cli_screens/served_profiles.json";
import { setCliProfiles, type ServedCliProfile } from "./providerAdapter";

// The runner's served CLI profiles, primed as the restore path primes them: with
// none loaded every record restores terminal-only and nothing is relaunched.
setCliProfiles(served as ServedCliProfile[]);

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const NOOP = () => {};
const REFS = { current: new Map() };
const LAYOUT_STATE = {
  layoutId: "quad",
  assignments: {},
  zoneLabels: {},
  zoneNotes: {},
  pinnedZones: new Set<number>(),
  focusedZone: 0,
};
const ZONES = {
  layoutId: "quad",
  setLayoutId: NOOP,
  placeRestoredTab: NOOP,
  setFocusedZone: NOOP,
  readGridView: () => ({ layoutId: "quad", assignments: {} }),
  setRestoreSettled: NOOP,
};
const LABELS = { setZoneLabel: NOOP, setZoneNote: NOOP, setPinnedZones: NOOP };
const PERSISTENCE = {
  hasSavedLayout: () => false,
  getSavedLayout: () => null,
  clearSavedLayout: NOOP,
  saveSessionLayout: NOOP,
  saveScrollbackBuffers: async () => ({}),
  updateScrollbackPaths: NOOP,
};

const out: {
  manager: ReturnType<typeof useTerminalManager> | null;
  init: ReturnType<typeof useTerminalInitialization> | null;
  showPage: (page: string) => void;
} = { manager: null, init: null, showPage: NOOP };

const OTHER_PAGE = "page-2";

/** Two pages, as the provider mounts them: the restore hook follows the active one. */
function Page() {
  const [active, setActive] = useState(PAGE);
  const first = useTerminalManager(PAGE);
  const second = useTerminalManager(OTHER_PAGE);
  const m = active === PAGE ? first : second;
  const init = useTerminalInitialization({
    pageId: active,
    authenticated: true,
    tabs: m.tabs,
    terminalRefs: REFS,
    reconnectToExistingSessions: m.reconnectToExistingSessions,
    createTerminal: m.createTerminal,
    createPlanTab: m.createPlanTab,
    adoptWorkerTab: m.adoptWorkerTab,
    setInitialized: m.setInitialized,
    updateTab: m.updateTab,
    zoneLayout: ZONES,
    labelsAndTags: LABELS,
    sessionPersistence: PERSISTENCE,
    layoutState: LAYOUT_STATE,
  } as never);
  useLayoutEffect(() => {
    out.manager = m;
    out.init = init;
    out.showPage = setActive;
  });
  return null;
}

const pane = (id: string, at: number): Pane => ({
  id,
  title: `Terminal ${at}`,
  pid: at,
  isAlive: true,
  exitCode: null,
  createdAt: at,
  pageId: PAGE,
});
const record = (sid: string, terminalId: string, zoneIndex: number) => ({
  claudeSessionId: sid,
  terminalId,
  zoneIndex,
  pageId: PAGE,
  workingDir: "/tmp",
  title: `session ${terminalId}`,
  openedAt: 1,
  lastSeenAt: 1,
  confirmedAt: 1,
  state: "open",
  origin: "authoritative",
  provider: "claude",
  transcriptExists: true,
  configDir: "/home/u/.claude-x",
});

/** The holder of `id` is lost: the pane is dead and its decision is running. */
function loseHolder(id: string, sessionId: string) {
  be.panes = panes().map((p) => (p.id === id ? { ...p, isAlive: false } : p));
  held()[id] = { sessionId, pageId: PAGE, state: "pending", reason: null };
}
function release(id: string) {
  const { sessionId, pageId } = held()[id];
  held()[id] = { sessionId, pageId, state: "released", reason: null };
  emit("pty-holder-session-released", { sessionId, terminalId: id, pageId });
}
function withhold(id: string, reason: "still-hosted" | "liveness-unknown", announce = true) {
  const { sessionId } = held()[id];
  held()[id] = { sessionId, pageId: PAGE, state: "withheld", reason };
  if (announce) {
    emit("pty-holder-relaunch-withheld", { sessionId, terminalId: id, pageId: PAGE, reason });
  }
}

let root: Root;
/** Every timer a test started. */
const timers = new Set<ReturnType<typeof setTimeout>>();
async function until(what: string, ready: () => boolean): Promise<void> {
  const deadline = Date.now() + 15_000;
  while (!ready()) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await act(async () => {
      await new Promise((r) => setTimeout(r, 10));
    });
  }
}
/** In short acts: React commits only when one ends, and a run needs commits to go on. */
async function settle(ms: number): Promise<void> {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    await act(async () => {
      await new Promise((r) => setTimeout(r, 2));
    });
  }
}

const tab = (id: string) => out.manager?.tabs.find((t) => t.id === id);
const tabOf = (sid: string) =>
  out.manager?.tabs.filter((t) => t.claudeSessionId === sid).map((t) => t.id);

async function mount() {
  root = createRoot(document.createElement("div"));
  await act(async () => {
    root.render(
      <ToastProvider showToast={NOOP as never}>
        <Page />
      </ToastProvider>,
    );
  });
}

/** The page restored, with all three sessions live in their panes. */
async function mountLive() {
  be.live = Object.values(SID);
  await mount();
  await until("the three live tabs", () => Object.values(SID).every((s) => tabOf(s)?.length === 1));
  await settle(50);
}

describe("two PTY holders lost together", () => {
  beforeEach(() => {
    const start = globalThis.setTimeout;
    vi.spyOn(globalThis, "setTimeout").mockImplementation(((...args: Parameters<typeof start>) => {
      const timer = start(...args);
      timers.add(timer);
      return timer;
    }) as typeof setTimeout);
    be.panes = [pane("a", 1), pane("b", 2), pane("c", 3)];
    be.held = {};
    be.records = [record(SID.a, "a", 0), record(SID.b, "b", 1), record(SID.c, "c", 2)];
    be.live = [];
    be.closed = [];
    be.created = 0;
    be.drained = false;
    out.manager = null;
    out.init = null;
    vi.spyOn(console, "warn").mockImplementation(NOOP);
    vi.spyOn(console, "error").mockImplementation(NOOP);
  });
  afterEach(async () => {
    await act(async () => root.unmount());
    // A restore's drain outlives its unmount, by design: it would go on in the
    // next test, or set state once this file's `window` is gone.
    timers.forEach(clearTimeout);
    timers.clear();
    vi.restoreAllMocks();
    // The drain subscription is module-wide and outlives a mount.
    for (const event of [...be.listeners.keys()]) {
      if (event !== "coord-drain-state-changed") be.listeners.delete(event);
    }
  });

  it("relaunching the first leaves the second's pane and decision alone, and the second then relaunches", async () => {
    await mountLive();
    loseHolder("a", SID.a);
    loseHolder("b", SID.b);
    be.live = [SID.b, SID.c]; // B's hung-up process has not exited yet.
    await act(async () => release("a"));
    await until("A's replacement", () => be.closed.includes("a") && tab("a") === undefined);

    expect(be.created).toBe(1);
    expect(tabOf(SID.a)).toEqual(["new-1"]);
    expect(be.closed).toEqual(["a"]);
    expect(held().b?.state).toBe("pending");
    expect(tab("b")).toMatchObject({ claudeSessionId: SID.b });

    be.live = [SID.c];
    await act(async () => release("b"));
    await until("B's replacement", () => be.closed.includes("b") && tab("b") === undefined);
    expect(be.created).toBe(2);
    expect(tabOf(SID.b)).toEqual(["new-2"]);
    expect(be.closed).toEqual(["a", "b"]);
    // A's new pane still knows its session: the runner confirms it only once
    // the resume is verified, and a Retry needs it before that.
    expect(tabOf(SID.a)).toEqual(["new-1"]);
    expect(tab("c")?.isAlive).toBe(true);
  }, 40_000);

  it("the second's not-relaunched banner survives the first's re-run", async () => {
    await mountLive();
    loseHolder("a", SID.a);
    loseHolder("b", SID.b);
    be.live = [SID.b, SID.c];
    await act(async () => withhold("b", "still-hosted"));
    expect(tab("b")?.relaunchWithheld?.reason).toBe("still-hosted");
    await act(async () => release("a"));
    await until("A's replacement", () => tabOf(SID.a)?.[0] === "new-1");
    await settle(50);
    expect(tab("b")?.relaunchWithheld?.reason).toBe("still-hosted");
    expect(be.closed).not.toContain("b");
  }, 40_000);

  it("a re-run that declines the relaunch banners the dead pane it kept", async () => {
    await mountLive();
    loseHolder("a", SID.a);
    be.live = [SID.b, SID.c];
    be.records = be.records.slice(1); // Past its restore window: A has no record now.
    await act(async () => release("a"));
    await until("the declined banner", () => tab("a")?.relaunchWithheld != null);
    expect(tab("a")?.relaunchWithheld?.reason).toBe("restore-declined");
    expect(be.created).toBe(0);
    expect(be.closed).toEqual([]);
  }, 40_000);

  it("the banner's Resume relaunches the session and closes the pane", async () => {
    await mountLive();
    loseHolder("b", SID.b);
    await act(async () => withhold("b", "still-hosted"));
    be.live = [SID.a, SID.c];
    await act(async () => out.init?.resumeWithheld("b"));
    await until("B's replacement", () => be.closed.includes("b") && tab("b") === undefined);
    expect(tabOf(SID.b)).toEqual(["new-1"]);
  }, 40_000);

  it("a live shell that once ran the session does not block its relaunch", async () => {
    await mountLive();
    // A was resumed in pane b; tab a, a plain shell since, still carries its id.
    be.records = [record(SID.a, "b", 1), record(SID.c, "c", 2)];
    await act(async () => out.manager?.updateTab("b", { claudeSessionId: SID.a }));
    loseHolder("b", SID.a);
    be.live = [SID.c];
    await act(async () => release("b"));
    await until("the replacement", () => be.closed.includes("b") && tab("b") === undefined);
    expect(be.created).toBe(1);
    expect(tab("new-1")?.claudeSessionId).toBe(SID.a);
    expect(tab("a")?.isAlive).toBe(true);
  }, 40_000);

  it("a Resume the drain deferred relaunches once the drain lifts", async () => {
    await mountLive();
    loseHolder("b", SID.b);
    await act(async () => withhold("b", "still-hosted"));
    be.live = [SID.a, SID.c];
    be.drained = true;
    const drain = (autonomousSpawnsAllowed: boolean) =>
      act(async () =>
        emit("coord-drain-state-changed", {
          state: autonomousSpawnsAllowed ? "clear" : "drained",
          autonomousSpawnsAllowed,
          deferredCount: 0,
        }),
      );
    await drain(false);
    await act(async () => out.init?.resumeWithheld("b"));
    await settle(150);
    expect(be.created).toBe(0);
    be.drained = false;
    await drain(true);
    await until("B's replacement", () => be.closed.includes("b") && tab("b") === undefined);
    expect(tabOf(SID.b)).toEqual(["new-1"]);
  }, 40_000);

  it("a pane released on another page relaunches when that page is opened", async () => {
    be.panes = [pane("a", 1), { ...pane("b", 2), pageId: OTHER_PAGE }];
    be.records = [record(SID.a, "a", 0), { ...record(SID.b, "b", 0), pageId: OTHER_PAGE }];
    be.live = [SID.a, SID.b];
    await mount();
    await until("page 1", () => tabOf(SID.a)?.length === 1);
    await act(async () => out.showPage(OTHER_PAGE));
    await until("page 2", () => tabOf(SID.b)?.length === 1);
    await settle(50);
    await act(async () => out.showPage(PAGE));
    await settle(50);

    loseHolder("b", SID.b);
    held().b.pageId = OTHER_PAGE;
    be.live = [SID.a];
    await act(async () => release("b"));
    await settle(50);
    // Any tab change on the page on screen.
    await act(async () => out.manager?.updateTab("a", { activityTitle: "x" }));
    await settle(50);
    expect(be.created).toBe(0);
    await act(async () => out.showPage(OTHER_PAGE));
    await until("B's replacement", () => be.closed.includes("b") && tab("b") === undefined);
    expect(tabOf(SID.b)).toEqual(["new-1"]);
  }, 40_000);

  it("a reloaded webview keeps undecided panes, banners the withheld and relaunches the released", async () => {
    loseHolder("a", SID.a);
    loseHolder("b", SID.b);
    loseHolder("c", SID.c);
    held().a.state = "released"; // The event went to the webview that is gone.
    withhold("c", "liveness-unknown", false);
    await mount();
    await until("A's replacement", () => be.closed.includes("a") && tab("a") === undefined);
    await settle(50);
    expect(be.created).toBe(1);
    expect(tabOf(SID.a)).toEqual(["new-1"]);
    expect(be.closed).toEqual(["a"]);
    // B's pane is undecided: not restored beside its own relaunch.
    expect(tabOf(SID.b)).toEqual(["b"]);
    expect(tab("b")?.relaunchWithheld).toBeUndefined();
    expect(tab("c")?.relaunchWithheld?.reason).toBe("liveness-unknown");
  }, 40_000);

  it("an ordinary dead pane is still closed", async () => {
    be.panes = [pane("a", 1), { ...pane("z", 2), isAlive: false }];
    be.records = [record(SID.a, "a", 0)];
    be.live = [SID.a];
    await mount();
    await until("the dead pane's close", () => be.closed.includes("z"));
    expect(be.closed).toEqual(["z"]);
  }, 40_000);
});
