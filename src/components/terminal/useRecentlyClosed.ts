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
import { invoke } from "@tauri-apps/api/core";

import { loadCliProfiles } from "./providerAdapter";
import type { ClickResumeOptions, ResumeOutcome } from "./resumeGate";
import type { ResumeTarget } from "./resumeInNewTab";
import {
  PROFILES_UNREAD,
  hasNoWayBack,
  lastReopenable,
  planReopen,
  reopenClosedSession,
  runsHere,
  type ReopenResult,
  type ReopenRow,
  type Whereabouts,
} from "./sessionReopen";
import type { ClosedSession, SessionOrgApplyResponse, SessionOrgOp } from "./sessionOrgTypes";
import type { SessionLocation } from "./sessionStatusModel";
import { personActsNow } from "./spawnSource";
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
  /** Whether it runs again in this runner. Then its tab is shown, and nothing resumed. */
  isOpenAgain: (entry: ClosedSession) => boolean;
  /** Whether nothing is known to resume it by: no listed transcript, line or folder. */
  hasNoWayBack: (entry: ClosedSession) => boolean;
  /** Reads the newest `most` into `entries`. False when that failed. */
  readMore: (most: number) => Promise<boolean>;
}

export interface UseRecentlyClosedDeps<R extends ReopenRow> {
  org: SessionOrgView;
  readClosed: SessionOrgClient["readClosed"];
  rows: readonly R[];
  /** The key a row has in the store. */
  keyOf: (row: R) => string;
  /** Where a closed session is now. `row` is the one it has in this window, if any. */
  locationOf: (entry: ClosedSession, row: R | null) => SessionLocation;
  applyOrg: (ops: SessionOrgOp[]) => Promise<SessionOrgApplyResponse>;
  resume: (
    row: R,
    opts: Pick<ClickResumeOptions, "startedByPerson">,
  ) => Promise<ResumeOutcome | null>;
  /** The same for a session whose transcript this window does not list. */
  resumeTarget: (target: ResumeTarget, opts: ClickResumeOptions) => Promise<ResumeOutcome>;
  folderOf: (row: R) => string | null;
  focus: (row: R) => void;
  /** Shows the tab that has this session, on whichever page. False: no such tab was found. */
  goToTab: (sessionKey: string) => Promise<boolean>;
}

export interface UseRecentlyClosedResult {
  recentlyClosed: RecentlyClosedView;
  reopenClosed: (entry: ClosedSession) => Promise<ReopenResult>;
  /** The chord: reopen the newest entry that can be reopened; `null` = none can, `not-done` = not known yet. */
  reopenLastClosed: () => Promise<ReopenResult | null>;
}

/** A question that fails says nothing about the folder. */
const folderIsGone = (folder: string) =>
  invoke<boolean>("folder_is_gone", { path: folder }).catch(() => false);

export function useRecentlyClosed<R extends ReopenRow>({
  org,
  readClosed,
  rows,
  keyOf,
  locationOf,
  applyOrg,
  resume,
  resumeTarget,
  folderOf,
  focus,
  goToTab,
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

  const unknownReason =
    org.phase === "unknown" ? org.reason : "the organization store is still loading";

  /** Answers where any closed session is now; the rows are gone through once for all of them. */
  const whereabouts = useCallback(() => {
    // Of two rows of one session its tab counts, which comes after the transcript.
    const rowOf = new Map(rows.map((row) => [keyOf(row), row] as const));
    return (entry: ClosedSession): Whereabouts<R> => {
      const row = rowOf.get(entry.sessionKey) ?? null;
      return { row, location: locationOf(entry, row) };
    };
  }, [rows, keyOf, locationOf]);

  const recentlyClosed = useMemo<RecentlyClosedView>(() => {
    const whereIs = whereabouts();
    return {
      entries: known?.recentlyClosed ?? null,
      total: known?.recentlyClosedTotal ?? null,
      unknownReason: known ? null : unknownReason,
      isOpenAgain: (entry) => runsHere(whereIs(entry)),
      hasNoWayBack: (entry) => hasNoWayBack(entry, whereIs(entry).row),
      readMore,
    };
  }, [known, unknownReason, whereabouts, readMore]);

  const run = useCallback(
    (entry: ClosedSession, startedByPerson = personActsNow()): Promise<ReopenResult> =>
      reopenClosedSession(entry, whereabouts()(entry), known, {
        resume: (row) => resume(row, { startedByPerson }),
        resumeRecorded: (target) =>
          resumeTarget(target, { startedByPerson, conversationName: target.displayName }),
        folderOf,
        folderIsGone,
        focus,
        goToTab,
        applyOrg,
      }),
    [whereabouts, known, applyOrg, resume, resumeTarget, folderOf, focus, goToTab],
  );

  const reopenLastClosed = useCallback(async (): Promise<ReopenResult | null> => {
    const startedByPerson = personActsNow();
    if (!known) return { state: "unknown", detail: `Not reopened: ${unknownReason}` };
    await loadCliProfiles();
    const { recentlyClosed: newest, recentlyClosedTotal: total } = known;
    const whereIs = whereabouts();
    let lookedAt: readonly ClosedSession[] = newest;
    let next = lastReopenable(newest, whereIs, known);
    if (next === null && newest.length < total) {
      const all = await readClosed(total).catch(() => null);
      if (all === null) {
        const detail = "Not reopened: the older closed sessions could not be read";
        return { state: "unknown", detail };
      }
      lookedAt = all;
      next = lastReopenable(all, whereIs, known);
    }
    if (next) return run(next, startedByPerson);
    // An entry held back only by unread profiles is not "none can be reopened".
    const heldBack = lookedAt.some((entry) => {
      const plan = planReopen(entry, whereIs(entry), known);
      return plan.kind === "refused" && plan.reason === PROFILES_UNREAD;
    });
    return heldBack ? { state: "not-done", detail: PROFILES_UNREAD } : null;
  }, [known, unknownReason, readClosed, whereabouts, run]);

  return { recentlyClosed, reopenClosed: run, reopenLastClosed };
}
