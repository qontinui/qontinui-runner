/**
 * Recently closed: Chrome's recently closed tabs, for sessions. At the top of
 * the Previous view, newest first, each with what closed it, the last thing it
 * said, and Resume (which also puts it back in its group). A store that could
 * not be read says so rather than reading as "nothing was closed".
 */

import { useState } from "react";
import { RotateCcw } from "lucide-react";

import { clockTime } from "./closing/pageWords";
import { useMinuteClock } from "./closing/useMinuteClock";
import { sessionOrgControlAttrs } from "./sessionOrgControls";
import type { ClosedBy, ClosedSession } from "./sessionOrgTypes";
import { NO_WAY_RECORDED } from "./sessionReopen";
import type { RecentlyClosedView, ReopenResult } from "./useRecentlyClosed";

/** The store keeps up to two thousand of them, and most visits are about the last few. */
const SHOWN_AT_FIRST = 25;
const SHOWN_WITH_EACH_MORE = 100;

/** Fits into two lines even in a narrow panel, so there is never a rest to ask for. */
const SHORT_MESSAGE = 80;

const WHAT_CLOSED_IT: Readonly<Record<ClosedBy, string>> = {
  runner: "Closed by itself: finished, and nothing was left in it",
  // The runner has one door for a click, a command and the page in the browser.
  person: "Closed by hand or by a command",
  restart: "The runner was restarted",
  exited: "The session ended by itself",
};

const RESULT_COLOR: Record<ReopenResult["state"], string> = {
  done: "#9ece6a",
  "not-done": "#e0af68",
  unknown: "#565f89",
};

function ago(at: number, now: number): string {
  const m = Math.max(0, Math.round((now - at) / 60_000));
  if (m < 60) return `${m}m ago`;
  const h = Math.round(m / 60);
  return h < 48 ? `${h}h ago` : `${Math.round(h / 24)}d ago`;
}

export interface RecentlyClosedSectionProps {
  view: RecentlyClosedView;
  onReopen: (entry: ClosedSession) => Promise<ReopenResult>;
}

export function RecentlyClosedSection({ view, onReopen }: RecentlyClosedSectionProps) {
  const [most, setMost] = useState(SHOWN_AT_FIRST);
  const [more, setMore] = useState<"offered" | "reading" | "failed">("offered");
  const now = useMinuteClock();
  const { entries, total } = view;
  if (entries !== null && entries.length === 0) return null;

  const shown = entries?.slice(0, most) ?? [];
  const left = (total ?? 0) - shown.length;

  const showMore = async () => {
    const next = shown.length + SHOWN_WITH_EACH_MORE;
    if ((entries?.length ?? 0) < Math.min(next, total ?? 0)) {
      setMore("reading");
      setMore((await view.readMore(next)) ? "offered" : "failed");
    }
    setMost(next);
  };

  return (
    <div
      {...sessionOrgControlAttrs("recentlyClosed")}
      data-shown-count={entries === null ? "unknown" : shown.length}
      data-total-count={total ?? "unknown"}
      className="border-b border-[#2a2d3d]"
    >
      <div className="flex items-center gap-2 px-3 pt-2 pb-1">
        <h3
          className="text-[10px] font-medium text-[#565f89]"
          title="A closed session stays here for 14 days"
        >
          Recently closed
          {total !== null && <span className="ml-1 text-[#414868]">({total})</span>}
        </h3>
        <div className="flex-1 h-px bg-[#2a2d3d]" />
      </div>
      {entries === null ? (
        <p className="px-3 pb-2 text-[10px] text-[#565f89]" title={view.unknownReason ?? undefined}>
          Recently closed: unknown — {view.unknownReason}
        </p>
      ) : (
        <ul className="max-h-64 overflow-y-auto scrollbar-dark">
          {shown.map((entry) => (
            <ClosedEntry
              key={`${entry.sessionKey}:${entry.closedAt}`}
              entry={entry}
              now={now}
              openAgain={view.isOpenAgain(entry)}
              noWayBack={view.hasNoWayBack(entry)}
              onReopen={onReopen}
            />
          ))}
          {left > 0 && (
            <li className="flex items-center gap-2 px-3 py-1.5 text-[10px] text-[#565f89]">
              <button
                type="button"
                {...sessionOrgControlAttrs("recentlyClosedMore")}
                // Not `disabled` while it reads: that would take the focus away.
                aria-disabled={more === "reading" || undefined}
                onClick={() => {
                  if (more !== "reading") void showMore();
                }}
                className="px-1.5 py-0.5 rounded font-medium text-[#a9b1d6] hover:bg-[#2a2d3d]"
              >
                {more === "reading"
                  ? "Reading…"
                  : `Show ${Math.min(SHOWN_WITH_EACH_MORE, left)} more`}
              </button>
              {shown.length} of {total} shown
              {more === "failed" && ". The others could not be read."}
            </li>
          )}
        </ul>
      )}
    </div>
  );
}

