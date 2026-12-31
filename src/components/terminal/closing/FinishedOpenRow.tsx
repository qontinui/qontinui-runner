/** One finished session that is still open: what holds it, who ends that, and a way to act. */

import { useLayoutEffect, useRef } from "react";
import { Loader2 } from "lucide-react";
import { sessionOrgControlAttrs } from "../sessionOrgControls";
import type { CloseState } from "./closeOnRequest";
import {
  leftAtFinish,
  moreAbout,
  nothingHolds,
  whatEndsWithTab,
  whatHolds,
  type ClosingRow,
  type ClosingSwitch,
} from "./closingList";
import { hasEnded, isOver } from "./closeOrders";
import type { OpenTab } from "./openTabs";
import { CLOSE_ANYWAY, clockTime, sinceWhen } from "./pageWords";

const BUTTON = "px-2 py-0.5 rounded text-[11px] whitespace-nowrap";
const PLAIN = `${BUTTON} text-[#a9b1d6] hover:bg-[#2a2d3d]`;
const ENDS_IT = `${BUTTON} text-[#f7768e] bg-[#f7768e]/15 hover:bg-[#f7768e]/25`;

const OUTCOME_COLOR: Record<CloseState["kind"], string> = {
  closing: "text-[#a9b1d6]",
  closed: "text-[#9ece6a]",
  gone: "text-[#a9b1d6]",
  outlived: "text-[#e0af68]",
  not_closed: "text-[#e0af68]",
  left_alone: "text-[#e0af68]",
  unknown: "text-[#e0af68]",
};

function facts(row: ClosingRow, byItself: boolean, pageName: string | null, now: number): string[] {
  const finished = row.reasons.includes("finish_taken_back")
    ? "finish taken back"
    : `finished ${clockTime(row.finishedAt, now)}`;
  const at = byItself && row.reasons.length > 0 ? clockTime(row.closesAt, now) : null;
  return [
    finished,
    ...(row.since !== null && row.reasons.length > 0 ? [`held ${sinceWhen(row.since, now)}`] : []),
    ...(pageName === null ? [] : [`on the page “${pageName}”`]),
    ...(at === null ? [] : [`closes by itself at ${at} if nothing changes`]),
  ];
}

/** Nothing holds it and closing is on: when it goes. */
function closesByItself(row: ClosingRow, now: number): string {
  const due = row.closesAt === null || row.closesAt <= now;
  return due
    ? "Nothing holds it. It is about to close by itself."
    : `Nothing holds it. It closes by itself at ${clockTime(row.closesAt, now)}.`;
}

