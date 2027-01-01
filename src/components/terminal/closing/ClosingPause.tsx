/**
 * At the top of the list while closing is paused: what was closed with work left,
 * the way back into it, and a person's order to let closing go on.
 */

import { useLayoutEffect, useRef, type ReactNode } from "react";
import { hasNoWayBack, type ReopenResult } from "../sessionReopen";
import type { ClosedSession } from "../sessionOrgTypes";
import { sessionOrgControlAttrs, type SessionOrgControlName } from "../sessionOrgControls";
import type { ClosingList, FalseClose } from "./closingList";
import { pauseOrders, wentOnLately, type OrderState, type PauseOrders } from "./pauseOrders";
import { isPaused, LET_GO_ON, OPEN_AGAIN, whatItEnded, whoLiftsThePause } from "./pauseWords";

export interface ReopenDoor {
  reopen: (entry: ClosedSession) => Promise<ReopenResult>;
  /** Whether it runs in this runner. */
  isOpen: (entry: ClosedSession) => boolean;
  goToTab: (entry: ClosedSession) => void;
}

/** Stays in the keyboard's order while its order runs, so that the focus is not lost. */
function OrderButton({
  name,
  itemId,
  running,
  onPress,
  children,
}: {
  name: SessionOrgControlName;
  itemId?: string;
  running: boolean;
  onPress: () => void;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      {...sessionOrgControlAttrs(name, itemId)}
      aria-disabled={running || undefined}
      onClick={() => !running && onPress()}
      className="shrink-0 rounded border border-[#3b4261] px-1.5 py-0.5 font-medium text-[#c0caf5] hover:bg-[#2a2d3d] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[#7aa2f7] aria-disabled:cursor-default aria-disabled:opacity-60"
    >
      {children}
    </button>
  );
}

function ClosedTab({
  close,
  order,
  door,
  listUnread,
  now,
}: {
  close: FalseClose;
  order: OrderState | undefined;
  door: ReopenDoor;
  listUnread: boolean;
  now: number;
}) {
  const entry = close.closedSession;
  const running = order?.kind === "running";
  const isOpen = entry !== null && !running && door.isOpen(entry);
  let way: ReactNode;
  if (entry === null) way = <span>{listUnread ? OPEN_AGAIN.unread : OPEN_AGAIN.noRecord}</span>;
  else if (isOpen) {
    way = (
      <>
        <span>{OPEN_AGAIN.isOpen}</span>{" "}
        <OrderButton
          name="finishedOpenReopen"
          itemId={close.claudeSessionId}
          running={false}
          onPress={() => door.goToTab(entry)}
        >
          {OPEN_AGAIN.goToTab}
        </OrderButton>
      </>
    );
  } else if (hasNoWayBack(entry)) way = <span>{OPEN_AGAIN.noRecord}</span>;
  else {
    way = (
      <OrderButton
        name="finishedOpenReopen"
        itemId={close.claudeSessionId}
        running={running}
        onPress={() => void pauseOrders.reopen(entry, door.reopen)}
      >
        {running ? OPEN_AGAIN.running : OPEN_AGAIN.button}
      </OrderButton>
    );
  }
  return (
    <li className="leading-5">
      <strong className="font-semibold text-[#c0caf5]">{close.name}</strong>,{" "}
      {whatItEnded(close, now)} {way}
      <span role="status" className="block text-[#e0af68] empty:hidden">
        {order?.kind === "said" && !isOpen ? order.text : ""}
      </span>
    </li>
  );
}

interface ClosingPauseProps {
  list: ClosingList;
  orders: PauseOrders;
  /** How many finished sessions are still open. */
  waiting: number;
  door: ReopenDoor;
  now: number;
}

export function ClosingPause({ list, orders, waiting, door, now }: ClosingPauseProps) {
  const paused = isPaused(list.closing);
  const wentOn = wentOnLately(list, now);
  const running = orders.letGoOn?.kind === "running";
  const said = orders.letGoOn?.kind === "said" ? orders.letGoOn.text : null;

  const result = useRef<HTMLParagraphElement>(null);
  const hadFocus = useRef(false);
  // The button goes with the pause. The keyboard goes on to what came of it.
  useLayoutEffect(() => {
    if (!hadFocus.current || paused) return;
    hadFocus.current = false;
    if (document.activeElement === document.body) result.current?.focus();
  }, [paused]);

  return (
    <div className={`px-3 text-[11px] text-[#a9b1d6] ${paused ? "pb-2" : ""}`}>
      {paused && (
        <div
          {...sessionOrgControlAttrs("finishedOpenPause")}
          onFocus={() => (hadFocus.current = true)}
          onBlur={(event) => {
            // Without a next one the button itself may be what went away.
            if (event.relatedTarget !== null) hadFocus.current = false;
          }}
          className="mt-1.5 space-y-1.5 border-l-2 border-[#e0af68] pl-2"
        >
          {list.falseCloses.length > 0 && (
            <ul className="scrollbar-dark max-h-40 space-y-1 overflow-y-auto p-0.5">
              {list.falseCloses.map((close) => (
                <ClosedTab
                  key={close.claudeSessionId}
                  close={close}
                  order={orders.reopened.get(close.claudeSessionId)}
                  door={door}
                  listUnread={list.closedListUnread}
                  now={now}
                />
              ))}
            </ul>
          )}
          <p>{whoLiftsThePause(waiting, list.closing, now)}</p>
          <div className="flex items-start gap-2">
            <OrderButton
              name="finishedOpenLetGoOn"
              running={running}
              onPress={() => void pauseOrders.letGoOn(list)}
            >
              {running ? LET_GO_ON.running : LET_GO_ON.button}
            </OrderButton>
            <p>{LET_GO_ON.means}</p>
          </div>
        </div>
      )}
      <p
        ref={result}
        role="status"
        tabIndex={-1}
        className={`pt-1.5 focus:outline-none empty:hidden ${said === null ? "text-[#c0caf5]" : "text-[#e0af68]"}`}
      >
        {said ?? (wentOn === null ? "" : LET_GO_ON.done(wentOn, now))}
      </p>
    </div>
  );
}
