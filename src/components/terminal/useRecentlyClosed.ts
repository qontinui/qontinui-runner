/**
 * `useRecentlyClosed` — the Session Manager's Recently closed list and its
 * reopen (plan
 * `2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search`,
 * Phase 5). The list is the organization store's `recentlyClosed` (every close
 * records into it, `sessionClose.ts`): its newest entries, and the older ones
 * once somebody asked for them. A reopen is planned by `sessionReopen.ts` and
 * answers what it did, including whether the session went back into its group.
 */

import { useCallback, useMemo } from "react";

import {
  lastReopenable,
  reopenClosedSession,
  type ReopenResult,
  type ReopenRow,
} from "./sessionReopen";
import type { ClosedSession, SessionOrgApplyResponse, SessionOrgOp } from "./sessionOrgTypes";
import type { SessionOrgClient, SessionOrgView } from "./useSessionOrg";

export type { ReopenResult } from "./sessionReopen";

/** The list as a surface renders it; `null` entries = the store is not known. */
export interface RecentlyClosedView {
  /** Newest first, as many as were read. */
  entries: readonly ClosedSession[] | null;
  /** How many there are. Null when `entries` is. */
  total: number | null;
  /** Why `entries` is null. */
  unknownReason: string | null;
  /** Reads the newest `most` into `entries`. False when that failed. */
  readMore: (most: number) => Promise<boolean>;
}

export interface UseRecentlyClosedDeps<R extends ReopenRow> {
  org: SessionOrgView;
  readClosed: SessionOrgClient["readClosed"];
  rows: readonly R[];
  applyOrg: (ops: SessionOrgOp[]) => Promise<SessionOrgApplyResponse>;
  resume: (row: R) => void;
  focus: (row: R) => void;
}

export interface UseRecentlyClosedResult {
  recentlyClosed: RecentlyClosedView;
  reopenClosed: (entry: ClosedSession) => Promise<ReopenResult>;
  /** The chord: reopen the newest entry that can be reopened; `null` = none can. */
  reopenLastClosed: () => Promise<ReopenResult | null>;
}

export function useRecentlyClosed<R extends ReopenRow>({
  org,
  readClosed,
  rows,
  applyOrg,
  resume,
  focus,
}: UseRecentlyClosedDeps<R>): UseRecentlyClosedResult {
  const known = org.phase === "known" ? org.org : null;

  const readMore = useCallback(
    (most: number) =>
      readClosed(most).then(
        () => true,
        () => false,
      ),
    [readClosed],
  );

  const recentlyClosed = useMemo<RecentlyClosedView>(
    () =>
      known
        ? {
            entries: known.recentlyClosed,
            total: known.recentlyClosedTotal,
            unknownReason: null,
            readMore,
          }
        : {
            entries: null,
            total: null,
            unknownReason:
              org.phase === "unknown" ? org.reason : "the organization store is still loading",
            readMore,
          },
    [known, org, readMore],
  );

  const run = useCallback(
    (entry: ClosedSession): Promise<ReopenResult> =>
      reopenClosedSession(entry, rows, known, { resume, focus, applyOrg }),
    [rows, known, applyOrg, resume, focus],
  );

  const reopenLastClosed = useCallback(async (): Promise<ReopenResult | null> => {
    if (!known) return null;
    const { recentlyClosed: newest, recentlyClosedTotal: total } = known;
    let next = lastReopenable(newest, rows, known);
    if (next === null && newest.length < total) {
      const all = await readClosed(total).catch(() => null);
      if (all === null) {
        const detail = "Not reopened: the older closed sessions could not be read";
        return { state: "unknown", detail };
      }
      next = lastReopenable(all, rows, known);
    }
    return next ? run(next.entry) : null;
  }, [known, readClosed, rows, run]);

  return { recentlyClosed, reopenClosed: run, reopenLastClosed };
}
