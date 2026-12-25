/**
 * The finished sessions that are still open on this computer: what holds each
 * one, who ends that, and when it closes by itself.
 */

import { useRef, useState } from "react";
import * as Dialog from "@radix-ui/react-dialog";
import { X } from "lucide-react";
import { sessionOrgControlAttrs } from "../sessionOrgControls";
import { closeOrders, useCloseOrders, type CloseOrder } from "./closeOrders";
import {
  isKept,
  isLeftAlone,
  whyNotByItself,
  type ClosingList,
  type ClosingRow,
} from "./closingList";
import { closingList } from "./closingStore";
import { FinishedOpenRow } from "./FinishedOpenRow";
import { openTabs } from "./openTabs";
import { clockTime, closingIsPaused, counted } from "./pageWords";
import { useReadState, type ReadState } from "./readStore";
import { useMinuteClock } from "./useMinuteClock";

const THIS_COMPUTER = "this computer";

/** Whether tabs close by themselves here, and if not, who changes that. */
function howItCloses({ closing, hostname }: ClosingList, now: number): string {
  if (closing.state === "paused") {
    return closingIsPaused(hostname ?? THIS_COMPUTER, closing.since, now);
  }
  const stopped = whyNotByItself(closing);
  return stopped === null
    ? "A finished session closes by itself as soon as nothing holds its tab any more."
    : `${stopped.says}. ${stopped.endedBy}`;
}

/** What is said in place of the rows; null when they speak for themselves. */
function inPlaceOfRows(
  read: ReadState<ClosingList>,
  shown: number,
  below: number,
  now: number,
): string | null {
  if (read.kind === "reading") return "Reading which finished sessions are still open…";
  if (read.kind === "unread") {
    return "Which finished sessions are still open could not be read. It is tried again every half minute.";
  }
  const { finishedOpen, lastLook, rows } = read.value;
  if (rows === null) {
    const looked = clockTime(lastLook, now);
    const when =
      looked === null
        ? "has not looked at its tabs since it started"
        : `last looked at its tabs at ${looked}`;
    return `${counted(finishedOpen, "finished session")} ${finishedOpen === 1 ? "is" : "are"} still open. What holds them is not known: the runner ${when}.`;
  }
  if (shown > 0) return null;
  return below === 0
    ? "No finished session is still open."
    : "Apart from what is said below, no finished session is still open.";
}

/** The tabs in the runner's list that stand on no line here, in words. */
function notListed(alone: readonly ClosingRow[]): string[] {
  const kept = alone.filter(isKept).length;
  const others = alone.length - kept;
  const them = kept === 1 ? "it" : "them";
  return [
    ...(kept > 0
      ? [
          `You pressed “Hands off” for ${counted(kept, "finished session")}. The runner leaves ${them} open until you close ${them} or press that again.`,
        ]
      : []),
    ...(others > 0
      ? [
          `Left alone by the runner and not listed: ${counted(others, "finished session")} of another computer, on the move to another account, or kept running on purpose.`,
        ]
      : []),
  ];
}

/** For a screen reader: what came of the last order. */
function lastOutcome(orders: Iterable<CloseOrder>): string {
  const last = [...orders].at(-1);
  return last === undefined || last.state.kind === "closing"
    ? ""
    : `${last.row.name}: ${last.state.text}`;
}

interface FinishedOpenDialogProps {
  pages: readonly { id: string; name: string }[];
  onGoToTab: (row: ClosingRow) => void;
  onDismiss: () => void;
}

export function FinishedOpenDialog({ pages, onGoToTab, onDismiss }: FinishedOpenDialogProps) {
  const read = useReadState(closingList);
  const orders = useCloseOrders();
  const now = useMinuteClock();
  const [asked, setAsked] = useState<ClosingRow | null>(null);
  /** Who had the keyboard before, to give it back. */
  const before = useRef<Element | null>(null);

  const list = read.kind === "read" ? read.value : null;
  const hostname = list?.hostname ?? THIS_COMPUTER;
  const tabs = list === null ? [] : openTabs(list, orders);
  const below = notListed(list?.rows?.filter(isLeftAlone) ?? []);
  const instead = inPlaceOfRows(read, tabs.length, below.length, now);

  const dismiss = () => {
    closeOrders.forgetSettled();
    onDismiss();
  };

  return (
    <Dialog.Root open onOpenChange={(open) => !open && dismiss()}>
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-50 bg-black/50" />
        <Dialog.Content
          {...sessionOrgControlAttrs("finishedOpenList")}
          onOpenAutoFocus={() => {
            before.current = document.activeElement;
          }}
          onCloseAutoFocus={(event) => {
            event.preventDefault();
            if (before.current instanceof HTMLElement) before.current.focus();
          }}
          onEscapeKeyDown={(event) => {
            if (asked === null) return;
            event.preventDefault();
            setAsked(null);
          }}
          className="fixed left-1/2 top-1/2 z-50 flex max-h-[80vh] w-[calc(100vw-2rem)] max-w-2xl -translate-x-1/2 -translate-y-1/2 flex-col rounded-lg border border-[#2a2d3d] bg-[#13141f] shadow-xl focus:outline-none"
        >
          <div className="flex items-center gap-2 border-b border-[#2a2d3d] px-3 py-2">
            <Dialog.Title className="flex-1 truncate text-xs font-semibold text-[#c0caf5]">
              Finished sessions still open on {hostname}
            </Dialog.Title>
            <Dialog.Close
              {...sessionOrgControlAttrs("finishedOpenDone")}
              aria-label="Close this list"
              className="rounded p-0.5 text-[#565f89] hover:text-[#c0caf5]"
            >
              <X className="h-3.5 w-3.5" />
            </Dialog.Close>
          </div>
          <Dialog.Description className="px-3 pt-2 text-[11px] text-[#a9b1d6]">
            {list === null ? "" : howItCloses(list, now)}
          </Dialog.Description>
          <p role="status" className="sr-only">
            {lastOutcome(orders.values())}
          </p>
          {instead !== null && <p className="px-3 py-2 text-[11px] text-[#c0caf5]">{instead}</p>}
          {list !== null && tabs.length > 0 && (
            <ul className="scrollbar-dark mt-1 min-h-0 overflow-y-auto border-t border-[#2a2d3d]">
              {tabs.map((tab) => (
                <FinishedOpenRow
                  key={tab.row.terminalId}
                  tab={tab}
                  closing={list.closing}
                  hostname={hostname}
                  pageName={pages.find(({ id }) => id === tab.row.page)?.name ?? null}
                  now={now}
                  asked={asked?.terminalId === tab.row.terminalId ? asked : null}
                  onAsk={setAsked}
                  onClose={(row, how) => void closeOrders.give(row, how)}
                  onGoToTab={(row) => {
                    // The tab takes the keyboard, not the one who had it before.
                    before.current = null;
                    dismiss();
                    onGoToTab(row);
                  }}
                />
              ))}
            </ul>
          )}
          {below.length > 0 && (
            <div className="space-y-1 border-t border-[#2a2d3d] px-3 py-2 text-[10px] text-[#565f89]">
              {below.map((said) => (
                <p key={said}>{said}</p>
              ))}
            </div>
          )}
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
