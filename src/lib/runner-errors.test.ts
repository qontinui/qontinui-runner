// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

import type { WindowError } from "./runner-errors";

type Module = typeof import("./runner-errors");

const PAGE = window.location.origin;
const printed = vi.fn();
const realConsoleError = Object.getOwnPropertyDescriptor(console, "error")!;
const listeners: [string, EventListener, boolean | undefined][] = [];
let errors: Module;

/** What reached the runner, in order. */
const sent = (): WindowError[] => invoke.mock.calls.map(([, args]) => args.error);

beforeEach(async () => {
  vi.useFakeTimers({ now: 1_000_000 });
  invoke.mockReset().mockResolvedValue("0123456789abcdef");
  printed.mockReset();
  Object.defineProperty(console, "error", { ...realConsoleError, value: printed });
  Object.assign(window, { __TAURI_INTERNALS__: {}, __BOOT_ERRORS: undefined });
  const add = window.addEventListener.bind(window);
  vi.spyOn(window, "addEventListener").mockImplementation(((
    name: string,
    listener: EventListener,
    capture?: boolean,
  ) => {
    listeners.push([name, listener, capture]);
    add(name, listener, capture);
  }) as typeof window.addEventListener);
  vi.resetModules();
  errors = await import("./runner-errors");
});

