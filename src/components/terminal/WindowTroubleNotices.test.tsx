// @vitest-environment jsdom
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const tauri = vi.hoisted(() => ({
  heard: new Map<string, (event: { payload: unknown }) => void>(),
  asked: vi.fn(),
  invoke: vi.fn(async (_command: string, _args?: unknown) => {}),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: tauri.invoke }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: async (event: string, hear: (event: { payload: unknown }) => void) => {
    await null; // The runner has to answer first.
    tauri.heard.set(event, hear);
    return () => tauri.heard.delete(event);
  },
  emit: async (event: string) => tauri.asked(event, [...tauri.heard.keys()]),
}));

import {
  ASK_EVENT,
  FROZE_EVENT,
  HELD_UP_EVENT,
  WindowTroubleNotices,
  type Froze,
  type HeldUp,
} from "./WindowTroubleNotices";

let container: HTMLDivElement;
let root: Root;

const text = () => container.textContent;
const send = (event: string, payload: unknown) => act(() => tauri.heard.get(event)!({ payload }));
const held = (typing: boolean, runningMs: number | null) =>
  send(HELD_UP_EVENT, {
    typing,
    by: runningMs === null ? null : { command: "git_status", runningMs },
  } satisfies HeldUp);
const froze = (hour: number, minute: number, secs: number) =>
  send(FROZE_EVENT, {
    atMs: new Date(2026, 11, 29, hour, minute).getTime(),
    secs,
    details: `froze ${hour}:${minute}`,
  } satisfies Froze);
const button = (name: string) =>
  [...container.querySelectorAll("button")].find(
    (b) => b.textContent === name || b.getAttribute("aria-label") === name,
  )!;

beforeEach(async () => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  vi.useFakeTimers({ now: new Date(2026, 11, 29, 14, 32) });
  vi.spyOn(Date.prototype, "toLocaleTimeString").mockImplementation(function (
    this: Date,
    _locales?: unknown,
    options?: Intl.DateTimeFormatOptions,
  ) {
    const day = ["Sun ", "Mon ", "Tue ", "Wed ", "Thu ", "Fri ", "Sat "][this.getDay()];
    const time = `${this.getHours()}:${String(this.getMinutes()).padStart(2, "0")}`;
    return options?.weekday ? day + time : time;
  });
  tauri.invoke.mockClear();
  tauri.asked.mockClear();
  container = document.createElement("div");
  root = createRoot(container);
  await act(async () => root.render(createElement(WindowTroubleNotices)));
});

afterEach(async () => {
  await act(async () => root.unmount());
  expect(tauri.heard.size, "it stops listening").toBe(0);
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("its connections, which no type checks", () => {
  const source = (path: string) => readFileSync(resolve(__dirname, "../../..", path), "utf8");
  const lanes = source("src-tauri/src/command_lane.rs");
  const freezes = source("src-tauri/src/window_freeze_notice.rs");

  it("is part of the app, once, and of the screen that covers it while it loads", () => {
    const app = source("src/App.tsx");
    expect(app.split("<WindowTroubleNotices />")).toHaveLength(2);
    const covering = app.split('{authOverlay === "loading" && (')[1].split("{authOverlay ===")[0];
    expect(covering).toContain("<WindowTroubleNotices loading />");
  });

  it("has the runner's names for the events", () => {
    expect(lanes).toContain(` HELD_UP_EVENT: &str = "${HELD_UP_EVENT}";`);
    expect(lanes).toContain(` ASK_EVENT: &str = "${ASK_EVENT}";`);
    expect(freezes).toContain(` FROZE_EVENT: &str = "${FROZE_EVENT}";`);
  });

  /** Each line is what a test there expects the runner to send. */
  it("reads what the runner sends", () => {
    const heldUp: HeldUp = { typing: true, by: { command: "git_status", runningMs: 3000 } };
    const over: HeldUp = { typing: false, by: null };
    const froze: Froze = { atMs: 1798551120000, secs: 25, details: "what to pass on" };
    expect(lanes).toContain(JSON.stringify(heldUp));
    expect(lanes).toContain(JSON.stringify(over));
    expect(freezes).toContain(JSON.stringify(froze));
  });
});

describe("while a command keeps others waiting", () => {
  it("asks for what it missed as soon as it listens", () => {
    expect(tauri.asked.mock.calls).toEqual([[ASK_EVENT, [HELD_UP_EVENT, FROZE_EVENT]]]);
  });

  it("says that typed text still arrives, counts the seconds, and goes away", () => {
    expect(text()).toBe("");
    held(true, 3_000);
    expect(text()).toBe(
      "The runner is busy (3s). What you type arrives when it is done. Your sessions keep running.",
    );
    act(() => vi.advanceTimersByTime(5_000));
    expect(text()).toContain("(8s)");
    held(true, null);
    expect(text()).toBe("");
  });

  it("asks whether the next command holds up others when one has ended", () => {
    held(true, 3_000);
    expect(tauri.asked).toHaveBeenCalledTimes(1);
    held(true, null);
    expect(tauri.asked).toHaveBeenCalledTimes(2);
  });

  it("says that typing goes on when only other commands wait", () => {
    held(false, 4_000);
    expect(text()).toBe(
      "The runner is busy (4s). Buttons react when it is done. You can keep typing.",
    );
  });

  it("says on the loading screen that the page still opens, and leaves the rest to the page", () => {
    act(() => root.render(createElement(WindowTroubleNotices, { loading: true })));
    froze(14, 32, 25);
    held(true, 60_000);
    expect(text()).toBe("");
    held(false, 9_000);
    expect(text()).toBe("The runner is busy (9s). This page may take longer to open.");
  });

  it("keeps the two kinds apart", () => {
    held(false, 9_000);
    held(true, 3_000);
    expect(text()).toContain("(9s). What you type and click arrives when it is done.");
    held(false, null);
    expect(text()).toContain("(3s). What you type arrives when it is done.");
  });
});

describe("after the window was frozen", () => {
  it("says when and for how long, until it is dismissed", () => {
    froze(14, 32, 25);
    expect(text()).toContain("The window froze for 25s (Tue 14:32). Your sessions kept running.");
    act(() => vi.advanceTimersByTime(3_600_000));
    expect(text()).toContain("The window froze for 25s");
    act(() => button("Dismiss freeze notice").click());
    expect(text()).toBe("");
  });

  it("counts freezes nobody has dismissed yet", () => {
    froze(13, 5, 14);
    froze(13, 40, 90);
    froze(14, 32, 25);
    expect(text()).toContain(
      "The window froze 3 times since Tue 13:05, last for 25s (Tue 14:32). Your",
    );
    act(() => button("Dismiss freeze notice").click());
    froze(15, 0, 14);
    expect(text()).toContain("The window froze for 14s (Tue 15:00).");
  });

  it("says it once, however often it is told", () => {
    froze(14, 32, 25);
    froze(14, 32, 25);
    expect(text()).toContain("The window froze for 25s (Tue 14:32).");
    act(() => button("Dismiss freeze notice").click());
    froze(14, 32, 25);
    expect(text(), "another window has asked").toBe("");
  });

  it("copies what to pass on", async () => {
    froze(13, 5, 14);
    froze(14, 32, 25);
    await act(async () => button("Copy details").click());
    expect(tauri.invoke).toHaveBeenCalledWith("clipboard_write_text", {
      text: "froze 13:5\nfroze 14:32",
    });
    expect(button("Copied")).toBeDefined();
    froze(15, 0, 14);
    expect(button("Copy details"), "there is more to copy now").toBeDefined();
  });
});
