// @vitest-environment jsdom
/**
 * How often a page asks for its restore while it cannot have it: withheld by
 * coord's drain or dispatch role, or broken off because the list of running
 * terminals could not be read (coord finding 15993a82).
 *
 * The REAL `useTerminalManager`, `useZoneLayout`, `useZoneLabelsAndTags`,
 * `useSessionPersistence` and `useTerminalInitialization`, wired the way the
 * provider and the page wire them: every render of a page's scope hands the
 * restore hook new objects, and the restore itself changes the tab list, which
 * renders the scope.
 *
 * On a fake clock, so 14 s of retries and a 30 s poll cost nothing.
 */

import { act, memo, useEffect, useMemo, useReducer, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

const { be } = vi.hoisted(() => ({
  be: {
    /** What coord allows right now, as the drain state reports it. */
    allowed: false,
    /** Withheld by the machine's dispatch role: the drain itself reads `clear`. */
    byRole: false,
    /** What the restore set answers, when it differs from `allowed`. */
    listWithheld: null as boolean | null,
    listUnreadable: false,
    sessionsUnreadable: false,
    /** The restore fails in the middle, after everything was read. */
    homeBroken: false,
    panes: [] as Array<{ id: string; pageId: string; title?: unknown }>,
    /** Terminals created so far in all tests: no id comes twice. */
    created: 0,
    /** The sessions a restore brings back once it is allowed. */
    records: [] as Array<Record<string, unknown>>,
    /** Whether the new program of every pane asked for bracketed paste; null: unreadable. */
    pasteMode: null as boolean | null,
    /** Nobody can say which sessions a process still runs. */
    livenessUnknown: false,
    /** No pane is mounted: the page is not on screen. */
    offScreen: false,
    /** What was written to which pane. The mock's files hold their own names. */
    written: [] as Array<{ pane: string; text: string }>,
    /** A restore that is done removes the last window's files. */
    filesRemoved: 0,
    /** The removal never ends. */
    cleanupHangs: false,
    /** Every file that a saved layout named. */
    files: new Set<string>(),
    removed: new Set<string>(),
    onClose: new Set<() => Promise<void>>(),
    /** How often a listener for the closing window was asked for. */
    closeListeners: 0,
    /** Set: the next one is there only when it is called. */
    holdCloseListener: null as null | ((release: () => void) => void),
    /** The terminals whose output was written to a file, once per write. */
    saves: [] as string[],
    /** Set: the next output is written only when this has ended. */
    duringSave: null as null | (() => Promise<void>),
    restoreReads: [] as number[],
    stateReads: 0,
    /** Restore runs begun: each one first asks which panes survived the last runner. */
    runs: 0,
    /** Set: the next restore read waits until it is called. */
    holdRestoreRead: null as null | ((release: () => void) => void),
    listeners: new Map<string, Set<(e: { payload: unknown }) => void>>(),
  },
}));

const snapshot = () => ({
  state: be.allowed || be.byRole ? "clear" : "drained",
  agentLaneClosedByRole: be.byRole,
  autonomousSpawnsAllowed: be.allowed,
  deferredCount: 0,
});
/** Coord's state changed, and the runner tells the window. */
function publishDrainState() {
  for (const fn of be.listeners.get("coord-drain-state-changed") ?? []) fn({ payload: snapshot() });
}

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string, args?: Record<string, unknown>) => {
    const ok = (data: unknown) => ({ success: true, message: null, data });
    // Real IPC takes a macrotask, and React commits between two calls.
    await new Promise((r) => setTimeout(r, 5));
    switch (cmd) {
      case "terminal_list":
        if (be.listUnreadable) throw new Error("terminal_list failed");
        return ok({
          terminals: be.panes.map((p, i) => ({
            title: `Terminal ${i + 1}`,
            ...p,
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
        be.runs++;
        return ok({ settled: true, held: [] });
      case "terminal_holder_sweep_settled":
        return ok({ settled: true });
      case "terminal_session_list_open": {
        if (args?.purpose !== "restore") return ok({ sessions: [], deferredByDrain: null });
        be.restoreReads.push(Date.now());
        if (be.sessionsUnreadable) throw new Error("store locked");
        const withheld = be.listWithheld ?? !be.allowed;
        const hold = be.holdRestoreRead;
        be.holdRestoreRead = null;
        if (hold) await new Promise<void>((release) => hold(release));
        return ok({
          sessions: withheld ? [] : be.records,
          deferredByDrain: withheld ? { reason: "drain" } : null,
        });
      }
      case "terminal_create": {
        const id = `new-${be.created++}`;
        const pane = { id, pageId: String(args?.pageId), title: args?.title };
        be.panes.push(pane);
        // The runner announces it before it answers.
        const info = { ...pane, pid: 1, isAlive: true, createdAt: 1 };
        for (const fn of be.listeners.get("terminal-created") ?? []) fn({ payload: info });
        await new Promise((r) => setTimeout(r, 20));
        return ok(info);
      }
      case "terminal_save_scrollback": {
        const pane = be.panes.find((p) => p.id === args?.terminalId);
        be.saves.push(String(args?.terminalId));
        const during = be.duringSave;
        be.duringSave = null;
        await during?.();
        return ok({ path: `/now/${pane?.title ?? args?.terminalId}` });
      }
      case "terminal_get_bracketed_paste":
        return ok(be.pasteMode === null ? null : { bracketedPaste: be.pasteMode });
      case "terminal_get_saved_scrollback":
        return ok({
          data: be.removed.has(String(args?.filePath)) ? "" : btoa(String(args?.filePath)),
        });
      case "terminal_cleanup_scrollback":
        be.filesRemoved++;
        if (be.cleanupHangs) await new Promise(() => {});
        for (const f of be.files) if (!(args?.keep as string[]).includes(f)) be.removed.add(f);
        return ok({});
      case "coord_drain_state_get":
        be.stateReads++;
        return snapshot();
      case "terminal_claude_session_list_live":
        if (be.livenessUnknown) throw new Error("registry locked");
        return ok({ sessions: [] });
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
    onCloseRequested: async (fn: () => Promise<void>) => {
      be.closeListeners++;
      const hold = be.holdCloseListener;
      be.holdCloseListener = null;
      if (hold) await new Promise<void>((release) => hold(release));
      be.onClose.add(fn);
      return () => be.onClose.delete(fn);
    },
    listen: async () => () => {},
  }),
  getAllWindows: async () => [],
}));

vi.mock("./defaultConfigHome", async (importOriginal) => {
  const real = await importOriginal<typeof import("./defaultConfigHome")>();
  return {
    ...real,
    loadDefaultConfigHome: async () => {
      if (be.homeBroken) throw new Error("no default home");
      return real.loadDefaultConfigHome();
    },
  };
});

vi.mock("./earlierOutput", async (importOriginal) => {
  const real = await importOriginal<typeof import("./earlierOutput")>();
  return { ...real, createdWithoutOutput: vi.fn(real.createdWithoutOutput) };
});

import { ToastProvider } from "@/contexts/ToastContext";
import served from "../../../src-tauri/tests/fixtures/cli_screens/served_profiles.json";
import { instanceStorage } from "@/lib/instance-storage";
import { setCliProfiles, type ServedCliProfile } from "./providerAdapter";
import { RestoreBook } from "./restoreBook";
import { createdWithoutOutput, showEarlierOutput } from "./earlierOutput";
import { leaveSavedScreen } from "./savedScreen";
import {
  CLOSING_MS,
  useSessionPersistence,
  type SavedSessionLayout,
} from "./useSessionPersistence";
import { useTerminalInitialization } from "./useTerminalInitialization";
import { useTerminalManager } from "./useTerminalManager";
import { useZoneLabelsAndTags } from "./useZoneLabelsAndTags";
import { useZoneLayout } from "./useZoneLayout";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

setCliProfiles(served as ServedCliProfile[]);

const NOOP = () => {};
const writeTo = (pane: string) => (text: string) => {
  be.written.push({ pane, text });
  return true;
};
const REFS = { current: new Map() };
/** A pane that is mounted shows what waits for it, as `TerminalInstance` does. */
function Pane({ id, pageId }: { id: string; pageId: string }) {
  useEffect(() => void showEarlierOutput(id, pageId, writeTo(id)), [id, pageId]);
  return null;
}

interface ScopeValue {
  manager: ReturnType<typeof useTerminalManager>;
  zone: ReturnType<typeof useZoneLayout>;
  labels: ReturnType<typeof useZoneLabelsAndTags>;
  persistence: ReturnType<typeof useSessionPersistence>;
  rerender: () => void;
}

/** A page's scope: always mounted, and it publishes a new value at every render. */
const Scope = memo(function Scope({
  pageId,
  publish,
}: {
  pageId: string;
  publish: (pageId: string, value: ScopeValue) => void;
}) {
  const manager = useTerminalManager(pageId);
  const tabIds = useMemo(() => manager.tabs.map((t) => t.id), [manager.tabs]);
  const zone = useZoneLayout(tabIds, pageId, "main", undefined, undefined, manager.initialized);
  const labels = useZoneLabelsAndTags(
    zone.layoutId,
    zone.assignments,
    pageId,
    zone.layoutSwitch,
    tabIds,
  );
  const persistence = useSessionPersistence(pageId);
  const [, rerender] = useReducer((n: number) => n + 1, 0);
  useEffect(() => {
    publish(pageId, { manager, zone, labels, persistence, rerender });
  });
  return null;
});

let pageRenders = 0;
let failures: ReturnType<typeof useTerminalInitialization>["restoreFailures"] = new Map();
function Page({
  pageId,
  value,
  restoreBook,
}: {
  pageId: string;
  value: ScopeValue;
  restoreBook: RestoreBook;
}) {
  const init = useTerminalInitialization({
    restoreBook,
    pageId,
    authenticated: true,
    tabs: value.manager.tabs,
    terminalRefs: REFS,
    reconnectToExistingSessions: value.manager.reconnectToExistingSessions,
    createTerminal: value.manager.createTerminal,
    createPlanTab: value.manager.createPlanTab,
    adoptWorkerTab: value.manager.adoptWorkerTab,
    setInitialized: value.manager.setInitialized,
    updateTab: value.manager.updateTab,
    zoneLayout: value.zone,
    labelsAndTags: value.labels,
    sessionPersistence: value.persistence,
    layoutState: {
      layoutId: value.zone.gridView.layoutId,
      assignments: value.zone.gridView.assignments,
      zoneLabels: value.labels.zoneLabels,
      zoneNotes: value.labels.zoneNotes,
      pinnedZones: value.labels.pinnedZones,
      focusedZone: value.zone.gridView.focusedZone,
    },
  } as never);
  useEffect(() => {
    pageRenders++;
    failures = init.restoreFailures;
  });
  return be.offScreen
    ? null
    : value.manager.tabs.map((t) => <Pane key={t.id} id={t.id} pageId={pageId} />);
}

const A = "page-a";
const B = "page-b";
const layoutKey = (page: string) => `page:${page}:qontinui-terminal-session-layout`;
const scopes = new Map<string, ScopeValue>();
let select: (page: string) => void = NOOP;
let remint: () => void = NOOP;
let remountPage: () => void = NOOP;

/** Two pages, as the provider mounts them: one restore hook follows the selected one. */
function Window() {
  const [values, setValues] = useState<Record<string, ScopeValue>>({});
  const [selected, setSelected] = useState(A);
  const [restoreBook] = useState(() => new RestoreBook());
  const [mount, nextMount] = useReducer((n: number) => n + 1, 0);
  const [generation, nextGeneration] = useReducer((n: number) => n + 1, 0);
  const publish = useMemo(
    () => (pageId: string, value: ScopeValue) => {
      scopes.set(pageId, value);
      setValues((prev) => ({ ...prev, [pageId]: value }));
    },
    [],
  );
  useEffect(() => {
    select = setSelected;
    remint = nextGeneration;
    remountPage = nextMount;
  }, []);
  return (
    <>
      <Scope key={generation} pageId={A} publish={publish} />
      <Scope pageId={B} publish={publish} />
      {values[selected] ? (
        <Page key={mount} pageId={selected} value={values[selected]} restoreBook={restoreBook} />
      ) : null}
    </>
  );
}

let root: Root;

/** Let `ms` of the fake clock pass, with React committing every 5 ms. */
async function pass(ms: number): Promise<void> {
  for (let t = 0; t < ms; t += 5) {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5);
    });
  }
}
async function open(): Promise<void> {
  root = createRoot(document.createElement("div"));
  await act(async () => {
    root.render(
      <ToastProvider showToast={NOOP as never}>
        <Window />
      </ToastProvider>,
    );
  });
  await pass(100);
}
async function selectPage(page: string): Promise<void> {
  await act(async () => select(page));
  await pass(100);
}
/** Render the page's scope `times` times, each with new objects for the restore hook. */
async function render(page: string, times: number, every = 5): Promise<void> {
  for (let i = 0; i < times; i++) {
    await act(async () => scopes.get(page)?.rerender());
    await pass(every);
  }
}
async function publish(): Promise<void> {
  await act(async () => publishDrainState());
  await pass(100);
}
/** The window reads coord's state every 30 s: wait until the next time is far off. */
async function justAfterAPoll(): Promise<void> {
  const before = be.stateReads;
  for (let t = 0; t < 31_000 && be.stateReads === before; t += 100) {
    await vi.advanceTimersByTimeAsync(100);
  }
}
async function closeWindow(): Promise<void> {
  await act(async () => {
    const saved = Promise.all([...be.onClose].map((fn) => fn()));
    await vi.advanceTimersByTimeAsync(50);
    await saved;
  });
}
/** The window is gone without another word, and a new one opens: no terminal survived. */
async function startAgain(): Promise<void> {
  const stored = Object.entries({ ...localStorage });
  const removed = [...be.removed];
  await act(async () => root.unmount());
  await vi.advanceTimersByTimeAsync(5_000);
  // A window that is gone does nothing any more.
  be.removed = new Set(removed);
  localStorage.clear();
  for (const [name, value] of stored) localStorage.setItem(name, value);
  be.panes = [];
  be.written = [];
  await open();
}

