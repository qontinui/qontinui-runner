// @vitest-environment jsdom
/**
 * Navigation as each kind of window has it: the real `useAppNavigation`,
 * `useSettingsChord`, `useFocusReturn` and `NavigationSwitch`, wired as
 * `App.tsx` wires them, with the Tauri event bus mocked.
 */
import { act, useEffect, useRef } from "react";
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

import { NavigationSwitch } from "@/components/navigation";
import { instanceStorage } from "@/lib/instance-storage";
import { readActiveTab } from "../active-tab";
import { NavigationProvider, useNavigation } from "../NavigationContext";
import { ACTIVE_TAB_STORAGE_KEY } from "../tab-types";
import { useAppNavigation } from "../useAppNavigation";
import { useFocusReturn } from "../useFocusReturn";
import { useSettingsChord } from "../useSettingsChord";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let nav: ReturnType<typeof useAppNavigation>;
let navigate: (page: string) => void;
let host: HTMLDivElement;
let root: Root;

function Shell({ chordEnabled = true }: { chordEnabled?: boolean }) {
  const appNavigation = useAppNavigation();
  const navigation = useNavigation();
  useEffect(() => {
    nav = appNavigation;
    navigate = navigation.navigate;
  });
  const { activeTab, setActiveTab, isPagePinned } = appNavigation;
  useSettingsChord({ activeTab, setActiveTab, enabled: chordEnabled && !isPagePinned });
  const terminal = useRef<HTMLDivElement>(null);
  useFocusReturn(terminal, activeTab === "terminal");
  return (
    <>
      {!isPagePinned && (
        <NavigationSwitch activeTab={activeTab} onTabChange={setActiveTab} needsOperatorCount={0} />
      )}
      <div ref={terminal} className={activeTab === "terminal" ? "" : "hidden"}>
        <textarea id="pane-1" />
        <textarea id="pane-2" />
      </div>
    </>
  );
}

async function openWindow(search: string, stored: string | null, chordEnabled = true) {
  window.history.replaceState({}, "", `/index.html${search}`);
  if (stored !== null) instanceStorage.setItem(ACTIVE_TAB_STORAGE_KEY, stored);
  (window as unknown as Record<string, unknown>).__UI_BRIDGE__ = {};
  await act(async () =>
    root.render(
      <NavigationProvider>
        <Shell chordEnabled={chordEnabled} />
      </NavigationProvider>,
    ),
  );
}

/** Press Ctrl+, on `target`; returns the event, to ask whether it was taken. */
function pressSettingsChord(target: EventTarget = document.body, init: KeyboardEventInit = {}) {
  const e = new KeyboardEvent("keydown", {
    key: ",",
    ctrlKey: true,
    bubbles: true,
    cancelable: true,
    ...init,
  });
  act(() => void target.dispatchEvent(e));
  return e;
}

const switchButton = (id: string) =>
  host.querySelector<HTMLButtonElement>(`[data-ui-bridge-id="nav:${id}"]`);
const stored = () => instanceStorage.getItem(ACTIVE_TAB_STORAGE_KEY);
const pane = (n: number) => document.getElementById(`pane-${n}`)!;

/** Every door an outside event can change the tab through. */
const EVENT_DOORS: Record<string, () => void> = {
  "ui-bridge-navigate": () =>
    window.dispatchEvent(new CustomEvent("ui-bridge-navigate", { detail: { page: "help" } })),
  "ui-bridge-set-tab": () =>
    window.dispatchEvent(new CustomEvent("ui-bridge-set-tab", { detail: { tab: "help" } })),
  "ui-bridge:activate-tab": () =>
    tauri.get("ui-bridge:activate-tab")!.forEach((h) => h({ payload: { tab_id: "help" } })),
  "test-navigation": () =>
    tauri.get("test-navigation")!.forEach((h) => h({ payload: { page: "help" } })),
  "navigate-to-error-monitor": () =>
    window.dispatchEvent(new CustomEvent("navigate-to-error-monitor", { detail: {} })),
  "navigate-to-active": () => window.dispatchEvent(new CustomEvent("navigate-to-active")),
  navigateHandler: () =>
    (
      window as unknown as { __UI_BRIDGE__: { navigateHandler: (u: string) => void } }
    ).__UI_BRIDGE__.navigateHandler("/help"),
  "tutorial navigate": () => navigate("help"),
  setActiveTab: () => nav.setActiveTab("help"),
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
    await openWindow(PINNED, "help");
    expect(nav.activeTab).toBe("terminal");
    expect(switchButton("terminal")).toBeNull();
    expect(switchButton("settings")).toBeNull();
    expect(stored()).toBe("help");
    // What this window shows, not what the main window stored.
    expect(readActiveTab()).toBe("terminal");
  });

  it.each(Object.keys(EVENT_DOORS))("ignores a tab change by %s", async (door) => {
    await openWindow(PINNED, "specs");
    act(EVENT_DOORS[door]);
    expect(nav.activeTab).toBe("terminal");
    expect(stored()).toBe("specs");
  });

  it("leaves Ctrl+, alone", async () => {
    await openWindow(PINNED, null);
    expect(pressSettingsChord().defaultPrevented).toBe(false);
    expect(nav.activeTab).toBe("terminal");
    expect(stored()).toBeNull();
  });
});

describe("a window bound to no page", () => {
  it.each(Object.keys(EVENT_DOORS))("changes its tab by %s", async (door) => {
    await openWindow("", "terminal");
    act(EVENT_DOORS[door]);
    expect(nav.activeTab).not.toBe("terminal");
    expect(stored()).toBe(nav.activeTab);
  });

  it("shows the switch in a pop-out opened without a page", async () => {
    await openWindow("?view=terminal&window=w2", "help");
    expect(nav.activeTab).toBe("terminal");
    act(() => switchButton("settings")!.click());
    expect(nav.activeTab).toBe("settings");
    act(() => switchButton("terminal")!.click());
    expect(nav.activeTab).toBe("terminal");
  });
});

describe("Ctrl+,", () => {
  it("opens Settings and returns to the page it was opened from", async () => {
    await openWindow("", "help");
    expect(pressSettingsChord().defaultPrevented).toBe(true);
    expect(nav.activeTab).toBe("settings");
    // Walking through the panels does not lose the way back.
    act(() => nav.setActiveTab("settings-ai"));
    pressSettingsChord(document.body, { ctrlKey: false, metaKey: true });
    expect(nav.activeTab).toBe("help");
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
    await openWindow("", "terminal", false);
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
      switchButton("settings")!.click();
    });
    act(() => {
      switchButton("terminal")!.focus();
      switchButton("terminal")!.click();
    });
    expect(document.activeElement).toBe(pane(2));
  });

  it("takes focus from nowhere when no terminal had it, or its pane is gone", async () => {
    await openWindow("", "terminal");
    pressSettingsChord();
    pressSettingsChord();
    expect(document.activeElement).toBe(document.body);
    pane(1).focus();
    pressSettingsChord();
    pane(1).remove();
    pressSettingsChord();
    expect(document.activeElement).toBe(document.body);
  });
});