function ClosedEntry({
  entry,
  now,
  openAgain,
  noWayBack,
  onReopen,
}: {
  entry: ClosedSession;
  now: number;
  /** It runs again in this runner. */
  openAgain: boolean;
  /** Nothing is known to resume it by. */
  noWayBack: boolean;
  onReopen: RecentlyClosedSectionProps["onReopen"];
}) {
  const [result, setResult] = useState<ReopenResult | "pending" | null>(null);
  const title = entry.title || entry.sessionKey;
  const whatClosedIt = entry.closedBy ? WHAT_CLOSED_IT[entry.closedBy] : undefined;
  const caption = openAgain ? "It is open again" : whatClosedIt;
  const busy = result === "pending";
  const noWay = !openAgain && noWayBack;
  return (
    <li data-session-key={entry.sessionKey} className="px-3 py-1 text-[11px]">
      <div className="flex items-center gap-2 min-w-0">
        <span className="truncate flex-1 text-[#a9b1d6]" title={title}>
          {title}
        </span>
        {!openAgain && (
          <span
            className="shrink-0 text-[10px] text-[#565f89]"
            title={clockTime(entry.closedAt, now) ?? undefined}
          >
            {ago(entry.closedAt, now)}
          </span>
        )}
        <button
          type="button"
          {...sessionOrgControlAttrs("recentlyClosedResume", entry.sessionKey)}
          disabled={noWay}
          // Not `disabled` while it runs: that would take the focus away.
          aria-disabled={busy || undefined}
          aria-label={openAgain ? `Go to the tab of “${title}”` : `Resume “${title}”`}
          title={
            openAgain
              ? "It runs in this runner"
              : noWay
                ? `Not possible: ${NO_WAY_RECORDED}`
                : "Resume it in a new tab, back in its group"
          }
          onClick={() => {
            if (busy) return;
            setResult("pending");
            void onReopen(entry).then(setResult);
          }}
          className="flex items-center gap-1 px-1.5 py-0.5 rounded text-[10px] text-[#9ece6a] hover:bg-[#9ece6a]/15 disabled:opacity-40 aria-disabled:opacity-40"
        >
          {!openAgain && <RotateCcw className="w-3 h-3" aria-hidden />}
          {openAgain ? "Go to its tab" : busy ? "Resuming…" : "Resume"}
        </button>
      </div>
      {caption !== undefined && <p className="text-[10px] text-[#565f89]">{caption}</p>}
      {entry.lastMessage && <LastMessage sessionKey={entry.sessionKey} text={entry.lastMessage} />}
      {/* There before the result is, or a screen reader would not say it. */}
      <div role="status">
        {result !== null && result !== "pending" && (
          <span
            className="block text-[10px] [overflow-wrap:anywhere]"
            data-reopen-state={result.state}
            style={{ color: RESULT_COLOR[result.state] }}
          >
            {result.detail}
          </span>
        )}
      </div>
    </li>
  );
}

/** Two lines at most until somebody asks for the rest. */
function LastMessage({ sessionKey, text }: { sessionKey: string; text: string }) {
  const [whole, setWhole] = useState(false);
  const quoted = `“${text.trim()}”`;
  const look = "text-[10px] text-[#a9b1d6] [overflow-wrap:anywhere]";
  if (text.length <= SHORT_MESSAGE && !text.includes("\n")) return <p className={look}>{quoted}</p>;
  return (
    <button
      type="button"
      {...sessionOrgControlAttrs("recentlyClosedMessage", sessionKey)}
      aria-expanded={whole}
      title={whole ? "Show less of its last message" : "Show its whole last message"}
      onClick={() => setWhole((was) => !was)}
      className={`block w-full text-left hover:text-[#c0caf5] ${look}`}
    >
      <span className={whole ? "block whitespace-pre-wrap" : "line-clamp-2"}>{quoted}</span>
    </button>
  );
}