const sessionId = (n: number) => `1111111${n}-1111-4111-8111-111111111111`;
/** Session `n` as the registry has it; the terminal it ran in is gone. */
const record = (n: number, zoneIndex = n, pageId = A) => ({
  claudeSessionId: sessionId(n),
  title: `s${n}`,
  terminalId: `gone-${n}`,
  pageId,
  zoneIndex,
  workingDir: "/w",
  provider: "claude",
  state: "open",
});
/** A conversation is known to be there, and whose it is. */
const RESUMABLE = { origin: "authoritative", confirmedAt: 1, configDir: "/account" };
const saved = (page = A) =>
  instanceStorage.getJSON<SavedSessionLayout | null>(layoutKey(page), null);
/** The page as the last window left it: session `n` in zone `n`, its output in a file. */
function lastWindowHad(sessions: number[], unnamedInZone?: number, page = A): void {
  const entry = (title: string, zoneIndex: number, claudeSessionId?: string) => ({
    title,
    zoneIndex,
    claudeSessionId,
    savedAt: Date.now(),
    scrollbackPath: `/before/${title}`,
  });
  const entries = sessions.map((n) => entry(`s${n}`, n, sessionId(n)));
  if (unnamedInZone !== undefined) entries.push(entry("unnamed", unnamedInZone));
  const layout = { layoutId: "quad", focusedZone: 0, savedAt: Date.now(), sessions: entries };
  for (const e of entries) be.files.add(e.scrollbackPath);
  instanceStorage.setJSON(layoutKey(page), layout satisfies SavedSessionLayout);
}
const nameOf = (claudeSessionId?: string) => (claudeSessionId ? `s${claudeSessionId[7]}` : "shell");
/** The earlier output that each session's tab shows. */
const shown = (page = A) =>
  be.written.map(({ pane, text }) => {
    const tab = scopes.get(page)?.manager.tabs.find((t) => t.id === pane);
    return `${nameOf(tab?.claudeSessionId)}: ${text.split(leaveSavedScreen(true)).filter(Boolean).join(" ")}`;
  });
