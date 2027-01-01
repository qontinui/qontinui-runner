/**
 * The orders this window gave while closing was paused: to let it go on, and to
 * open again what was closed with work left. Kept outside the list, which is put
 * away while a question about one of them is on the screen.
 */

import { useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { describeThrown } from "@/lib/utils";
import type { ReopenResult } from "../sessionReopen";
import type { ClosedSession } from "../sessionOrgTypes";
import { closeOrders } from "./closeOrders";
import type { ClosingList } from "./closingList";
import { closingList } from "./closingStore";
import { DAY_MS } from "./pageWords";
import { isPaused, LET_GO_ON } from "./pauseWords";
import type { ReadState } from "./readStore";

/** An order that runs, or what came of it when that has to be said. */
export type OrderState = { kind: "running" } | { kind: "said"; text: string };

export interface PauseOrders {
  letGoOn: OrderState | null;
  /** When the runner took the order to let closing go on, until its list says so. */
  wentOnAt: number | null;
  /** By the session. */
  reopened: ReadonlyMap<string, OrderState>;
}

/** What the runner answers (`let_closing_go_on`). */
type Answer = { result: "goes_on"; at: number } | { result: "changed" } | { result: "not_paused" };

function asSentence(text: string): string {
  const begun = text.charAt(0).toUpperCase() + text.slice(1);
  return /[.!?]$/.test(begun) ? begun : `${begun}.`;
}

const NONE: PauseOrders = { letGoOn: null, wentOnAt: null, reopened: new Map() };

export function createPauseOrders({
  list,
  order,
}: {
  list: Pick<typeof closingList, "read">;
  /** Tells the runner what the person saw. */
  order: (seen: unknown) => Promise<Answer>;
}) {
  let orders = NONE;
  const listeners = new Set<() => void>();
  const publish = (next: Partial<PauseOrders>) => {
    orders = { ...orders, ...next };
    for (const listener of listeners) listener();
  };
  const say = (text: string) => publish({ letGoOn: { kind: "said", text } });
  /** The first read may have begun before the order was answered. */
  const readAgain = async () => {
    await list.read();
    return list.read();
  };
  const sayReopened = (sessionKey: string, state: OrderState) =>
    publish({ reopened: new Map(orders.reopened).set(sessionKey, state) });

  return {
    all: () => orders,
    subscribe: (listener: () => void) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    /** `shown`: the list the person had before them. The order covers nothing else. */
    letGoOn: async ({ closing, falseCloses }: ClosingList): Promise<void> => {
      if (orders.letGoOn?.kind === "running") return;
      publish({ letGoOn: { kind: "running" } });
      const closes = falseCloses.map(({ claudeSessionId, reasons }) => ({
        claudeSessionId,
        reasons,
      }));
      let answer: Answer;
      try {
        answer = await order({ since: closing.since, source: closing.source, closes });
      } catch (e) {
        say(asSentence(LET_GO_ON.failed(describeThrown(e, "the runner gave no reason"))));
        void list.read();
        return;
      }
      if (answer.result === "goes_on") {
        publish({ letGoOn: null, wentOnAt: answer.at });
        if ((await readAgain()) !== null) publish({ wentOnAt: null });
        return;
      }
      const fresh = await readAgain();
      if (answer.result === "not_paused") say(LET_GO_ON.notPaused);
      else say(fresh === null ? LET_GO_ON.changedUnread : LET_GO_ON.changed);
    },
    reopen: async (
      entry: ClosedSession,
      reopen: (entry: ClosedSession) => Promise<ReopenResult>,
    ): Promise<void> => {
      const { sessionKey } = entry;
      if (orders.reopened.get(sessionKey)?.kind === "running") return;
      sayReopened(sessionKey, { kind: "running" });
      const detail = await reopen(entry).then(
        (result) => result.detail,
        (e: unknown) => `not reopened: ${describeThrown(e, "no reason was given")}`,
      );
      sayReopened(sessionKey, { kind: "said", text: asSentence(detail) });
    },
    /** For whoever showed what came of them, once that is put away. */
    forgetSaid: () => {
      const running = [...orders.reopened].filter(([, state]) => state.kind === "running");
      publish({
        letGoOn: orders.letGoOn?.kind === "running" ? orders.letGoOn : null,
        reopened: new Map(running),
      });
    },
  };
}

export const pauseOrders = createPauseOrders({
  list: closingList,
  order: (seen) => invoke<Answer>("let_closing_go_on", { seen }),
});

/** What came of the orders given in the list, once the list is put away. */
export function forgetWhatWasSaid(): void {
  closeOrders.forgetSettled();
  pauseOrders.forgetSaid();
}

export function usePauseOrders(): PauseOrders {
  return useSyncExternalStore(pauseOrders.subscribe, pauseOrders.all, pauseOrders.all);
}

/**
 * The list as it is since the order to let closing go on, which the runner took
 * before the list was read again. A pause that began later stands.
 */
export function afterTheOrder(
  read: ReadState<ClosingList>,
  { wentOnAt }: PauseOrders,
): ReadState<ClosingList> {
  if (read.kind !== "read" || wentOnAt === null) return read;
  const { closing } = read.value;
  const since = closing.since ?? Infinity;
  const ended = isPaused(closing) && since <= wentOnAt;
  return {
    kind: "read",
    value: {
      ...read.value,
      letGoOnAt: wentOnAt,
      ...(ended ? { closing: { state: "on", source: null, since: null }, falseCloses: [] } : {}),
    },
  };
}

/**
 * When a person let closing go on, while that is worth a line: for a day. The
 * runner looks a second time at every close within that day, so an order that
 * was a mistake shows itself by then, as a new pause.
 */
export function wentOnLately({ closing, letGoOnAt }: ClosingList, now: number): number | null {
  const lately = letGoOnAt !== null && now - letGoOnAt < DAY_MS;
  return lately && closing.state === "on" ? letGoOnAt : null;
}
