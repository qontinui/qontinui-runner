// @vitest-environment jsdom
/** Which terminal a person is at, and when the runner hears of it. */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  SAY_AGAIN_MS,
  inFrontReporter,
  terminalViewAttrs,
  terminalWithKeyboard,
  watchForAPerson,
} from "./terminalInFront";

/** A window whose events the test makes itself: no script can make a trusted one. */
function fakeWindow() {
  const listeners = new Map<string, Set<(event: Event) => void>>();
  return {
    target: {
      addEventListener: (type: string, listener: unknown) => {
        const set = listeners.get(type) ?? new Set();
        listeners.set(type, set.add(listener as (event: Event) => void));
      },
      removeEventListener: (type: string, listener: unknown) => {
        listeners.get(type)?.delete(listener as (event: Event) => void);
      },
    } as unknown as Window,
    fire: (type: string, isTrusted = true) => {
      for (const listener of listeners.get(type) ?? []) listener({ type, isTrusted } as Event);
      vi.advanceTimersByTime(0);
    },
    listening: () => [...listeners.values()].reduce((n, set) => n + set.size, 0),
  };
}

/** A terminal view with its keyboard field, as the panes have it. */
function pane(terminalId: string): HTMLElement {
  const view = document.createElement("div");
  for (const [name, value] of Object.entries(terminalViewAttrs(terminalId))) {
    view.setAttribute(name, value);
  }
  const keyboard = document.createElement("textarea");
  view.append(keyboard);
  document.body.append(view);
  return keyboard;
}

let now = 0;
let sent: string[] = [];
let win: ReturnType<typeof fakeWindow>;
let stop: () => void;

beforeEach(() => {
  vi.useFakeTimers();
  vi.spyOn(document, "hasFocus").mockReturnValue(true);
  now = 1_000;
  sent = [];
  win = fakeWindow();
  stop = watchForAPerson(
    win.target,
    inFrontReporter({
      now: () => now,
      inFront: terminalWithKeyboard,
      send: (terminalId) => sent.push(terminalId),
    }),
  );
});
afterEach(() => {
  stop();
  document.body.replaceChildren();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("which terminal has the keyboard while this window is in front", () => {
  it("reports it on a key press or a pointer movement, and again only half a minute later", () => {
    pane("a").focus();
    win.fire("keydown");
    win.fire("pointermove");
    now += SAY_AGAIN_MS - 1;
    win.fire("keydown");
    expect(sent).toEqual(["a"]);
    now += 1;
    win.fire("wheel");
    expect(sent).toEqual(["a", "a"]);
  });

  it("reports at once when another terminal gets the keyboard", () => {
    const a = pane("a");
    const b = pane("b");
    a.focus();
    win.fire("keydown");
    b.focus();
    win.fire("pointerdown");
    a.focus();
    win.fire("pointerdown");
    expect(sent).toEqual(["a", "b", "a"]);
  });

  it("sees the terminal that the click itself gave the keyboard to", () => {
    pane("a").focus();
    const b = pane("b");
    win.target.addEventListener("pointerdown", () => b.focus());
    win.fire("pointerdown");
    expect(sent).toEqual(["b"]);
  });

  it("says nothing while nobody does anything, however long that lasts", () => {
    pane("a").focus();
    win.fire("keydown");
    now += 60 * 60_000;
    vi.advanceTimersByTime(60 * 60_000);
    expect(sent).toEqual(["a"]);
  });

  it("says nothing while the window is in the background", () => {
    pane("a").focus();
    vi.mocked(document.hasFocus).mockReturnValue(false);
    win.fire("pointermove");
    win.fire("keydown");
    expect(sent).toEqual([]);
  });

  it("says nothing while no terminal has the keyboard", () => {
    pane("a");
    const search = document.createElement("input");
    document.body.append(search);
    search.focus();
    win.fire("keydown");
    expect(sent).toEqual([]);
  });

  it("does not take a script's click for a person", () => {
    pane("a").focus();
    win.fire("pointerdown", false);
    win.fire("keydown", false);
    expect(sent).toEqual([]);
  });

  it("stops with the window", () => {
    pane("a").focus();
    stop();
    expect(win.listening()).toBe(0);
    win.fire("keydown");
    expect(sent).toEqual([]);
  });
});
