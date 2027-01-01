// @vitest-environment jsdom
/** The one line above the session list: only what waits for a person looks like a task. */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { aHeldRow, aList, anOrder, aRow, aRunner, NOW } from "./closing.testkit";
import type { ClosingList } from "./closingList";
import { closingList } from "./closingStore";
import { anEmptyWindow, type Shown } from "./dom.testkit";
import { bannerLine, FinishedOpenBanner } from "./FinishedOpenBanner";

const { tracedFetch } = vi.hoisted(() => ({ tracedFetch: vi.fn() }));
vi.mock("@/lib/runner-api", () => ({ getApiBase: () => "http://runner", tracedFetch }));

const line = (list: ClosingList, orders = new Map()) =>
  bannerLine({ kind: "read", value: list }, orders, NOW);

const free = aRow({ terminalId: "free" });
const held = aHeldRow({ terminalId: "held", reasons: ["background_work"] });
const needsYou = aHeldRow({ terminalId: "asks", reasons: ["dialog_open"] });

describe("the line", () => {
  it("is quiet about sessions that close by themselves", () => {
    expect(line(aList({ rows: [free] }))).toEqual({
      text: "1 finished session closes by itself",
      tone: "quiet",
      button: "Show them",
    });
    const two = [free, aRow({ terminalId: "t2" })];
    expect(line(aList({ rows: two }))?.text).toBe("2 finished sessions close by themselves");
  });

  it("says how many are open once something holds one, without calling for a person", () => {
    expect(line(aList({ rows: [free, held] }))).toEqual({
      text: "2 finished sessions are still open",
      tone: "held",
      button: "Show them",
    });
  });

  it("asks only when one needs a person", () => {
    expect(line(aList({ rows: [free, held, needsYou] }))).toEqual({
      text: "3 finished sessions are still open, 1 needs you",
      tone: "asks",
      button: "Show them",
    });
  });

  it("does not promise a close where closing is off", () => {
    const closing = { state: "off", source: "setting", since: null };
    expect(line(aList({ rows: [free], closing }))).toMatchObject({
      text: "1 finished session is still open",
      tone: "held",
    });
  });

  it("goes by the runner's count while what holds them is not known", () => {
    expect(line(aList({ rows: null, finishedOpen: 4 }))).toMatchObject({
      text: "4 finished sessions are still open",
      tone: "held",
    });
  });

  it("is not there when none is open, nor while the first read runs", () => {
    expect(line(aList())).toBeNull();
    expect(bannerLine({ kind: "reading" }, new Map(), NOW)).toBeNull();
  });

  it("does not count a tab that was closed just now", () => {
    const orders = new Map([["held", anOrder(held, { kind: "closed", text: "Closed." })]]);
    expect(line(aList({ rows: [held] }), orders)).toBeNull();
  });
});

describe("on the screen", () => {
  let page: Shown;
  beforeEach(() => {
    vi.useFakeTimers({ now: NOW });
    page = anEmptyWindow();
  });
  afterEach(() => {
    page.leave();
    vi.useRealTimers();
  });

  it("a list that could not be read is said, and not shown as none", async () => {
    tracedFetch.mockRejectedValue(new Error("refused"));
    await closingList.read();
    vi.advanceTimersByTime(3 * 60_000);
    await closingList.read();
    await page.show(<FinishedOpenBanner onShow={() => {}} />);
    expect(page.text()).toBe("Which finished sessions are still open could not be read.");
    expect(page.control("finishedOpenShow")).toBeNull();
  });

  it("“Show them” opens the list", async () => {
    const runner = aRunner();
    runner.list = aList({ rows: [needsYou] });
    tracedFetch.mockImplementation(runner.fetch);
    await closingList.read();
    const onShow = vi.fn();
    await page.show(<FinishedOpenBanner onShow={onShow} />);
    expect(page.control("finishedOpen")?.dataset.tone).toBe("asks");
    await page.press("finishedOpenShow");
    expect(onShow).toHaveBeenCalledTimes(1);
  });
});
