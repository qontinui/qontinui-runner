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
import type { RecentlyClosedView, ReopenResult } from "./useRecentlyClosed";

/** The store keeps up to two thousand of them, and most visits are about the last few. */
const SHOWN_AT_FIRST = 25;
const SHOWN_WITH_EACH_MORE = 100;

/** Fits into two lines even in a narrow panel, so there is never a rest to ask for. */
const SHORT_MESSAGE = 80;

const WHAT_CLOSED_IT: Readonly<Record<ClosedBy, string>> = {
  runner: "Closed by itself: finished, and nothing was left in it",
  person: "Closed by you",
  restart: "The runner was restarted",
  exited: "Claude Code left by itself",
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
        <span
          className="text-[10px] font-medium text-[#565f89]"
          title="A closed session stays here for 14 days"
        >
          Recently closed
          {total !== null && <span className="ml-1 text-[#414868]">({total})</span>}
        </span>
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
  onReopen,
}: {
  entry: ClosedSession;
  now: number;
  onReopen: RecentlyClosedSectionProps["onReopen"];
}) {
  const [result, setResult] = useState<ReopenResult | "pending" | null>(null);
  const title = entry.title || entry.sessionKey;
  const whatClosedIt = entry.closedBy ? WHAT_CLOSED_IT[entry.closedBy] : undefined;
  return (
    <li data-session-key={entry.sessionKey} className="px-3 py-1 text-[11px]">
      <div className="flex items-center gap-2 min-w-0">
        <span className="truncate flex-1 text-[#a9b1d6]" title={title}>
          {title}
        </span>
        <span
          className="shrink-0 text-[10px] text-[#565f89]"
          title={clockTime(entry.closedAt, now) ?? undefined}
        >
          {ago(entry.closedAt, now)}
        </span>
        <button
          type="button"
          {...sessionOrgControlAttrs("recentlyClosedResume", entry.sessionKey)}
          disabled={entry.resumeCmd === null || result === "pending"}
          title={
            entry.resumeCmd === null
              ? "Closed with no resumable transcript"
              : "Resume it in a new tab, back in its group"
          }
          onClick={() => {
            setResult("pending");
            void onReopen(entry).then(setResult);
          }}
          className="flex items-center gap-1 px-1.5 py-0.5 rounded text-[10px] text-[#9ece6a] hover:bg-[#9ece6a]/15 disabled:opacity-40"
        >
          <RotateCcw className="w-3 h-3" />
          {result === "pending" ? "Resuming…" : "Resume"}
        </button>
      </div>
      {whatClosedIt !== undefined && <p className="text-[10px] text-[#565f89]">{whatClosedIt}</p>}
      {entry.lastMessage && <LastMessage sessionKey={entry.sessionKey} text={entry.lastMessage} />}
      {result !== null && result !== "pending" && (
        <span
          className="block text-[10px] [overflow-wrap:anywhere]"
          data-reopen-state={result.state}
          style={{ color: RESULT_COLOR[result.state] }}
        >
          {result.detail}
        </span>
      )}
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
