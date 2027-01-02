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
  /** The Claude sessions that wait, by session id. */
  ids: readonly string[];
  /** Those of `ids` whose process runs in this runner. */
  inRunner: readonly string[];
  /** Waiting tabs that carry no Claude session id (yet), by tab id. */
  unnamedTabs: readonly string[];
  /** The Claude session ids tabs carry, waiting or not. */
  claimed: readonly string[];
  /** Everything behind this has answered: what is missing from it is not waiting. */
  known: boolean;
}

/** The slice of a page's session value the count reads. */
export interface PageSessionSlice {
  initialized: boolean;
  tabs: readonly { id: string; claudeSessionId?: string | null }[];
  sessionStates: Record<string, SessionState>;
  sessionManager: {
    needsInputIds: readonly string[];
    needsInputInRunner: readonly string[];
    needsInputKnown: boolean;
  };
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

type IdField = "ids" | "inRunner" | "unnamedTabs" | "claimed";

const union = (shares: readonly (SessionsWaiting | undefined)[], field: IdField) =>
  new Set(shares.flatMap((s) => s?.[field] ?? []));

/** One page's share, its tabs' included. */
function waitingOnPage(
  { pageId, session }: PageSession,
  liveTerminals: readonly LiveTerminal[] | null,
): SessionsWaiting {
  if (!session) return { ids: [], inRunner: [], unnamedTabs: [], claimed: [], known: false };
  const { tabs, sessionStates, sessionManager } = session;
  const unnamed = new Set(tabs.filter((t) => !t.claudeSessionId).map((t) => t.id));
  // The session manager names a session by its tab where it has no id.
  const waiting = [
    ...sessionManager.needsInputIds,
    ...tabs
      .filter((t) => sessionStates[t.id] === "needs-input")
      .map((t) => t.claudeSessionId || t.id),
  ];
  // A page that was never opened has not picked up its terminals. It is known
  // all the same when the runner has none running that the page does not show.
  const shown = new Set(tabs.map((t) => t.id));
  const complete =
    session.initialized ||
    (liveTerminals !== null && liveTerminals.every((t) => t.pageId !== pageId || shown.has(t.id)));
  return {
    ids: waiting.filter((id) => !unnamed.has(id)),
    inRunner: sessionManager.needsInputInRunner,
    unnamedTabs: waiting.filter((id) => unnamed.has(id)),
    claimed: tabs.flatMap((t) => t.claudeSessionId || []),
    known: complete && sessionManager.needsInputKnown,
  };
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
    ids: [...union(shares, "ids")].sort(),
    inRunner: [...union(shares, "inRunner")].sort(),
    unnamedTabs: [...union(shares, "unnamedTabs")].sort(),
    claimed: [...union(shares, "claimed")].sort(),
    known: shares.every((s) => s.known),
  };
}

/**
 * The one number for all windows. `null` is UNKNOWN: nothing was seen waiting,
 * but a page or window has not answered, so zero would claim more than was
 * observed. A session seen waiting is counted either way.
 *
 * A session typed into a plain shell is seen twice until its tab learns its id:
 * as a waiting session no tab carries, and as a waiting tab with no id. So each
 * such tab first stands for such a session, and only the rest are added. The
 * session can also be one with no loaded tab: on a page not opened yet, or a
 * headless one. It then hides one waiting plain terminal, so the count can be
 * one too low for each, though never zero.
 */
export function countWaiting(shares: readonly (SessionsWaiting | undefined)[]): number | null {
  const claimed = union(shares, "claimed");
  const unclaimed = [...union(shares, "inRunner")].filter((id) => !claimed.has(id)).length;
  const count =
    union(shares, "ids").size + Math.max(0, union(shares, "unnamedTabs").size - unclaimed);
  return count > 0 || shares.every((s) => s?.known) ? count : null;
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
  send(WAITING_EVENT, { source, ...waiting } satisfies WaitingReport);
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
      if (disposed) return;
      const { source, ...waiting } = payload;
      onReport(source, waiting);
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
