// @vitest-environment jsdom
/** The line above the terminals, from the runner's answer to what a person sees. */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { aList, aRunner, DAY, HOUR, MINUTE, NOW, oldRows } from "./closing.testkit";
import type { ClosingList } from "./closingList";
import { anEmptyWindow, settle, type Shown } from "./dom.testkit";

const mocks = vi.hoisted(() => ({ tracedFetch: vi.fn(), invoke: vi.fn(), openUrl: vi.fn() }));
vi.mock("@/lib/runner-api", async (original) => ({
  ...(await original<object>()),
  tracedFetch: mocks.tracedFetch,
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl: mocks.openUrl }));

let runner: ReturnType<typeof aRunner>;
/** What coord says of the other computers. Null: it does not answer. */
let others: Record<string, unknown>[] | null;
let page: Shown;
let line: {
  read: () => Promise<void>;
  show: () => Promise<void>;
  onShowHere: ReturnType<typeof vi.fn<() => void>>;
  onFailed: ReturnType<typeof vi.fn<(message: string) => void>>;
};

const nawa = (over: Record<string, unknown> = {}) => ({
  deviceId: "device-nawa",
  hostname: "nawa",
  heard: "fresh",
  closing: "works",
  overADay: 12,
  overADayTopReason: "background_work",
  ...over,
});

/** The window as it starts: it remembers only what it has stored. */
async function aNewWindow() {
  vi.resetModules();
  const [{ PileLine }, { closingList }, { otherComputers }] = await Promise.all([
    import("./PileLine"),
    import("./closingStore"),
    import("./otherComputers"),
  ]);
  page = anEmptyWindow();
  const onShowHere = vi.fn<() => void>();
  const onFailed = vi.fn<(message: string) => void>();
  line = {
    onShowHere,
    onFailed,
    read: () => settle(() => Promise.all([closingList.read(), otherComputers.read()])),
    show: () => page.show(<PileLine onShowHere={onShowHere} onFailed={onFailed} />),
  };
}

/** Shows the line over what the runner and coord say now. */
async function look(list: ClosingList | null, computers: typeof others = null) {
  runner.list = list;
  others = computers;
  await line.read();
  await line.show();
}

const passes = (ms: number) => settle(() => vi.advanceTimersByTime(ms));

beforeEach(async () => {
  vi.useFakeTimers({ now: NOW });
  localStorage.clear();
  runner = aRunner();
  mocks.tracedFetch.mockImplementation(runner.fetch);
  mocks.invoke.mockImplementation(async (command: string) => {
    if (command === "get_web_frontend_origin") return "https://web.example/";
    if (others === null) throw "HTTP 503";
    return { sessions: [], callerDeviceId: "device-here", computers: others };
  });
  mocks.openUrl.mockResolvedValue(undefined);
  await aNewWindow();
});
afterEach(() => {
  page.leave();
  vi.useRealTimers();
  vi.clearAllMocks();
});

describe("it is there", () => {
  it("for six sessions that finished over a day ago, and for five there is nothing at all", async () => {
    await look(aList({ rows: oldRows(5) }));
    expect(document.body.innerHTML).toBe("<div></div>");
    await look(aList({ rows: oldRows(6) }));
    expect(page.control("pileLine")).not.toBeNull();
    expect(page.text()).toContain(
      "6 sessions that finished over a day ago are still open on spaceship.",
    );
  });

  it("for a pause of more than a day, with a single tab open", async () => {
    const since = NOW - DAY - HOUR;
    await look(
      aList({ rows: oldRows(1), closing: { state: "paused", source: "false_close", since } }),
    );
    expect(page.text()).toContain("Closing has been paused on spaceship since 22 Dec, 13:30");
  });

  it("when closing is switched off, and coord does not answer", async () => {
    const off = { state: "off", source: "machine_switch", since: null };
    await look(aList({ rows: oldRows(6), closing: off }), null);
    expect(page.text()).toContain(
      "still open on spaceship. Closing is switched off by the computer's own switch.",
    );
  });

  it("not for a list that could not be read, whatever stood there before", async () => {
    await look(null);
    expect(document.body.innerHTML).toBe("<div></div>");
    await look(aList({ rows: oldRows(6) }));
    await passes(MINUTE);
    // One failed read says nothing yet: the last answer still stands.
    await look(null);
    expect(page.control("pileLine")).not.toBeNull();
    await passes(2 * MINUTE);
    await look(null);
    expect(page.control("pileLine")).toBeNull();
  });
});

