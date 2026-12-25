/**
 * The orders this window gave to close a finished tab, and how each one went.
 * Kept outside the list, so that an answer is not lost when the list is closed
 * before it comes.
 */

import { useSyncExternalStore } from "react";
import { closeOnRequest, leftAlone, type CloseResult, type CloseState } from "./closeOnRequest";
import {
  isKept,
  isLeftAlone,
  LOOK_IS_OLD_AFTER_MS,
  type ClosingList,
  type ClosingRow,
} from "./closingList";
import { closingList } from "./closingStore";
import { CLOSE_ANYWAY, heldReason } from "./pageWords";

export interface CloseOrder {
  /** The session as it was listed when the order was given. */
  row: ClosingRow;
  /** The same as the list had it right before the order went out, if it did. */
  checked: ClosingRow | undefined;
  state: CloseState;
  /** When it was answered. Null while it runs. */
  settledAt: number | null;
  /** False when the second look stopped it before the runner heard of it. */
  sent: boolean;
  /**
   * What came of it was read. It is kept only because the runner lists a closed
   * tab until its next look: without it the tab would read as open again.
   */
  read: boolean;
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
  // Such a row carries no reasons, so nothing below would object to it.
  if (isLeftAlone(current)) return leftAlone(isKept(current) ? "overlord_exempt" : "elsewhere");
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
  const say = (order: Omit<CloseOrder, "read">) => {
    const next = new Map(orders);
    next.delete(order.row.terminalId);
    publish(next.set(order.row.terminalId, { ...order, read: false }));
  };

  const carryOut = async (row: ClosingRow, anyway: boolean): Promise<CloseResult> => {
    say({ row, checked: undefined, state: { kind: "closing" }, settledAt: null, sent: false });
    const known = list.state();
    const byItself = known.kind === "read" && known.value.closing.state === "on";
    const fresh = anyway ? await list.read() : null;
    const objection = anyway ? objectionTo(row, fresh) : null;
    const result = objection ?? (await close(row, { anyway, byItself }));
    underWay.delete(row.terminalId);
    say({
      row,
      checked: rowOf(row, fresh),
      state: result,
      settledAt: Date.now(),
      sent: objection === null,
    });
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
    /** For whoever showed the results, once they are put away. */
    forgetSettled: () => {
      const now = Date.now();
      const next = new Map<string, CloseOrder>();
      for (const [terminalId, order] of orders) {
        if (order.settledAt === null) next.set(terminalId, order);
        else if (order.sent && hasEnded(order.state) && isRecent(order, now)) {
          next.set(terminalId, { ...order, read: true });
        }
      }
      publish(next);
    },
  };
}

export const closeOrders = createCloseOrders({ list: closingList, close: closeOnRequest });

export function useCloseOrders(): CloseOrders {
  return useSyncExternalStore(closeOrders.subscribe, closeOrders.all, closeOrders.all);
}

/** Afterwards the runner has looked at the tab again, and its own word is newer. */
function isRecent({ settledAt }: CloseOrder, now: number): boolean {
  return settledAt === null || now - settledAt < LOOK_IS_OLD_AFTER_MS;
}

/**
 * The order that speaks about this session as it is listed now. One given
 * before the session worked and finished again says nothing about it, unless
 * that is what the second look found: then the line says so.
 */
export function orderFor(
  orders: CloseOrders,
  row: ClosingRow,
  now: number,
): CloseOrder | undefined {
  const order = orders.get(row.terminalId);
  if (order === undefined || !isRecent(order, now)) return undefined;
  // Not sent because the tab was not listed. It is, so that is wrong by now.
  if (!order.sent && order.state.kind === "gone") return undefined;
  const speaks =
    order.state.kind === "closing" ||
    isSameFinish(order.row, row) ||
    (order.checked !== undefined && isSameFinish(order.checked, row));
  return speaks ? order : undefined;
}

/** Whether the order ended the tab. The runner drops it from its list only on its next look. */
export function hasEnded(state: CloseState | undefined): boolean {
  return state?.kind === "closed" || state?.kind === "gone" || state?.kind === "outlived";
}

/** Whether there is nothing left to close here: the tab has ended, or it is to be left alone. */
export function isOver(state: CloseState | undefined): boolean {
  return hasEnded(state) || state?.kind === "left_alone";
}
