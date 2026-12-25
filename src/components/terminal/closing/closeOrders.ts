/**
 * The orders this window gave to close a finished tab, and how each one went.
 * Kept outside the list, so that an answer is not lost when the list is closed
 * before it comes.
 */

import { useSyncExternalStore } from "react";
import { closeOnRequest, type CloseResult, type CloseState } from "./closeOnRequest";
import type { ClosingList, ClosingRow } from "./closingList";
import { closingList } from "./closingStore";
import { CLOSE_ANYWAY, heldReason } from "./pageWords";

export interface CloseOrder {
  /** The session as it was listed when the order was given. */
  row: ClosingRow;
  /** The same as the list had it right before the order went out, if it did. */
  checked: ClosingRow | undefined;
  state: CloseState;
}

/** The last order for each tab, by the tab's id, the one with the latest news last. */
export type CloseOrders = ReadonlyMap<string, CloseOrder>;

/**
 * Why a tab must not be closed on what the confirmation named; null = go ahead.
 * Something new can start in it while somebody reads.
 */
export function objectionTo(shown: ClosingRow, fresh: ClosingList | null): CloseResult | null {
  if (fresh === null || fresh.rows === null) {
    return { kind: "not_closed", text: CLOSE_ANYWAY.unread };
  }
  const current = rowOf(shown, fresh);
  if (current === undefined) return { kind: "gone", text: CLOSE_ANYWAY.over };
  if (!isSameFinish(current, shown)) return { kind: "not_closed", text: CLOSE_ANYWAY.workedAgain };
  // By the sentence, not by the word: two words can stand for the same thing.
  const told = shown.reasons.map((word) => heldReason(word).says);
  const unseen = current.reasons
    .map(heldReason)
    .find(({ says, endsWithTab }) => endsWithTab !== null && !told.includes(says));
  return unseen === undefined
    ? null
    : { kind: "not_closed", text: CLOSE_ANYWAY.somethingNew(unseen) };
}

function rowOf({ terminalId }: ClosingRow, list: ClosingList | null): ClosingRow | undefined {
  return list?.rows?.find((row) => row.terminalId === terminalId);
}

function isSameFinish(a: ClosingRow, b: ClosingRow): boolean {
  return a.claudeSessionId === b.claudeSessionId && a.finishedAt === b.finishedAt;
}

export function createCloseOrders({
  list,
  close,
}: {
  list: Pick<typeof closingList, "read" | "state">;
  close: typeof closeOnRequest;
}) {
  let orders: CloseOrders = new Map();
  const underWay = new Map<string, Promise<CloseResult>>();
  const listeners = new Set<() => void>();

  const publish = (next: CloseOrders) => {
    orders = next;
    for (const listener of listeners) listener();
  };
  const say = (row: ClosingRow, state: CloseState, checked?: ClosingRow) => {
    const next = new Map(orders);
    next.delete(row.terminalId);
    publish(next.set(row.terminalId, { row, checked, state }));
  };

  const carryOut = async (row: ClosingRow, anyway: boolean): Promise<CloseResult> => {
    say(row, { kind: "closing" });
    const known = list.state();
    const byItself = known.kind === "read" && known.value.closing.state === "on";
    const fresh = anyway ? await list.read() : null;
    const objection = anyway ? objectionTo(row, fresh) : null;
    const result = objection ?? (await close(row.terminalId, { anyway, byItself }));
    underWay.delete(row.terminalId);
    say(row, result, rowOf(row, fresh));
    void list.read();
    return result;
  };

  return {
    all: () => orders,
    subscribe: (listener: () => void) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    /** One order for a tab at a time: a second one waits for the first. */
    give: (row: ClosingRow, { anyway }: { anyway: boolean }): Promise<CloseResult> => {
      const running = underWay.get(row.terminalId);
      if (running !== undefined) return running;
      const order = carryOut(row, anyway);
      underWay.set(row.terminalId, order);
      return order;
    },
    forgetSettled: () =>
      publish(new Map([...orders].filter(([, order]) => order.state.kind === "closing"))),
  };
}

export const closeOrders = createCloseOrders({ list: closingList, close: closeOnRequest });

export function useCloseOrders(): CloseOrders {
  return useSyncExternalStore(closeOrders.subscribe, closeOrders.all, closeOrders.all);
}

/**
 * The order that speaks about this session as it is listed now. One given
 * before the session worked and finished again says nothing about it, unless
 * that is what the second look found: then the line says so.
 */
export function orderFor(orders: CloseOrders, row: ClosingRow): CloseOrder | undefined {
  const order = orders.get(row.terminalId);
  if (order === undefined) return undefined;
  const speaks =
    order.state.kind === "closing" ||
    isSameFinish(order.row, row) ||
    (order.checked !== undefined && isSameFinish(order.checked, row));
  return speaks ? order : undefined;
}

/** Whether the order ended the tab. The runner drops it from its list only on its next look. */
export function isOver(state: CloseState | undefined): boolean {
  return state?.kind === "closed" || state?.kind === "gone" || state?.kind === "outlived";
}
