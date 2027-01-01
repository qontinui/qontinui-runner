// @vitest-environment jsdom
/**
 * While closing is paused, the window says what was closed with work left, opens
 * it again, and takes a person's order to let closing go on.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  aFalseClose,
  aHeldRow,
  aList,
  aPausedList,
  aRow,
  aRunner,
  DAY,
  HOUR,
  MINUTE,
  NOW,
} from "./closing.testkit";
import { closingList } from "./closingStore";
import type { ClosingList } from "./closingList";
import { anEmptyWindow, settle, type Shown } from "./dom.testkit";
import { FinishedOpenBanner } from "./FinishedOpenBanner";
import { FinishedOpenDialog } from "./FinishedOpenDialog";
import { afterTheOrder, createPauseOrders } from "./pauseOrders";
import type { ReopenResult } from "../sessionReopen";

const { tracedFetch, invoke } = vi.hoisted(() => ({ tracedFetch: vi.fn(), invoke: vi.fn() }));
vi.mock("@/lib/runner-api", () => ({ getApiBase: () => "http://runner", tracedFetch }));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

const MEANS =
  "Finished sessions then close by themselves again, a few at a time. Their conversations, " +
  "files and branches stay. The cause may not be repaired yet, so it can happen again.";

let runner: ReturnType<typeof aRunner>;
let page: Shown;
const reopen = vi.fn<() => Promise<ReopenResult>>();
const goToTab = vi.fn();
const onDismiss = vi.fn();
let isOpen = false;

const list = (
  <FinishedOpenDialog
    pages={[]}
    onGoToTab={() => {}}
    closed={{ reopen, isOpen: () => isOpen, goToTab }}
    onDismiss={onDismiss}
    somethingAsks={false}
  />
);

/** Shows the list, or `what`, over what the runner says now. */
async function open(says: ClosingList, what = list) {
  runner.list = says;
  await settle(() => closingList.read());
  await page.show(what);
}

/** An answer that the test gives when it wants to. */
function later<T>() {
  let give: (answer: T) => void = () => {};
  const promise = new Promise<T>((resolve) => (give = resolve));
  return { promise, give: (answer: T) => settle(() => give(answer)) };
}

beforeEach(() => {
  vi.useFakeTimers({ now: NOW });
  runner = aRunner();
  tracedFetch.mockImplementation(runner.fetch);
  isOpen = false;
  page = anEmptyWindow();
});
afterEach(async () => {
  // Puts away what was said, for the next test.
  if (page.control("finishedOpenDone")) await page.press("finishedOpenDone");
  page.leave();
  vi.clearAllMocks();
  vi.useRealTimers();
});

describe("the line above the session list", () => {
  it("says the pause also when no finished session is open, uncut, and opens the list", async () => {
    const onShow = vi.fn();
    await open(aPausedList(), <FinishedOpenBanner onShow={onShow} />);
    expect(page.text()).toBe(
      "Closing is paused since 13:30: a tab was closed with work left.See it",
    );
    const line = page.control("finishedOpen");
    expect(line?.dataset.tone).toBe("asks");
    expect(line?.querySelector(".truncate")).toBeNull();
    await page.press("finishedOpenShow");
    expect(onShow).toHaveBeenCalledTimes(1);
  });

  it("says it before anything else about the sessions, and while those are not known", async () => {
    const banner = <FinishedOpenBanner onShow={() => {}} />;
    await open(aPausedList({ rows: [aHeldRow()] }), banner);
    expect(page.text()).toContain("Closing is paused since 13:30");
    await open(aPausedList({ rows: null, finishedOpen: 3 }), banner);
    expect(page.text()).toContain("Closing is paused since 13:30");
  });

  it("counts the tabs when there were more, and names a memory that could not be read", async () => {
    const banner = <FinishedOpenBanner onShow={() => {}} />;
    const two = [aFalseClose(), aFalseClose({ claudeSessionId: "closed-2" })];
    await open(aPausedList({ falseCloses: two }), banner);
    expect(page.text()).toContain("since 13:30: 2 tabs were closed with work left.");
    const closing = { state: "paused", source: "memory_unreadable", since: NOW - HOUR };
    await open(aPausedList({ closing, falseCloses: [] }), banner);
    expect(page.text()).toBe(
      "Closing is paused since 13:30: the runner's memory could not be read.See it",
    );
  });
});

