// @vitest-environment jsdom
/**
 * Navigation as each kind of window has it: the real `useAppNavigation` and
 * `AppShell`, which `App.tsx` mounts too, with the Tauri event bus mocked.
 */
import { act, useEffect } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

type Handler = (e: { payload: unknown }) => void;
const tauri = new Map<string, Set<Handler>>();
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn((event: string, handler: Handler) => {
    const set = tauri.get(event) ?? new Set<Handler>();
    tauri.set(event, set.add(handler));
    return Promise.resolve(() => set.delete(handler));
  }),
}));
vi.mock("@qontinui/ui-bridge", async (importOriginal) => ({
  ...(await importOriginal<object>()),
  useRouteAwareness: () => {},
}));
vi.mock("@/hooks", () => ({
  useApiReady: () => true,
  useRenderPerformance: () => ({ ProfilerWrapper: ({ children }: never) => children }),
}));

// The doctor badge polls the backend; it is not what these tests are about.
vi.mock("@/components/doctor", () => ({ DoctorHealthBadge: () => null }));

import { personClick, personKey } from "@/lib/__test-helpers__/person-event";
import { AdvisorySlot } from "@/components/terminal/AdvisoryStack";
import {
  requestTerminalFocus,
  useTerminalFocusRequest,
} from "@/components/terminal/terminalFocusRequest";
import { instanceStorage } from "@/lib/instance-storage";
import { readActiveTab, whenTabShown } from "../active-tab";
import { AppShell } from "../AppShell";
import { NavigationProvider, useNavigation } from "../NavigationContext";
import { ACTIVE_TAB_STORAGE_KEY } from "../tab-types";
import { useAppNavigation } from "../useAppNavigation";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
// jsdom has no layout: an element shows unless something around it is `hidden`.
HTMLElement.prototype.checkVisibility = function () {
  return this.isConnected && !this.closest(".hidden");
};

let nav: ReturnType<typeof useAppNavigation>;
let navigate: (page: string) => void;
let host: HTMLDivElement;
let root: Root;

/** Stands in for the terminal page: pane 1 is in its focused zone. */
function Panes({ loaded }: { loaded: boolean }) {
  useTerminalFocusRequest(loaded, () => document.getElementById("pane-1")?.focus());
  return (
    <>
      <textarea id="pane-1" />
      <textarea id="pane-2" />
    </>
  );
}

interface ShellState {
  covered?: boolean;
  /** The screen that replaces the whole app while the tier is unreadable. */
  replaced?: boolean;
  loaded?: boolean;
}

function Shell({ covered = false, replaced = false, loaded = true }: ShellState) {
  const appNavigation = useAppNavigation();
  const navigation = useNavigation();
  useEffect(() => {
    nav = appNavigation;
    navigate = navigation.navigate;
  });
  if (replaced) return <p>unavailable</p>;
  return (
    <AppShell
      navigation={appNavigation}
      covered={covered}
      status={{ pythonStatus: "running", executionActive: false }}
      banners={<p id="banner">banner</p>}
      advisories={
        <AdvisorySlot>
          <p id="advisory">advisory</p>
        </AdvisorySlot>
      }
      page={<input id="page-input" />}
      terminal={<Panes loaded={loaded} />}
    />
  );
}

const show = (state: ShellState = {}) =>
  act(async () =>
    root.render(
      <NavigationProvider>
        <Shell {...state} />
      </NavigationProvider>,
    ),
  );

async function openWindow(search: string, stored: string | null, state: ShellState = {}) {
  window.history.replaceState({}, "", `/index.html${search}`);
  if (stored !== null) instanceStorage.setItem(ACTIVE_TAB_STORAGE_KEY, stored);
  (window as unknown as Record<string, unknown>).__UI_BRIDGE__ = {};
  await show(state);
}

/** Press Ctrl+, on `target`; returns the event, to ask whether it was taken. */
function pressSettingsChord(target: EventTarget = document.body, init: KeyboardEventInit = {}) {
  let e!: KeyboardEvent;
  act(() => {
    e = personKey(target, ",", { ctrlKey: true, ...init });
  });
  return e;
}

