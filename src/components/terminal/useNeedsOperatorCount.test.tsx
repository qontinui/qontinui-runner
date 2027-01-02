// @vitest-environment jsdom
/**
 * The count beside Terminal over two pages and two windows: the real hook under
 * the real `WindowAssignmentsProvider`, one React root per window, with the
 * windows' Tauri events on the shared test bus.
 */
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock(
  "@tauri-apps/api/window",
  async () => (await import("@/lib/__test-helpers__/tauri-window-bus")).tauriWindowModule,
);
vi.mock(
  "@tauri-apps/api/event",
  async () => (await import("@/lib/__test-helpers__/tauri-window-bus")).tauriEventModule,
);

import { settle } from "@/lib/__test-helpers__/mount-window";
import {
  dispatch,
  openWindows,
  resetBus,
  windowLabel,
} from "@/lib/__test-helpers__/tauri-window-bus";
import { WindowAssignmentsProvider } from "./contexts/WindowAssignmentsContext";
import type { PageSession, PageSessionSlice } from "./sessionsWaiting";
import { useNeedsOperatorCount } from "./useNeedsOperatorCount";

/** `label → bound page` of the open windows, as the runner's registry has it. */
let windows: Record<string, string | null>;
let terminals: { id: string; pageId: string; isAlive: boolean }[] | "fail";
let mounted: { root: Root; host: HTMLElement }[] = [];

function page(pageId: string, session: Partial<PageSessionSlice> | null = {}): PageSession {
  return {
    pageId,
    session: session && {
      initialized: true,
      tabs: [],
      sessionStates: {},
      sessionManager: { needsInputIds: [], needsInputInRunner: [], needsInputKnown: true },
      ...session,
    },
  };
}
/** A plain terminal (no Claude session) that waits at a prompt. */
const waitingTab = (id: string, claudeSessionId?: string): Partial<PageSessionSlice> => ({
  tabs: [{ id, claudeSessionId }],
  sessionStates: { [id]: "needs-input" },
});
const claudeWaiting = (...ids: string[]): Partial<PageSessionSlice> => ({
  sessionManager: { needsInputIds: ids, needsInputInRunner: ids, needsInputKnown: true },
});

async function openWindow(label: string, initial: PageSession[]) {
  const host = document.createElement("div");
  const root = createRoot(host);
  mounted.push({ root, host });
  function Count({ pages }: { pages: PageSession[] }) {
    return String(useNeedsOperatorCount(pages));
  }
  const render = async (pages: PageSession[]) => {
    windowLabel.current = label;
    await act(async () =>
      root.render(
        <WindowAssignmentsProvider>
          <Count pages={pages} />
        </WindowAssignmentsProvider>,
      ),
    );
    await settle();
    windowLabel.current = "main";
  };
  await render(initial);
  return { render, count: () => host.textContent };
}

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  localStorage.clear();
  resetBus();
  windows = { main: null };
  terminals = [];
  invoke.mockReset();
  invoke.mockImplementation(async (cmd: string) => {
    if (cmd === "get_window_assignments") {
      return {
        session_owner: {},
        windows: Object.fromEntries(
          Object.entries(windows).map(([label, bound_page]) => [label, { label, bound_page }]),
        ),
      };
    }
    if (cmd === "terminal_list") {
      if (terminals === "fail") throw new Error("no answer");
      return { success: true, data: { terminals } };
    }
    throw new Error(`unexpected ${cmd}`);
  });
});

afterEach(() => {
  for (const { root } of mounted) act(() => root.unmount());
  mounted = [];
});

