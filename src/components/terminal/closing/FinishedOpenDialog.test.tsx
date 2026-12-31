// @vitest-environment jsdom
/**
 * The list of the finished sessions that are still open: what stands on each
 * line, and that a result which is not a close is never shown as one.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  aHeldRow,
  aList,
  aRow,
  aRowLeftAlone,
  aRunner,
  DAY,
  HOUR,
  MINUTE,
  NOW,
} from "./closing.testkit";
import type { ClosingList, ClosingRow } from "./closingList";
import { closeOrders } from "./closeOrders";
import { closingList } from "./closingStore";
import { anEmptyWindow, settle, type Shown } from "./dom.testkit";
import { bannerLine } from "./FinishedOpenBanner";
import { FinishedOpenDialog } from "./FinishedOpenDialog";

const { tracedFetch } = vi.hoisted(() => ({ tracedFetch: vi.fn() }));
vi.mock("@/lib/runner-api", () => ({ getApiBase: () => "http://runner", tracedFetch }));

let runner: ReturnType<typeof aRunner>;
let page: Shown;
const onGoToTab = vi.fn<(row: ClosingRow) => void>();
const onDismiss = vi.fn<() => void>();

/** Shows the list over what the runner says now. */
async function open(list: ClosingList | null = runner.list) {
  runner.list = list;
  await settle(() => closingList.read());
  await page.show(
    <FinishedOpenDialog
      pages={[{ id: "p1", name: "Runner" }]}
      onGoToTab={onGoToTab}
      onDismiss={onDismiss}
    />,
  );
}
const openRows = (...rows: ClosingRow[]) => open(aList({ rows }));

/** What one line says, without its buttons. */
const line = (terminalId = "t1") => document.querySelector(`li[data-terminal-id="${terminalId}"]`);
const words = (terminalId?: string) => {
  const copy = line(terminalId)?.cloneNode(true) as Element | undefined;
  for (const button of copy?.querySelectorAll("button") ?? []) button.remove();
  return copy?.textContent ?? null;
};

beforeEach(() => {
  vi.useFakeTimers({ now: NOW });
  runner = aRunner();
  tracedFetch.mockImplementation(runner.fetch);
  page = anEmptyWindow();
});
afterEach(() => {
  page.leave();
  // Later than the runner's next look, or the closed tabs of one test stay closed in the next.
  vi.setSystemTime(NOW + DAY);
  closeOrders.forgetSettled();
  vi.useRealTimers();
  vi.clearAllMocks();
});

describe("a line, for each decision of the runner", () => {
  it("wait, for the quiet time: when it closes, and a way to look before that", async () => {
    await openRows(aRow());
    expect(words()).toBe(
      "Runner fixesfinished 14:25 · on the page “Runner”" +
        "Nothing holds it. It closes by itself at 14:35.",
    );
    const buttons = [...(line()?.querySelectorAll("button") ?? [])];
    expect(buttons.map((button) => button.textContent)).toEqual(["Go to the tab"]);
  });

  it("close: it can be closed right away", async () => {
    await openRows(aRow({ decision: "close", closesAt: null }));
    expect(words()).toContain("Nothing holds it. It is about to close by itself.");
    expect(page.control("finishedOpenClose", "t1")).not.toBeNull();
    expect(page.control("finishedOpenCloseAnyway", "t1")).toBeNull();
  });

  it("wait, for something: what it is, since when, who ends it and when it closes", async () => {
    await openRows(
      aRow({ reasons: ["wake_up_pending"], since: NOW - 10 * MINUTE, closesAt: NOW + HOUR }),
    );
    expect(words()).toBe(
      "Runner fixesfinished 14:25 · held since 14:20 · on the page “Runner” · " +
        "closes by itself at 15:30 if nothing changes" +
        "It has set itself a wake-up. It ends by itself, ten minutes after the wake-up.",
    );
    expect(page.control("finishedOpenCloseAnyway", "t1")).not.toBeNull();
  });

  it("list: everything that holds it, and what the runner adds", async () => {
    await openRows(
      aHeldRow({
        reasons: ["unsent_text", "background_work"],
        finishedAt: NOW - 2 * DAY,
        detail: "still running: npm run dev",
        page: "elsewhere",
      }),
    );
    expect(words()).toBe(
      "Runner fixesfinished 21 Dec, 14:30 · held since 13:30" +
        "There is unsent text in it. Only you can end this, in the tab." +
        "A command, an agent or a monitor is still running. " +
        "It ends by itself; after three hours the hourly job asks the session about it." +
        "Still running: npm run dev",
    );
    expect(page.control("finishedOpenClose", "t1")).toBeNull();
  });

  it("what was open when it finished is on the line, after what holds it now", async () => {
    await openRows(aHeldRow({ openAtFinish: ["you have a repeating job"] }));
    expect(words()).toMatch(
      /Open when it finished \(“you” is the session\): you have a repeating job$/,
    );
  });

  it("elsewhere: not on a line, and said below", async () => {
    await openRows(aHeldRow(), aRowLeftAlone({ terminalId: "t2" }));
    expect(line("t2")).toBeNull();
    expect(page.text()).toContain(
      "Left alone by the runner and not listed: 1 finished session. Another session runs in the " +
        "tab by now, the session is being moved to another account, or the runner keeps it running on purpose.",
    );
  });

  it("one that its user keeps: not on a line, and said as such", async () => {
    const kept = { decision: "elsewhere", reasons: ["overlord_exempt"], closesAt: null };
    await openRows(aRow({ terminalId: "t2", ...kept }));
    expect(line("t2")).toBeNull();
    expect(page.text()).toContain(
      "Apart from what is said below, no finished session is still open.",
    );
    expect(page.text()).toContain(
      "You pressed “Hands off” for 1 finished session. " +
        "The runner leaves it open until you close it or press that again.",
    );
    expect(page.text()).not.toContain("Left alone by the runner");
    await openRows(aRow({ terminalId: "t2", ...kept }), aRow({ terminalId: "t3", ...kept }));
    expect(page.text()).toContain("for 2 finished sessions. The runner leaves them open until");
  });

  it("a finish that was taken back is not called finished", async () => {
    await openRows(aHeldRow({ reasons: ["finish_taken_back"] }));
    expect(words()).toContain("finish taken back · held since 13:30");
    expect(words()).toContain("It went on working after it reported finished.");
  });
});

