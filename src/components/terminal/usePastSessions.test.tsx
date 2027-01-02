// @vitest-environment jsdom
/**
 * The window reads its session history once, not once per Terminal tab: the
 * page mounts again the first time each tab is selected, and each of those
 * mounts used to walk the whole history on disk while the window waited.
 */

import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("./useLiveClaudeSessions", () => ({
  useLiveClaudeSessions: () => ({ names: new Map() }),
}));
vi.mock("./SessionSearchPalette", () => ({
  SessionSearchPalette: ({ previous }: { previous: { claudeSessionId: string }[] }) =>
    previous.map((s) => s.claudeSessionId).join(","),
}));

import { PastSessionsView } from "./PastSessionsView";
import { SessionSearchPaletteHost } from "./SessionSearchPaletteHost";
import { sessionSearchPaletteStore } from "./sessionSearchPaletteStore";
import {
  __resetPastSessionsForTest,
  refreshPastSessions,
  usePastSessions,
} from "./usePastSessions";

const HOST_PROPS = {
  manager: {
    liveFacts: [],
    allSessions: [],
    openSession: () => {},
    recentlyClosed: { entries: [] },
    reopenClosed: async () => ({ state: "done", detail: "" }),
  },
  zoneLayout: {},
  onResumePastSession: () => {},
  notify: () => {},
} as unknown as Parameters<typeof SessionSearchPaletteHost>[0];

/** The history reads so far, each waiting for the test to answer it. */
let reads: {
  answer: (ids: string[]) => void;
  garble: () => void;
  fail: (message: string) => void;
}[];
let container: HTMLDivElement;
let root: Root;

const settle = () => act(async () => {});
/** The Terminal page, mounted anew for the tab `tab`. */
const selectTab = (tab: string) =>
  act(() => root.render(createElement(SessionSearchPaletteHost, { key: tab, ...HOST_PROPS })));

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  reads = [];
  invokeMock.mockReset();
  invokeMock.mockImplementation(
    (command: string) =>
      new Promise((resolve) => {
        expect(command).toBe("terminal_session_list_history");
        reads.push({
          answer: (ids) =>
            resolve({
              success: true,
              data: { sessions: ids.map((claudeSessionId) => ({ claudeSessionId })) },
            }),
          garble: () => resolve({ success: true, data: { sessions: "?" } }),
          fail: (message) => resolve({ success: false, message }),
        });
      }),
  );
  __resetPastSessionsForTest();
  container = document.createElement("div");
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  act(() => sessionSearchPaletteStore.setOpen(false));
});

describe("the previous sessions in the search palette", () => {
  it("are read once for the window, however many tabs are selected for the first time", async () => {
    selectTab("one");
    selectTab("two");
    reads[0].answer(["old"]);
    await settle();
    expect(container.textContent).toBe("old");

    for (const tab of ["three", "four", "five"]) {
      selectTab(tab);
      expect(container.textContent).toBe("old");
    }
    await settle();
    expect(reads).toHaveLength(1);
  });

  it("are read again each time the palette opens, the last ones shown meanwhile", async () => {
    selectTab("one");
    reads[0].answer(["old"]);
    await settle();

    act(() => sessionSearchPaletteStore.setOpen(true));
    expect(reads).toHaveLength(2);
    expect(container.textContent).toBe("old");
    reads[1].answer(["old", "new"]);
    await settle();
    expect(container.textContent).toBe("old,new");

    act(() => sessionSearchPaletteStore.setOpen(false));
    act(() => sessionSearchPaletteStore.setOpen(true));
    expect(reads).toHaveLength(3);
  });
});

describe("the Previous Sessions view", () => {
  it("reads them again each time it opens", async () => {
    for (const time of [1, 2]) {
      act(() =>
        root.render(
          createElement(PastSessionsView, { key: time, onResumePastSession: async () => {} }),
        ),
      );
      expect(reads).toHaveLength(time);
      reads[time - 1].answer([]);
      await settle();
      expect(container.textContent).toContain("No previous sessions found");
    }
  });
});

describe("usePastSessions", () => {
  let state: ReturnType<typeof usePastSessions>;
  function Reader() {
    state = usePastSessions();
    return null;
  }
  beforeEach(() => act(() => root.render(createElement(Reader))));

  it("reads nothing by itself", () => {
    expect(reads).toHaveLength(0);
    expect(state).toEqual({ sessions: [], loading: false, loaded: false, error: null });
  });

  it("reads once more for what is asked during a read, and shows that answer", async () => {
    act(refreshPastSessions);
    // Marked finished while the first read was already past that session.
    act(refreshPastSessions);
    act(refreshPastSessions);
    expect(reads).toHaveLength(1);
    reads[0].answer(["before"]);
    await settle();
    expect(reads).toHaveLength(2);
    expect(state.loading).toBe(true);
    reads[1].answer(["after"]);
    await settle();
    expect(reads).toHaveLength(2);
    expect(state).toMatchObject({ sessions: [{ claudeSessionId: "after" }], loading: false });
  });

  it("keeps what it has when a read fails, and says why", async () => {
    act(refreshPastSessions);
    reads[0].answer(["old"]);
    await settle();
    act(refreshPastSessions);
    reads[1].fail("disk gone");
    await settle();
    expect(state).toEqual({
      sessions: [{ claudeSessionId: "old" }],
      loading: false,
      loaded: true,
      error: "disk gone",
    });
  });

  it("does not take an answer it cannot read for an empty history", async () => {
    act(refreshPastSessions);
    reads[0].garble();
    await settle();
    expect(state).toEqual({ sessions: [], loading: false, loaded: false, error: null });
  });

  it("can be asked again when a read is never answered, and ignores its late answer", async () => {
    vi.useFakeTimers();
    act(refreshPastSessions);
    await act(() => vi.advanceTimersByTimeAsync(5 * 60_000 - 1));
    expect(state.loading).toBe(true);
    await act(() => vi.advanceTimersByTimeAsync(1));
    expect(state).toMatchObject({ loading: false, loaded: false });
    expect(state.error).toContain("no answer within 5 minutes");

    act(refreshPastSessions);
    expect(state).toMatchObject({ loading: true, error: null });
    reads[0].answer(["late"]);
    await settle();
    expect(state).toMatchObject({ loading: true, sessions: [] });
    reads[1].answer(["now"]);
    await settle();
    expect(state).toMatchObject({ loading: false, sessions: [{ claudeSessionId: "now" }] });
    vi.useRealTimers();
  });
});
