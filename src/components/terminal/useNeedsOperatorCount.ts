import { useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getAllWindows } from "@tauri-apps/api/window";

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

/** The events after which the runner's running terminals are others, or elsewhere. */
const TERMINAL_EVENTS = ["terminal-created", "terminal-exit", "terminal-page-changed"] as const;
/** One read for a burst of them. */
const TERMINALS_SETTLE_MS = 250;
const RETRY_MS = 15_000;

/** The runner's running terminals, read only while `needed`; `null` = not read. */
function useLiveTerminals(needed: boolean): readonly LiveTerminal[] | null {
  const [terminals, setTerminals] = useState<readonly LiveTerminal[] | null>(null);
  useEffect(() => {
    if (!needed) return;
    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const readIn = (ms: number) => {
      clearTimeout(timer);
      timer = setTimeout(read, ms);
    };
    const take = (next: readonly LiveTerminal[] | null) => {
      if (stopped) return;
      setTerminals(next);
      if (next === null) readIn(RETRY_MS);
    };
    function read() {
      invoke<{
        success: boolean;
        data?: { terminals: { id: string; pageId?: string | null; isAlive: boolean }[] };
      }>("terminal_list")
        .then((r) => {
          take(
            r.success && r.data
              ? r.data.terminals
                  .filter((t) => t.isAlive)
                  .map((t) => ({ id: t.id, pageId: t.pageId || "default" }))
              : null,
          );
        })
        .catch(() => take(null));
    }
    const listening = TERMINAL_EVENTS.map((event) =>
      listen(event, () => {
        if (!stopped) readIn(TERMINALS_SETTLE_MS);
      }),
    );
    // Listen first, so that no change falls between the read and the listeners.
    // Without them the list could go stale unseen, so it is not read at all.
    Promise.all(listening)
      .then(() => {
        if (!stopped) read();
      })
      .catch((err: unknown) => console.warn("[sessions-waiting] terminal events", err));
    return () => {
      stopped = true;
      clearTimeout(timer);
      for (const l of listening) l.then((unlisten) => unlisten()).catch(() => {});
    };
  }, [needed]);
  return needed ? terminals : null;
}

/**
 * Those of `labels` that no open window has. A pop-out that could not be built
 * when the runner started keeps its record, and will never report. Read only
 * after a while, because the windows are built one after the other.
 */
function useWindowsNotBuilt(labels: readonly string[]): ReadonlySet<string> {
  const [missing, setMissing] = useState<ReadonlySet<string>>(new Set());
  const key = JSON.stringify(labels);
  useEffect(() => {
    const wanted = JSON.parse(key) as string[];
    if (wanted.length === 0) return;
    let stopped = false;
    const timer = setInterval(async () => {
      try {
        const open = new Set((await getAllWindows()).map((w) => w.label));
        if (!stopped) setMissing(new Set(wanted.filter((label) => !open.has(label))));
      } catch (err) {
        console.warn("[sessions-waiting] could not list the open windows", err);
      }
    }, RETRY_MS);
    return () => {
      stopped = true;
      clearInterval(timer);
    };
  }, [key]);
  return missing;
}

/**
 * How many sessions need the operator, over all pages of this window (`pages`)
 * and of every other open one; `null` while that is not known.
 */
export function useNeedsOperatorCount(pages: readonly PageSession[]): number | null {
  const { windowLabel, windowLabels, isOwned, hostOf } = useWindowAssignments();
  const [others, setOthers] = useState<Record<string, SessionsWaiting>>({});
  const otherLabels = windowLabels?.filter((label) => label !== windowLabel) ?? [];
  const silent = otherLabels.filter((label) => !others[label]);
  const missing = useWindowsNotBuilt(silent);
  const notBuilt = silent.filter((label) => missing.has(label));
  const allTerminals = useLiveTerminals(
    notBuilt.length > 0 || pages.some((p) => p.session && !p.session.initialized),
  );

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
  // Only open windows count: what a closed one last said is void. One that was
  // never built says nothing, and is left out unless a terminal runs in it: no
  // window shows that one, so whether it waits is not known.
  const counted = otherLabels.filter(
    (label) =>
      !notBuilt.includes(label) ||
      allTerminals === null ||
      allTerminals.some((t) => hostOf(t.id, t.pageId) === label),
  );
  return countWaiting([own, ...counted.map((label) => others[label])]);
}
