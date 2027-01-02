import { useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

import { useWindowAssignments } from "./contexts/WindowAssignmentsContext";
import {
  countWaiting,
  listenWaiting,
  reportWaiting,
  waitingInWindow,
  type LiveTerminal,
  type PageSession,
  type SessionsWaiting,
} from "./sessionsWaiting";

/** How often the running terminals are re-read while a page is still unopened. */
const LIVE_TERMINALS_POLL_MS = 15_000;

/** The runner's running terminals, read only while `needed`; `null` = not read. */
function useLiveTerminals(needed: boolean): readonly LiveTerminal[] | null {
  const [terminals, setTerminals] = useState<readonly LiveTerminal[] | null>(null);
  useEffect(() => {
    if (!needed) return;
    let stopped = false;
    const read = () =>
      invoke<{
        success: boolean;
        data?: { terminals: { id: string; pageId?: string | null; isAlive: boolean }[] };
      }>("terminal_list")
        .then((r) => {
          if (stopped) return;
          setTerminals(
            r.success && r.data
              ? r.data.terminals
                  .filter((t) => t.isAlive)
                  .map((t) => ({ id: t.id, pageId: t.pageId || "default" }))
              : null,
          );
        })
        .catch(() => {
          if (!stopped) setTerminals(null);
        });
    void read();
    const timer = setInterval(() => void read(), LIVE_TERMINALS_POLL_MS);
    return () => {
      stopped = true;
      clearInterval(timer);
    };
  }, [needed]);
  return needed ? terminals : null;
}

/**
 * How many sessions need the operator, over all pages of this window (`pages`)
 * and of every other open one; `null` while that is not known.
 */
export function useNeedsOperatorCount(pages: readonly PageSession[]): number | null {
  const { windowLabel, windowLabels, isOwned } = useWindowAssignments();
  const allTerminals = useLiveTerminals(pages.some((p) => p.session && !p.session.initialized));

  const computed = waitingInWindow(
    pages,
    allTerminals?.filter((t) => isOwned(t.id, t.pageId)) ?? null,
  );
  // One object per distinct content: the page values change far more often than
  // what is waiting, and each new object is sent to every window.
  const content = JSON.stringify(computed);
  const own = useMemo(() => JSON.parse(content) as SessionsWaiting, [content]);

  const ownRef = useRef(own);
  useEffect(() => {
    ownRef.current = own;
    reportWaiting(windowLabel, own);
  }, [own, windowLabel]);

  const [others, setOthers] = useState<Record<string, SessionsWaiting>>({});
  useEffect(
    () =>
      listenWaiting(
        (source, waiting) => {
          if (source !== windowLabel) setOthers((prev) => ({ ...prev, [source]: waiting }));
        },
        () => reportWaiting(windowLabel, ownRef.current),
      ),
    [windowLabel],
  );

  if (windowLabels === null) return countWaiting([own, undefined]);
  // Only open windows count: what a closed one last said is void.
  return countWaiting([
    own,
    ...windowLabels.filter((label) => label !== windowLabel).map((label) => others[label]),
  ]);
}
