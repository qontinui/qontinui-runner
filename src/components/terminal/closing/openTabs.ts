/**
 * The finished sessions that are still open, as the window lists them: what the
 * runner says about each, and how the window's last order to close it went.
 */

import type { CloseState } from "./closeOnRequest";
import { isOver, orderFor, type CloseOrders } from "./closeOrders";
import {
  isLeftAlone,
  whatHolds,
  type ClosingList,
  type ClosingRow,
  type ClosingSwitch,
} from "./closingList";

export interface OpenTab {
  row: ClosingRow;
  /** How the last order to close it went, if there was one. */
  state: CloseState | undefined;
}

/** Those that need a person, then the others that are held, then the rest. */
function rank(row: ClosingRow, closing: ClosingSwitch): number {
  const reasons = whatHolds(row, closing);
  if (reasons.some((reason) => reason.needsPerson)) return 0;
  return reasons.length > 0 ? 1 : 2;
}

/**
 * What needs a person first, what closes by itself last, each the oldest finish
 * first. A tab with an order keeps the place it had when the order was given,
 * also when it is not listed any more, so that its line can say what came of it.
 */
export function openTabs(
  { rows, closing }: ClosingList,
  orders: CloseOrders,
  now: number,
): OpenTab[] {
  const listed = (rows ?? []).filter((row) => !isLeftAlone(row));
  const ids = new Set(listed.map((row) => row.terminalId));
  const noLongerListed = [...orders.values()].filter(
    ({ row, state }) => !ids.has(row.terminalId) && (state.kind === "closing" || isOver(state)),
  );
  return [
    ...listed.map((row) => ({ row, order: orderFor(orders, row, now) })),
    ...noLongerListed.map((order) => ({ row: order.row, order })),
  ]
    .filter(({ order }) => order?.read !== true)
    .map(({ row, order }) => {
      const asPlaced = order?.row ?? row;
      return { row, state: order?.state, asPlaced, rank: rank(asPlaced, closing) };
    })
    .sort((a, b) => a.rank - b.rank || a.asPlaced.finishedAt - b.asPlaced.finishedAt)
    .map(({ row, state }) => ({ row, state }));
}

/** How many are open, how many of them are held, and how many need a person. */
export function countOpen(tabs: readonly OpenTab[], closing: ClosingSwitch) {
  const ranks = tabs.filter(({ state }) => !isOver(state)).map(({ row }) => rank(row, closing));
  return {
    open: ranks.length,
    held: ranks.filter((r) => r < 2).length,
    needPerson: ranks.filter((r) => r === 0).length,
  };
}