const switchButton = (id: string) =>
  host.querySelector<HTMLButtonElement>(`[data-ui-bridge-id="nav:${id}"]`);
const stored = () => instanceStorage.getItem(ACTIVE_TAB_STORAGE_KEY);
const pane = (n: number) => document.getElementById(`pane-${n}`)!;

/** Every door an outside event can change the tab through. */
const EVENT_DOORS: Record<string, () => void> = {
  "ui-bridge-navigate": () =>
    window.dispatchEvent(
      new CustomEvent("ui-bridge-navigate", { detail: { page: "workflow-queue" } }),
    ),
  "ui-bridge-set-tab": () =>
    window.dispatchEvent(
      new CustomEvent("ui-bridge-set-tab", { detail: { tab: "workflow-queue" } }),
    ),
  "ui-bridge:activate-tab": () =>
    tauri
      .get("ui-bridge:activate-tab")!
      .forEach((h) => h({ payload: { tab_id: "workflow-queue" } })),
  "test-navigation": () =>
    tauri.get("test-navigation")!.forEach((h) => h({ payload: { page: "workflow-queue" } })),
  "navigate-to-error-monitor": () =>
    window.dispatchEvent(new CustomEvent("navigate-to-error-monitor", { detail: {} })),
  "navigate-to-active": () => window.dispatchEvent(new CustomEvent("navigate-to-active")),
  navigateHandler: () =>
    (
      window as unknown as { __UI_BRIDGE__: { navigateHandler: (u: string) => void } }
    ).__UI_BRIDGE__.navigateHandler("/workflow-queue"),
  "tutorial navigate": () => navigate("workflow-queue"),
  setActiveTab: () => nav.setActiveTab("workflow-queue"),
};

beforeEach(() => {
  tauri.clear();
  localStorage.clear();
  vi.spyOn(console, "warn").mockImplementation(() => {});
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});

afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
  vi.restoreAllMocks();
});

describe("a window bound to one terminal page", () => {
  const PINNED = "?view=terminal&window=w1&page=page-7";

  it("shows the Terminal, no switch, and stores no tab", async () => {
    await openWindow(PINNED, "workflow-queue");
    expect(nav.activeTab).toBe("terminal");
    expect(switchButton("terminal")).toBeNull();
    expect(switchButton("settings")).toBeNull();
    expect(stored()).toBe("workflow-queue");
    // What this window shows, not what the main window stored.
    expect(readActiveTab()).toBe("terminal");
  });

  it.each(Object.keys(EVENT_DOORS))("ignores a tab change by %s", async (door) => {
    await openWindow(PINNED, "specs");
    act(EVENT_DOORS[door]);
    expect(nav.activeTab).toBe("terminal");
    expect(stored()).toBe("specs");
  });

  it("says that it did not navigate", async () => {
    await openWindow(PINNED, null);
    const { navigateHandler } = (
      window as unknown as { __UI_BRIDGE__: { navigateHandler: (u: string) => boolean } }
    ).__UI_BRIDGE__;
    expect(navigateHandler("/workflow-queue")).toBe(false);
    expect(navigateHandler("/no-such-page")).toBe(false);
  });

  it("leaves Ctrl+, alone", async () => {
    await openWindow(PINNED, null);
    expect(pressSettingsChord().defaultPrevented).toBe(false);
    expect(nav.activeTab).toBe("terminal");
    expect(stored()).toBeNull();
  });
});

