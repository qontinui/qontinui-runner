/**
 * The finished sessions that are still open on this computer: what holds each
 * one, who ends that, and when it closes by itself.
 */

import { useLayoutEffect, useRef, useState, type RefObject } from "react";
import * as Dialog from "@radix-ui/react-dialog";
import { X } from "lucide-react";
import { placeOf, returnFocusTo, type Place } from "@/lib/focusReturn";
import { sessionOrgControlAttrs } from "../sessionOrgControls";
import { ClosingPause, type ReopenDoor } from "./ClosingPause";
import { closeOrders, isOver, useCloseOrders, type CloseOrders } from "./closeOrders";
import {
  isKept,
  isLeftAlone,
  whyNotByItself,
  type ClosingList,
  type ClosingRow,
} from "./closingList";
import { closingList } from "./closingStore";
import { FinishedOpenRow } from "./FinishedOpenRow";
import { countOpen, openTabs, type OpenTab } from "./openTabs";
import { clockTime, counted } from "./pageWords";
import { afterTheOrder, forgetWhatWasSaid, usePauseOrders } from "./pauseOrders";
import { isPaused, pausedHere } from "./pauseWords";
import { useReadState, type ReadState } from "./readStore";
import { useMinuteClock } from "./useMinuteClock";

const THIS_COMPUTER = "this computer";

/** Whether tabs close by themselves here, and if not, who changes that. */
function howItCloses(list: ClosingList, now: number): string {
  const { closing, hostname } = list;
  if (isPaused(closing)) return pausedHere(hostname ?? THIS_COMPUTER, list, now);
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
  // The count is right also before the runner has looked at its tabs.
  if (rows === null && finishedOpen > 0) {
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
          `Left alone by the runner and not listed: ${counted(others, "finished session")}. Another session runs in the tab by now, the session is being moved to another account, or the runner keeps it running on purpose.`,
        ]
      : []),
  ];
}

/** For a screen reader: what came of the last order, while its line says so too. */
function lastOutcome(tabs: readonly OpenTab[], orders: CloseOrders): string {
  const last = [...orders.keys()].at(-1);
  const tab = tabs.find(({ row }) => row.terminalId === last);
  return tab?.state === undefined || tab.state.kind === "closing"
    ? ""
    : `${tab.row.name}: ${tab.state.text}`;
}

/**
 * A line loses its buttons when its tab closes. The keyboard then goes on to the
 * next line that has one, and not back to the top of the list.
 */
function useFocusStaysInList() {
  const list = useRef<HTMLUListElement>(null);
  const done = useRef<HTMLButtonElement>(null);
  /** The line with the keyboard, and its place in the list. */
  const at = useRef<{ line: Element; index: number } | null>(null);

  useLayoutEffect(() => {
    if (at.current === null) return;
    const lines = [...(list.current?.children ?? [])];
    const index = lines.indexOf(at.current.line);
    if (index >= 0) at.current.index = index;
    if (document.activeElement !== document.body) return;
    const next = lines.slice(at.current.index).map((line) => line.querySelector("button"));
    (next.find((button) => button !== null) ?? done.current)?.focus();
  });

  const onFocusCapture = (event: { target: EventTarget }) => {
    const line = event.target instanceof Element ? event.target.closest("li") : null;
    const index = line === null ? -1 : [...(list.current?.children ?? [])].indexOf(line);
    at.current = line === null || index < 0 ? null : { line, index };
  };
  return { list, done, onFocusCapture };
}

interface FinishedOpenDialogProps {
  pages: readonly { id: string; name: string }[];
  onGoToTab: (row: ClosingRow) => void;
  /** The window's way to open a closed session again. */
  closed: ReopenDoor;
  onDismiss: () => void;
  /** A question is on the screen. It lies under this list, so the list makes way. */
  somethingAsks: boolean;
}

/** Keeps who had the keyboard before the list while the list makes way for a question. */
export function FinishedOpenDialog({ somethingAsks, ...list }: FinishedOpenDialogProps) {
  const beforeRef = useRef<Place>([]);
  const makesWayRef = useRef(somethingAsks);
  useLayoutEffect(() => {
    makesWayRef.current = somethingAsks;
  });
  return somethingAsks ? null : (
    <FinishedOpenList {...list} beforeRef={beforeRef} makesWayRef={makesWayRef} />
  );
}

