/**
 * `useSessionTriage` — the Live view's triage state (plan
 * `2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search`,
 * Phase 5): the bulk actions over the selection with their per-item outcome.
 *
 * Close never runs here: the bulk bar opens the D7 confirmation
 * (`SessionCloseDialog`) on its rows.
 */

import { useCallback, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

import { sessionCardName } from "./SessionCard";
import {
  bulkApplyOrg,
  bulkMarkFinished,
  bulkResumeItems,
  moveResults,
  resumeBlockerOf,
  type BulkItem,
  type BulkOutcome,
  type OrgBulkAction,
} from "./sessionBulkActions";
import { personActsNow } from "./spawnSource";
import { isInjectedSession } from "./syntheticTabs";
import type { CloseRequest } from "./useSessionPanelOrg";
import type { UnifiedSession, UseSessionManagerReturn } from "./useSessionManager";

export interface SessionTriageDeps {
  manager: UseSessionManagerReturn;
  /** The selected row ids. */
  selectedIds: ReadonlySet<string>;
  clearSelection: () => void;
  pageName: (pageId: string) => string;
  requestCloseRows: (request: CloseRequest) => void;
}

/** The Claude session id a row carries: its own for a transcript row, its key's otherwise. */
function claudeIdOf(row: UnifiedSession, sessionKey: string): string | null {
  if (row.source === "transcript") return row.sessionId;
  return sessionKey.startsWith("pane:") ? null : sessionKey;
}

export function useSessionTriage({
  manager,
  selectedIds,
  clearSelection,
  pageName,
  requestCloseRows,
}: SessionTriageDeps) {
  const { allSessions, sessionKeyOf, applyOrgChecked, moveSessionsToPage, resumeSession, refresh } =
    manager;

  const selectedRows = useMemo(
    () => allSessions.filter((s) => selectedIds.has(s.sessionId)),
    [allSessions, selectedIds],
  );

  const itemOf = useCallback(
    (row: UnifiedSession): BulkItem => {
      const sessionKey = sessionKeyOf(row);
      return {
        sessionId: row.sessionId,
        title: sessionCardName(row),
        sessionKey,
        claudeSessionId: claudeIdOf(row, sessionKey),
        resumeBlocker: resumeBlockerOf({
          source: row.source,
          injected: isInjectedSession(row),
          status: row.status,
        }),
      };
    },
    [sessionKeyOf],
  );

  // ── Bulk actions ─────────────────────────────────────────────────────────

  /** The batch in flight ("Pinning 4…"), then its per-item outcome. */
  const [running, setRunning] = useState<string | null>(null);
  const [outcome, setOutcome] = useState<BulkOutcome | null>(null);
  const dismissOutcome = useCallback(() => setOutcome(null), []);

  const runBatch = useCallback(
    async (
      progress: string,
      label: string,
      act: (items: BulkItem[]) => Promise<BulkOutcome["results"]>,
    ) => {
      const items = selectedRows.map(itemOf);
      if (items.length === 0) return;
      setRunning(`${progress} ${items.length}…`);
      setOutcome(null);
      try {
        setOutcome({ label, results: await act(items) });
      } finally {
        setRunning(null);
      }
    },
    [selectedRows, itemOf],
  );

  const applyOrgAction = useCallback(
    (progress: string, action: OrgBulkAction) =>
      runBatch(progress, action.label, (items) => bulkApplyOrg(items, action, applyOrgChecked)),
    [runBatch, applyOrgChecked],
  );

  const markFinished = useCallback(
    () =>
      runBatch("Marking finished", "Marked finished", async (items) => {
        const results = await bulkMarkFinished(items, (claudeSessionId) =>
          invoke<unknown>("terminal_session_set_finished", {
            claudeSessionId,
            finished: true,
            reason: "marked finished from the Session Manager",
          }),
        );
        // The rows' Finished word comes from the session-info listing; re-read it.
        refresh();
        return results;
      }),
    [runBatch, refresh],
  );

  const moveToPage = useCallback(
    (pageId: string) =>
      runBatch("Moving", `Moved to ${pageName(pageId)}`, async (items) =>
        moveResults(
          items,
          await moveSessionsToPage(
            selectedRows.filter((r) => items.some((i) => i.sessionId === r.sessionId)),
            pageId,
          ),
          pageName(pageId),
        ),
      ),
    [runBatch, moveSessionsToPage, selectedRows, pageName],
  );

  const resume = useCallback(
    () =>
      runBatch("Resuming", "Resumed", async (items) => {
        const startedByPerson = personActsNow();
        const results = await bulkResumeItems(items, {
          resume: async (item) => {
            const row = selectedRows.find((r) => r.sessionId === item.sessionId);
            // Through the click gate, NON-interactively: a row the gate's own
            // fresh liveness read finds live or unknown is skipped, never
            // forked and never a dialog per row.
            return row ? resumeSession(row, { interactive: false, startedByPerson }) : null;
          },
          sleep: (ms) => new Promise((r) => setTimeout(r, ms)),
        });
        clearSelection();
        return results;
      }),
    [runBatch, selectedRows, resumeSession, clearSelection],
  );

  const closeSelected = useCallback(() => {
    if (selectedRows.length === 0) return;
    requestCloseRows({
      heading: `Close ${selectedRows.length} session${selectedRows.length === 1 ? "" : "s"}?`,
      sessionIds: selectedRows.map((r) => r.sessionId),
      excludable: selectedRows.length > 1,
    });
  }, [selectedRows, requestCloseRows]);

  return {
    selectedRows,
    running,
    outcome,
    dismissOutcome,
    applyOrgAction,
    markFinished,
    moveToPage,
    resume,
    closeSelected,
  };
}
