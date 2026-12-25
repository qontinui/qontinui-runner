/**
 * What "Close all finished" would close: this computer's sessions by its own
 * runner's list, the others' by the list the server keeps.
 */

import { isOver, type CloseOrders } from "./closeOrders";
import type { ClosingList, ClosingRow } from "./closingList";
import { openTabs } from "./openTabs";
import { counted } from "./pageWords";

/** This computer's finished sessions that are still open. Null when they are not known. */
export function ownToClose(list: ClosingList | null, orders: CloseOrders): ClosingRow[] | null {
  if (list === null || list.rows === null) return null;
  return openTabs(list, orders)
    .filter(({ state }) => !isOver(state))
    .map(({ row }) => row);
}

export interface ToClose {
  /** On this computer. Null when not known. */
  own: number | null;
  /** On the other computers. Null when not known. */
  elsewhere: number | null;
  /** There are more elsewhere than one read covers. */
  more: boolean;
  /** One of the two is being read. */
  reading: boolean;
}

/** "3 on this computer and 2 on other computers", as far as there are any. */
export function whereTheyAre(own: number, elsewhere: number): string {
  const parts = [
    ...(own > 0 ? [`${own} on this computer`] : []),
    ...(elsewhere > 0 ? [`${elsewhere} on other computers`] : []),
  ];
  return parts.join(" and ");
}

/** The button. A part that is not known never reads as "none". */
export function closeAllButton({ own, elsewhere, more, reading }: ToClose): {
  label: string;
  title: string;
  disabled: boolean;
} {
  const n = (own ?? 0) + (elsewhere ?? 0);
  const complete = own !== null && elsewhere !== null && !more;
  if (n > 0) {
    return {
      label: `Close all finished (${n}${complete ? "" : "+"})`,
      title:
        `Close ${counted(n, "finished session")}: ${whereTheyAre(own ?? 0, elsewhere ?? 0)}. ` +
        "What came of each one is said, and none is forced.",
      disabled: false,
    };
  }
  if (complete) {
    return {
      label: "Close all finished (0)",
      title: "No finished session is still open.",
      disabled: true,
    };
  }
  return reading
    ? {
        label: "Close all finished (…)",
        title: "Reading which finished sessions are still open…",
        disabled: true,
      }
    : {
        label: "Close all finished (?)",
        title: "Which finished sessions are still open is not known.",
        disabled: true,
      };
}
