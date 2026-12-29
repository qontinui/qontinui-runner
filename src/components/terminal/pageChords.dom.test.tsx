// @vitest-environment jsdom
/**
 * A page chord pressed inside a focused terminal reaches the page and writes
 * nothing to the PTY; the shell's own keys still reach the shell.
 *
 * A real `@xterm/xterm` terminal and the real page listeners. The terminal's key
 * handler here is the one clause of `TerminalInstance`'s that hands chords over
 * (that component cannot load under jsdom); the last test pins that it is there.
 */

import { readFileSync } from "node:fs";
import { resolve } from "node:path";

import { Terminal } from "@xterm/xterm";
import { act, useRef } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@/lib/surfaceVisible", () => ({ isSurfaceVisible: () => true }));
const runRegistryAction = vi.hoisted(() => vi.fn());
vi.mock("./commands", () => ({ runRegistryAction }));

import { PAGE_CHORDS, matchesPageChord } from "@/lib/globalChords";

import { sessionSearchPaletteStore, useSessionSearchHotkey } from "./sessionSearchPaletteStore";
import { TERMINAL_INPUT_ROOT_ATTR, isTextEditingTarget } from "./textEditingTarget";
import { useKeyboardShortcuts } from "./useKeyboardShortcuts";

type Params = Parameters<typeof useKeyboardShortcuts>[0];

let root: Root;
let host: HTMLElement;
let term: Terminal;
/** Every byte the terminal would have sent to its PTY. */
let pty: string[];
/** Every page action a press reached. */
let actions: string[];
let zones: number;

function pageParams(): Params {
  const act =
    (name: string) =>
    (...args: unknown[]) => {
      actions.push(
        [name, ...args.filter((a) => typeof a !== "function" && typeof a !== "object")].join(" "),
      );
    };
  return {
    activeId: "t1",
    tabs: [{ id: "t1" }, { id: "t2" }],
    dispatch: (a) => actions.push(a.type),
    swapSource: null,
    selectedZones: new Set(),
    createAndAssignTerminal: async () => {
      actions.push("createTerminal");
      return null;
    },
    closeTerminal: act("closeTerminal"),
    setActiveId: act("setActiveId"),
    zoneLayout: {
      isMultiZone: zones > 1,
      focusedZone: 0,
      layoutId: "quad",
      maximizedZone: null,
      assignments: {},
      layout: { zones: Array.from({ length: zones }) },
      setFocusedZone: act("setFocusedZone"),
      focusPrevZone: act("focusPrevZone"),
      focusNextZone: act("focusNextZone"),
      focusNextNeedsInput: () => {
        actions.push("focusNextNeedsInput");
        return true;
      },
      toggleMaximize: act("toggleMaximize"),
      setMaximizedZone: act("setMaximizedZone"),
      setLayoutId: act("setLayoutId"),
      assignTabToZone: act("assignTabToZone"),
      workMode: "grid",
      enterTmuxMode: act("enterTmuxMode"),
      exitTmuxMode: act("exitTmuxMode"),
      shownTabId: null,
      requestReveal: act("requestReveal"),
      gridView: { layoutId: "quad" },
      cosmeticZoneFor: (z) => z,
    },
    sessionStates: {},
    handleRestartInZone: act("restart"),
    labelsAndTags: {
      allTags: ["x"],
      togglePin: act("togglePin"),
      setActiveTagFilters: act("setActiveTagFilters"),
    },
    focusHistory: { goBack: act("goBack"), goForward: act("goForward") },
    transitionEffects: {
      toggleAutoFocus: act("toggleAutoFocus"),
      toggleSound: act("toggleSound"),
      setUnseenNeedsInput: act("setUnseenNeedsInput"),
    },
    incrementMetric: act("incrementMetric"),
    addHistoryEvent: act("addHistoryEvent"),
    terminalRefs: new Map(),
    workflowGen: {
      rightPanelMode: null,
      showSidebar: false,
      setShowSidebar: act("setShowSidebar"),
      setRightPanelMode: act("setRightPanelMode"),
      setSelectedTranscriptSessionId: act("setSelectedTranscriptSessionId"),
    },
    sessionManager: {
      noOutputCount: 0,
      needsInputCount: 0,
      sessions: [],
      openSession: act("openSession"),
      get allSessions() {
        actions.push("walkGroup");
        return [];
      },
      groupPlaceOf: () => null,
      reopenLastClosed: async () => {
        actions.push("reopenLastClosed");
        return null;
      },
    },
    surfaceRef: { current: null },
  };
}

