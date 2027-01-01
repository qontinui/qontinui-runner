/**
 * How many finished sessions are still open, in one line above the session list.
 *
 * Only what waits for a person is amber. A session that closes by itself is
 * nobody's task, so the line about it is as quiet as a caption.
 */

import { AlertTriangle, CheckCircle2 } from "lucide-react";
import { sessionOrgControlAttrs } from "../sessionOrgControls";
import { useCloseOrders, type CloseOrders } from "./closeOrders";
import type { ClosingList } from "./closingList";
import { closingList } from "./closingStore";
import { countOpen, openTabs } from "./openTabs";
import { counted } from "./pageWords";
import { afterTheOrder, usePauseOrders } from "./pauseOrders";
import { isPaused, pausedLine } from "./pauseWords";
import { useReadState, type ReadState } from "./readStore";
import { useMinuteClock } from "./useMinuteClock";

export interface BannerLine {
  text: string;
  tone: "asks" | "held" | "quiet";
  /** The button that opens the list. Null when there is nothing to list. */
  button: "Show them" | "See it" | null;
}

/** Null when there is nothing to say. A failed read is not "none". */
export function bannerLine(
  read: ReadState<ClosingList>,
  orders: CloseOrders,
  now: number,
): BannerLine | null {
  if (read.kind === "reading") return null;
  if (read.kind === "unread") {
    return {
      text: "Which finished sessions are still open could not be read.",
      tone: "quiet",
      button: null,
    };
  }
  const { closing, finishedOpen, rows } = read.value;
  // Also when none is open: the tab that was closed is what to look at.
  if (isPaused(closing)) {
    return { text: pausedLine(read.value, now), tone: "asks", button: "See it" };
  }
  const { open, held, needPerson } =
    rows === null
      ? { open: finishedOpen, held: finishedOpen, needPerson: 0 }
      : countOpen(openTabs(read.value, orders, now), closing);
  if (open === 0) return null;
  const sessions = counted(open, "finished session");
  if (held === 0) {
    return {
      text: `${sessions} ${open === 1 ? "closes by itself" : "close by themselves"}`,
      tone: "quiet",
      button: "Show them",
    };
  }
  const need = needPerson === 0 ? "" : `, ${needPerson} ${needPerson === 1 ? "needs" : "need"} you`;
  return {
    text: `${sessions} ${open === 1 ? "is" : "are"} still open${need}`,
    tone: needPerson > 0 ? "asks" : "held",
    button: "Show them",
  };
}

const TONE: Record<BannerLine["tone"], string> = {
  asks: "text-[#e0af68] bg-[#e0af68]/5",
  held: "text-[#a9b1d6]",
  quiet: "text-[#565f89]",
};

export function FinishedOpenBanner({ onShow }: { onShow: () => void }) {
  const read = afterTheOrder(useReadState(closingList), usePauseOrders());
  const line = bannerLine(read, useCloseOrders(), useMinuteClock());
  if (line === null) return null;
  const Icon = line.tone === "asks" ? AlertTriangle : CheckCircle2;
  return (
    <div
      {...sessionOrgControlAttrs("finishedOpen")}
      data-tone={line.tone}
      className={`flex items-center gap-2 px-3 py-1 text-[10px] border-b border-[#2a2d3d] ${TONE[line.tone]}`}
    >
      {line.button !== null && <Icon className="w-3 h-3 shrink-0" aria-hidden />}
      <span
        className={`min-w-0 flex-1 ${line.button === "See it" ? "" : "truncate"}`}
        title={line.text}
      >
        {line.text}
      </span>
      {line.button !== null && (
        <button
          type="button"
          {...sessionOrgControlAttrs("finishedOpenShow")}
          onClick={onShow}
          className="px-1.5 py-0.5 rounded font-medium text-[#a9b1d6] hover:bg-[#2a2d3d] focus-visible:outline-2 focus-visible:outline-[#7aa2f7]"
          title={
            line.button === "See it"
              ? "See what was closed, open it again, and let closing go on"
              : "List them with what holds each one, and close one from there"
          }
        >
          {line.button}
        </button>
      )}
    </div>
  );
}
