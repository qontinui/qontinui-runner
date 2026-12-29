/**
 * Change Tracking Command Handler
 *
 * Extracted from useUIBridgeEventHandler.ts for testability.
 * Dispatches snake_case change tracking commands to a ChangeTracker instance.
 */

import { capDiff, type SemanticDiff } from "@qontinui/ui-bridge/ai";

/**
 * How many entries of each change list a buffered diff is answered with: the
 * SDK's own door default. Its buffer keeps every diff uncapped, with an empty
 * summary, so a non-draining read has to cap (and so summarize) what it serves.
 */
const BUFFERED_DIFF_CAP = 20;

// ---------------------------------------------------------------------------
// Minimal interface describing the ChangeTracker methods used by dispatch.
// ---------------------------------------------------------------------------

export interface ChangeTrackerLike {
  saveBookmark(name: string): unknown;
  getBookmark(name: string): { snapshot: unknown } | null;
  deleteBookmark(name: string): boolean;
  listBookmarks(): unknown;
  diffFromBookmark(name: string): unknown;
  executeWithDiff(request: unknown): Promise<unknown>;
  waitForChange(predicate: unknown, options?: unknown): Promise<unknown>;
  categorizeLastDiff(): { diff: unknown } | null;
  scopedDiffFromBookmark(bookmarkName: string, scope: string): unknown;
  summarizeLastDiff(options: SummaryOptions): string | null;
  summarizeDiffFromBookmark(name: string, options: SummaryOptions): string | null;
  enableBuffer(): void;
  disableBuffer(): void;
  drainBuffer(): unknown;
  getBufferSize(): number;
  isBufferEnabled(): boolean;
  /** P1.3 — push a SPA route-change entry into the change buffer. */
  pushRouteChange?(from: string, to: string, at?: number): void;
  /**
   * Phase E (plan 2026-05-07) — non-draining read of the registry-level
   * change buffer. Returns a shallow copy; safe to call repeatedly.
   * Backs `get_changes_since` and `get_element_history`. Optional so
   * older SDKs (pre-0.3.5) still typecheck — the handlers fall back to
   * `[]` when the method is absent.
   */
  peekBuffer?(): unknown[];
}

export interface SummaryOptions {
  budget: number;
  includeIds?: boolean;
  includeCategory?: boolean;
}

/** `entry` with its diff capped; a route-change entry has none and passes through. */
function cappedEntry<T extends { diff?: unknown }>(entry: T): T {
  return entry.diff
    ? { ...entry, diff: capDiff(entry.diff as SemanticDiff, BUFFERED_DIFF_CAP) }
    : entry;
}

/** {@link cappedEntry}, keeping `id`'s own rows even when they fall past the cap. */
function cappedEntryFor<T extends { diff?: unknown }>(entry: T, id: string): T {
  if (!entry.diff) return entry;
  const full = entry.diff as SemanticDiff;
  const capped = capDiff(full, BUFFERED_DIFF_CAP);
  const keep = <E extends { elementId?: string }>(all: E[], shown: E[]): E[] => [
    ...shown,
    ...all.slice(shown.length).filter((e) => e.elementId === id),
  ];
  return {
    ...entry,
    diff: {
      ...capped,
      changes: {
        appeared: keep(full.changes.appeared, capped.changes.appeared),
        disappeared: keep(full.changes.disappeared, capped.changes.disappeared),
        modified: keep(full.changes.modified, capped.changes.modified),
      },
    },
  };
}

/** Dependencies needed only for the `structured_changes` command. */
export interface ChangeTrackingDeps {
  /* eslint-disable @typescript-eslint/no-explicit-any */
  createSnapshot: (...args: any[]) => any;
  createSnapshotManager: (...args: any[]) => any;
  analyzeStructuredChanges: (...args: any[]) => any;
  /* eslint-enable @typescript-eslint/no-explicit-any */
}

/**
 * Dispatch a snake_case change tracking command to the ChangeTracker.
 *
 * @returns The command result (varies per action).
 * @throws On missing required parameters (e.g. bookmark name).
 */