function Page() {
  useKeyboardShortcuts(pageParams());
  useSessionSearchHotkey(useRef(null));
  return null;
}

/** Mount the page with `n` zones and a terminal whose handler knows about them. */
async function mount(n: number) {
  zones = n;
  await act(async () => root.render(<Page />));
  term.attachCustomKeyEventHandler(
    (e) => !(e.type === "keydown" && matchesPageChord(e, { focusableZoneCount: n > 1 ? n : 0 })),
  );
}

/** Key codes xterm reads beside `key`. */
const CODES: Record<string, number> = {
  Tab: 9,
  Enter: 13,
  Escape: 27,
  Backspace: 8,
  ArrowLeft: 37,
  ArrowRight: 39,
  ArrowDown: 40,
  " ": 32,
  "/": 191,
  "?": 191,
};

function press(target: EventTarget, init: KeyboardEventInit & { key: string }): KeyboardEvent {
  const keyCode = CODES[init.key] ?? init.key.toUpperCase().charCodeAt(0);
  const e = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...init });
  Object.defineProperty(e, "keyCode", { value: keyCode });
  target.dispatchEvent(e);
  return e;
}

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  window.matchMedia ??= ((query: string) => ({
    matches: false,
    media: query,
    addListener: () => {},
    removeListener: () => {},
    addEventListener: () => {},
    removeEventListener: () => {},
  })) as unknown as typeof window.matchMedia;
  pty = [];
  actions = [];
  runRegistryAction.mockImplementation((id: string) => actions.push(id));
  const reactHost = document.createElement("div");
  host = document.createElement("div");
  host.setAttribute(TERMINAL_INPUT_ROOT_ATTR, "");
  document.body.append(reactHost, host);
  root = createRoot(reactHost);
  term = new Terminal();
  term.open(host);
  term.onData((d) => pty.push(d));
});

afterEach(async () => {
  await act(async () => root.unmount());
  term.dispose();
  document.body.replaceChildren();
});

describe("a chord pressed inside a focused terminal", () => {
  it.each(Object.entries(PAGE_CHORDS))(
    "%s reaches the page and not the PTY",
    async (name, chord) => {
      await mount(4);
      const unmountPalette = sessionSearchPaletteStore.mount();
      const e = press(term.textarea!, { key: chord.key, ctrlKey: true, shiftKey: chord.shift });
      await act(async () => {});
      expect(pty).toEqual([]);
      expect(e.defaultPrevented).toBe(true);
      if (name === "sessionSearch") expect(sessionSearchPaletteStore.isOpen()).toBe(true);
      // No session here is silent, so there is none for this chord to open.
      else if (name !== "nextNoOutput") expect(actions).not.toEqual([]);
      unmountPalette();
    },
  );

  it.each(["approveAll", "reopenClosed", "newTerminal", "closeTerminal", "restartZone"] as const)(
    "holding %s down acts once and never falls back to the PTY",
    async (name) => {
      await mount(4);
      const init = { key: PAGE_CHORDS[name].key, ctrlKey: true, shiftKey: true };
      press(term.textarea!, init);
      await act(async () => {});
      const once = [...actions];
      expect(once).not.toEqual([]);
      const e = press(term.textarea!, { ...init, repeat: true });
      await act(async () => {});
      expect(e.defaultPrevented).toBe(true);
      expect([pty, actions]).toEqual([[], once]);
    },
  );

  // `key` is the bare digit only on layouts whose Shift+digit reports one.
  it.each([1, 2, 3, 4, 5, 6, 7, 8])("Ctrl+Shift+%i sets a layout", async (d) => {
    await mount(1);
    press(term.textarea!, { key: String(d), ctrlKey: true, shiftKey: true });
    expect(pty).toEqual([]);
    expect(actions).toHaveLength(1);
  });

  it("Ctrl+Alt+Shift+W is the shell's: no page chord names Alt", async () => {
    await mount(4);
    press(term.textarea!, { key: "W", ctrlKey: true, shiftKey: true, altKey: true });
    expect([pty, actions]).toEqual([["\x1b\x17"], []]);
  });

  it("holding Ctrl+Shift+Space toggles the search palette once", async () => {
    await mount(4);
    const unmountPalette = sessionSearchPaletteStore.mount();
    const init = { key: PAGE_CHORDS.sessionSearch.key, ctrlKey: true, shiftKey: true };
    press(term.textarea!, init);
    press(term.textarea!, { ...init, repeat: true });
    expect([pty, sessionSearchPaletteStore.isOpen()]).toEqual([[], true]);
    unmountPalette();
  });

  it("Ctrl+<digit> focuses a zone the page has, and is the shell's otherwise", async () => {
    await mount(4);
    press(term.textarea!, { key: "4", ctrlKey: true });
    expect([pty, actions]).toEqual([[], ["setFocusedZone 3"]]);
    press(term.textarea!, { key: "5", ctrlKey: true });
    expect([pty, actions]).toEqual([["\x1d"], ["setFocusedZone 3"]]);
  });

  it("Ctrl+4 on a single-zone page sends FS (SIGQUIT)", async () => {
    await mount(1);
    press(term.textarea!, { key: "4", ctrlKey: true });
    expect([pty, actions]).toEqual([["\x1c"], []]);
  });

  it.each([
    ["Ctrl+K", { key: "k", ctrlKey: true }, "\x0b"],
    ["Ctrl+R", { key: "r", ctrlKey: true }, "\x12"],
    ["Ctrl+C", { key: "c", ctrlKey: true }, "\x03"],
    ["Escape", { key: "Escape" }, "\x1b"],
  ])("%s still reaches the PTY", async (_label, init, bytes) => {
    await mount(4);
    press(term.textarea!, init);
    expect(pty).toEqual([bytes]);
    expect(actions).toEqual([]);
  });
});