export function FinishedOpenRow({
  tab: { row, state },
  closing,
  hostname,
  pageName,
  now,
  asked,
  onAsk,
  onClose,
  onGoToTab,
}: {
  tab: OpenTab;
  closing: ClosingSwitch;
  hostname: string;
  /** Null when the page is not known here. */
  pageName: string | null;
  now: number;
  /** The session as it was when "Close anyway" was pressed, while that asks. */
  asked: ClosingRow | null;
  onAsk: (row: ClosingRow | null) => void;
  onClose: (row: ClosingRow, how: { anyway: boolean }) => void;
  onGoToTab: (row: ClosingRow) => void;
}) {
  const action = useRef<HTMLButtonElement>(null);
  const reasons = whatHolds(row, closing);
  const more = moreAbout(row);
  const left = leftAtFinish(row);
  const free = nothingHolds(row);
  const quietEnough = row.closesAt === null || row.closesAt <= now;
  const over = isOver(state);
  const busy = state?.kind === "closing";
  const asking = asked !== null;

  // The question takes the focus and goes away with it. Without this somebody
  // who works with the keyboard would start again at the top of the list.
  const wasAsking = useRef(false);
  useLayoutEffect(() => {
    const isAnswered = wasAsking.current && !asking;
    wasAsking.current = asking;
    if (isAnswered && document.activeElement === document.body) action.current?.focus();
  }, [asking]);

  return (
    <li
      data-terminal-id={row.terminalId}
      data-decision={row.decision}
      data-order={state?.kind}
      className="px-3 py-1.5 text-[11px] border-b border-[#2a2d3d] last:border-b-0"
    >
      <div className="flex items-start gap-3">
        <div className="min-w-0 flex-1">
          <p
            className={`truncate font-medium ${reasons.length > 0 && !over ? "text-[#c0caf5]" : "text-[#a9b1d6]"}`}
            title={row.name}
          >
            {row.name}
          </p>
          <p className="text-[10px] text-[#565f89]">
            {facts(row, closing.state === "on", pageName, now).join(" · ")}
          </p>
          {!over &&
            reasons.map(({ says, endedBy, needsPerson }) => (
              <p key={says} className={needsPerson ? "text-[#e0af68]" : "text-[#c0caf5]"}>
                {says}. <span className="text-[#a9b1d6]">{endedBy}</span>
              </p>
            ))}
          {!over && reasons.length === 0 && (
            <p className="text-[#a9b1d6]">{closesByItself(row, now)}</p>
          )}
          {!over && more !== null && (
            <p className="text-[#a9b1d6] [overflow-wrap:anywhere]">{more}</p>
          )}
          {!over && left !== null && (
            <p className="text-[#565f89] [overflow-wrap:anywhere]">{left}</p>
          )}
          {state !== undefined && state.kind !== "closing" && (
            <p className={`font-medium ${OUTCOME_COLOR[state.kind]}`}>{state.text}</p>
          )}
        </div>
        {!hasEnded(state) && (
          <div className="flex shrink-0 items-center gap-1">
            <button
              type="button"
              {...sessionOrgControlAttrs("finishedOpenGoToTab", row.terminalId)}
              aria-label={`Go to the tab of “${row.name}”`}
              onClick={() => onGoToTab(row)}
              className={PLAIN}
            >
              Go to the tab
            </button>
            {!over && (!free || quietEnough) && (
              <button
                // One button for each of the two orders: the UI Bridge knows a
                // button by its node, and the two are not the same button.
                key={free ? "close" : "close-anyway"}
                ref={action}
                type="button"
                {...sessionOrgControlAttrs(
                  free ? "finishedOpenClose" : "finishedOpenCloseAnyway",
                  row.terminalId,
                )}
                aria-label={free ? `Close “${row.name}”` : `Close “${row.name}” anyway`}
                aria-expanded={free ? undefined : asking}
                // Not `disabled` while it runs: that would take the focus away.
                aria-disabled={busy || undefined}
                onClick={() => {
                  if (busy) return;
                  if (free) onClose(row, { anyway: false });
                  else onAsk(asking ? null : row);
                }}
                className={`${PLAIN} flex items-center gap-1 ${busy ? "cursor-progress opacity-60" : ""}`}
              >
                {busy && <Loader2 className="w-3 h-3 animate-spin" aria-hidden />}
                {busy ? "Closing…" : free ? "Close" : "Close anyway"}
              </button>
            )}
          </div>
        )}
      </div>
      {asked !== null && !over && !busy && (
        <CloseAnywayQuestion
          row={asked}
          hostname={hostname}
          onKeep={() => onAsk(null)}
          onConfirm={() => {
            onAsk(null);
            onClose(asked, { anyway: true });
          }}
        />
      )}
    </li>
  );
}

/** Names everything that ends with the tab before it is closed. */
function CloseAnywayQuestion({
  row,
  hostname,
  onKeep,
  onConfirm,
}: {
  row: ClosingRow;
  hostname: string;
  onKeep: () => void;
  onConfirm: () => void;
}) {
  const keep = useRef<HTMLButtonElement>(null);
  useLayoutEffect(() => keep.current?.focus(), []);
  const ending = whatEndsWithTab(row);
  const title = CLOSE_ANYWAY.title(row.name, hostname);
  return (
    <div
      role="group"
      aria-label={title}
      className="mt-1.5 rounded border border-[#f7768e]/35 bg-[#f7768e]/5 px-2.5 py-2 text-[#a9b1d6]"
    >
      <p className="font-medium text-[#c0caf5]">{title}</p>
      <p>{CLOSE_ANYWAY.stays}</p>
      <p className="mt-1 font-medium text-[#c0caf5]">{CLOSE_ANYWAY.endsWithIt}</p>
      <ul className="list-disc pl-4">
        {ending.length === 0 ? (
          <li>{CLOSE_ANYWAY.nothingEnds}</li>
        ) : (
          ending.map((what) => <li key={what}>{what}.</li>)
        )}
      </ul>
      <div className="mt-1.5 flex justify-end gap-2">
        <button
          type="button"
          {...sessionOrgControlAttrs("finishedOpenKeep", row.terminalId)}
          ref={keep}
          onClick={onKeep}
          className={PLAIN}
        >
          Keep it open
        </button>
        <button
          type="button"
          {...sessionOrgControlAttrs("finishedOpenCloseConfirm", row.terminalId)}
          onClick={onConfirm}
          className={ENDS_IT}
        >
          {CLOSE_ANYWAY.confirm}
        </button>
      </div>
    </div>
  );
}
