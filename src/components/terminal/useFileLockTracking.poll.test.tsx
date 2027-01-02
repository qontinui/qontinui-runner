// @vitest-environment jsdom
/**
 * The lock poll runs once per window, each page applies its answer to its own
 * tabs, and an unmounted page leaves no listener behind.
 */

import { act, createElement, Fragment } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

type Handler = (event: { payload: unknown }) => void;
const events = vi.hoisted(() => ({
  live: new Map<string, Set<(event: { payload: unknown }) => void>>(),
  /** What `listen` waits for before it answers. */
  answered: Promise.resolve() as Promise<void>,
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: async (name: string, handler: Handler) => {
    const handlers = events.live.get(name) ?? new Set();
    events.live.set(name, handlers);
    handlers.add(handler);
    await events.answered;
    return () => void handlers.delete(handler);
  },
}));

import { getTerminalHotStore } from "./terminalHotStore";
import type { TerminalTab } from "./useTerminalManager";
import { useFileLockTracking } from "./useFileLockTracking";

const tab = (id: string, title: string, claudeSessionId?: string) =>
  ({ id, title, claudeSessionId }) as TerminalTab;
const lock = (file_path: string, holder_name: string, holder_task_run_id = "run") => ({
  file_path,
  holder_name,
  holder_task_run_id,
  acquired_at: 1,
});

let root: Root;
let n = 0;
/** Page ids are new in each test, because a page's store outlives its mount. */
let prefix = "";
let locks: ReturnType<typeof lock>[] | "fails";
const fetchMock = vi.fn(async (url: string) => {
  if (!url.endsWith("/file-locks/info")) return { ok: true, json: async () => [] };
  return { ok: locks !== "fails", json: async () => locks };
});

function Page({ id, tabs }: { id: string; tabs: TerminalTab[] }) {
  useFileLockTracking(id, tabs);
  return null;
}
async function pass(ms: number) {
  await act(() => vi.advanceTimersByTimeAsync(ms));
}
async function show(pages: Record<string, TerminalTab[]>) {
  act(() =>
    root.render(
      createElement(
        Fragment,
        null,
        Object.entries(pages).map(([id, tabs]) =>
          createElement(Page, { key: id, id: prefix + id, tabs }),
        ),
      ),
    ),
  );
  await pass(1);
}
const states = (page: string) => getTerminalHotStore(prefix + page).getField("lockStates");
const emit = (name: string, payload: unknown) =>
  act(() => events.live.get(name)?.forEach((handler) => handler({ payload })));
const listeners = () => [...events.live.values()].reduce((sum, set) => sum + set.size, 0);

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  vi.useFakeTimers();
  vi.stubGlobal("fetch", fetchMock);
  fetchMock.mockClear();
  events.live.clear();
  events.answered = Promise.resolve();
  locks = [];
  prefix = `t${++n}-`;
  root = createRoot(document.createElement("div"));
});