describe("the top of the list", () => {
  it("names the tab, what was open in it, who ends the pause, and what letting go on means", async () => {
    const rows = Array.from({ length: 12 }, (_, i) => aRow({ terminalId: `t${i}` }));
    await open(aPausedList({ rows }));
    const text = page.text();
    const parts = [
      "Closing is paused on spaceship since 13:30, because a tab was closed here with work left.",
      "Fix the login page, closed at 13:20. Still open in it: a command that was running. Open it again",
      "12 finished sessions wait. You need to do nothing: the hourly job looks for the cause and then lifts the pause.",
      `Let closing go on${MEANS}`,
      "Runner fixes",
    ].map((part) => text.indexOf(part));
    expect(parts).not.toContain(-1);
    expect(parts).toEqual([...parts].sort((a, b) => a - b));
  });

  it("says each thing that was open once, in words, and a word it does not know as it is", async () => {
    const reasons = ["wake_up_pending", "own_unsaved_work", "wake_up_pending", "new_word"];
    const close = aFalseClose({ reasons, closedAt: NOW - DAY });
    await open(aPausedList({ falseCloses: [close] }));
    expect(page.text()).toContain(
      "closed on 22 Dec, 14:30. Still open in it: a wake-up that was still to come, " +
        "work that exists only on this computer, “new_word”.",
    );
  });

  it("does not say after a day that there is nothing to do", async () => {
    const closing = { state: "paused", source: "false_close", since: NOW - DAY - HOUR };
    await open(aPausedList({ closing, rows: [aRow()] }));
    expect(page.text()).toContain(
      "1 finished session waits. In a day the hourly job has not lifted the pause.",
    );
    expect(page.text()).not.toContain("You need to do nothing");
  });

  it("names no tab when the memory could not be read, and leaves the one button", async () => {
    const closing = { state: "paused", source: "memory_unreadable", since: NOW - HOUR };
    await open(aPausedList({ closing, falseCloses: [] }));
    expect(page.text()).toContain(
      "Closing is paused on spaceship since 13:30, because the runner's memory of its " +
        "finished sessions could not be read.",
    );
    const buttons = [...document.querySelectorAll("button")].map((b) => b.textContent);
    expect(buttons).toEqual(["", "Let closing go on"]);
  });
});

describe("“Open it again”", () => {
  const press = () => page.press("finishedOpenReopen", "closed-1");
  const button = () => page.control("finishedOpenReopen", "closed-1");

  it("hands what the runner kept to the window's own way, once, and leaves the pause", async () => {
    const answer = later<ReopenResult>();
    reopen.mockReturnValue(answer.promise);
    await open(aPausedList());
    await press();
    expect(button()?.textContent).toBe("Opening it…");
    expect(button()?.getAttribute("aria-disabled")).toBe("true");
    await press();
    expect(reopen.mock.calls).toEqual([[aFalseClose().closedSession]]);
    isOpen = true;
    await answer.give({ state: "done", detail: "Reopened" });
    expect(page.text()).toContain("It is open again. Go to its tab");
    expect(page.text()).toContain("Closing is paused on spaceship");
    expect(invoke).not.toHaveBeenCalled();
    await press();
    expect(goToTab).toHaveBeenCalledWith(aFalseClose().closedSession);
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });

  it("shows why it did not work, and can be pressed again", async () => {
    const why = "The folder /work/login no longer exists, so nothing was started in it.";
    reopen.mockResolvedValue({ state: "not-done", detail: `not reopened: ${why}` });
    await open(aPausedList());
    await press();
    expect(page.text()).toContain(`Not reopened: ${why}`);
    expect(button()?.textContent).toBe("Open it again");
    reopen.mockRejectedValue(new Error("the window is going away"));
    await press();
    expect(page.text()).toContain("Not reopened: the window is going away.");
  });

  it("is not there when nothing was kept to open it with", async () => {
    const gone = aFalseClose({ closedSession: null });
    await open(aPausedList({ falseCloses: [gone] }));
    expect(button()).toBeNull();
    // Its name went with the record.
    expect(page.text()).toContain("closed-1, closed at 13:20.");
    expect(page.text()).toContain("the runner kept no record of how");
    await open(aPausedList({ falseCloses: [gone], closedListUnread: true }));
    expect(page.text()).toContain("the list of closed sessions could not be read");
    const nowhere = { ...aFalseClose().closedSession!, workingDir: null };
    await open(aPausedList({ falseCloses: [aFalseClose({ closedSession: nowhere })] }));
    expect(button()).toBeNull();
  });
});