export async function handleChangeTrackingCommand(
  ct: ChangeTrackerLike,
  type: string,
  payload: Record<string, unknown>,
  deps: ChangeTrackingDeps,
): Promise<unknown> {
  switch (type) {
    case "save_bookmark": {
      if (typeof payload.name !== "string") {
        throw new Error("save_bookmark requires a 'name' parameter");
      }
      return ct.saveBookmark(payload.name);
    }
    case "get_bookmark": {
      if (typeof payload.name !== "string") {
        throw new Error("get_bookmark requires a 'name' parameter");
      }
      const bm = ct.getBookmark(payload.name);
      if (!bm) throw new Error(`Bookmark '${payload.name}' not found`);
      return bm;
    }
    case "delete_bookmark": {
      if (typeof payload.name !== "string") {
        throw new Error("delete_bookmark requires a 'name' parameter");
      }
      return { deleted: ct.deleteBookmark(payload.name) };
    }
    case "list_bookmarks":
      return ct.listBookmarks();
    case "diff_from_bookmark": {
      if (typeof payload.name !== "string") {
        throw new Error("diff_from_bookmark requires a 'name' parameter");
      }
      return ct.diffFromBookmark(payload.name);
    }
    case "execute_with_diff":
      return ct.executeWithDiff(payload);
    case "execute_batch_with_diff": {
      const operations = (payload.operations ?? []) as Array<Record<string, unknown>>;
      const results: unknown[] = [];
      for (const op of operations) {
        results.push(await ct.executeWithDiff(op));
      }
      return { results };
    }
    case "wait_for_change": {
      const wfcPayload = payload as {
        predicate: unknown;
        options?: unknown;
      };
      return ct.waitForChange(wfcPayload.predicate, wfcPayload.options);
    }
    case "categorize_last_diff":
      return ct.categorizeLastDiff();
    case "scoped_diff": {
      const sdPayload = payload as { scope: string; fromBookmark?: string };
      if (sdPayload.fromBookmark) {
        return ct.scopedDiffFromBookmark(sdPayload.fromBookmark, sdPayload.scope);
      }
      return null;
    }
    case "summarize_diff": {
      const { fromBookmark, budget, includeIds, includeCategory } =
        payload as unknown as SummaryOptions & { fromBookmark?: string };
      // The SDK's summarizers read the UNCAPPED diff; summarizing a diff a door
      // answered would drop whatever sits past its cap.
      const options = { budget, includeIds, includeCategory };
      const summary = fromBookmark
        ? ct.summarizeDiffFromBookmark(fromBookmark, options)
        : ct.summarizeLastDiff(options);
      return { summary: summary ?? "No changes detected" };
    }
    case "structured_changes": {
      const scPayload = payload as { fromBookmark?: string };
      if (scPayload?.fromBookmark) {
        const bm = ct.getBookmark(scPayload.fromBookmark);
        if (!bm) throw new Error(`Bookmark '${scPayload.fromBookmark}' not found`);
        const snap = deps.createSnapshot();
        const mgr = deps.createSnapshotManager({});
        const currentSemantic = mgr.createSnapshot({
          timestamp: Date.now(),
          // eslint-disable-next-line @typescript-eslint/no-explicit-any -- deps.createSnapshot() returns any
          elements: snap.elements.map((e: any) => ({
            id: e.id,
            type: e.type,
            label: e.label ?? "",
            actions: e.actions,
            state: e.state,
          })),
          components: [],
          workflows: [],
          activeRuns: [],
        });
        return deps.analyzeStructuredChanges(bm.snapshot, currentSemantic);
      }
      return { hasStructuredData: false, tableChanges: [], listChanges: [] };
    }
    case "enable_change_buffer":
      ct.enableBuffer();
      return { enabled: true };
    case "disable_change_buffer":
      ct.disableBuffer();
      return { enabled: false };
    case "drain_change_buffer":
      return ct.drainBuffer();
    case "get_change_buffer_size":
      return {
        size: ct.getBufferSize(),
        enabled: ct.isBufferEnabled(),
      };
    case "get_changes_since": {
      // Rust handler ui_bridge_get_changes_since_handler forwards
      // `{ params: { since, limit } }` where the values arrive as
      // strings from the URL query (Query<HashMap<String, String>>),
      // so coerce explicitly with Number() rather than relying on
      // `typeof === "number"`. SDK-shape divergence note: the SDK's
      // getChangesSince reads from a separate DOMChangeEvent buffer
      // (relay-handlers.ts:1609); the runner exposes the
      // ChangeTracker.changeBuffer view — entries carry `recordedAt`,
      // not `timestamp`.
      const params =
        (payload.params as { since?: string | number; limit?: string | number } | undefined) ?? {};
      const since = Number(params.since ?? 0);
      const limit = Number(params.limit ?? 100);
      const buffer = (ct.peekBuffer?.() ?? []) as Array<{ recordedAt: number; diff?: unknown }>;
      const events = buffer
        .filter((e) => e.recordedAt > since)
        .slice(-limit)
        .map(cappedEntry);
      return { events, count: events.length };
    }
    case "get_element_history": {
      // Rust handler ui_bridge_get_element_history_handler uses the
      // `ipc_handler_path_get!` macro with param "id", so the React
      // side receives `{ params: { id: <id-from-path> } }`.
      const params = (payload.params as { id?: string } | undefined) ?? {};
      const id = typeof params.id === "string" ? params.id : null;
      if (!id) {
        throw new Error("get_element_history requires an 'id' parameter");
      }

      // BufferEntry = BufferedChange | BufferedRouteChange. Element IDs
      // are reachable only via nested SemanticDiff arrays on the
      // BufferedChange side (ai/types.ts:951-985 + 646-679). Skip
      // route-change entries via the `type` discriminator.
      type ElIdHolder = { elementId?: string };
      type DiffShape = {
        changes?: {
          appeared?: ElIdHolder[];
          disappeared?: ElIdHolder[];
          modified?: ElIdHolder[];
        };
        contentChanges?: {
          textChanges?: ElIdHolder[];
          metricChanges?: ElIdHolder[];
          statusChanges?: ElIdHolder[];
        };
      };
      type CandidateEntry = {
        type?: string;
        diff?: DiffShape;
      };

      const mentionsId = (diff: DiffShape | undefined): boolean => {
        if (!diff) return false;
        const lists: ElIdHolder[][] = [
          diff.changes?.appeared ?? [],
          diff.changes?.disappeared ?? [],
          diff.changes?.modified ?? [],
          diff.contentChanges?.textChanges ?? [],
          diff.contentChanges?.metricChanges ?? [],
          diff.contentChanges?.statusChanges ?? [],
        ];
        return lists.some((list) => list.some((e) => e.elementId === id));
      };

      const buffer = (ct.peekBuffer?.() ?? []) as CandidateEntry[];
      // Matched on the uncapped lists, so an id past the cap is still found.
      return buffer
        .filter((e) => e.type !== "route-change" && mentionsId(e.diff))
        .map((e) => cappedEntryFor(e, id));
    }
    default:
      return undefined;
  }
}