describe("where tabs do not close by themselves", () => {
  it("the list says why, and no line promises a close", async () => {
    const closing = { state: "off", source: "setting", since: null };
    await open(aList({ closing, rows: [aRow()] }));
    expect(page.text()).toContain(
      "Closing is switched off in the saved setting. Only you can switch it on again.",
    );
    expect(page.text()).not.toContain("closes by itself");
  });

  it("a pause says since when, and what ends it", async () => {
    const closing = { state: "paused", source: "false_close", since: NOW - HOUR };
    await open(aList({ closing, rows: [aRow()] }));
    expect(page.text()).toContain(
      "Closing is paused on spaceship since 13:30, because a tab was closed there with work left. " +
        "The hourly job lifts the pause once it has the cause.",
    );
  });
});

describe("without lines", () => {
  it("none is said only when the list was read", async () => {
    await open(aList());
    expect(page.text()).toContain("No finished session is still open.");
  });

  it("none is said also before the runner has looked at its tabs", async () => {
    await open(aList({ rows: null, finishedOpen: 0 }));
    expect(page.text()).toContain("No finished session is still open.");
    expect(page.text()).not.toContain("0 finished sessions");
  });

  it("a failed read is said as one", async () => {
    await settle(() => vi.advanceTimersByTime(3 * MINUTE));
    await open(null);
    expect(page.text()).toContain(
      "Which finished sessions are still open could not be read. It is tried again every half minute.",
    );
    expect(page.text()).not.toContain("No finished session");
  });

  it("how many there are is said also while the runner has not looked at its tabs", async () => {
    await open(aList({ rows: null, finishedOpen: 4, lastLook: NOW - HOUR }));
    expect(page.text()).toContain(
      "4 finished sessions are still open. What holds them is not known: the runner last looked at its tabs at 13:30.",
    );
  });
});