describe("a window bound to no page", () => {
  it("says whether it navigated", async () => {
    await openWindow("", "terminal");
    const { navigateHandler } = (
      window as unknown as { __UI_BRIDGE__: { navigateHandler: (u: string) => boolean } }
    ).__UI_BRIDGE__;
    let results: boolean[] = [];
    act(() => {
      results = [navigateHandler("/no-such-page"), navigateHandler("/workflow-queue")];
    });
    expect(results).toEqual([false, true]);
  });

  it.each(Object.keys(EVENT_DOORS))("changes its tab by %s", async (door) => {
    await openWindow("", "terminal");
    act(EVENT_DOORS[door]);
    expect(nav.activeTab).not.toBe("terminal");
    expect(stored()).toBe(nav.activeTab);
  });

  it.each(["projects", "productivity", "productivity-knowledge", "help"])(
    "opens the Terminal for a link to the removed page `%s`",
    async (gone) => {
      const doors: Record<string, () => void> = {
        "ui-bridge-navigate": () =>
          window.dispatchEvent(new CustomEvent("ui-bridge-navigate", { detail: { page: gone } })),
        "ui-bridge-set-tab": () =>
          window.dispatchEvent(new CustomEvent("ui-bridge-set-tab", { detail: { tab: gone } })),
        "ui-bridge:activate-tab": () =>
          tauri.get("ui-bridge:activate-tab")!.forEach((h) => h({ payload: { tab_id: gone } })),
        "test-navigation": () =>
          tauri.get("test-navigation")!.forEach((h) => h({ payload: { page: gone } })),
        navigate: () => navigate(gone),
      };
      await openWindow("", "workflow-queue");
      for (const [door, open] of Object.entries(doors)) {
        act(() => nav.setActiveTab("workflow-queue"));
        act(open);
        expect(nav.activeTab, door).toBe("terminal");
        expect(stored(), door).toBe("terminal");
      }
    },
  );

  it("shows the switch in a pop-out opened without a page", async () => {
    await openWindow("?view=terminal&window=w2", "workflow-queue");
    expect(nav.activeTab).toBe("terminal");
    act(() => personClick(switchButton("settings")!));
    expect(nav.activeTab).toBe("settings");
    act(() => personClick(switchButton("terminal")!));
    expect(nav.activeTab).toBe("terminal");
  });
});

describe("Ctrl+,", () => {
  it("opens Settings and returns to the page it was opened from", async () => {
    await openWindow("", "workflow-queue");
    expect(pressSettingsChord().defaultPrevented).toBe(true);
    expect(nav.activeTab).toBe("settings");
    // Walking through the panels does not lose the way back.
    act(() => nav.setActiveTab("settings-ai"));
    pressSettingsChord(document.body, { ctrlKey: false, metaKey: true });
    expect(nav.activeTab).toBe("workflow-queue");
  });

  it("returns to the Terminal when the window opened on Settings", async () => {
    await openWindow("", "settings-general");
    expect(nav.activeTab).toBe("settings-general");
    pressSettingsChord();
    expect(nav.activeTab).toBe("terminal");
  });

  it("works while a terminal has the focus, which never sees the key", async () => {
    await openWindow("", "terminal");
    const seen = vi.fn();
    pane(1).addEventListener("keydown", seen);
    pane(1).focus();
    pressSettingsChord(pane(1));
    expect(nav.activeTab).toBe("settings");
    expect(seen).not.toHaveBeenCalled();
  });

  it("acts once for a held key, and not with Shift", async () => {
    await openWindow("", "terminal");
    pressSettingsChord();
    expect(pressSettingsChord(document.body, { repeat: true }).defaultPrevented).toBe(true);
    expect(nav.activeTab).toBe("settings");
    pressSettingsChord(document.body, { shiftKey: true });
    expect(nav.activeTab).toBe("settings");
  });

  it("does nothing behind a full-screen gate", async () => {
    await openWindow("", "terminal", { covered: true });
    pressSettingsChord();
    expect(nav.activeTab).toBe("terminal");
  });
});