afterEach(() => {
  for (const [name, listener, capture] of listeners.splice(0)) {
    window.removeEventListener(name, listener, capture);
  }
  Object.defineProperty(console, "error", realConsoleError);
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("framesOf", () => {
  it("reads a stack of WebKit", () => {
    const stack = [
      "load@tauri://localhost/assets/index-Dk3x_9aZ.js:10:52311",
      "@tauri://localhost/assets/index-Dk3x_9aZ.js:4:7",
      "promiseReactionJob@[native code]",
      "other@https://example.com/x.js:1:2",
    ].join("\n");
    expect(errors.framesOf(stack, "tauri://localhost/")).toEqual([
      "assets/index-Dk3x_9aZ.js:10:52311",
      "assets/index-Dk3x_9aZ.js:4:7",
    ]);
  });

  it("reads a stack of Chromium", () => {
    const stack = [
      "TypeError: x is not a function (http://tauri.localhost/not-a-place)",
      "    at load (http://tauri.localhost/assets/index-Dk3x_9aZ.js:10:52311)",
      "    at async http://tauri.localhost/assets/index-Dk3x_9aZ.js:4:7",
      "    at new Promise (<anonymous>)",
    ].join("\n");
    expect(errors.framesOf(stack, "http://tauri.localhost/#/settings")).toEqual([
      "assets/index-Dk3x_9aZ.js:10:52311",
      "assets/index-Dk3x_9aZ.js:4:7",
    ]);
  });

  it("keeps ten places, and has none without a stack", () => {
    const line = "f@tauri://localhost/a.js:1:2\n";
    expect(errors.framesOf(line.repeat(30), "tauri://localhost/")).toHaveLength(10);
    expect(errors.framesOf(undefined)).toEqual([]);
  });
});

describe("console.error", () => {
  beforeEach(() => errors.installWindowErrors());

  it("prints as before and is listed with the text the console shows", () => {
    console.error("Failed to load:", new TypeError("x is null"), { id: 1 }, 7);
    expect(printed).toHaveBeenCalledWith("Failed to load:", expect.any(TypeError), { id: 1 }, 7);
    expect(sent()).toEqual([
      expect.objectContaining({
        text: 'Failed to load: TypeError: x is null {"id":1} 7',
        relayed: false,
      }),
    ]);
  });

  it("takes the places of the error and not those of the call", () => {
    const error = new Error("no");
    error.stack = `f@${PAGE}/assets/a.js:3:4`;
    console.error("Failed:", error);
    expect(sent()[0].frames).toEqual(["assets/a.js:3:4"]);
  });

  it("asks for the stack of its caller, whichever way it was called", () => {
    const callees: string[] = [];
    vi.spyOn(Error, "captureStackTrace").mockImplementation((into, callee) => {
      callees.push(callee?.name ?? "");
      Object.assign(into, { stack: `f@${PAGE}/assets/a.js:${callees.length}:1` });
    });
    console.error("a");
    errors.relayedError("b");
    void errors.showFailure(vi.fn(), "", "c");
    expect(callees).toEqual(["outer", "relayedError", "showFailure"]);
    expect(sent().map((e) => e.frames)).toEqual([
      ["assets/a.js:1:1"],
      ["assets/a.js:2:1"],
      ["assets/a.js:3:1"],
    ]);
  });

  it("is listed once when a library puts its own wrapper in place", () => {
    const before = console.error;
    const seen = vi.fn();
    console.error = (...args: unknown[]) => {
      seen(...args);
      before(...args);
    };
    console.error("once");
    expect(seen).toHaveBeenCalledTimes(1);
    expect(printed).toHaveBeenCalledTimes(1);
    expect(sent()).toHaveLength(1);
  });

  it("does not list itself when the runner does not answer", async () => {
    invoke.mockRejectedValue("no such command");
    console.error("a");
    await vi.runAllTimersAsync();
    expect(printed).toHaveBeenCalledTimes(1);
    expect(sent()).toHaveLength(1);
  });

  it("survives what cannot be written as text", () => {
    const round: { self?: unknown } = {};
    round.self = round;
    console.error("loop", round, undefined, null);
    expect(sent()[0].text).toBe("loop [object Object] undefined null");
  });

  it("sends twenty in a second and says how many it kept back", () => {
    for (let i = 0; i < 23; i++) console.error("again");
    expect(sent()).toHaveLength(20);
    // the last one goes by itself, with the number of the others
    vi.advanceTimersByTime(1000);
    expect(sent()).toHaveLength(21);
    expect(invoke.mock.lastCall?.[1]).toMatchObject({ error: { text: "again" }, lost: 2 });
    console.error("later");
    expect(invoke.mock.lastCall?.[1].lost).toBe(0);
  });

  it("does not forget what the runner did not take", async () => {
    invoke.mockRejectedValueOnce("busy");
    console.error("a");
    await vi.advanceTimersByTimeAsync(0);
    console.error("b");
    expect(invoke.mock.lastCall?.[1]).toMatchObject({ error: { text: "b" }, lost: 1 });
  });

  it("neither throws nor runs in circles over a value that does", () => {
    const bare = Object.create(null) as { self?: unknown };
    bare.self = bare;
    expect(() => console.error("bare", bare)).not.toThrow();
    const talks = {
      toJSON() {
        console.error("while read", talks);
        return "read";
      },
    };
    console.error("talks", talks);
    expect(sent().map((e) => e.text)).toEqual(["bare [object Object]", 'talks "read"']);
    expect(() => errors.reportCrashOfPage(null, null)).not.toThrow();
  });

  it("sends nothing where there is no runner", () => {
    delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    console.error("a");
    expect(printed).toHaveBeenCalled();
    expect(invoke).not.toHaveBeenCalled();
  });
});

describe("the logger", () => {
  it("is not taken for the place of an error it writes", async () => {
    errors.installWindowErrors();
    const { createLogger } = await import("./logger");
    const above = vi.spyOn(Error, "captureStackTrace").mockImplementation(() => {});
    const log = createLogger("Page");
    log.error("Failed:", "no");
    expect(sent()[0].text).toBe("[Page] Failed: no");
    expect(above).toHaveBeenCalledWith({}, log.error);
  });
});

describe("the other ways an error gets here", () => {
  it("marks what the window only passes on", () => {
    errors.installWindowErrors();
    errors.relayedError("Process failed:", "exit 1");
    console.error("own");
    expect(sent().map((e) => [e.text, e.relayed])).toEqual([
      ["Process failed: exit 1", true],
      ["own", false],
    ]);
  });

  it("shows a failure with a way to its entry, and without one when it has none", async () => {
    errors.installWindowErrors();
    const show = vi.fn();
    await errors.showFailure(show, "It failed", "Failed:", new Error("no"));
    const action = expect.objectContaining({ label: "Show in Runner Errors" });
    expect(show).toHaveBeenLastCalledWith("It failed", "error", action);
    const opened = vi.fn();
    window.addEventListener("ui-bridge-set-tab", opened);
    show.mock.lastCall?.[2].onClick();
    expect(opened.mock.lastCall?.[0].detail).toEqual({ tab: "settings-runner-errors" });
    const { takeWantedRunnerError } = await import("./show-runner-error");
    expect(takeWantedRunnerError()).toBe("0123456789abcdef");
    invoke.mockRejectedValueOnce("no list");
    await errors.showFailure(show, "It failed", "Failed:", new Error("no"));
    expect(show).toHaveBeenLastCalledWith("It failed", "error", undefined);
  });

  it("makes one line and one entry of a crash of the page", () => {
    errors.installWindowErrors();
    errors.reportCrashOfPage(new RangeError("too deep"), "\n    at App");
    expect(printed).toHaveBeenCalledTimes(1);
    expect(sent().map((e) => e.text)).toEqual(["RangeError: too deep"]);
  });

  it("hears an uncaught error, a promise nobody handled and a file that is missing", () => {
    errors.installWindowErrors();
    window.dispatchEvent(
      new ErrorEvent("error", { error: new TypeError("x"), message: "Uncaught TypeError: x" }),
    );
    window.dispatchEvent(
      new ErrorEvent("error", {
        message: "Script error.",
        filename: `${PAGE}/assets/a.js`,
        lineno: 5,
        colno: 6,
      }),
    );
    window.dispatchEvent(Object.assign(new Event("unhandledrejection"), { reason: "refused" }));
    const script = document.createElement("script");
    script.setAttribute("src", "/assets/gone.js");
    document.head.append(script);
    script.dispatchEvent(new Event("error"));
    const picture = document.createElement("img");
    picture.setAttribute("src", "https://example.com/users-own.png");
    document.body.append(picture);
    picture.dispatchEvent(new Event("error"));
    expect(sent().map((e) => e.text)).toEqual([
      "TypeError: x",
      "Script error.",
      "refused",
      "Failed to load /assets/gone.js",
    ]);
    expect(sent()[1].frames).toEqual(["assets/a.js:5:6"]);
  });

  it("leaves out a layout that took longer than one frame", () => {
    errors.installWindowErrors();
    const message = "ResizeObserver loop completed with undelivered notifications.";
    window.dispatchEvent(new ErrorEvent("error", { message }));
    expect(sent()).toEqual([]);
  });

  it("takes what happened before it was there", () => {
    Object.assign(window, {
      __BOOT_ERRORS: [
        { msg: "Uncaught ReferenceError: a", src: `${PAGE}/assets/a.js`, line: 1, col: 2 },
        { type: "unhandledrejection", reason: "Error: early" },
      ],
    });
    errors.installWindowErrors();
    errors.installWindowErrors();
    expect(sent()).toEqual([
      { text: "Uncaught ReferenceError: a", frames: ["assets/a.js:1:2"], relayed: false },
      { text: "Error: early", frames: [], relayed: false },
    ]);
  });
});