/** The files with output that no pane has shown yet. */
const waiting = (page = A) => saved(page)?.withheld?.map((s) => s.scrollbackPath) ?? [];
/** The file that the saved layout names for each session. */
const files = (page = A) =>
  saved(page)?.sessions.map((s) => `${nameOf(s.claudeSessionId)}: ${s.scrollbackPath ?? "none"}`);

// For the whole file: the drain subscription's poll is module-wide, and it is
// set up once, on whichever clock the first mount finds.
beforeAll(() => {
  vi.useFakeTimers({
    toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date"],
  });
});
afterAll(() => {
  vi.useRealTimers();
});

beforeEach(() => {
  be.allowed = false;
  be.byRole = false;
  be.listWithheld = null;
  be.listUnreadable = false;
  be.sessionsUnreadable = false;
  be.homeBroken = false;
  be.panes = [{ id: "live", pageId: A }];
  be.records = [];
  be.written = [];
  be.filesRemoved = 0;
  be.cleanupHangs = false;
  be.files.clear();
  be.removed.clear();
  be.livenessUnknown = false;
  be.offScreen = false;
  be.pasteMode = null;
  be.onClose.clear();
  be.closeListeners = 0;
  be.holdCloseListener = null;
  be.saves = [];
  be.duringSave = null;
  be.restoreReads = [];
  be.stateReads = 0;
  be.runs = 0;
  be.holdRestoreRead = null;
  vi.spyOn(console, "warn").mockImplementation(NOOP);
  vi.spyOn(console, "error").mockImplementation(NOOP);
});
afterEach(async () => {
  await act(async () => root.unmount());
  // A page saves its layout once more as it goes, half a second later or after the
  // wait of a closing window, and a restore that is under way goes on to its end.
  await vi.advanceTimersByTimeAsync(CLOSING_MS);
  vi.restoreAllMocks();
  scopes.clear();
  localStorage.clear();
  // The drain subscription is module-wide and outlives a mount.
  for (const event of [...be.listeners.keys()]) {
    if (event !== "coord-drain-state-changed") be.listeners.delete(event);
  }
});