describe("over the pages of one window", () => {
  it("counts a terminal that waits on a page nobody is looking at", async () => {
    const main = await openWindow("main", [page("a"), page("b", waitingTab("t-1"))]);
    expect(main.count()).toBe("1");
  });

  it("counts a session once, however many pages list it", async () => {
    const main = await openWindow("main", [
      page("a", claudeWaiting("s-1", "s-2")),
      page("b", { ...claudeWaiting("s-1", "s-2"), ...waitingTab("t-1", "s-1") }),
    ]);
    expect(main.count()).toBe("2");
  });

  it("is zero only when every page has answered", async () => {
    const main = await openWindow("main", [page("a"), page("b", null)]);
    expect(main.count()).toBe("null");
    const unread = { needsInputIds: [], needsInputInRunner: [], needsInputKnown: false };
    await main.render([page("a"), page("b", { sessionManager: unread })]);
    expect(main.count()).toBe("null");
    await main.render([page("a"), page("b")]);
    expect(main.count()).toBe("0");
    // What was seen waiting is shown all the same.
    await main.render([page("a", claudeWaiting("s-1")), page("b", null)]);
    expect(main.count()).toBe("1");
  });

  it("knows a page that was never opened when nothing runs on it unseen", async () => {
    const pages = [page("a"), page("b", { initialized: false })];
    terminals = [
      { id: "t-1", pageId: "b", isAlive: false },
      { id: "t-2", pageId: "a", isAlive: true },
    ];
    expect((await openWindow("main", pages)).count()).toBe("0");
    terminals = [{ id: "t-1", pageId: "b", isAlive: true }];
    expect((await openWindow("main", pages)).count()).toBe("null");
    terminals = "fail";
    expect((await openWindow("main", pages)).count()).toBe("null");
  });
});

describe("a session whose tab does not carry its id yet", () => {
  it("counts once, from whichever page or manager row it is seen", async () => {
    const typed = { ...waitingTab("t-1"), ...claudeWaiting("s-1") };
    const main = await openWindow("main", [page("a", typed), page("b", claudeWaiting("s-1"))]);
    expect(main.count()).toBe("1");
    // The manager names such a tab by its own id.
    const named = { needsInputIds: ["s-1", "t-1"], needsInputInRunner: ["s-1"] };
    await main.render([
      page("a", { ...typed, sessionManager: { ...named, needsInputKnown: true } }),
    ]);
    expect(main.count()).toBe("1");
    await main.render([page("a", { ...waitingTab("t-1", "s-1"), ...claudeWaiting("s-1") })]);
    expect(main.count()).toBe("1");
  });

  it("does not hide a plain terminal behind a session of another tab or program", async () => {
    const two: Partial<PageSessionSlice> = {
      ...claudeWaiting("s-1"),
      tabs: [{ id: "t-1", claudeSessionId: "s-1" }, { id: "t-2" }],
      sessionStates: { "t-1": "needs-input", "t-2": "needs-input" },
    };
    const main = await openWindow("main", [page("a", two)]);
    expect(main.count()).toBe("2");
    const outside = { needsInputIds: ["s-9"], needsInputInRunner: [], needsInputKnown: true };
    await main.render([page("a", { ...waitingTab("t-2"), sessionManager: outside })]);
    expect(main.count()).toBe("2");
  });
});

describe("the running terminals", () => {
  const list = () => invoke.mock.calls.filter((c) => c[0] === "terminal_list").length;
  afterEach(() => void vi.useRealTimers());

  it("are read again when one starts, ends or moves, and not by the clock", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const main = await openWindow("main", [page("a"), page("b", { initialized: false })]);
    expect(main.count()).toBe("0");
    await act(async () => vi.advanceTimersByTimeAsync(60_000));
    expect(list()).toBe(1);

    for (const event of ["terminal-created", "terminal-exit", "terminal-page-changed"]) {
      terminals = [{ id: "t-1", pageId: "b", isAlive: event !== "terminal-exit" }];
      const before = list();
      await act(async () => {
        for (let i = 0; i < 5; i++) dispatch(event, {});
        await vi.advanceTimersByTimeAsync(300);
      });
      expect(list()).toBe(before + 1);
      expect(main.count()).toBe(event === "terminal-exit" ? "0" : "null");
    }
  });

  it("are asked for again after a failed read", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    terminals = "fail";
    const main = await openWindow("main", [page("a", { initialized: false })]);
    expect(main.count()).toBe("null");
    terminals = [];
    await act(async () => vi.advanceTimersByTimeAsync(15_000));
    expect(main.count()).toBe("0");
  });
});