/** The outer verdict the runner answers a change-tracking request with. */
export interface ChangeTrackingVerdict {
  success: boolean;
  error?: string;
}

/** The inner action's own error message off an `ActionDiffResult`, if any. */
function innerActionError(opResult: unknown): string | null {
  if (opResult === null || typeof opResult !== "object") return null;
  const inner = (opResult as { actionResult?: unknown }).actionResult;
  if (inner === null || typeof inner !== "object") return null;
  const err = (inner as { error?: unknown }).error;
  return typeof err === "string" && err.length > 0 ? err : null;
}

/** `true` only for an op the SDK reported `actionSuccess: true` for. */
function opActionSucceeded(opResult: unknown): boolean {
  return (
    opResult !== null &&
    typeof opResult === "object" &&
    (opResult as { actionSuccess?: unknown }).actionSuccess === true
  );
}

/**
 * The outer `success` for a change-tracking response.
 *
 * `execute_with_diff` / `execute_batch_with_diff` report the SDK's OWN verdict:
 * `ChangeTracker.executeWithDiff` already reads the action result strictly into
 * `actionSuccess`, so the outer envelope is `success: actionSuccess === true`
 * (every op, for the batch) — an inner action failure must not surface as an
 * outer success. `actionResult.success` is deliberately NOT re-read here: the
 * SDK's `actionSuccess` is the one definition. The caller keeps the result as
 * `data` either way, so the diff around a failed action still reaches the HTTP
 * caller. Every other command answers `success: true`.
 *
 * Plan: 2026-09-10-two-runner-call-sites-still-report-success-for-an-action-that-did-not-happen (Phase 3)
 */
export function changeTrackingVerdict(type: string, result: unknown): ChangeTrackingVerdict {
  if (type === "execute_with_diff") {
    if (opActionSucceeded(result)) return { success: true };
    const inner = innerActionError(result);
    return {
      success: false,
      error: `ACTION_FAILED: ${inner ?? "the action did not report success (actionSuccess is not true)"}`,
    };
  }
  if (type === "execute_batch_with_diff") {
    const results =
      result !== null && typeof result === "object"
        ? (result as { results?: unknown }).results
        : undefined;
    // An empty batch is vacuously successful (`[].every(...)` semantics):
    // nothing was asked to run, so nothing failed. The runner, not the SDK,
    // owns this loop, so there is no SDK verdict to defer to.
    if (!Array.isArray(results)) {
      return { success: false, error: "ACTION_FAILED: batch returned no per-operation results" };
    }
    const failed = results.map((r, i) => ({ r, i })).filter(({ r }) => !opActionSucceeded(r));
    if (failed.length === 0) return { success: true };
    const first = failed[0];
    const firstError = innerActionError(first.r) ?? "actionSuccess is not true";
    // 1-based operation number, matching "N of M".
    return {
      success: false,
      error: `ACTION_FAILED: ${failed.length} of ${results.length} operations failed (first: operation ${first.i + 1}: ${firstError})`,
    };
  }
  return { success: true };
}

/** The response fields the runner sends for a change-tracking request. */
export interface ChangeTrackingResponse extends ChangeTrackingVerdict {
  data: unknown;
}

/**
 * Build the change-tracking response the runner sends back over IPC: the
 * outer verdict from {@link changeTrackingVerdict}, with the command result
 * ALWAYS kept as `data` — on a failure too, so the diff observed around a
 * failed action still reaches the HTTP caller. `useChangeTrackingEvents`
 * sends exactly this (plus requestId/type/timestamp).
 */
export function buildChangeTrackingResponse(type: string, result: unknown): ChangeTrackingResponse {
  return { ...changeTrackingVerdict(type, result), data: result };
}