describe("a withheld restore", () => {
  it("is asked for once, with a terminal running and whatever renders follow", async () => {
    await open();
    expect(scopes.get(A)?.manager.tabs.map((t) => t.id)).toEqual(["live"]);
    expect(be.restoreReads).toHaveLength(1);
    await pass(1_000);
    await render(A, 50);
    expect(be.restoreReads).toHaveLength(1);
  });

  it.each([
    ["a drain", false],
    ["a dispatch role", true],
  ])("is asked for once more when %s lifts, however often that is reported", async (_, byRole) => {
    be.byRole = byRole;
    await open();
    // News that is no lift changes nothing.
    await publish();
    await publish();
    expect(be.restoreReads).toHaveLength(1);

    be.allowed = true;
    await publish();
    expect(be.restoreReads).toHaveLength(2);
    await publish();
    await render(A, 20);
    expect(be.restoreReads).toHaveLength(2);
  });

  it("is asked for again at every later lift", async () => {
    await open();
    for (const reads of [2, 3]) {
      // The lift does not last: by the time the page asks, it is withheld again.
      be.allowed = true;
      be.listWithheld = true;
      await publish();
      expect(be.restoreReads).toHaveLength(reads);
      be.allowed = false;
      await publish();
      await render(A, 10);
      expect(be.restoreReads).toHaveLength(reads);
    }
  });

  it("is not forgotten when the lift comes while the page is still asking", async () => {
    let answer = NOOP;
    be.holdRestoreRead = (release) => (answer = release);
    await open();
    expect(be.restoreReads).toHaveLength(1);
    // Nothing is deferred yet, so this news finds nothing to do.
    be.allowed = true;
    await publish();
    expect(be.restoreReads).toHaveLength(1);
    // The answer that was under way says "withheld" all the same.
    answer();
    await pass(200);
    expect(be.restoreReads).toHaveLength(2);
  });

  it("is not forgotten when a second lift comes while it is being asked for again", async () => {
    await open();
    let answer = NOOP;
    be.holdRestoreRead = (release) => (answer = release);
    be.listWithheld = true;
    be.allowed = true;
    await publish();
    be.allowed = false;
    await publish();
    be.listWithheld = null;
    be.allowed = true;
    await publish();
    expect(be.restoreReads).toHaveLength(2);
    answer();
    await pass(200);
    expect(be.restoreReads).toHaveLength(3);
  });

  it("is asked for at the lift itself, not only at the next news", async () => {
    await open();
    await selectPage(B);
    be.allowed = true;
    await publish();
    expect(be.restoreReads).toHaveLength(3);
  });

  it("brings the sessions back with their earlier output, however long it took", async () => {
    lastWindowHad([0, 1]);
    be.records = [record(0), record(1)];
    await open();
    await pass(1_000);
    // The page has saved what it shows meanwhile: its one running terminal, which sits in
    // the zone of a withheld session.
    expect(saved()?.sessions.map((s) => s.zoneIndex)).toEqual([0]);
    expect(files()).toEqual(["shell: none"]);
    // A lift that does not last, and then the one that does.
    be.listWithheld = true;
    be.allowed = true;
    await publish();
    expect(be.restoreReads).toHaveLength(2);
    be.listWithheld = null;
    await publish();
    await pass(6_000);
    expect(be.panes).toHaveLength(3);
    expect(shown()).toEqual(["s0: /before/s0", "s1: /before/s1"]);
  });

  it("gives each output to its own session, whoever has its zone by then", async () => {
    lastWindowHad([1, 2, 3], 0);
    await open();
    await pass(1_000);
    // Two sessions changed places, one was finished, and two others took the places of
    // the finished one and of the terminal that named no session.
    be.records = [record(1, 2), record(2, 1), record(4, 3), record(5, 0)];
    be.allowed = true;
    await publish();
    await pass(8_000);
    expect(be.panes).toHaveLength(5);
    expect(shown()).toEqual(["s1: /before/s1", "s2: /before/s2"]);
  });

  it("does not go round when the drain state says it is allowed and the list says it is not", async () => {
    be.allowed = true;
    be.listWithheld = true;
    await justAfterAPoll();
    await open();
    await pass(2_000);
    // The page's own question, and one more because the drain state said so.
    expect(be.restoreReads).toHaveLength(2);
    // From there on only the 30 s poll asks again.
    await pass(30_000);
    expect(be.restoreReads).toHaveLength(3);
  });

  it("waits for its page to be selected, and is then asked for once", async () => {
    await open();
    await selectPage(B);
    expect(be.restoreReads).toHaveLength(2);
    // Going back and forth while it is withheld asks nothing.
    await selectPage(A);
    await selectPage(B);
    await selectPage(A);
    expect(be.restoreReads).toHaveLength(2);

    be.allowed = true;
    await publish();
    await publish();
    expect(be.restoreReads).toHaveLength(3);
    await selectPage(B);
    expect(be.restoreReads).toHaveLength(4);
    await selectPage(A);
    await selectPage(B);
    await render(B, 20);
    expect(be.restoreReads).toHaveLength(4);
  });

  it("makes the page render for a lift only when something was withheld", async () => {
    be.allowed = true;
    await open();
    await pass(1_000);
    const before = pageRenders;
    await publish();
    await publish();
    expect(pageRenders).toBe(before);
  });

  it("leaves the selected tab alone", async () => {
    be.panes = [
      { id: "first", pageId: A },
      { id: "last", pageId: A },
    ];
    await open();
    await act(async () => scopes.get(A)?.manager.setActiveId("first"));
    await render(A, 50);
    expect(scopes.get(A)?.manager.activeId).toBe("first");
  });
});

describe("a restore that was broken off because the running terminals could not be listed", () => {
  it("is tried again after 2, 4 and 8 seconds and then every 30, not at every render", async () => {
    be.listUnreadable = true;
    const start = Date.now();
    await open();
    const tries = Array<number>(be.runs).fill(0);
    while (Date.now() - start < 80_000) {
      const before = be.runs;
      await render(A, 1, 45);
      if (be.runs > before) tries.push(Math.round((Date.now() - start) / 1_000));
    }
    expect(tries).toEqual([0, 2, 6, 14, 44, 74]);
    expect(be.runs).toBe(6);
    expect(be.restoreReads).toHaveLength(0);
  });

  it("goes on by itself when the list can be read again", async () => {
    be.allowed = true;
    be.listUnreadable = true;
    await open();
    expect(scopes.get(A)?.manager.tabs).toEqual([]);
    be.listUnreadable = false;
    await pass(2_500);
    expect(scopes.get(A)?.manager.tabs.map((t) => t.id)).toEqual(["live"]);
    expect(be.restoreReads).toHaveLength(1);
    await pass(20_000);
    expect(be.restoreReads).toHaveLength(1);
  });

  it("is tried again at once when its page is selected, also when it is only tried slowly", async () => {
    be.listUnreadable = true;
    await open();
    await pass(20_000);
    expect(be.runs).toBe(4);
    await selectPage(B);
    expect(be.runs).toBe(5);
    await selectPage(A);
    expect(be.runs).toBe(6);
  });
});

