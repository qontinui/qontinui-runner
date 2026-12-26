import { useState } from "react";

import { ConfirmDialog } from "../ui/ConfirmDialog";
import { whatWasNotRead, whereTheyAre, type NotRead } from "./closing/closeAll";
import type { CloseResult } from "./closing/closeOnRequest";
import { closeOrders } from "./closing/closeOrders";
import type { ClosingRow } from "./closing/closingList";
import { counted } from "./closing/pageWords";
import { remoteSessionEnd } from "./remoteSessionEnd";
import {
  CLOSE_ALL_FINISHED_CONCURRENCY,
  describeEndResult,
  endInvokeFailure,
  fleetCloseAllFinishedResultId,
  FLEET_CLOSE_ALL_FINISHED_CANCEL_ID,
  FLEET_CLOSE_ALL_FINISHED_CONFIRM_ID,
  FLEET_CLOSE_ALL_FINISHED_DIALOG_ID,
  FLEET_CLOSE_ALL_FINISHED_RESULTS_ID,
  runBounded,
  type EndResultView,
} from "./remoteSessionEndView";
import type { RemoteSessionEndResult } from "./remoteTabs";

/**
 * "Close all finished" (plan
 * `2026-09-30-close-remote-sessions-from-the-local-runner`, Phase 5c): confirm
 * a listed set, close each one, and show one result per session. This
 * computer's go through its own runner, which judges each one again; the
 * others' are ended GRACEFULLY there. No force in bulk — a refused or wedged
 * session is left running and said so.
 */

/** A session in the list, on this computer or on another one. */
export interface ListedSession {
  sessionId: string;
  deviceLabel: string;
  sessionLabel: string;
}

/** A session on another computer. */
export interface BulkEndItem extends ListedSession {
  deviceId: string;
  /** The tenant the row was listed under — its end mints under it. */
  tenant?: string | null;
}

/** What the list shows of a result, from here or from elsewhere. */
export interface ListedResult {
  outcome: string;
  /** The word the summary counts it under. */
  label: string;
  /** What the line says in place of that word. */
  text?: string;
  detail: string | null;
  toneClass: string;
}

/** A settled row, or undefined while it is still in flight / not started. */
export type BulkEndResults = Record<string, ListedResult | undefined>;

const OWN_RESULT: Record<CloseResult["kind"], { label: string; toneClass: string }> = {
  closed: { label: "closed", toneClass: "text-[#9ece6a]" },
  gone: { label: "already gone", toneClass: "text-[#565f89]" },
  outlived: { label: "only the tab closed", toneClass: "text-[#e0af68]" },
  not_closed: { label: "not closed", toneClass: "text-[#e0af68]" },
  left_alone: { label: "left alone", toneClass: "text-[#e0af68]" },
  unknown: { label: "unknown", toneClass: "text-[#f7768e]" },
};

function ownResult({ kind, text }: CloseResult): ListedResult {
  return { ...OWN_RESULT[kind], outcome: kind, text, detail: null };
}

/**
 * The per-session result list. Pure markup over `results`, exported so the
 * rendering rules are testable with `renderToStaticMarkup`.
 */
export function BulkEndResultList({
  items,
  results,
  showStatus = true,
}: {
  items: readonly ListedSession[];
  results: BulkEndResults;
  /** False before the run: the list is what WILL be ended, with no status yet. */
  showStatus?: boolean;
}) {
  return (
    <ul
      data-ui-bridge-id={FLEET_CLOSE_ALL_FINISHED_RESULTS_ID}
      className="max-h-64 overflow-y-auto text-xs space-y-1"
    >
      {items.map((it) => {
        const v = results[it.sessionId];
        return (
          <li
            key={it.sessionId}
            data-ui-bridge-id={fleetCloseAllFinishedResultId(it.sessionId)}
            data-end-outcome={v?.outcome ?? "pending"}
            className="break-words"
          >
            <span className="text-zinc-300">{it.deviceLabel}</span>
            <span className="text-zinc-500"> · {it.sessionLabel}</span>
            {showStatus && " — "}
            {!showStatus ? null : v ? (
              <>
                <span className={v.toneClass}>{v.text ?? v.label}</span>
                {v.detail && <span className="text-zinc-500"> ({v.detail})</span>}
              </>
            ) : (
              <span className="text-zinc-500">…</span>
            )}
          </li>
        );
      })}
    </ul>
  );
}

/** One-line tally of settled results, by rendered outcome. */
export function bulkEndSummary(items: readonly ListedSession[], results: BulkEndResults): string {
  const counts: Record<string, number> = {};
  let settled = 0;
  for (const it of items) {
    const v = results[it.sessionId];
    if (!v) continue;
    settled += 1;
    counts[v.label] = (counts[v.label] ?? 0) + 1;
  }
  const parts = Object.entries(counts).map(([k, n]) => `${n} ${k}`);
  return `${settled} of ${items.length} answered${parts.length ? ` — ${parts.join(", ")}` : ""}.`;
}

