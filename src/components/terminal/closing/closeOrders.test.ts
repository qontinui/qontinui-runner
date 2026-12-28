/** Orders to close a finished tab: one at a time for a tab, and none on old news. */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { aHeldRow, aList, aRow, aRowLeftAlone, MINUTE, NOW } from "./closing.testkit";
import type { CloseResult } from "./closeOnRequest";
import { createCloseOrders, hasEnded, isOver, objectionTo, orderFor } from "./closeOrders";
import type { ClosingList } from "./closingList";
import { openTabs } from "./openTabs";
import type { ReadState } from "./readStore";

const CLOSED: CloseResult = { kind: "closed", text: "Closed 14:30." };

describe("closing a tab anyway, when the list says by then that", () => {
  const shown = aHeldRow({ reasons: ["unsent_text"] });
  const isNow = (...rows: ClosingList["rows"] & object) => objectionTo(shown, aList({ rows }));

  it("nothing has changed: go ahead", () => {
    expect(isNow(shown)).toBeNull();
    // Less than before, or a reason that ends nothing with the tab.
    expect(isNow({ ...shown, reasons: [] })).toBeNull();
    expect(isNow({ ...shown, reasons: ["unsent_text", "own_unsaved_work"] })).toBeNull();
  });

  it("the same thing holds it, in another word: go ahead", () => {
    const refused = aHeldRow({ reasons: ["exit_refused"] });
    const stuck = aList({ rows: [{ ...refused, reasons: ["exit_stuck"] }] });
    expect(objectionTo(refused, stuck)).toBeNull();
  });

  it("something new is in it that nobody was told about", () => {
    expect(isNow({ ...shown, reasons: ["unsent_text", "background_work"] })).toEqual({
      kind: "not_closed",
      text: "Not closed: something new is in the tab. A command, an agent or a monitor is still running. Look again before you close it.",
    });
    expect(isNow({ ...shown, reasons: ["moon_phase"] })?.kind).toBe("not_closed");
  });

  it("the session has worked and finished again, or another one is in the tab", () => {
    const again = { kind: "not_closed", text: expect.stringContaining("it has worked again") };
    expect(isNow({ ...shown, finishedAt: NOW })).toEqual(again);
    expect(isNow({ ...shown, claudeSessionId: "c2" })).toEqual(again);
  });

  const LEFT_ALONE =
    "Not closed: the runner leaves this tab alone. Another session runs in it by now, its session " +
    "is being moved to another account, or the runner keeps it running on purpose.";
  // Of the first three the runner says no more than that it leaves them alone.
  it.each([
    ["another session runs in it", { claudeSessionId: "c2" }, LEFT_ALONE],
    ["its session is being moved", {}, LEFT_ALONE],
    ["it is kept running on purpose", { finishedAt: NOW }, LEFT_ALONE],
    [
      "its user pressed “Hands off”",
      { reasons: ["overlord_exempt"] },
      "Not closed: its user keeps it open (“Hands off”).",
    ],
  ])("%s: leave it alone", (_, over, text) => {
    const { terminalId, claudeSessionId, finishedAt } = shown;
    const row = aRowLeftAlone({ terminalId, claudeSessionId, finishedAt, ...over });
    expect(isNow(row)).toEqual({ kind: "left_alone", text });
  });

  it("it is not open any more", () => {
    expect(isNow(aRow({ terminalId: "t2" }))?.kind).toBe("gone");
  });

  it("nothing: it could not be read, or the runner has not looked", () => {
    const unread = { kind: "not_closed", text: expect.stringContaining("could not be read") };
    expect(objectionTo(shown, null)).toEqual(unread);
    expect(objectionTo(shown, aList({ rows: null }))).toEqual(unread);
  });
});

