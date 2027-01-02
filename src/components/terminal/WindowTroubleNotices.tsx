/**
 * Says why the window did not react.
 *
 * - While one command keeps others waiting, what waits, and that it still
 *   arrives. The runner reports this (`command_lane.rs`).
 * - After the window itself was frozen, when that was and for how long
 *   (`window_freeze_notice.rs`). While it lasts, only the operating system can
 *   say so.
 *
 * Mounted once, beside every tab, because both concern the whole window, and
 * with `loading` on the screen that covers all of it until the page is ready.
 */

import { useEffect, useState, type ReactNode } from "react";
import { emit, listen } from "@tauri-apps/api/event";
import { AlertTriangle, Hourglass, X } from "lucide-react";
import { StatusBanner } from "@/components/ui/StatusBanner";
import { writeClipboard } from "@/lib/clipboard";
import { formatDuration } from "@/lib/formatting";
import { AdvisorySlot } from "./AdvisoryStack";
import { useNow1Hz } from "./useNow1Hz";

/** `HELD_UP_EVENT` and `HeldUp` in `command_lane.rs`. */
export const HELD_UP_EVENT = "commands-held-up";
/** `ASK_EVENT` there: sends that one again, and the last freeze. */
export const ASK_EVENT = "ask-window-trouble";
export interface HeldUp {
  /** Whether typed text is what waits. */
  typing: boolean;
  /** The command the others wait for; `null` once it has ended. */
  by: { command: string; runningMs: number } | null;
}

/** `FROZE_EVENT` and `Froze` in `window_freeze_notice.rs`. */
export const FROZE_EVENT = "window-froze";
export interface Froze {
  atMs: number;
  secs: number;
  details: string;
}

/** Since when typed text, and everything else, has been waiting. */
interface Waiting {
  typing: number | null;
  others: number | null;
}

export function busyText({ typing, others }: Waiting, loading: boolean): string {
  if (loading) return "This page may take longer to open.";
  if (typing === null) return "Buttons react when it is done. You can keep typing.";
  const what = others === null ? "What you type arrives" : "What you type and click arrives";
  return `${what} when it is done. Your sessions keep running.`;
}

/** With the day, because the notice stays until somebody dismisses it. */
const clock = (atMs: number) =>
  new Date(atMs).toLocaleTimeString([], { weekday: "short", hour: "2-digit", minute: "2-digit" });

export function frozeText(freezes: Froze[]): string {
  const last = freezes[freezes.length - 1];
  const lately = `for ${formatDuration(last.secs * 1000)} (${clock(last.atMs)})`;
  const before =
    freezes.length === 1 ? "" : `${freezes.length} times since ${clock(freezes[0].atMs)}, last `;
  return `The window froze ${before}${lately}. Your sessions kept running.`;
}

function Notice({ id, icon, children }: { id: string; icon: ReactNode; children: ReactNode }) {
  return (
    <AdvisorySlot>
      {/* The solid base keeps the tinted banner legible over a terminal. */}
      <div className="w-[340px] rounded-lg bg-[#16161e] shadow-lg" data-ui-bridge-id={id}>
        <StatusBanner status="warning" icon={icon} className="text-[12px] leading-snug">
          {children}
        </StatusBanner>
      </div>
    </AdvisorySlot>
  );
}

function BusyNotice({ waiting, loading }: { waiting: Waiting; loading: boolean }) {
  const since = Math.min(waiting.typing ?? Infinity, waiting.others ?? Infinity);
  const busyFor = formatDuration(Math.max(1000, useNow1Hz() - since));
  return (
    <Notice
      id={loading ? "runner-busy-notice.loading" : "runner-busy-notice"}
      icon={<Hourglass className="w-4 h-4" />}
    >
      <div role="status">
        The runner is busy
        {/* Hidden, or a screen reader would read the line again every second. */}
        <span aria-hidden> ({busyFor})</span>. {busyText(waiting, loading)}
      </div>
    </Notice>
  );
}

function FrozeNotice({ freezes, onClose }: { freezes: Froze[]; onClose: () => void }) {
  const [copied, setCopied] = useState<Froze[] | null>(null);
  const copy = async () => {
    if (await writeClipboard(freezes.map((f) => f.details).join("\n"))) setCopied(freezes);
  };
  return (
    <Notice id="window-froze-notice" icon={<AlertTriangle className="w-4 h-4" />}>
      <button
        type="button"
        aria-label="Dismiss freeze notice"
        onClick={onClose}
        className="float-right ml-2 -mt-0.5 opacity-70 hover:opacity-100"
        data-ui-bridge-id="window-froze-notice.dismiss"
      >
        <X className="w-4 h-4" />
      </button>
      <div role="status">{frozeText(freezes)}</div>
      <button
        type="button"
        onClick={() => void copy()}
        className="mt-1 underline opacity-80 hover:opacity-100"
        data-ui-bridge-id="window-froze-notice.copy"
      >
        {copied === freezes ? "Copied" : "Copy details"}
      </button>
    </Notice>
  );
}

export function WindowTroubleNotices({ loading = false }: { loading?: boolean }) {
  const [waiting, setWaiting] = useState<Waiting>({ typing: null, others: null });
  const [freezes, setFreezes] = useState<Froze[]>([]);

  useEffect(() => {
    let lastFreeze: number | null = null;
    const listening = [
      listen<HeldUp>(HELD_UP_EVENT, ({ payload: { typing, by } }) => {
        const since = by && Date.now() - by.runningMs;
        setWaiting((was) => ({ ...was, [typing ? "typing" : "others"]: since }));
        // The next one may hold up others by now, and its message may have
        // overtaken this one.
        if (!by) void emit(ASK_EVENT);
      }),
      listen<Froze>(FROZE_EVENT, ({ payload }) => {
        // Whichever window asks, every window hears the answer.
        if (payload.atMs === lastFreeze) return;
        lastFreeze = payload.atMs;
        setFreezes((before) => [...before, payload]);
      }),
    ];
    // While it was loading, a page has heard nothing of either.
    void Promise.all(listening).then(() => emit(ASK_EVENT));
    return () => listening.forEach((started) => void started.then((stop) => stop()));
  }, []);

  // A page opens without the commands that typed text waits for.
  const held = loading ? { ...waiting, typing: null } : waiting;
  return (
    <>
      {(held.typing ?? held.others) !== null && <BusyNotice waiting={held} loading={loading} />}
      {freezes.length > 0 && !loading && (
        <FrozeNotice freezes={freezes} onClose={() => setFreezes([])} />
      )}
    </>
  );
}
