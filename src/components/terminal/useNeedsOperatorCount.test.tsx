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
import { dispatch, resetBus, windowLabel } from "@/lib/__test-helpers__/tauri-window-bus";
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
      sessionManager: { needsInputIds: [], needsInputKnown: true },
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
  sessionManager: { needsInputIds: ids, needsInputKnown: true },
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
    const unread = { needsInputIds: [], needsInputKnown: false };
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

describe("over the windows", () => {
  it("adds what a pop-out shows, and a session both see counts once", async () => {
    windows = { main: null, "term-1": "b" };
    const main = await openWindow("main", [page("a", claudeWaiting("s-1"))]);
    const popOut = await openWindow("term-1", [
      page("b", { ...claudeWaiting("s-1"), ...waitingTab("t-9") }),
    ]);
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
});
