import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn<(command: string) => Promise<unknown>>());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

/** Frame callbacks that have been asked for and not run. */
let frames: FrameRequestCallback[] = [];
let page: { visibilityState: DocumentVisibilityState };
/** The query of every pong that went out. */
let pongs: URLSearchParams[] = [];
let stop: (() => void) | undefined;

const sent = (field: string) => pongs.map((pong) => pong.get(field));
const paint = () => {
  for (const callback of frames.splice(0)) callback(0);
};
const tick = (times = 1) => vi.advanceTimersByTimeAsync(3_000 * times);

/** A page of its own for each test: the clocks belong to the module. */
async function openPage() {
  vi.resetModules();
  const utils = await import("./utils");
  stop = utils.startSafetyNetPongs(() => "main");
  await vi.advanceTimersByTimeAsync(0);
  return utils;
}

beforeEach(() => {
  vi.useFakeTimers({
    toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
  });
  frames = [];
  pongs = [];
  page = { visibilityState: "visible" };
  invoke.mockReset().mockResolvedValue(null);
  vi.stubGlobal("document", page);
  vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) => frames.push(callback));
  vi.stubGlobal("fetch", (url: string) => {
    pongs.push(new URL(url).searchParams);
    return Promise.resolve({ ok: true });
  });
});

afterEach(() => {
  stop?.();
  stop = undefined;
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("the wait for a frame", () => {
  it("grows while no frame comes", async () => {
    await openPage();
    await tick(2);
    expect(sent("frameWaitMs")).toEqual(["0", "3000", "6000"]);
    expect(sent("hidden")).toEqual(["false", "false", "false"]);
    expect(frames).toHaveLength(1);
  });

  it("ends with the second frame, not with the first", async () => {
    await openPage();
    paint();
    await tick();
    expect(sent("frameWaitMs").at(-1)).toBe("3000");
    paint();
    await tick(2);
    expect(sent("frameWaitMs").slice(-2)).toEqual(["0", "3000"]);
  });

  it("is none while the page is hidden, which the pong says", async () => {
    page.visibilityState = "hidden";
    await openPage();
    await tick(2);
    expect(sent("frameWaitMs")).toEqual(["0", "0", "0"]);
    expect(sent("hidden")).toEqual(["true", "true", "true"]);
    expect(frames).toHaveLength(0);
  });

  it("is none as soon as the page is hidden, also between two ticks", async () => {
    const { pongEventPayload } = await openPage();
    await tick();
    page.visibilityState = "hidden";
    expect(pongEventPayload("main")).toMatchObject({ frameWaitMs: 0, hidden: true });
  });

  it("starts anew when the page is shown again, whatever was kept meanwhile", async () => {
    await openPage();
    page.visibilityState = "hidden";
    await tick(20);
    page.visibilityState = "visible";
    await tick(2);
    expect(sent("frameWaitMs").slice(-2)).toEqual(["0", "3000"]);
    // The two callbacks of the question asked before it was hidden.
    frames.shift()?.(0);
    frames.pop()?.(0);
    await tick();
    expect(sent("frameWaitMs").at(-1)).toBe("6000");
  });
});

describe("the wait for an answer", () => {
  it("grows while the command is not answered, and asks again every minute", async () => {
    invoke.mockReturnValue(new Promise(() => {}));
    await openPage();
    await tick(20);
    expect(sent("answerWaitMs").slice(0, 3)).toEqual(["0", "3000", "6000"]);
    expect(invoke.mock.calls).toEqual([["window_answer_probe"]]);
    await tick();
    expect(invoke).toHaveBeenCalledTimes(2);
    await tick(60);
    expect(invoke).toHaveBeenCalledTimes(4);
    expect(sent("answerWaitMs").at(-1)).toBe("243000");
  });

  it("ends although two answers were lost", async () => {
    invoke
      .mockReturnValueOnce(new Promise(() => {}))
      .mockReturnValueOnce(new Promise(() => {}))
      .mockResolvedValue(null);
    await openPage();
    await tick(42);
    expect(sent("answerWaitMs").at(-1)).toBe("126000");
    await tick();
    expect(sent("answerWaitMs").at(-1)).toBe("0");
  });

  it.each([0, 1])("ends with an answer to either question (%i)", async (which) => {
    const answers: (() => void)[] = [];
    invoke.mockImplementation(() => new Promise((resolve) => answers.push(() => resolve(null))));
    await openPage();
    await tick(21);
    expect(answers).toHaveLength(2);
    answers[which]?.();
    await tick();
    expect(sent("answerWaitMs").slice(-2)).toEqual(["63000", "0"]);
    expect(invoke).toHaveBeenCalledTimes(3);
    // The other answer belongs to a wait that is over.
    answers[1 - which]?.();
    await tick();
    expect(sent("answerWaitMs").at(-1)).toBe("3000");
  });

  it("takes an error for an answer", async () => {
    invoke.mockRejectedValue(new Error("no such command"));
    await openPage();
    await tick(2);
    expect(sent("answerWaitMs")).toEqual(["0", "0", "0"]);
    expect(invoke).toHaveBeenCalledTimes(3);
  });
});

it("both forms of the pong carry the same numbers", async () => {
  invoke.mockReturnValue(new Promise(() => {}));
  const { pongEventPayload } = await openPage();
  await tick(2);
  expect(pongEventPayload("main")).toMatchObject({
    frameWaitMs: 6000,
    answerWaitMs: 6000,
    hidden: false,
  });
  expect(sent("frameWaitMs").at(-1)).toBe("6000");
  expect(sent("answerWaitMs").at(-1)).toBe("6000");
});