const JUDGED_HERE =
  "This computer's runner looks at each one again and closes only what nothing holds.";
const ASKED_ELSEWHERE =
  "On other computers these are the ones that finished more than three hours ago. One " +
  "that is still running is refused for now and left running; a terminal with no session the " +
  "runner can end is closed.";
const MORE_EXIST = "There are more there than are listed here: run it again afterwards.";
const PARTLY_UNREAD =
  "Not every organisation could be read, so there may be more on other computers.";
const LIST_IS_LATE =
  "Those that ended on other computers are hidden from the list here. The list itself learns " +
  "of it late, so it may still show them elsewhere until it catches up.";

type Phase = "confirm" | "running" | "done";

export interface CloseAllFinishedDialogProps {
  /** This computer's sessions, and its name. */
  own: readonly ClosingRow[];
  hostname: string;
  /** The other computers' sessions. */
  items: readonly BulkEndItem[];
  /** Of these none is in the lists above. */
  notRead: NotRead;
  /** True when the read of the others hit its bound — more exist than listed. */
  moreExist: boolean;
  /** One of the organisations could not be read. */
  partlyUnread: boolean;
  /** One session on another computer was answered for. */
  onEnded: (sessionId: string, result: EndResultView) => void;
  onClose: () => void;
}

export function CloseAllFinishedDialog({
  own,
  hostname,
  items,
  notRead,
  moreExist,
  partlyUnread,
  onEnded,
  onClose,
}: CloseAllFinishedDialogProps) {
  const [phase, setPhase] = useState<Phase>("confirm");
  const [results, setResults] = useState<BulkEndResults>({});

  const settle = (sessionId: string, result: ListedResult) =>
    setResults((prev) => ({ ...prev, [sessionId]: result }));

  /** One after the other: the runner closes one tab at a time. */
  const closeOwn = () =>
    runBounded(
      own,
      1,
      (row) => closeOrders.give(row, { anyway: false }),
      (row, result) => settle(row.terminalId, ownResult(result)),
    );

  const endElsewhere = () =>
    runBounded(
      items,
      CLOSE_ALL_FINISHED_CONCURRENCY,
      async (it): Promise<RemoteSessionEndResult> => {
        try {
          return await remoteSessionEnd(it.deviceId, it.sessionId, false, it.tenant ?? null);
        } catch (err) {
          return endInvokeFailure(err, it.deviceId, it.sessionId);
        }
      },
      (it, r) => {
        const result = describeEndResult(r, false);
        settle(it.sessionId, result);
        onEnded(it.sessionId, result);
      },
    );

  const run = async () => {
    setPhase("running");
    await Promise.all([closeOwn(), endElsewhere()]);
    setPhase("done");
  };

  const listed: ListedSession[] = [
    ...own.map((row) => ({
      sessionId: row.terminalId,
      deviceLabel: hostname,
      sessionLabel: row.name,
    })),
    ...items,
  ];
  const n = listed.length;
  const message =
    phase === "confirm"
      ? `Close ${counted(n, "finished session")}: ${whereTheyAre(own.length, items.length)}?`
      : phase === "running"
        ? `Closing — ${bulkEndSummary(listed, results)}`
        : `Done — ${bulkEndSummary(listed, results)}`;
  const description =
    phase === "confirm"
      ? [
          ...(own.length > 0 ? [JUDGED_HERE] : []),
          ...(items.length > 0 ? [ASKED_ELSEWHERE] : []),
          ...(moreExist ? [MORE_EXIST] : []),
          ...(partlyUnread ? [PARTLY_UNREAD] : []),
          ...[whatWasNotRead(notRead)].filter((said) => said !== null),
        ].join(" ")
      : phase === "done" && items.length > 0
        ? LIST_IS_LATE
        : undefined;

  return (
    <ConfirmDialog
      open
      title="Close all finished sessions"
      message={message}
      description={description}
      variant="warning"
      confirmText={`Close ${n}`}
      cancelText={phase === "confirm" ? "Cancel" : "Close"}
      isLoading={phase === "running"}
      hideConfirm={phase === "done"}
      dialogId={FLEET_CLOSE_ALL_FINISHED_DIALOG_ID}
      confirmId={FLEET_CLOSE_ALL_FINISHED_CONFIRM_ID}
      cancelId={FLEET_CLOSE_ALL_FINISHED_CANCEL_ID}
      onClose={() => {
        closeOrders.forgetSettled();
        onClose();
      }}
      onConfirm={() => void run()}
    >
      <BulkEndResultList items={listed} results={results} showStatus={phase !== "confirm"} />
    </ConfirmDialog>
  );
}