describe("a restore that failed", () => {
  it("says that the running terminals could not be listed, until they can", async () => {
    be.allowed = true;
    be.listUnreadable = true;
    await open();
    expect(failures.get(A)?.what).toBe("terminals-unlisted");
    await pass(2_500);
    expect(failures.get(A)?.what).toBe("terminals-unlisted");
    be.listUnreadable = false;
    await pass(4_500);
    expect(failures.size).toBe(0);
  });

  it("says that the saved sessions could not be read, and asks for them again", async () => {
    be.allowed = true;
    be.sessionsUnreadable = true;
    // Its page is gone, so the first page that reads the list takes it over.
    be.records = [{ ...record(1, 1, "gone"), ...RESUMABLE }];
    const start = Date.now();
    await open();
    expect(failures.get(A)).toEqual({ what: "sessions-unread", cause: "Error: store locked" });
    await pass(50_000);
    const tries = be.restoreReads.map((at) => Math.round((at - start) / 1_000));
    expect(tries).toEqual([0, 2, 6, 14, 44]);
    expect(scopes.get(A)?.manager.tabs.map((t) => t.id)).toEqual(["live"]);

    be.sessionsUnreadable = false;
    await pass(30_000);
    expect(failures.size).toBe(0);
    expect(be.restoreReads).toHaveLength(6);
    expect(scopes.get(A)?.manager.tabs.map((t) => t.claudeSessionId)).toEqual([
      undefined,
      sessionId(1),
    ]);
    await pass(40_000);
    expect(be.restoreReads).toHaveLength(6);
  });

  it("says so when anything else went wrong, and does not repeat it", async () => {
    be.allowed = true;
    be.homeBroken = true;
    be.panes = [];
    await open();
    expect(failures.get(A)).toEqual({ what: "restore-failed", cause: "Error: no default home" });
    await pass(40_000);
    expect(be.runs).toBe(1);
    expect(failures.get(A)?.what).toBe("restore-failed");
    // It is about this page only.
    be.homeBroken = false;
    await selectPage(B);
    expect([...failures.keys()]).toEqual([A]);
  });

  it("no longer says so once the page has had a terminal", async () => {
    be.allowed = true;
    be.homeBroken = true;
    be.panes = [];
    await open();
    expect(failures.get(A)?.what).toBe("restore-failed");
    let id: string | null = null;
    await act(async () => {
      const made = scopes.get(A)?.manager.createTerminal("mine");
      await vi.advanceTimersByTimeAsync(50);
      id = (await made) ?? null;
    });
    await act(async () => scopes.get(A)?.manager.closeTerminal(id ?? ""));
    await pass(100);
    expect(scopes.get(A)?.manager.tabs).toEqual([]);
    expect(failures.size).toBe(0);
  });

  it("is forgotten when its page id is used again, before the new page is restored", async () => {
    be.allowed = true;
    be.sessionsUnreadable = true;
    await open();
    expect(failures.size).toBe(1);
    be.sessionsUnreadable = false;
    be.holdRestoreRead = NOOP;
    await act(async () => remint());
    await pass(100);
    expect(be.restoreReads).toHaveLength(2);
    expect(failures.size).toBe(0);
  });

  it("is not said of a new page with the same id", async () => {
    be.allowed = true;
    be.panes = [];
    let answer = NOOP;
    be.holdRestoreRead = (release) => (answer = release);
    await open();
    await act(async () => remint());
    await pass(200);
    expect(be.restoreReads).toHaveLength(2);
    be.homeBroken = true;
    answer();
    await pass(200);
    expect(failures.size).toBe(0);
  });

  it("is no failure when it is only withheld", async () => {
    await open();
    expect(be.restoreReads).toHaveLength(1);
    expect(failures.size).toBe(0);
  });
});

