import { emit, listen } from "@tauri-apps/api/event";

import type { SessionState } from "./useZoneLayout";

/**
 * Which sessions wait for the operator, over every terminal page and every
 * window of this runner.
 *
 * Each window holds live state only for the pages and tabs it renders, so each
 * one reports its own share and adds up what the others reported. Sessions are
 * named by id, not counted, so one that several pages or windows see counts
 * once.
 */
export interface SessionsWaiting {
  /** Claude session id, or the tab id of a terminal that has none. */
  ids: readonly string[];
  /** Everything behind `ids` has answered: an id missing from it is not waiting. */
  known: boolean;
}

/** The slice of a page's session value the count reads. */
export interface PageSessionSlice {
  initialized: boolean;
  tabs: readonly { id: string; claudeSessionId?: string | null }[];
  sessionStates: Record<string, SessionState>;
  sessionManager: { needsInputIds: readonly string[]; needsInputKnown: boolean };
}

export interface PageSession {
  pageId: string;
  /** `null` while the page has published nothing yet. */
  session: PageSessionSlice | null;
}

/** A terminal that is running in the runner. */
export interface LiveTerminal {
  id: string;
  pageId: string;
}

/** One page's share, its tabs' included. */
function waitingOnPage(
  { pageId, session }: PageSession,
  liveTerminals: readonly LiveTerminal[] | null,
): SessionsWaiting {
  if (!session) return { ids: [], known: false };
  const { tabs, sessionStates, sessionManager } = session;
  const ids = [
    ...sessionManager.needsInputIds,
    ...tabs
      .filter((t) => sessionStates[t.id] === "needs-input")
      .map((t) => t.claudeSessionId ?? t.id),
  ];
  // A page that was never opened has not picked up its terminals. It is known
  // all the same when the runner has none running that the page does not show.
  const shown = new Set(tabs.map((t) => t.id));
  const complete =
    session.initialized ||
    (liveTerminals !== null && liveTerminals.every((t) => t.pageId !== pageId || shown.has(t.id)));
  return { ids, known: complete && sessionManager.needsInputKnown };
}

/**
 * One window's share. `liveTerminals`: the running terminals this window owns,
 * or `null` when they could not be read.
 */
export function waitingInWindow(
  pages: readonly PageSession[],
  liveTerminals: readonly LiveTerminal[] | null,
): SessionsWaiting {
  const shares = pages.map((p) => waitingOnPage(p, liveTerminals));
  return {
    ids: [...new Set(shares.flatMap((s) => s.ids))].sort(),
    known: shares.every((s) => s.known),
  };
}

/**
 * The one number for all windows. `null` is UNKNOWN: nothing was seen waiting,
 * but a page or window has not answered, so zero would claim more than was
 * observed. A session seen waiting is counted either way.
 */
export function countWaiting(shares: readonly (SessionsWaiting | undefined)[]): number | null {
  const ids = new Set(shares.flatMap((s) => s?.ids ?? []));
  return ids.size > 0 || shares.every((s) => s?.known) ? ids.size : null;
}

// ── Between windows ──────────────────────────────────────────────────────────
//
// Tauri events, as for the page roster (`terminalPagesSync.ts`): `emit` reaches
// every webview of this runner process, the sender included.

const WAITING_EVENT = "terminal-sessions-waiting";
/** Sent by a window that has just begun to listen; every window answers. */
const WAITING_REQUEST_EVENT = "terminal-sessions-waiting-request";

interface WaitingReport extends SessionsWaiting {
  source: string;
}

function send(event: string, payload: unknown): void {
  emit(event, payload).catch((err: unknown) => {
    console.warn(`[sessions-waiting] ${event} was not sent`, err);
  });
}

export function reportWaiting(source: string, waiting: SessionsWaiting): void {
  send(WAITING_EVENT, { source, ids: waiting.ids, known: waiting.known } satisfies WaitingReport);
}

/**
 * Listen for every window's share, and ask for the ones reported before now.
 * `onRequest`: a window asks for this one's. Returns the unsubscribe.
 */
export function listenWaiting(
  onReport: (source: string, waiting: SessionsWaiting) => void,
  onRequest: () => void,
): () => void {
  let disposed = false;
  const unlisten: (() => void)[] = [];
  Promise.all([
    listen<WaitingReport>(WAITING_EVENT, ({ payload }) => {
      if (!disposed) onReport(payload.source, { ids: payload.ids, known: payload.known });
    }),
    listen(WAITING_REQUEST_EVENT, () => {
      if (!disposed) onRequest();
    }),
  ])
    .then((fns) => {
      if (disposed) {
        for (const fn of fns) fn();
        return;
      }
      unlisten.push(...fns);
      send(WAITING_REQUEST_EVENT, null);
    })
    .catch((err: unknown) => {
      // Without the others' share the count stays unknown, never zero.
      console.warn("[sessions-waiting] could not listen to the other windows", err);
    });
  return () => {
    disposed = true;
    for (const fn of unlisten) fn();
  };
}