describe("“Close”", () => {
  const row = aRow({ decision: "close", closesAt: null });

  it("asks the runner for exactly that, and shows the close it reports", async () => {
    await openRows(row);
    await page.press("finishedOpenClose", "t1");
    expect(runner.asked).toEqual([["t1", {}]]);
    expect(words()).toContain("Closed 14:30.");
    expect(line()?.querySelectorAll("button")).toHaveLength(0);
    // For who cannot see the line change.
    expect(document.querySelector('[role="status"]')?.textContent).toBe(
      "Runner fixes: Closed 14:30.",
    );
  });

  it.each([
    [
      { result: "not_closed", reasons: ["background_work"] },
      "Not closed: a command, an agent or a monitor is still running.",
    ],
    [
      { result: "not_closed", closesAt: NOW + MINUTE },
      "Not closed yet: it closes by itself at 14:31.",
    ],
    [{ result: "skipped", reasons: ["starting"] }, "Not closed: the runner is starting or"],
    [{ result: "not_a_candidate", reasons: ["not_finished"] }, "Not closed: it does not read as"],
    [{ result: "certainly" }, "it may or may not have closed"],
    [null, "it may or may not have closed"],
  ])("never shows %j as closed", async (answer, text) => {
    runner.answer = async () => answer;
    await openRows(row);
    await page.press("finishedOpenClose", "t1");
    expect(words()).toContain(text);
    expect(words()).not.toMatch(/Closed \d/);
    // It is still there, and it can be tried again.
    expect(page.control("finishedOpenClose", "t1")).not.toBeNull();
  });

  it("does not read as open again once its result was seen, though it is still listed", async () => {
    await openRows(row);
    await page.press("finishedOpenClose", "t1");
    await page.press("finishedOpenDone");
    const [read, orders] = [closingList.state(), closeOrders.all()];
    expect(read).toMatchObject({ value: { rows: [{ terminalId: "t1" }] } });
    expect(bannerLine(read, orders, NOW)).toBeNull();
    await page.show(null);
    await open();
    expect(line()).toBeNull();
    expect(document.querySelector('[role="status"]')?.textContent).toBe("");
  });

  it("offers no close where the runner says that the tab is to be left alone", async () => {
    runner.answer = async () => ({ result: "not_a_candidate", reasons: ["overlord_exempt"] });
    await openRows(row);
    await page.press("finishedOpenClose", "t1");
    expect(words()).toContain("Not closed: its user keeps it open (“Hands off”).");
    expect(page.control("finishedOpenClose", "t1")).toBeNull();
    expect(page.control("finishedOpenGoToTab", "t1")).not.toBeNull();
  });

  it("is under way until the runner answers, also when the list is closed and opened again", async () => {
    let answer: (said: { result: string }) => void = () => {};
    runner.answer = () => new Promise((resolve) => (answer = resolve));
    await openRows(row);
    await page.press("finishedOpenClose", "t1");
    expect(page.control("finishedOpenClose", "t1")?.textContent).toBe("Closing…");
    await page.press("finishedOpenClose", "t1");
    expect(runner.asked).toHaveLength(1);
    await page.press("finishedOpenDone");
    await page.show(null);
    await settle(() => answer({ result: "closed" }));
    // By now the runner does not list it any more; what came of it is still said.
    await open(aList());
    expect(words()).toContain("Closed 14:30.");
  });
});

describe("“Close anyway”", () => {
  const row = aHeldRow({ reasons: ["unsent_text", "background_work"] });
  const ask = async (...rows: ClosingRow[]) => {
    await openRows(...rows);
    await page.press("finishedOpenCloseAnyway", "t1");
  };

  it("names everything that ends with the tab, and what stays, before anything is sent", async () => {
    await ask(row);
    expect(document.querySelector('[role="group"]')?.getAttribute("aria-label")).toBe(
      "Close “Runner fixes” on spaceship?",
    );
    expect(words()).toContain(
      "Its files, its branches and its conversation stay. What is only in the tab ends with it." +
        "Ends with the tab:The unsent text.The command, agent or monitor that is still running in it.",
    );
    expect(runner.asked).toEqual([]);
  });

  it("“Keep it open” sends nothing and gives the keyboard back to the button", async () => {
    await ask(row);
    expect(document.activeElement).toBe(page.control("finishedOpenKeep", "t1"));
    await page.press("finishedOpenKeep", "t1");
    expect(runner.asked).toEqual([]);
    expect(page.control("finishedOpenKeep", "t1")).toBeNull();
    expect(document.activeElement).toBe(page.control("finishedOpenCloseAnyway", "t1"));
  });

  it("Escape takes back the question, not the list", async () => {
    await ask(row);
    const escape = () =>
      document.activeElement?.dispatchEvent(
        new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }),
      );
    await settle(escape);
    expect(page.control("finishedOpenKeep", "t1")).toBeNull();
    expect(onDismiss).not.toHaveBeenCalled();
    await settle(escape);
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });

  it("is sent as such once it is confirmed, and its result shown", async () => {
    runner.answer = async () => ({ result: "not_closed", reasons: ["exit_stuck"] });
    await ask(row);
    await page.press("finishedOpenCloseConfirm", "t1");
    const { claudeSessionId, finishedAt } = row;
    expect(runner.asked).toEqual([["t1", { anyway: true, claudeSessionId, finishedAt }]]);
    expect(words()).toContain("Still open: it did not exit when asked. Close it in the tab.");
  });

  it("is not sent when something is in the tab by then that the question did not name", async () => {
    await ask(aHeldRow());
    runner.list = aList({ rows: [aHeldRow({ reasons: ["unsent_text", "dialog_open"] })] });
    await page.press("finishedOpenCloseConfirm", "t1");
    expect(runner.asked).toEqual([]);
    expect(words()).toContain(
      "Not closed: something new is in the tab. A dialog is open in the tab.",
    );
  });

  it.each([
    [[], "Not closed: the runner leaves this tab alone. Another session runs in it by now"],
    [["overlord_exempt"], "Not closed: its user keeps it open (“Hands off”)."],
  ])(
    "is not sent to a tab that is left alone by then (%j), and says why",
    async (reasons, text) => {
      await ask(row);
      runner.list = aList({ rows: [aRowLeftAlone({ reasons })] });
      await page.press("finishedOpenCloseConfirm", "t1");
      expect(runner.asked).toEqual([]);
      expect(words()).toContain(text);
      expect(page.control("finishedOpenCloseAnyway", "t1")).toBeNull();
    },
  );

  it("can be asked for again when the tab was missing for one look only", async () => {
    await ask(row);
    runner.list = aList();
    await page.press("finishedOpenCloseConfirm", "t1");
    expect(words()).toContain("No longer left open");
    await openRows(row);
    expect(words()).not.toContain("No longer left open");
    expect(page.control("finishedOpenCloseAnyway", "t1")).not.toBeNull();
  });

  it("goes away with the line, and does not come back with it", async () => {
    await ask(row);
    await openRows();
    const escape = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
    await settle(() => document.activeElement?.dispatchEvent(escape));
    expect(onDismiss).toHaveBeenCalledTimes(1);
    await openRows(row);
    expect(page.control("finishedOpenKeep", "t1")).toBeNull();
  });

  it("is not sent when nobody can tell what is in the tab by then", async () => {
    await ask(row);
    runner.list = null;
    await page.press("finishedOpenCloseConfirm", "t1");
    expect(runner.asked).toEqual([]);
    expect(words()).toContain("Not closed: what holds it now could not be read.");
  });

  it("asks about one tab at a time", async () => {
    await ask(row, aHeldRow({ terminalId: "t2" }));
    await page.press("finishedOpenCloseAnyway", "t2");
    expect(page.control("finishedOpenCloseConfirm", "t1")).toBeNull();
    expect(page.control("finishedOpenCloseConfirm", "t2")).not.toBeNull();
  });
});