describe("“Let closing go on”", () => {
  const button = () => page.control("finishedOpenLetGoOn");
  const press = () => page.press("finishedOpenLetGoOn");

  it("orders it for what is shown, says when, and hands the keyboard on", async () => {
    const answer = later<unknown>();
    invoke.mockReturnValue(answer.promise);
    await open(aPausedList({ rows: [aRow()] }));
    button()?.focus();
    await press();
    expect(button()?.textContent).toBe("Letting it go on…");
    expect(button()?.getAttribute("aria-disabled")).toBe("true");
    await press();
    expect(invoke.mock.calls).toEqual([
      [
        "let_closing_go_on",
        {
          seen: {
            since: NOW - HOUR,
            source: "false_close",
            closes: [{ claudeSessionId: "closed-1", reasons: ["background_work"] }],
          },
        },
      ],
    ]);
    const at = NOW + 10 * MINUTE;
    runner.list = aList({ rows: [aRow()], letGoOnAt: at });
    await answer.give({ result: "goes_on", at });
    expect(page.text()).toContain("You let closing go on at 14:40.");
    expect(page.text()).not.toContain("paused");
    expect(document.activeElement?.textContent).toBe("You let closing go on at 14:40.");
  });

  it("changes nothing when more was found since, says so, and shows the new list", async () => {
    await open(aPausedList());
    const second = aFalseClose({ claudeSessionId: "closed-2", name: "Move the cache" });
    invoke.mockImplementation(async () => {
      runner.list = aPausedList({ falseCloses: [aFalseClose(), second] });
      return { result: "changed" };
    });
    await press();
    expect(page.text()).toContain("Nothing was changed: more was found since this list was read.");
    expect(page.text()).toContain("2 tabs were closed here with work left");
    expect(page.text()).toContain("Move the cache, closed at 13:20.");
    expect(button()?.textContent).toBe("Let closing go on");
  });

  it("says when somebody else was faster, and why an order failed", async () => {
    await open(aPausedList());
    invoke.mockRejectedValue("the runner is stopping");
    await press();
    expect(page.text()).toContain("That did not work: the runner is stopping.");
    expect(page.text()).toContain("Closing is paused on spaceship");
    invoke.mockImplementation(async () => {
      runner.list = aList();
      return { result: "not_paused" };
    });
    await press();
    expect(page.text()).toContain("Nothing was changed: the pause had already been lifted.");
    expect(page.text()).not.toContain("Closing is paused");
  });
});

describe("after it", () => {
  const said = "You let closing go on at";

  it("the line stands for a day, while closing goes on", async () => {
    await open(aList({ letGoOnAt: NOW - 23 * HOUR }));
    expect(page.text()).toContain(`${said} 22 Dec, 15:30.`);
    await open(aList({ letGoOnAt: NOW - 25 * HOUR }));
    expect(page.text()).not.toContain(said);
    await open(aPausedList({ letGoOnAt: NOW - 2 * HOUR }));
    expect(page.text()).not.toContain(said);
  });

  it("is so at once, and while the list cannot be read again, until a later pause", async () => {
    const order = async () => ({ result: "goes_on" as const, at: NOW });
    const orders = createPauseOrders({ list: { read: async () => null }, order });
    const paused = aPausedList({ rows: [aRow()] });
    await orders.letGoOn(paused);
    const now = (value: ClosingList) => afterTheOrder({ kind: "read", value }, orders.all());
    expect(now(paused)).toMatchObject({
      value: { closing: { state: "on" }, falseCloses: [], letGoOnAt: NOW, rows: [aRow()] },
    });
    const since = NOW + MINUTE;
    const again = aPausedList({ closing: { state: "paused", source: "false_close", since } });
    expect(now(again)).toMatchObject({ value: { closing: again.closing } });
  });

  it("the list is read again by a read that began after the answer", async () => {
    const read = vi.fn(async () => aList());
    const orders = createPauseOrders({
      list: { read },
      order: async () => ({ result: "changed" }),
    });
    await orders.letGoOn(aPausedList());
    expect(read).toHaveBeenCalledTimes(2);
  });
});
