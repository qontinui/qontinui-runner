/** Which finished sessions the window lists, in which order, and how it counts them. */

import { describe, expect, it } from "vitest";

import {
  aHeldRow,
  aList,
  anOrder,
  aRow,
  aRowLeftAlone,
  HOUR,
  MINUTE,
  NOW,
} from "./closing.testkit";
import type { CloseState } from "./closeOnRequest";
import type { CloseOrders } from "./closeOrders";
import type { ClosingRow } from "./closingList";
import { countOpen, openTabs } from "./openTabs";

const needsYou = aHeldRow({ terminalId: "asks", finishedAt: NOW - HOUR });
const held = aHeldRow({ terminalId: "held", reasons: ["background_work"] });
const older = aHeldRow({
  terminalId: "older",
  reasons: ["repeating_schedule"],
  finishedAt: NOW - 9 * HOUR,
});
const free = aRow({ terminalId: "free", finishedAt: NOW - 20 * HOUR });
const mirror = aRow({ terminalId: "mirror", decision: "elsewhere", closesAt: null });

const ON = aList().closing;
const OFF = { state: "off", source: "setting", since: null };

const ordered = (row: ClosingRow, state: CloseState): CloseOrders =>
  new Map([[row.terminalId, anOrder(row, state)]]);
const ids = (rows: ClosingRow[], orders: CloseOrders = new Map()) =>
  openTabs(aList({ rows }), orders, NOW).map(({ row }) => row.terminalId);

describe("the list", () => {
  it("puts what needs a person first and what closes by itself last, the oldest first", () => {
    expect(ids([free, held, needsYou, older])).toEqual(["asks", "older", "held", "free"]);
  });

  it("leaves out what the runner does not decide about", () => {
    expect(ids([mirror, held])).toEqual(["held"]);
  });

  it("keeps the place of a tab while an order runs, and until its result was read", () => {
    const orders = ordered(needsYou, { kind: "closing" });
    // By now nothing holds it any more, so it would go to the end.
    const now = { ...needsYou, decision: "close", reasons: [] };
    expect(ids([now, held], orders)).toEqual(["asks", "held"]);
    // And now the runner does not list it any more.
    const closed = ordered(needsYou, { kind: "closed", text: "Closed 14:30." });
    expect(ids([held], closed)).toEqual(["asks", "held"]);
  });

  it("drops a tab that is not listed any more and was not closed by the order", () => {
    const orders = ordered(needsYou, { kind: "not_closed", text: "Not closed." });
    expect(ids([held], orders)).toEqual(["held"]);
  });

  it("does not show an old result on a session that finished again", () => {
    const orders = ordered(needsYou, { kind: "not_closed", text: "Not closed." });
    const [tab] = openTabs(aList({ rows: [{ ...needsYou, finishedAt: NOW }] }), orders, NOW);
    expect(tab.state).toBeUndefined();
  });
});

it("says of a tab why it was left alone, although it is on no list any more", () => {
  const alone = { kind: "left_alone", text: "Not closed." } as const;
  const list = aList({ rows: [aRowLeftAlone({ terminalId: held.terminalId })] });
  const tabs = openTabs(list, ordered(held, alone), NOW);
  expect(tabs).toEqual([{ row: held, state: alone }]);
  expect(countOpen(tabs, ON).open).toBe(0);
});

it("does not put a result of hours ago on a tab that is still open", () => {
  const orders = ordered(held, { kind: "not_closed", text: "It closes by itself at 14:31." });
  const stateAt = (now: number) => openTabs(aList({ rows: [held] }), orders, now)[0].state;
  expect(stateAt(NOW + MINUTE)).toBeDefined();
  expect(stateAt(NOW + 5 * HOUR)).toBeUndefined();
});

describe("the count", () => {
  const count = (rows: ClosingRow[], orders: CloseOrders = new Map(), closing = ON) =>
    countOpen(openTabs(aList({ rows, closing }), orders, NOW), closing);

  it("tells what needs a person, what is held and what closes by itself apart", () => {
    expect(count([needsYou, held, older, free, mirror])).toEqual({
      open: 4,
      held: 3,
      needPerson: 1,
    });
  });

  it("does not count a tab that was closed just now", () => {
    const orders = ordered(held, { kind: "closed", text: "Closed 14:30." });
    expect(count([held, free], orders)).toEqual({ open: 1, held: 0, needPerson: 0 });
  });

  it("everything is held where closing is off", () => {
    expect(count([free], new Map(), OFF)).toEqual({ open: 1, held: 1, needPerson: 0 });
  });
});