describe("with several computers", () => {
  it("the worst is in the sentence, and the others are counted", async () => {
    await look(aList({ rows: oldRows(6) }), [
      nawa(),
      nawa({ deviceId: "device-nilan", hostname: "nilan", overADay: 7 }),
    ]);
    expect(page.control("pileLine")?.dataset.computer).toBe("device-nawa");
    expect(page.text()).toMatch(
      /^12 sessions that finished over a day ago are still open on nawa\..*2 other computers need a look too/,
    );
  });
});

it("the other computers are one press away, also when this one is the worst", async () => {
  await look(aList({ rows: oldRows(6) }));
  expect(page.control("pileLineOthers")).toBeNull();
  await look(aList({ rows: oldRows(9) }), [nawa({ overADay: 7 })]);
  expect(page.control("pileLine")?.dataset.computer).toBe("here");
  expect(page.control("pileLineOthers")?.title).toContain("still open on nawa.");
  await page.press("pileLineOthers");
  expect(mocks.openUrl).toHaveBeenCalledWith("https://web.example/admin/coord/unfinished");
  expect(line.onShowHere).not.toHaveBeenCalled();
});

describe("“Show them”", () => {
  it("opens the list for this computer", async () => {
    await look(aList({ rows: oldRows(6) }));
    await page.press("pileLineShow");
    expect(line.onShowHere).toHaveBeenCalledTimes(1);
    expect(mocks.openUrl).not.toHaveBeenCalled();
  });

  it("opens the page in the browser for another one", async () => {
    await look(aList(), [nawa()]);
    await page.press("pileLineShow");
    expect(mocks.openUrl).toHaveBeenCalledWith("https://web.example/admin/coord/unfinished");
    expect(line.onShowHere).not.toHaveBeenCalled();
    expect(line.onFailed).not.toHaveBeenCalled();
  });

  it("says so when the page does not open", async () => {
    mocks.openUrl.mockRejectedValue(new Error("no browser"));
    await look(aList(), [nawa()]);
    await page.press("pileLineShow");
    expect(line.onFailed).toHaveBeenCalledTimes(1);
  });
});

describe("put away", () => {
  const pile = () => aList({ rows: oldRows(6) });
  const isThere = () => page.control("pileLine") !== null;

  it("it stays away until the next day, and is back then if the pile still is", async () => {
    await look(pile());
    await page.press("pileLinePutAway");
    expect(isThere()).toBe(false);
    // Still the same day, a quarter to midnight.
    await passes(9 * HOUR + 15 * MINUTE);
    await look(pile());
    expect(isThere()).toBe(false);
    // The next morning.
    await passes(9 * HOUR);
    await look(pile());
    expect(isThere()).toBe(true);
    await look(aList());
    expect(isThere()).toBe(false);
  });

  it("it stays away also when the window is started again", async () => {
    await look(pile());
    await page.press("pileLinePutAway");
    page.leave();
    await aNewWindow();
    await look(pile());
    expect(isThere()).toBe(false);
    await passes(20 * HOUR);
    await look(pile());
    expect(isThere()).toBe(true);
  });

  it("shortly before midnight, it is not back a few minutes later but in the morning", async () => {
    await passes(9 * HOUR + 20 * MINUTE);
    await look(pile());
    await page.press("pileLinePutAway");
    await passes(HOUR);
    await look(pile());
    expect(isThere()).toBe(false);
    await passes(5 * HOUR);
    await look(pile());
    expect(isThere()).toBe(true);
  });

  it("it is away for that computer only", async () => {
    await look(pile(), [nawa()]);
    await page.press("pileLinePutAway");
    expect(page.control("pileLine")?.dataset.computer).toBe("here");
    await page.press("pileLinePutAway");
    expect(isThere()).toBe(false);
  });

  it("it comes back when what was stored makes no sense", async () => {
    localStorage.setItem("terminal.finished-open.put-away", '{"here":"yes"}');
    await look(pile());
    expect(isThere()).toBe(true);
  });
});

it("never takes the keyboard from the terminal", async () => {
  const terminal = document.createElement("textarea");
  document.body.appendChild(terminal);
  terminal.focus();
  await look(aList({ rows: oldRows(6) }), [nawa()]);
  expect(document.activeElement).toBe(terminal);
  for (const name of ["pileLineShow", "pileLineOthers", "pileLinePutAway"] as const) {
    // A browser moves the focus on the press of the button, unless that is prevented.
    const press = new MouseEvent("mousedown", { bubbles: true, cancelable: true });
    page.control(name)?.dispatchEvent(press);
    expect(press.defaultPrevented).toBe(true);
  }
  terminal.remove();
});