interface FinishedOpenListProps extends Omit<FinishedOpenDialogProps, "somethingAsks"> {
  /** Who had the keyboard before, to give it back. */
  beforeRef: RefObject<Place>;
  /** Read once the list is gone: the question has the keyboard then. */
  makesWayRef: RefObject<boolean>;
}

function FinishedOpenList({
  pages,
  onGoToTab,
  closed,
  onDismiss,
  beforeRef,
  makesWayRef,
}: FinishedOpenListProps) {
  const ordered = usePauseOrders();
  const read = afterTheOrder(useReadState(closingList), ordered);
  const orders = useCloseOrders();
  const now = useMinuteClock();
  const [asked, setAsked] = useState<ClosingRow | null>(null);
  const { list: lines, done, onFocusCapture } = useFocusStaysInList();

  const list = read.kind === "read" ? read.value : null;
  const hostname = list?.hostname ?? THIS_COMPUTER;
  const tabs = list === null ? [] : openTabs(list, orders, now);
  const below = notListed(list?.rows?.filter(isLeftAlone) ?? []);
  const instead = inPlaceOfRows(read, tabs.length, below.length, now);

  // Without its line nobody sees the question. Kept, it would swallow an Escape,
  // and come back with the line.
  const canBeAsked = tabs.some(
    ({ row, state }) => row.terminalId === asked?.terminalId && !isOver(state),
  );
  if (asked !== null && !canBeAsked) setAsked(null);

  const dismiss = () => {
    forgetWhatWasSaid();
    onDismiss();
  };

  /** The tab takes the keyboard, not the one who had it before. */
  const leaveFor = (goThere: () => void) => {
    beforeRef.current = [];
    dismiss();
    goThere();
  };

  return (
    <Dialog.Root open onOpenChange={(open) => !open && dismiss()}>
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-50 bg-black/50" />
        <Dialog.Content
          {...sessionOrgControlAttrs("finishedOpenList")}
          onOpenAutoFocus={() => {
            if (beforeRef.current.length === 0) beforeRef.current = placeOf(document.activeElement);
          }}
          onCloseAutoFocus={(event) => {
            event.preventDefault();
            if (!makesWayRef.current) returnFocusTo(beforeRef.current);
          }}
          onEscapeKeyDown={(event) => {
            if (asked === null) return;
            event.preventDefault();
            setAsked(null);
          }}
          onFocusCapture={onFocusCapture}
          className="fixed left-1/2 top-1/2 z-50 flex max-h-[80vh] w-[calc(100vw-2rem)] max-w-2xl -translate-x-1/2 -translate-y-1/2 flex-col rounded-lg border border-[#2a2d3d] bg-[#13141f] shadow-xl focus:outline-none"
        >
          <div className="flex items-center gap-2 border-b border-[#2a2d3d] px-3 py-2">
            <Dialog.Title className="flex-1 truncate text-xs font-semibold text-[#c0caf5]">
              Finished sessions still open on {hostname}
            </Dialog.Title>
            <Dialog.Close
              {...sessionOrgControlAttrs("finishedOpenDone")}
              ref={done}
              aria-label="Close this list"
              className="rounded p-0.5 text-[#565f89] hover:text-[#c0caf5]"
            >
              <X className="h-3.5 w-3.5" />
            </Dialog.Close>
          </div>
          <Dialog.Description className="px-3 pt-2 text-[11px] text-[#a9b1d6]">
            {list === null ? "" : howItCloses(list, now)}
          </Dialog.Description>
          {list !== null && (
            <ClosingPause
              list={list}
              orders={ordered}
              waiting={list.rows === null ? list.finishedOpen : countOpen(tabs, list.closing).open}
              door={{ ...closed, goToTab: (entry) => leaveFor(() => closed.goToTab(entry)) }}
              now={now}
            />
          )}
          <p role="status" className="sr-only">
            {lastOutcome(tabs, orders)}
          </p>
          {instead !== null && <p className="px-3 py-2 text-[11px] text-[#c0caf5]">{instead}</p>}
          {list !== null && tabs.length > 0 && (
            <ul
              ref={lines}
              className="scrollbar-dark mt-1 min-h-0 overflow-y-auto border-t border-[#2a2d3d]"
            >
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
                  onGoToTab={(row) => leaveFor(() => onGoToTab(row))}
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