afterEach(() => {
  act(() => root.unmount());
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("the lock poll", () => {
  it("makes two requests per tick for three pages, and each page shows its own tabs", async () => {
    locks = [lock("/r/a.rs", "A"), lock("/r/c.rs", "C")];
    await show({ p1: [tab("1", "A")], p2: [tab("2", "B")], p3: [tab("3", "C")] });
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(states("p1")).toMatchObject({ "1": { kind: "holding", filePath: "/r/a.rs" } });
    expect(states("p2")).toEqual({ "2": { kind: "idle" } });
    expect(states("p3")).toMatchObject({ "3": { kind: "holding", filePath: "/r/c.rs" } });

    const before = states("p1");
    await pass(10_000);
    expect(fetchMock).toHaveBeenCalledTimes(4);
    expect(states("p1")).toBe(before);
  });

  it("gives a page mounted later the last answer at once", async () => {
    locks = [lock("/r/b.rs", "B")];
    await show({ p1: [] });
    await show({ p1: [], p2: [tab("2", "B")] });
    expect(states("p2")).toMatchObject({ "2": { kind: "holding" } });
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("stops with the last page", async () => {
    await show({ p1: [], p2: [] });
    await show({ p2: [] });
    await pass(10_000);
    expect(fetchMock).toHaveBeenCalledTimes(4);
    await show({});
    await pass(60_000);
    expect(fetchMock).toHaveBeenCalledTimes(4);
  });

  it("leaves the states as they are when the locks cannot be read", async () => {
    locks = [lock("/r/a.rs", "A")];
    await show({ p1: [tab("1", "A")] });
    const before = states("p1");
    locks = "fails";
    await pass(10_000);
    expect(states("p1")).toBe(before);
  });
});

describe("a state whose event was missed", () => {
  it("ends a hold that the answer no longer shows", async () => {
    locks = [lock("/r/a.rs", "A")];
    await show({ p1: [tab("1", "A")] });
    locks = [];
    await pass(10_000);
    expect(states("p1")).toEqual({ "1": { kind: "idle" } });
  });

  it("ends a wait when nobody holds the file, and not before", async () => {
    locks = [lock("c:/r/a.rs", "B")];
    await show({ p1: [tab("1", "A"), tab("2", "B")] });
    emit("file-lock-waiting", { file_path: "C:\\r\\a.rs", holder_name: "A", blocked_by: "B" });
    await pass(10_000);
    expect(states("p1")).toMatchObject({
      "1": { kind: "waiting" },
      "2": { kind: "holding", waiterCount: 1 },
    });
    locks = [lock("c:/r/other.rs", "B")];
    await pass(10_000);
    expect(states("p1")).toMatchObject({
      "1": { kind: "idle" },
      "2": { kind: "holding", waiterCount: 0 },
    });
  });

  it("keeps what an event said while the answer was on its way", async () => {
    await show({ p1: [tab("1", "A"), tab("2", "W")] });
    let answer = () => {};
    fetchMock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          answer = () => resolve({ ok: true, json: async () => [] });
        }),
    );
    await pass(10_000);
    emit("file-lock-acquired", { file_path: "/r/a.rs", holder_name: "A" });
    emit("file-lock-waiting", { file_path: "/r/a.rs", holder_name: "W", blocked_by: "A" });
    answer();
    await pass(5);
    expect(states("p1")).toMatchObject({ "1": { kind: "holding" }, "2": { kind: "waiting" } });
    locks = [lock("/r/a.rs", "A")];
    await pass(10_000);
    expect(states("p1")).toMatchObject({ "1": { waiterCount: 1 }, "2": { kind: "waiting" } });
  });

  it("keeps a release that came while the answer was on its way", async () => {
    locks = [lock("/r/a.rs", "A"), lock("/r/b.rs", "B")];
    await show({ p1: [tab("1", "A"), tab("2", "B")] });
    let answer = () => {};
    const asked = [...locks];
    fetchMock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          answer = () => resolve({ ok: true, json: async () => asked });
        }),
    );
    await pass(10_000);
    emit("file-lock-released", { file_path: "/r/a.rs", holder_name: "A", task_run_id: "run" });
    answer();
    await pass(5);
    expect(states("p1")).toMatchObject({ "1": { kind: "idle" }, "2": { kind: "holding" } });
    // A later answer counts again.
    await pass(10_000);
    expect(states("p1")).toMatchObject({ "1": { kind: "holding" } });
  });

  it("does not end the hold of a tab that was renamed", async () => {
    locks = [lock("/r/a.rs", "A", "session-a")];
    await show({ p1: [tab("1", "A", "session-a")] });
    await show({ p1: [tab("1", "New name", "session-a")] });
    await pass(10_000);
    expect(states("p1")).toMatchObject({ "1": { kind: "holding" } });
  });
});

describe("the event listeners", () => {
  it("are taken off at an unmount, also when it comes before `listen` has answered", async () => {
    await show({ p1: [] });
    expect(listeners()).toBe(5);
    await show({});
    expect(listeners()).toBe(0);

    let answer = () => {};
    events.answered = new Promise((resolve) => (answer = resolve));
    await show({ p2: [] });
    await show({});
    answer();
    await pass(1);
    expect(listeners()).toBe(0);
  });
});