describe("an order", () => {
  const row = aHeldRow();
  let state: ReadState<ClosingList>;
  const read = vi.fn<() => Promise<ClosingList | null>>();
  const close = vi.fn<() => Promise<CloseResult>>();
  const newOrders = () => createCloseOrders({ list: { read, state: () => state }, close });

  beforeEach(() => {
    vi.useFakeTimers({ now: NOW });
    state = { kind: "read", value: aList({ rows: [row] }) };
    read.mockReset().mockResolvedValue(aList({ rows: [row] }));
    close.mockReset().mockResolvedValue(CLOSED);
  });
  afterEach(() => void vi.useRealTimers());

  it("is under way until the answer is there, and the list is read again after it", async () => {
    const orders = newOrders();
    const heard: (string | undefined)[] = [];
    orders.subscribe(() => heard.push(orders.all().get("t1")?.state.kind));
    expect(await orders.give(row, { anyway: false })).toBe(CLOSED);
    expect(heard).toEqual(["closing", "closed"]);
    expect(read).toHaveBeenCalledTimes(1);
  });

  it("is given once: who presses again waits for the same answer", async () => {
    const orders = newOrders();
    const both = [orders.give(row, { anyway: false }), orders.give(row, { anyway: true })];
    expect(await Promise.all(both)).toEqual([CLOSED, CLOSED]);
    expect(close).toHaveBeenCalledTimes(1);
    // After the answer it can be given again.
    await orders.give(row, { anyway: false });
    expect(close).toHaveBeenCalledTimes(2);
  });

  it("to close anyway looks first, and sends nothing when there is an objection", async () => {
    read.mockResolvedValue(null);
    const result = await newOrders().give(row, { anyway: true });
    expect(result.kind).toBe("not_closed");
    expect(close).not.toHaveBeenCalled();
  });

  it("to close anyway is not sent to a tab that is left alone by then", async () => {
    for (const reasons of [[], ["overlord_exempt"]]) {
      read.mockResolvedValue(
        aList({ rows: [{ ...aRowLeftAlone(), terminalId: row.terminalId, reasons }] }),
      );
      expect((await newOrders().give(row, { anyway: true })).kind).toBe("left_alone");
    }
    expect(close).not.toHaveBeenCalled();
  });

  it("to close anyway is sent as one, with the session it is about", async () => {
    await newOrders().give(row, { anyway: true });
    expect(close).toHaveBeenCalledWith(row, { anyway: true, byItself: true });
  });

  it("does not promise a close by itself unless this computer is known to do that", async () => {
    const byItself = async () => {
      await newOrders().give(row, { anyway: false });
      return close.mock.lastCall;
    };
    expect(await byItself()).toEqual([row, { anyway: false, byItself: true }]);
    const off = { state: "off", source: "setting", since: null };
    state = { kind: "read", value: aList({ rows: [row], closing: off }) };
    expect(await byItself()).toEqual([row, { anyway: false, byItself: false }]);
    state = { kind: "unread" };
    expect(await byItself()).toEqual([row, { anyway: false, byItself: false }]);
  });

  it("says nothing about the session once it has worked and finished again", async () => {
    const orders = newOrders();
    await orders.give(row, { anyway: false });
    expect(orderFor(orders.all(), row, NOW)?.state).toBe(CLOSED);
    expect(orderFor(orders.all(), { ...row, finishedAt: NOW }, NOW)).toBeUndefined();
  });

  it("says why it was not given to the session that the second look found", async () => {
    const again = { ...row, finishedAt: NOW };
    read.mockResolvedValue(aList({ rows: [again] }));
    const orders = newOrders();
    const result = await orders.give(row, { anyway: true });
    expect(result).toMatchObject({ text: expect.stringContaining("it has worked again") });
    expect(orderFor(orders.all(), again, NOW)?.state).toBe(result);
    expect(orderFor(orders.all(), { ...row, finishedAt: NOW + 1 }, NOW)).toBeUndefined();
  });

  it("speaks about its tab as long as it is under way", () => {
    close.mockReturnValue(new Promise(() => {}));
    const orders = newOrders();
    void orders.give(row, { anyway: false });
    expect(orderFor(orders.all(), { ...row, finishedAt: NOW }, NOW)?.state.kind).toBe("closing");
  });

  it("says nothing any more once the runner has long looked at the tab again", async () => {
    const orders = newOrders();
    await orders.give(row, { anyway: false });
    expect(orderFor(orders.all(), row, NOW + 4 * MINUTE)?.state).toBe(CLOSED);
    expect(orderFor(orders.all(), row, NOW + 5 * MINUTE)).toBeUndefined();
  });

  it("that was not sent because the tab was gone says nothing once it is listed again", async () => {
    read.mockResolvedValue(aList({ rows: [] }));
    const orders = newOrders();
    expect((await orders.give(row, { anyway: true })).kind).toBe("gone");
    expect(orderFor(orders.all(), row, NOW)).toBeUndefined();
    // As long as it is not listed, its line says what came of it.
    expect(openTabs(aList({ rows: [] }), orders.all(), NOW)).toMatchObject([
      { state: { kind: "gone" } },
    ]);
  });

  it("that closed its tab is not shown again, and the tab does not read as open", async () => {
    const orders = newOrders();
    await orders.give(row, { anyway: false });
    orders.forgetSettled();
    // The runner lists it until its next look, and then no more.
    const other = aRow({ terminalId: "t2" });
    for (const rows of [[row, other], [other]]) {
      const shown = openTabs(aList({ rows }), orders.all(), NOW);
      expect(shown.map((tab) => tab.row.terminalId)).toEqual(["t2"]);
    }
    vi.setSystemTime(NOW + 6 * MINUTE);
    orders.forgetSettled();
    expect(orders.all().size).toBe(0);
  });

  it("is forgotten when it is settled and its tab is there, not while it runs", async () => {
    close.mockResolvedValue({ kind: "not_closed", text: "Not closed." });
    const orders = newOrders();
    await orders.give(row, { anyway: false });
    close.mockReturnValue(new Promise(() => {}));
    void orders.give(aHeldRow({ terminalId: "t2" }), { anyway: false });
    orders.forgetSettled();
    expect([...orders.all().keys()]).toEqual(["t2"]);
  });
});

it("only a tab that is gone has ended, and one to be left alone is over too", () => {
  const kinds = [
    "closing",
    "closed",
    "gone",
    "outlived",
    "not_closed",
    "left_alone",
    "unknown",
  ] as const;
  const ended = ["closed", "gone", "outlived"];
  expect(kinds.filter((kind) => hasEnded({ kind, text: "" }))).toEqual(ended);
  expect(kinds.filter((kind) => isOver({ kind, text: "" }))).toEqual([...ended, "left_alone"]);
  expect(isOver(undefined)).toBe(false);
});