describe("over the windows", () => {
  it("adds what a pop-out shows, and a session both see counts once", async () => {
    windows = { main: null, "term-1": "b" };
    const main = await openWindow("main", [page("a", claudeWaiting("s-1"))]);
    const popOut = await openWindow("term-1", [
      page("b", { ...claudeWaiting("s-1"), ...waitingTab("t-9") }),
    ]);
    // The pop-out's plain terminal may hold s-1 until a tab carries that id.
    expect(main.count()).toBe("1");
    expect(popOut.count()).toBe("1");
    await main.render([page("a", { ...claudeWaiting("s-1"), ...waitingTab("t-1", "s-1") })]);
    expect(main.count()).toBe("2");
    expect(popOut.count()).toBe("2");
    await popOut.render([page("b")]);
    expect(main.count()).toBe("1");
  });

  it("is unknown until every open pop-out has reported", async () => {
    windows = { main: null, "term-1": "b" };
    const main = await openWindow("main", [page("a")]);
    expect(main.count()).toBe("null");
    await openWindow("term-1", [page("b")]);
    expect(main.count()).toBe("0");
  });

  it("learns what a pop-out reported before this window listened", async () => {
    windows = { main: null, "term-1": "b" };
    await openWindow("term-1", [page("b", waitingTab("t-9"))]);
    expect((await openWindow("main", [page("a")])).count()).toBe("1");
  });

  it("forgets a closed window", async () => {
    windows = { main: null, "term-1": "b" };
    const main = await openWindow("main", [page("a")]);
    await openWindow("term-1", [page("b", waitingTab("t-9"))]);
    expect(main.count()).toBe("1");
    windows = { main: null };
    await act(async () => dispatch("window-closed", { label: "term-1" }));
    await settle();
    expect(main.count()).toBe("0");
  });

  it("is unknown while the open windows are", async () => {
    invoke.mockImplementation(async () => {
      throw new Error("no answer");
    });
    expect((await openWindow("main", [page("a")])).count()).toBe("null");
  });

  describe("that do not answer", () => {
    beforeEach(() => void vi.useFakeTimers({ shouldAdvanceTime: true }));
    afterEach(() => void vi.useRealTimers());
    const wait = () => act(async () => vi.advanceTimersByTimeAsync(15_000));

    it("leaves out one that was never built, and takes it back when it reports", async () => {
      windows = { main: null, "term-1": "b" };
      const main = await openWindow("main", [page("a")]);
      expect(main.count()).toBe("null");
      await wait();
      expect(main.count()).toBe("0");
      await openWindow("term-1", [page("b", waitingTab("t-9"))]);
      expect(main.count()).toBe("1");
    });

    it("stays unknown while a terminal runs on the page of one that was never built", async () => {
      windows = { main: null, "term-1": "b" };
      terminals = [{ id: "t-9", pageId: "b", isAlive: true }];
      const main = await openWindow("main", [page("a")]);
      await wait();
      await settle();
      expect(main.count()).toBe("null");
      terminals = [
        { id: "t-9", pageId: "b", isAlive: false },
        { id: "t-1", pageId: "a", isAlive: true },
      ];
      await act(async () => {
        dispatch("terminal-exit", {});
        await vi.advanceTimersByTimeAsync(300);
      });
      expect(main.count()).toBe("0");
      terminals = [{ id: "t-8", pageId: "b", isAlive: true }];
      await act(async () => {
        dispatch("terminal-created", {});
        await vi.advanceTimersByTimeAsync(300);
      });
      expect(main.count()).toBe("null");
    });

    it("stays unknown for one that is open", async () => {
      windows = { main: null, "term-1": "b" };
      openWindows.current = ["main", "term-1"];
      const main = await openWindow("main", [page("a")]);
      await wait();
      expect(main.count()).toBe("null");
    });

    it("reads the open windows again after a failure", async () => {
      const answer = invoke.getMockImplementation()!;
      invoke.mockRejectedValue(new Error("no answer"));
      const main = await openWindow("main", [page("a")]);
      expect(main.count()).toBe("null");
      invoke.mockImplementation(answer);
      await wait();
      expect(main.count()).toBe("0");
    });
  });
});