describe("text-editing chords inside a text field", () => {
  const EDITING = ["focusBack", "focusForward", "nextInGroup", "reopenClosed"] as const;

  function field(tag: string, attrs: Record<string, string> = {}): HTMLElement {
    const el = document.createElement(tag);
    for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, v);
    document.body.append(el);
    return el;
  }

  it.each(EDITING)("%s is left to the field", async (name) => {
    await mount(4);
    const { key } = PAGE_CHORDS[name];
    const e = press(field("input"), { key, ctrlKey: true, shiftKey: true });
    expect(e.defaultPrevented).toBe(false);
    expect(actions).toEqual([]);
  });

  it("every other chord still fires from a field", async () => {
    await mount(4);
    press(field("input"), { key: "T", ctrlKey: true, shiftKey: true });
    expect(actions).toEqual(["createTerminal"]);
  });

  it("tells a text field from a terminal and from other controls", () => {
    expect(isTextEditingTarget(field("input"))).toBe(true);
    expect(isTextEditingTarget(field("input", { type: "search" }))).toBe(true);
    expect(isTextEditingTarget(field("textarea"))).toBe(true);
    const editable = field("div", { contenteditable: "true" });
    expect(isTextEditingTarget(editable.appendChild(document.createElement("b")))).toBe(true);

    expect(isTextEditingTarget(field("div", { contenteditable: "false" }))).toBe(false);
    expect(isTextEditingTarget(field("input", { type: "checkbox" }))).toBe(false);
    expect(isTextEditingTarget(field("button"))).toBe(false);
    expect(isTextEditingTarget(document.body)).toBe(false);
    expect(isTextEditingTarget(window)).toBe(false);
    expect(isTextEditingTarget(null)).toBe(false);

    expect(isTextEditingTarget(term.textarea!)).toBe(false);
    // ghostty-web makes the container itself contenteditable.
    expect(
      isTextEditingTarget(
        field("div", { contenteditable: "true", [TERMINAL_INPUT_ROOT_ATTR]: "" }),
      ),
    ).toBe(false);
  });
});

describe("TerminalInstance", () => {
  const source = readFileSync(resolve(__dirname, "TerminalInstance.tsx"), "utf8");

  it("hands page chords over without cancelling them, and marks its input root", () => {
    expect(source).toMatch(
      /event\.type === "keydown" &&\s+matchesPageChord\(event, \{ focusableZoneCount: focusableZoneCountRef\.current \}\)\s+\) \{\s+return false;/,
    );
    expect(source).toMatch(
      /ref=\{containerRef\}\s+\{\.\.\.\{ \[TERMINAL_INPUT_ROOT_ATTR\]: "" \}\}/,
    );
  });
});