describe("the saved layout", () => {
  it("is not touched when its page is left while the restore is broken off", async () => {
    be.allowed = true;
    be.sessionsUnreadable = true;
    lastWindowHad([1, 2]);
    be.records = [record(1), record(2)];
    await open();
    await selectPage(B);
    await pass(1_000);
    expect(files()).toEqual(["s1: /before/s1", "s2: /before/s2"]);
    be.sessionsUnreadable = false;
    await selectPage(A);
    await pass(5_000);
    expect(shown()).toEqual(["s1: /before/s1", "s2: /before/s2"]);
  });

  it.each([
    ["at once", true],
    ["after it was withheld", false],
  ])(
    "gives output that names no session to the one in its zone, restored %s",
    async (_, allowed) => {
      be.allowed = allowed;
      be.panes = [];
      lastWindowHad([], 1);
      be.records = [record(1), record(2)];
      await open();
      await pass(1_000);
      be.allowed = true;
      await publish();
      await pass(4_000);
      expect(shown()).toEqual(["s1: /before/unnamed"]);
    },
  );

  it("gives output that names no session to one session only, also when two have its zone", async () => {
    be.allowed = true;
    be.panes = [];
    lastWindowHad([], 1);
    be.records = [record(1), record(2, 1)];
    await open();
    await pass(4_000);
    expect(be.panes).toHaveLength(2);
    expect(shown()).toEqual(["s1: /before/unnamed"]);
  });

  it("notes a withheld session once, whose output of two windows nobody has seen", async () => {
    lastWindowHad([1]);
    const before = saved();
    const older = { zoneIndex: 1, claudeSessionId: sessionId(1), scrollbackPath: "/older/s1" };
    instanceStorage.setJSON(layoutKey(A), { ...before, withheld: [older] });
    await open();
    expect(saved()?.withheld).toEqual([older, { ...older, scrollbackPath: "/before/s1" }]);
  });

  // In each case session 1 was finished since the last window, so the tabs no longer have
  // the positions of the saved list.
  describe("when the window closes", () => {
    beforeEach(() => {
      be.allowed = true;
      lastWindowHad([1, 2, 3]);
      be.records = [record(2), record(3)];
    });

    it("keeps the last window's files beside the new ones while the restore is not done", async () => {
      be.offScreen = true;
      await open();
      await pass(1_000);
      expect(be.panes).toHaveLength(3);
      expect(be.filesRemoved).toBe(0);
      await closeWindow();
      expect(files()).toEqual(["s1: none", "s2: /now/s2", "s3: /now/s3", "shell: /now/live"]);
      expect(waiting()).toEqual(["/before/s2", "/before/s3"]);
      be.offScreen = false;
      await startAgain();
      await pass(6_000);
      expect(shown()).toEqual(["s2: /before/s2 /now/s2", "s3: /before/s3 /now/s3"]);
      expect(waiting()).toEqual([]);
    });

    it("names the file of what was opened while the restore was withheld, also right after the lift", async () => {
      be.allowed = false;
      await open();
      await pass(1_000);
      expect(files()).toEqual(["shell: none"]);
      be.allowed = true;
      await publish();
      await closeWindow();
      expect(be.filesRemoved).toBe(0);
      expect(files()).toEqual(["shell: /now/live", "s2: /now/s2", "s3: /now/s3"]);
    });

    it("names each session's own file when the layout of this window is not saved yet", async () => {
      be.panes = [];
      await open();
      while (be.filesRemoved === 0) await pass(5);
      await pass(20);
      await closeWindow();
      expect(files()).toEqual(["s2: /now/s2", "s3: /now/s3"]);
      expect(waiting()).toEqual([]);
    });

    it("does so when the save is refused, because it would name fewer sessions", async () => {
      await open();
      await pass(4_000);
      await closeWindow();
      expect(files()).toEqual(["s1: none", "s2: /now/s2", "s3: /now/s3", "shell: /now/live"]);
    });

    it("names the file of every terminal once the layout is saved", async () => {
      lastWindowHad([1, 2]);
      await open();
      await pass(4_000);
      // A tab that lost its session's id is still that session's.
      const manager = scopes.get(A)?.manager;
      const s2 = manager?.tabs.find((t) => t.claudeSessionId === sessionId(2));
      await act(async () => manager?.updateTab(s2?.id ?? "", { claudeSessionId: undefined }));
      await pass(1_000);
      await closeWindow();
      expect(files()?.sort()).toEqual(["s2: /now/s2", "s3: /now/s3", "shell: /now/live"]);
    });
  });

  it("keeps the earlier output when its session prints new one and the restore is broken off", async () => {
    be.allowed = true;
    be.sessionsUnreadable = true;
    lastWindowHad([1]);
    await open();
    await act(async () =>
      scopes.get(A)?.manager.updateTab("live", { claudeSessionId: sessionId(1) }),
    );
    await closeWindow();
    expect(files()).toEqual(["s1: /now/live"]);
    expect(waiting()).toEqual(["/before/s1"]);
  });

  it("leaves output that names no session where it is when the restore is broken off", async () => {
    be.allowed = true;
    be.sessionsUnreadable = true;
    lastWindowHad([], 0);
    await open();
    await closeWindow();
    expect(files()).toEqual(["shell: /before/unnamed"]);
  });

  it("does not give a session without output that of the terminal that took its zone", async () => {
    lastWindowHad([0, 1]);
    const before = saved();
    delete before?.sessions[0].scrollbackPath;
    instanceStorage.setJSON(layoutKey(A), before);
    be.records = [record(0)];
    await open();
    await pass(1_000);
    await closeWindow();
    expect(files()).toEqual(["shell: /now/live"]);
    be.allowed = true;
    await startAgain();
    await publish();
    await pass(4_000);
    expect(scopes.get(A)?.manager.tabs).toHaveLength(1);
    expect(shown()).toEqual([]);
  });

  it("is saved although the page renders every 100 ms", async () => {
    be.allowed = true;
    await open();
    expect(be.restoreReads).toHaveLength(1);
    await render(A, 20, 100);
    expect(saved()?.sessions).toHaveLength(1);
  });

  it("is not saved before the page's restore is done", async () => {
    be.allowed = true;
    let answer = NOOP;
    be.holdRestoreRead = (release) => (answer = release);
    await open();
    expect(scopes.get(A)?.manager.tabs).toHaveLength(1);
    await pass(2_000);
    expect(saved()).toBeNull();
    answer();
    await pass(1_000);
    expect(saved()?.sessions).toHaveLength(1);
  });

  it("waits for the restore again when the page's id is given to a new page", async () => {
    be.allowed = true;
    await open();
    await selectPage(B);
    await pass(1_000);
    const before = saved()?.savedAt ?? 0;
    expect(before).toBeGreaterThan(0);

    // The new page already shows its terminal when it is looked at first, and nothing
    // else changes when its restore is done.
    await act(async () => remint());
    await pass(100);
    expect(scopes.get(A)?.manager.tabs).toHaveLength(1);
    let answer = NOOP;
    be.holdRestoreRead = (release) => (answer = release);
    await selectPage(A);
    expect(be.restoreReads).toHaveLength(3);
    await pass(2_000);
    expect(saved()?.savedAt).toBe(before);
    answer();
    await pass(1_000);
    expect(saved()?.savedAt).toBeGreaterThan(before);
  });

  it("is saved again while nothing changes, so that it never counts as a day old", async () => {
    be.allowed = true;
    const HOUR = 60 * 60 * 1_000;
    await open();
    await pass(1_000);
    const first = saved()?.savedAt ?? 0;
    expect(first).toBeGreaterThan(0);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(26 * HOUR);
    });
    expect(Date.now() - first).toBeGreaterThan(24 * HOUR);
    expect(Date.now() - (saved()?.savedAt ?? 0)).toBeLessThan(2 * HOUR);
  });

  it("is handled by one object for as long as the page is the same", async () => {
    await open();
    const before = scopes.get(A)?.persistence;
    await render(A, 3);
    expect(scopes.get(A)?.persistence).toBe(before);
    expect(scopes.get(B)?.persistence).not.toBe(before);
  });
});