describe("the keyboard", () => {
  it("starts at the harmless end of the list, also when nothing had it before", async () => {
    expect(document.activeElement).toBe(document.body);
    await openRows(aHeldRow());
    expect(document.activeElement).toBe(page.control("finishedOpenDone"));
  });

  it("goes back to where it was when the list is closed", async () => {
    const terminal = document.createElement("textarea");
    document.body.appendChild(terminal);
    terminal.focus();
    await openRows(aHeldRow());
    expect(document.activeElement).not.toBe(terminal);
    await page.press("finishedOpenDone");
    expect(onDismiss).toHaveBeenCalledTimes(1);
    await page.show(null);
    await settle(() => vi.advanceTimersByTime(1));
    expect(document.activeElement).toBe(terminal);
    terminal.remove();
  });

  const due = (terminalId: string) =>
    aRow({ terminalId, claudeSessionId: terminalId, decision: "close", closesAt: null });
  const closeByKeyboard = async (terminalId: string) => {
    page.control("finishedOpenClose", terminalId)?.focus();
    await page.press("finishedOpenClose", terminalId);
    await settle(() => vi.advanceTimersByTime(50));
  };

  it("goes on to the next line when its tab has closed, and to the end after the last", async () => {
    await openRows(due("t1"), due("t2"), due("t3"));
    await closeByKeyboard("t2");
    expect(document.activeElement).toBe(page.control("finishedOpenGoToTab", "t3"));
    await closeByKeyboard("t3");
    expect(document.activeElement).toBe(page.control("finishedOpenDone"));
  });

  it("goes to what is left of the place it came from", async () => {
    const panel = document.createElement("div");
    panel.innerHTML = "<p><button>Show them</button></p><button>Refresh</button>";
    document.body.appendChild(panel);
    panel.querySelector("button")?.focus();
    await openRows(aHeldRow());
    panel.querySelector("p")?.remove();
    await page.show(null);
    await settle(() => vi.advanceTimersByTime(1));
    expect(document.activeElement).toBe(panel.querySelector("button"));
    panel.remove();
  });

  it("goes to the tab when that is what was asked for", async () => {
    const row = aHeldRow();
    await openRows(row);
    await page.press("finishedOpenGoToTab", "t1");
    expect(onDismiss).toHaveBeenCalledTimes(1);
    expect(onGoToTab).toHaveBeenCalledWith(row);
  });
});