describe("coming back to the Terminal", () => {
  it("gives the keyboard back to the terminal that had it, by key and by button", async () => {
    await openWindow("", "terminal");
    pane(1).focus();
    pane(2).focus();
    pressSettingsChord(pane(2));
    expect(document.activeElement).not.toBe(pane(2));
    pressSettingsChord();
    expect(document.activeElement).toBe(pane(2));

    act(() => {
      switchButton("settings")!.focus();
      personClick(switchButton("settings")!);
    });
    act(() => {
      switchButton("terminal")!.focus();
      personClick(switchButton("terminal")!);
    });
    expect(document.activeElement).toBe(pane(2));
  });

  it.each([
    ["no terminal had it", () => {}],
    ["its pane is gone", () => pane(2).remove()],
    ["its pane is hidden", () => pane(2).classList.add("hidden")],
  ])("gives it to the focused zone when %s", async (_case, lose) => {
    await openWindow("", "terminal");
    if (_case !== "no terminal had it") pane(2).focus();
    pressSettingsChord();
    lose();
    pressSettingsChord();
    expect(document.activeElement).toBe(pane(1));
  });

  it.each(["setActiveTab", "activate-tab event", "script click", "script key"])(
    "leaves the keyboard alone when no operator switched (%s)",
    async (door) => {
      await openWindow("", "terminal");
      pane(2).focus();
      pressSettingsChord();
      if (door === "setActiveTab") act(() => nav.setActiveTab("terminal"));
      else if (door === "script click") act(() => switchButton("terminal")!.click());
      else if (door === "script key")
        act(
          () =>
            void document.body.dispatchEvent(
              new KeyboardEvent("keydown", { key: ",", ctrlKey: true, bubbles: true }),
            ),
        );
      else
        act(() =>
          tauri
            .get("ui-bridge:activate-tab")!
            .forEach((h) => h({ payload: { tab_id: "terminal" } })),
        );
      expect(nav.activeTab).toBe("terminal");
      expect(document.activeElement).toBe(document.body);
    },
  );

  it("still does after the whole app was replaced and came back", async () => {
    await openWindow("", "terminal");
    await show({ replaced: true });
    await show();
    pane(2).focus();
    pressSettingsChord();
    expect(document.activeElement).not.toBe(pane(2));
    pressSettingsChord();
    expect(document.activeElement).toBe(pane(2));
  });
});

describe("a request for the terminal's keyboard", () => {
  it("waits for the page to load", async () => {
    await openWindow("", "terminal", { loaded: false });
    act(() => requestTerminalFocus());
    expect(document.activeElement).toBe(document.body);
    await show({ loaded: true });
    expect(document.activeElement).toBe(pane(1));
  });

  it("is dropped when the operator went elsewhere before the page loaded", async () => {
    await openWindow("", "terminal", { loaded: false });
    act(() => requestTerminalFocus());
    const input = document.getElementById("page-input")!;
    input.focus();
    await show({ loaded: true });
    expect(document.activeElement).toBe(input);

    await show({ loaded: false });
    input.blur();
    act(() => requestTerminalFocus());
    act(() => nav.setActiveTab("workflow-queue"));
    await show({ loaded: true });
    act(() => nav.setActiveTab("terminal"));
    expect(document.activeElement).toBe(document.body);
  });
});

describe("the shell around the page", () => {
  it("puts banners in the flow between the status bar and the page, advisories in the page", async () => {
    await openWindow("", "terminal");
    const main = host.querySelector("main")!;
    const stack = document.getElementById("banner")!.parentElement!;
    expect(stack.dataset.uiBridgeId).toBe("app.banner-stack");
    expect(stack.className).not.toMatch(/fixed|absolute/);
    const follows = (a: Element, b: Element) =>
      (a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING) !== 0;
    // Many banners scroll; they do not take the terminal's height.
    expect(stack.className).toMatch(/max-h-.*overflow-y-auto/);
    expect(follows(switchButton("terminal")!, stack)).toBe(true);
    expect(follows(stack, main)).toBe(true);
    const advisories = document.getElementById("advisory")!.closest("[data-ui-bridge-id]")!;
    expect(advisories.getAttribute("data-ui-bridge-id")).toBe("terminal.advisory-stack");
    expect(main.contains(advisories)).toBe(true);
    // Anchored to the page, so that a banner above pushes it down too.
    expect(advisories.className).toMatch(/(^| )absolute /);
  });

  it("says when a tab is on screen", async () => {
    await openWindow("", "terminal");
    expect(await whenTabShown("terminal", 0)).toBe(true);
    expect(await whenTabShown("workflow-queue", 0)).toBe(false);
    act(() => nav.setActiveTab("workflow-queue"));
    expect(await whenTabShown("workflow-queue", 0)).toBe(true);
  });
});