describe("the closing window", () => {
  it("is listened for once, however often the page renders and whichever page is selected", async () => {
    be.allowed = true;
    await open();
    await render(A, 20);
    await selectPage(B);
    expect(be.closeListeners).toBe(1);
    expect(be.onClose.size).toBe(1);
  });

  it("is no longer listened for when the page goes before the listener is there", async () => {
    let registered = NOOP;
    be.holdCloseListener = (release) => (registered = release);
    await open();
    await act(async () => root.unmount());
    expect(be.onClose.size).toBe(0);
    registered();
    await vi.advanceTimersByTimeAsync(5);
    expect(be.closeListeners).toBe(1);
    expect(be.onClose.size).toBe(0);
  });

  it("writes the output of each terminal once", async () => {
    be.allowed = true;
    be.panes = [
      { id: "one", pageId: A },
      { id: "two", pageId: A },
    ];
    await open();
    await render(A, 20);
    await closeWindow();
    expect(be.saves.sort()).toEqual(["one", "two"]);
  });

  it("names the output in the layout of the page on screen, not in the first page's", async () => {
    be.allowed = true;
    be.panes.push({ id: "other", pageId: B });
    await open();
    await pass(1_000);
    await selectPage(B);
    await pass(1_000);
    const before = saved(A);
    expect(files(B)).toEqual(["shell: none"]);
    await closeWindow();
    expect(files(B)).toEqual(["shell: /now/other"]);
    expect(saved(A)).toEqual(before);
  });

  it.each([
    ["with a terminal open", true],
    ["with none open", false],
  ])("keeps the output of a withheld restore for the next window, %s", async (_, opened) => {
    lastWindowHad([0, 1]);
    be.records = [record(0), record(1)];
    if (!opened) be.panes = [];
    await open();
    // It waits for longer than a saved layout counts.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(25 * 60 * 60 * 1_000);
    });
    await closeWindow();
    expect(be.saves).toEqual(opened ? ["live"] : []);
    expect(be.filesRemoved).toBe(0);

    // The next one waits too, and closes again.
    await startAgain();
    expect(be.written).toEqual([]);
    await closeWindow();

    be.allowed = true;
    await startAgain();
    // From here on the drain state says so as well.
    await publish();
    await pass(6_000);
    expect(shown()).toEqual(["s0: /before/s0", "s1: /before/s1"]);
    expect(be.filesRemoved).toBe(1);
    expect(waiting()).toEqual([]);
  });

  it("gives a session that was resumed by hand meanwhile its newer output as well", async () => {
    lastWindowHad([0, 1]);
    be.records = [record(0), record(1)];
    await open();
    await act(async () =>
      scopes.get(A)?.manager.updateTab("live", { claudeSessionId: sessionId(1) }),
    );
    await pass(1_000);
    await closeWindow();
    be.allowed = true;
    await startAgain();
    await publish();
    await pass(6_000);
    expect(shown()).toEqual(["s0: /before/s0", "s1: /before/s1 /now/live"]);
  });
});

describe("a layout save that is pending when the window closes", () => {
  beforeEach(async () => {
    be.allowed = true;
    be.panes = [
      { id: "one", pageId: A },
      { id: "two", pageId: A },
    ];
    await open();
    await pass(1_000);
  });
  const rename = (title: string) => act(async () => scopes.get(A)?.manager.renameTab("one", title));
  const endOne = () =>
    act(async () => {
      be.panes = be.panes.filter((p) => p.id !== "one");
      await scopes.get(A)?.manager.closeTerminal("one");
    });
  const named = () => saved()?.sessions.map((s) => `${s.title}: ${s.scrollbackPath ?? "none"}`);
  const title = (id: string) => scopes.get(A)?.manager.tabs.find((t) => t.id === id)?.title;
  const all = (one: string) => [`${one}: /now/one`, `${title("two")}: /now/two`];

  it("does not take the names of the output away", async () => {
    await rename("changed");
    await closeWindow();
    const stored = saved();
    // The change is in it as well.
    expect(named()).toEqual(all("changed"));
    await pass(1_000);
    expect(saved()).toEqual(stored);
  });

  it("writes nothing for the terminals that end while the runner does", async () => {
    await closeWindow();
    const stored = saved();
    await endOne();
    expect(scopes.get(A)?.manager.tabs.map((t) => t.id)).toEqual(["two"]);
    await pass(1_000);
    // A second click on the X finds only what is left.
    await closeWindow();
    await vi.advanceTimersByTimeAsync(15_000);
    expect(saved()).toEqual(stored);
  });

  it("leaves each name with its terminal when one ends while the output is written", async () => {
    let written = NOOP;
    be.duringSave = () => new Promise<void>((done) => (written = done));
    const names = all(title("one") ?? "");
    const closing = Promise.all([...be.onClose].map((fn) => fn()));
    await endOne();
    await pass(100);
    written();
    await closing;
    expect(named()).toEqual(names);
  });

  it("gets a terminal that was opened before the window is asked to close again", async () => {
    await closeWindow();
    const names = all(title("one") ?? "");
    await endOne();
    be.panes.push({ id: "three", pageId: A, title: "third" });
    await act(async () => {
      for (const fn of be.listeners.get("terminal-created") ?? []) {
        fn({ payload: { id: "three", title: "third", pid: 3, pageId: A } });
      }
    });
    await pass(100);
    expect(scopes.get(A)?.manager.tabs.map((t) => t.id)).toEqual(["two", "three"]);
    await closeWindow();
    expect(named()).toEqual([...names, "third: /now/third"]);
    // It took the zone of the one that ended, which is still that one's here.
    expect(saved()?.sessions.map((s) => s.zoneIndex)).toEqual([0, 1, -1]);
    await closeWindow();
    expect(named()).toHaveLength(3);
  });

  it("is written later with the names when the window did not close after all", async () => {
    await closeWindow();
    await rename("later");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CLOSING_MS);
    });
    expect(named()).toEqual(all("later"));
    await rename("as before");
    await pass(600);
    expect(named()).toEqual(all("as before"));
    // The name goes with its terminal.
    await endOne();
    await pass(600);
    expect(named()).toEqual([`${title("two")}: /now/two`]);
  });
});

