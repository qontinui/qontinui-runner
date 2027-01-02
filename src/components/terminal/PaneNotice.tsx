/**
 * Says why a pane lacks text, or shows old text. A small box over the terminal,
 * never written into it: the picture painted later would cover it.
 */

import { useEffect, useState } from "react";
import { X } from "lucide-react";

/** What `TerminalInstance` knows about its text. */
export interface PaneFacts {
  /** The pane is filled, and takes part in all that follows. */
  ready: boolean;
  /** Why the display could not be started. */
  displayError?: string;
  /** This window does not hear new output. */
  deaf: boolean;
  /** `late`: the pane goes on without its history, which is still on its way. */
  history: "expected" | "late" | "missing";
  /** Why the history could not be read. */
  historyError?: string;
}

export const NOTHING_KNOWN: PaneFacts = { ready: false, deaf: false, history: "expected" };

/**
 * A pane that is on screen for this long and not ready says so. A moment more
 * than the pane waits for its history, so that it does not say first that all
 * text is late, and then that only the older text is.
 */
const SLOW_MS = 5_050;
/** After this long it also says since when, and offers to try again. */
const LONG_MS = 60_000;

type Trouble = "display" | "deaf" | "slow" | "history-late" | "history-missing";

const TEXT: Record<Trouble, string> = {
  display: "The text of this session can't be shown here. This does not stop your session.",
  deaf: "New text does not arrive here. What you see may be old. This does not stop your session.",
  slow: "The text of this session is taking longer than usual to load. Waiting does not stop your session.",
  "history-late": "Older text of this session is still loading.",
  "history-missing": "Older text of this session could not be loaded.",
};

/** One box at a time: the first that holds. */
function troubleOf(facts: PaneFacts, slow: boolean): Trouble | null {
  if (facts.displayError !== undefined) return "display";
  if (facts.deaf) return "deaf";
  if (!facts.ready && slow) return "slow";
  if (facts.history === "missing") return "history-missing";
  return facts.history === "late" ? "history-late" : null;
}

/** `14:02` */
const timeOf = (ms: number) =>
  new Date(ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });

interface PaneNoticeProps {
  terminalId: string;
  /** The pane is on screen. */
  visible: boolean;
  facts: PaneFacts;
  /** How often the pane was built again. */
  reloads: number;
  onReload: () => void;
  belowFindBar: boolean;
}

/** The box stands in a region that is always there: a screen reader tells what comes into it. */
export function PaneNotice(props: PaneNoticeProps) {
  return (
    <div role="status">
      <PaneNoticeBox {...props} />
    </div>
  );
}

function PaneNoticeBox({
  terminalId,
  visible,
  facts,
  reloads,
  onReload,
  belowFindBar,
}: PaneNoticeProps) {
  const waiting = visible && !facts.ready;
  const [slow, setSlow] = useState(false);
  /** When the wait began, once it is long. */
  const [longSince, setLongSince] = useState<number | null>(null);
  /** What was wrong when the person last asked to reload. */
  const [reloadedFrom, setReloadedFrom] = useState<Trouble | null>(null);
  const [closed, setClosed] = useState(false);

  useEffect(() => {
    if (!waiting) return;
    const timer = setTimeout(() => setSlow(true), SLOW_MS);
    return () => {
      clearTimeout(timer);
      setSlow(false);
    };
  }, [waiting, reloads]);

  // Not started again by a reload: the person has waited since then.
  useEffect(() => {
    if (!waiting) return;
    const began = Date.now();
    const timer = setTimeout(() => setLongSince(began), LONG_MS);
    return () => {
      clearTimeout(timer);
      setLongSince(null);
    };
  }, [waiting]);

  const found = troubleOf(facts, slow);
  const allWell = facts.ready && found === null;
  if (allWell && (reloadedFrom !== null || closed)) {
    setReloadedFrom(null);
    setClosed(false);
  }

  const reloading = reloadedFrom !== null && found === null && !facts.ready;
  const trouble = found ?? (reloading ? reloadedFrom : null);
  if (trouble === null) return null;

  const place = {
    "data-ui-bridge-id": `terminal.pane-notice.${terminalId}`,
    // Keeps the keyboard with the terminal.
    onMouseDown: (e: React.MouseEvent) => e.preventDefault(),
  };
  const at = `absolute left-1 z-20 rounded border border-[#2a2d3d] bg-[#16161e] text-[11px] leading-snug ${
    belowFindBar ? "top-10" : "top-1"
  }`;
  if (trouble === "history-missing" && closed) {
    return (
      <div
        {...place}
        data-pane-notice="history-missing-closed"
        title={facts.historyError}
        className={`${at} px-1.5 py-0.5 text-[#a9b1d6]`}
      >
        Older text is missing
      </div>
    );
  }

  const mayReload =
    trouble === "slow" ? longSince !== null || reloading : trouble !== "history-late";
  return (
    <div
      {...place}
      data-pane-notice={trouble}
      title={facts.displayError ?? facts.historyError}
      className={`${at} flex max-w-[min(48rem,calc(100%-0.5rem))] flex-wrap items-center gap-x-3 gap-y-1 px-2.5 py-1.5 text-[#c0caf5] shadow-lg`}
    >
      <span className="min-w-0 break-words">
        {!reloading && reloadedFrom === trouble && "Reloading did not help. "}
        {TEXT[trouble]}
        {trouble === "slow" && longSince !== null && ` Since ${timeOf(longSince)}.`}
      </span>
      {mayReload && (
        <button
          type="button"
          // Not `disabled`: that can take the focus away.
          aria-disabled={reloading || undefined}
          onClick={() => {
            if (reloading) return;
            setReloadedFrom(trouble);
            onReload();
          }}
          className="rounded bg-[#7dcfff]/10 px-1.5 py-0.5 text-[#7dcfff] transition-colors hover:bg-[#7dcfff]/20 aria-disabled:opacity-60"
        >
          {reloading ? "Reloading..." : "Reload this view"}
        </button>
      )}
      {trouble === "history-missing" && !reloading && (
        <button
          type="button"
          aria-label="Close"
          title="Close"
          onClick={() => setClosed(true)}
          className="rounded p-0.5 text-[#a9b1d6] transition-colors hover:bg-[#2a2d3d]"
        >
          <X className="h-3 w-3" />
        </button>
      )}
    </div>
  );
}