describe("the earlier output of a session", () => {
  beforeEach(() => {
    be.allowed = true;
    be.panes = [];
    lastWindowHad([0]);
    be.records = [record(0)];
  });

  it.each([
    [true, true],
    [false, false],
    [null, true],
  ])(
    "ends by leaving the old program's screen, with bracketed paste as the new one has it (%s)",
    async (now, kept) => {
      be.pasteMode = now;
      await open();
      await pass(4_000);
      expect(be.written.map((w) => w.text)).toEqual([`/before/s0${leaveSavedScreen(kept)}`]);
    },
  );

  it("waits for its pane when the page was left before it could be written", async () => {
    be.offScreen = true;
    await open();
    await selectPage(B);
    await pass(4_000);
    expect(be.written).toEqual([]);
    expect([...be.removed]).toEqual([]);
    expect(waiting()).toEqual(["/before/s0"]);

    // The pane is mounted, goes before it has a screen, and is mounted again.
    await selectPage(A);
    const mount = (screen: boolean) =>
      act(async () => {
        const write = screen ? writeTo(be.panes[0].id) : () => false;
        // Two at once, as when a pane is mounted again before the first has read it.
        const mounted = Promise.all([1, 2].map(() => showEarlierOutput(be.panes[0].id, A, write)));
        await vi.advanceTimersByTimeAsync(50);
        await mounted;
      });
    await mount(false);
    expect(waiting()).toEqual(["/before/s0"]);
    await mount(true);
    expect(shown()).toEqual(["s0: /before/s0"]);
    expect(waiting()).toEqual([]);
    expect([...be.removed]).toEqual(["/before/s0"]);
  });

  it("waits in the saved layout when the window closes before its page is seen", async () => {
    be.offScreen = true;
    await open();
    await selectPage(B);
    await pass(4_000);
    be.offScreen = false;
    await startAgain();
    await pass(4_000);
    expect(shown()).toEqual(["s0: /before/s0"]);
  });

  it.each([
    ["at once", true],
    ["after it was withheld", false],
  ])("stays when its session is not brought back, restored %s", async (_, allowed) => {
    be.allowed = allowed;
    be.livenessUnknown = true;
    lastWindowHad([1, 2]);
    // Another session comes back, and only one of the two can have a pane again.
    be.records = [record(0), { ...record(2), ...RESUMABLE }];
    await open();
    be.allowed = true;
    await publish();
    await pass(4_000);
    expect(be.panes).toHaveLength(1);
    expect(waiting()).toEqual(["/before/s2"]);
    expect([...be.removed].sort()).toEqual(["/before/s0", "/before/s1"]);

    be.livenessUnknown = false;
    await startAgain();
    await pass(4_000);
    expect(shown()).toEqual(["s2: /before/s2"]);
  });

  it("is the last three windows' when nobody has looked at its pane for longer", async () => {
    be.offScreen = true;
    for (let n = 1; n <= 5; n++) {
      // The mock names a file after the terminal's title.
      be.records = [{ ...record(0), title: `${n}` }];
      await (n === 1 ? open() : startAgain());
      await pass(4_000);
      await closeWindow();
    }
    be.offScreen = false;
    await startAgain();
    await pass(4_000);
    expect(shown()).toEqual(["s0: /now/3 /now/4 /now/5"]);
    expect(waiting()).toEqual([]);
  });

  it("is never said to be missing for a terminal that it is kept for", async () => {
    be.records.push(record(1));
    const withoutOutput = vi.mocked(createdWithoutOutput);
    withoutOutput.mockClear();
    await open();
    await pass(4_000);
    expect(be.panes).toHaveLength(2);
    expect(withoutOutput.mock.calls).toEqual([[be.panes[1].id]]);
  });

  it("does not wait for the clean-up of the files", async () => {
    be.cleanupHangs = true;
    const before = saved()?.savedAt ?? 0;
    be.offScreen = true;
    await open();
    await pass(4_000);
    let shownNow = false;
    await act(async () => {
      void showEarlierOutput(be.panes[0].id, A, writeTo(be.panes[0].id)).then(
        () => (shownNow = true),
      );
      await vi.advanceTimersByTimeAsync(50);
    });
    expect(shownNow).toBe(true);
    // Nor does the page's layout wait to be saved.
    expect(saved()?.savedAt).toBeGreaterThan(before);
  });

  it("is shown however old the layout is", async () => {
    vi.setSystemTime(Date.now() + 48 * 60 * 60 * 1_000);
    await open();
    await pass(4_000);
    expect(shown()).toEqual(["s0: /before/s0"]);
  });

  it("is still there for a page that is selected after another one was restored", async () => {
    lastWindowHad([1], undefined, B);
    be.records.push(record(1, 1, B));
    await open();
    await pass(4_000);
    expect(shown()).toEqual(["s0: /before/s0"]);
    expect([...be.removed]).toEqual(["/before/s0"]);

    be.written = [];
    await selectPage(B);
    await pass(4_000);
    expect(shown(B)).toEqual(["s1: /before/s1"]);
    expect([...be.removed]).toEqual(["/before/s0", "/before/s1"]);
  });

  it("is kept for a page that still waits for its restore", async () => {
    be.allowed = false;
    be.panes = [{ id: "live", pageId: B }];
    lastWindowHad([1, 2], undefined, B);
    be.records.push(record(1, 1, B));
    await open();
    await selectPage(B);
    await pass(1_000);
    // B has saved what it shows meanwhile.
    expect(files(B)).toEqual(["shell: none"]);
    await selectPage(A);
    be.allowed = true;
    await publish();
    await pass(4_000);
    expect(be.filesRemoved).toBe(1);

    be.written = [];
    await selectPage(B);
    await pass(4_000);
    expect(shown(B)).toEqual(["s1: /before/s1"]);
  });
});

describe("a page component that is mounted again, as opening a new page does", () => {
  const remount = async () => {
    await act(async () => remountPage());
    await pass(100);
  };

  it("does not restore the pages that were restored already", async () => {
    be.allowed = true;
    await open();
    await selectPage(B);
    expect(be.runs).toBe(2);
    await remount();
    await selectPage(A);
    await selectPage(B);
    expect(be.runs).toBe(2);
    expect(be.restoreReads).toHaveLength(2);
  });

  it("goes on saving the layout of a page whose restore ended meanwhile", async () => {
    be.allowed = true;
    let answer = NOOP;
    be.holdRestoreRead = (release) => (answer = release);
    await open();
    await remount();
    answer();
    await pass(1_000);
    expect(be.runs).toBe(1);
    expect(saved()?.sessions).toHaveLength(1);
  });

  it("still asks once for a restore that was withheld", async () => {
    await open();
    await remount();
    await render(A, 10);
    expect(be.restoreReads).toHaveLength(1);
    be.allowed = true;
    await publish();
    await publish();
    expect(be.restoreReads).toHaveLength(2);
  });

  it("still tries a restore again that was broken off", async () => {
    be.allowed = true;
    be.listUnreadable = true;
    await open();
    expect(be.runs).toBe(1);
    await remount();
    expect(be.runs).toBe(2);
    be.listUnreadable = false;
    await pass(4_500);
    expect(scopes.get(A)?.manager.tabs.map((t) => t.id)).toEqual(["live"]);
    await pass(20_000);
    expect(be.runs).toBe(3);
  });
});
