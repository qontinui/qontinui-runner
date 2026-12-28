/**
 * Change Tracking Handler Tests (Runner — snake_case commands)
 *
 * Tests the extracted command dispatch logic that maps snake_case actions
 * to ChangeTracker method calls.
 */

import { describe, it, expect, beforeEach, vi } from "vitest";
import {
  buildChangeTrackingResponse,
  changeTrackingVerdict,
  handleChangeTrackingCommand,
  type ChangeTrackerLike,
  type ChangeTrackingDeps,
} from "./changeTrackingHandler";

// ============================================================================
// Helpers
// ============================================================================

function createMockTracker(overrides?: Partial<ChangeTrackerLike>): ChangeTrackerLike {
  return {
    saveBookmark: vi.fn().mockReturnValue({ name: "test", snapshot: {} }),
    getBookmark: vi.fn().mockReturnValue({ name: "test", snapshot: {}, timestamp: 123 }),
    deleteBookmark: vi.fn().mockReturnValue(true),
    listBookmarks: vi.fn().mockReturnValue(["a", "b"]),
    diffFromBookmark: vi
      .fn()
      .mockReturnValue({ changes: { appeared: [], disappeared: [], modified: [] } }),
    executeWithDiff: vi.fn().mockResolvedValue({ actionResult: {}, diff: null }),
    waitForChange: vi.fn().mockResolvedValue(null),
    categorizeLastDiff: vi.fn().mockReturnValue({ category: "no-op", confidence: 1, diff: null }),
    scopedDiffFromBookmark: vi.fn().mockReturnValue(null),
    summarizeLastDiff: vi.fn().mockReturnValue(null),
    summarizeDiffFromBookmark: vi.fn().mockReturnValue("2 elements changed"),
    enableBuffer: vi.fn(),
    disableBuffer: vi.fn(),
    drainBuffer: vi.fn().mockReturnValue({ changes: [], count: 0 }),
    getBufferSize: vi.fn().mockReturnValue(0),
    isBufferEnabled: vi.fn().mockReturnValue(false),
    ...overrides,
  };
}

function createMockDeps(overrides?: Partial<ChangeTrackingDeps>): ChangeTrackingDeps {
  return {
    createSnapshot: vi.fn().mockReturnValue({
      elements: [
        {
          id: "btn-1",
          type: "button",
          label: "Save",
          actions: ["click"],
          state: { visible: true },
        },
      ],
    }),
    createSnapshotManager: vi.fn().mockReturnValue({
      createSnapshot: vi.fn().mockReturnValue({ snapshotId: "snap-1" }),
    }),
    analyzeStructuredChanges: vi.fn().mockReturnValue({
      hasStructuredData: false,
      tableChanges: [],
      listChanges: [],
    }),
    ...overrides,
  };
}

// ============================================================================
// Tests
// ============================================================================

describe("handleChangeTrackingCommand (runner/snake_case)", () => {
  let ct: ChangeTrackerLike;
  let deps: ChangeTrackingDeps;

  beforeEach(() => {
    ct = createMockTracker();
    deps = createMockDeps();
  });

  // =========================================================================
  // Bookmark CRUD
  // =========================================================================

  describe("bookmark operations", () => {
    it("save_bookmark delegates with name", async () => {
      await handleChangeTrackingCommand(ct, "save_bookmark", { name: "snap1" }, deps);
      expect(ct.saveBookmark).toHaveBeenCalledWith("snap1");
    });

    it("get_bookmark returns bookmark when found", async () => {
      const bookmark = { name: "snap1", snapshot: { id: "s1" }, timestamp: 1 };
      (ct.getBookmark as ReturnType<typeof vi.fn>).mockReturnValue(bookmark);
      const result = await handleChangeTrackingCommand(ct, "get_bookmark", { name: "snap1" }, deps);
      expect(result).toBe(bookmark);
    });

    it("get_bookmark throws when not found", async () => {
      (ct.getBookmark as ReturnType<typeof vi.fn>).mockReturnValue(null);
      await expect(
        handleChangeTrackingCommand(ct, "get_bookmark", { name: "missing" }, deps),
      ).rejects.toThrow("Bookmark 'missing' not found");
    });

    it("delete_bookmark wraps result in { deleted }", async () => {
      (ct.deleteBookmark as ReturnType<typeof vi.fn>).mockReturnValue(true);
      const result = await handleChangeTrackingCommand(
        ct,
        "delete_bookmark",
        { name: "old" },
        deps,
      );
      expect(result).toEqual({ deleted: true });
      expect(ct.deleteBookmark).toHaveBeenCalledWith("old");
    });

    it("delete_bookmark returns false when not found", async () => {
      (ct.deleteBookmark as ReturnType<typeof vi.fn>).mockReturnValue(false);
      const result = await handleChangeTrackingCommand(
        ct,
        "delete_bookmark",
        { name: "nope" },
        deps,
      );
      expect(result).toEqual({ deleted: false });
    });

    it("list_bookmarks delegates directly", async () => {
      const names = ["a", "b", "c"];
      (ct.listBookmarks as ReturnType<typeof vi.fn>).mockReturnValue(names);
      const result = await handleChangeTrackingCommand(ct, "list_bookmarks", {}, deps);
      expect(result).toBe(names);
    });
  });

  // =========================================================================
  // Diff Operations
  // =========================================================================

  describe("diff operations", () => {
    it("diff_from_bookmark delegates with name", async () => {
      const diff = { changes: { appeared: [{ id: "e1" }], disappeared: [], modified: [] } };
      (ct.diffFromBookmark as ReturnType<typeof vi.fn>).mockReturnValue(diff);
      const result = await handleChangeTrackingCommand(
        ct,
        "diff_from_bookmark",
        { name: "snap1" },
        deps,
      );
      expect(result).toBe(diff);
      expect(ct.diffFromBookmark).toHaveBeenCalledWith("snap1");
    });

    it("execute_with_diff passes entire payload", async () => {
      const payload = {
        elementId: "btn-1",
        action: "click",
        settleTimeout: 2000,
      };
      await handleChangeTrackingCommand(ct, "execute_with_diff", payload, deps);
      expect(ct.executeWithDiff).toHaveBeenCalledWith(payload);
    });

    it("wait_for_change passes predicate and options", async () => {
      const predicate = { minChanges: 1 };
      const options = { timeout: 5000 };
      await handleChangeTrackingCommand(ct, "wait_for_change", { predicate, options }, deps);
      expect(ct.waitForChange).toHaveBeenCalledWith(predicate, options);
    });

    it("wait_for_change works without options", async () => {
      const predicate = { minChanges: 1 };
      await handleChangeTrackingCommand(ct, "wait_for_change", { predicate }, deps);
      expect(ct.waitForChange).toHaveBeenCalledWith(predicate, undefined);
    });

    it("categorize_last_diff delegates directly", async () => {
      const categorized = { category: "content-update", confidence: 0.9, diff: {} };
      (ct.categorizeLastDiff as ReturnType<typeof vi.fn>).mockReturnValue(categorized);
      const result = await handleChangeTrackingCommand(ct, "categorize_last_diff", {}, deps);
      expect(result).toBe(categorized);
    });
  });

  // =========================================================================
  // Scoped Diff
  // =========================================================================

  describe("scoped_diff", () => {
    it("delegates to scopedDiffFromBookmark when fromBookmark provided", async () => {
      const scopedDiff = { changes: {} };
      (ct.scopedDiffFromBookmark as ReturnType<typeof vi.fn>).mockReturnValue(scopedDiff);
      const result = await handleChangeTrackingCommand(
        ct,
        "scoped_diff",
        { scope: ".sidebar", fromBookmark: "snap1" },
        deps,
      );
      expect(ct.scopedDiffFromBookmark).toHaveBeenCalledWith("snap1", ".sidebar");
      expect(result).toBe(scopedDiff);
    });

    it("returns null when fromBookmark is not provided", async () => {
      const result = await handleChangeTrackingCommand(
        ct,
        "scoped_diff",
        { scope: ".sidebar" },
        deps,
      );
      expect(result).toBeNull();
      expect(ct.scopedDiffFromBookmark).not.toHaveBeenCalled();
    });
  });

  // =========================================================================
  // Summarize Diff
  // =========================================================================

  describe("summarize_diff", () => {
    const options = { budget: 100, includeIds: true, includeCategory: undefined };

    it("summarizes from the bookmark's uncapped diff", async () => {
      const ct = createMockTracker();
      const result = await handleChangeTrackingCommand(
        ct,
        "summarize_diff",
        { budget: 100, includeIds: true, fromBookmark: "bm" },
        createMockDeps(),
      );
      expect(ct.summarizeDiffFromBookmark).toHaveBeenCalledWith("bm", options);
      expect(result).toEqual({ summary: "2 elements changed" });
    });

    it("falls back to the last diff when no fromBookmark", async () => {
      const ct = createMockTracker({
        summarizeLastDiff: vi.fn().mockReturnValue("content changed"),
      });
      const result = await handleChangeTrackingCommand(
        ct,
        "summarize_diff",
        { budget: 100, includeIds: true },
        createMockDeps(),
      );
      expect(ct.summarizeLastDiff).toHaveBeenCalledWith(options);
      expect(result).toEqual({ summary: "content changed" });
    });

    it("returns 'No changes detected' when no diff is available", async () => {
      const result = await handleChangeTrackingCommand(
        createMockTracker(),
        "summarize_diff",
        { budget: 100 },
        createMockDeps(),
      );
      expect(result).toEqual({ summary: "No changes detected" });
    });
  });

  describe("buffered diffs are served capped", () => {
    const rows = Array.from({ length: 30 }, (_, i) => ({
      elementId: `el-${i}`,
      type: "button",
      description: `button ${i}`,
    }));
    const entry = {
      recordedAt: 5,
      diff: {
        summary: "",
        changes: { appeared: rows, disappeared: [], modified: [] },
      },
    };
    type Served = {
      diff: { summary: string; appearedTotal: number; changes: { appeared: unknown[] } };
    };

    it("get_changes_since caps each list and writes the summary", async () => {
      const ct = createMockTracker({ peekBuffer: vi.fn().mockReturnValue([entry]) });
      const result = (await handleChangeTrackingCommand(
        ct,
        "get_changes_since",
        {},
        createMockDeps(),
      )) as { events: Served[] };
      const { diff } = result.events[0];
      expect(diff.changes.appeared).toHaveLength(20);
      expect(diff.appearedTotal).toBe(30);
      expect(diff.summary).not.toBe("");
    });

    it("get_element_history finds and keeps an id past the cap", async () => {
      const ct = createMockTracker({ peekBuffer: vi.fn().mockReturnValue([entry]) });
      const result = (await handleChangeTrackingCommand(
        ct,
        "get_element_history",
        { params: { id: "el-29" } },
        createMockDeps(),
      )) as Served[];
      expect(result).toHaveLength(1);
      expect(result[0].diff.changes.appeared).toHaveLength(21);
      expect(result[0].diff.changes.appeared.at(-1)).toEqual(rows[29]);
    });
  });

  // =========================================================================
  // Structured Changes
  // =========================================================================

  describe("structured_changes", () => {
    it("analyzes from bookmark when provided", async () => {
      const bookmark = { name: "snap1", snapshot: { snapshotId: "s1" } };
      (ct.getBookmark as ReturnType<typeof vi.fn>).mockReturnValue(bookmark);
      const analysis = {
        hasStructuredData: true,
        tableChanges: [{ type: "row-added" }],
        listChanges: [],
      };
      (deps.analyzeStructuredChanges as ReturnType<typeof vi.fn>).mockReturnValue(analysis);

      const result = await handleChangeTrackingCommand(
        ct,
        "structured_changes",
        { fromBookmark: "snap1" },
        deps,
      );

      expect(ct.getBookmark).toHaveBeenCalledWith("snap1");
      expect(deps.createSnapshot).toHaveBeenCalled();
      expect(deps.createSnapshotManager).toHaveBeenCalledWith({});
      expect(deps.analyzeStructuredChanges).toHaveBeenCalledWith(
        bookmark.snapshot,
        expect.anything(),
      );
      expect(result).toBe(analysis);
    });

    it("throws when bookmark not found", async () => {
      (ct.getBookmark as ReturnType<typeof vi.fn>).mockReturnValue(null);

      await expect(
        handleChangeTrackingCommand(ct, "structured_changes", { fromBookmark: "missing" }, deps),
      ).rejects.toThrow("Bookmark 'missing' not found");
    });

    it("returns empty analysis without fromBookmark", async () => {
      const result = await handleChangeTrackingCommand(ct, "structured_changes", {}, deps);

      expect(result).toEqual({
        hasStructuredData: false,
        tableChanges: [],
        listChanges: [],
      });
      expect(ct.getBookmark).not.toHaveBeenCalled();
    });
  });

  // =========================================================================
  // Change Buffer
  // =========================================================================

  describe("change buffer operations", () => {
    it("enable_change_buffer enables and returns status", async () => {
      const result = await handleChangeTrackingCommand(ct, "enable_change_buffer", {}, deps);
      expect(ct.enableBuffer).toHaveBeenCalled();
      expect(result).toEqual({ enabled: true });
    });

    it("disable_change_buffer disables and returns status", async () => {
      const result = await handleChangeTrackingCommand(ct, "disable_change_buffer", {}, deps);
      expect(ct.disableBuffer).toHaveBeenCalled();
      expect(result).toEqual({ enabled: false });
    });

    it("drain_change_buffer delegates directly", async () => {
      const drained = { changes: [{ id: "c1" }], count: 1 };
      (ct.drainBuffer as ReturnType<typeof vi.fn>).mockReturnValue(drained);

      const result = await handleChangeTrackingCommand(ct, "drain_change_buffer", {}, deps);
      expect(result).toBe(drained);
    });

    it("get_change_buffer_size returns size and enabled status", async () => {
      (ct.getBufferSize as ReturnType<typeof vi.fn>).mockReturnValue(5);
      (ct.isBufferEnabled as ReturnType<typeof vi.fn>).mockReturnValue(true);

      const result = await handleChangeTrackingCommand(ct, "get_change_buffer_size", {}, deps);
      expect(result).toEqual({ size: 5, enabled: true });
    });

    // -----------------------------------------------------------------------
    // Phase E (plan 2026-05-07): get_changes_since + get_element_history
    // back ChangeTracker.changeBuffer via peekBuffer().
    // -----------------------------------------------------------------------

    it("get_changes_since filters by recordedAt and respects limit", async () => {
      const fixture = [
        { recordedAt: 1, sequence: 0 },
        { recordedAt: 5, sequence: 1 },
        { recordedAt: 10, sequence: 2 },
        { recordedAt: 15, sequence: 3 },
      ];
      ct.peekBuffer = vi.fn().mockReturnValue(fixture);

      const result = (await handleChangeTrackingCommand(
        ct,
        "get_changes_since",
        { params: { since: "5", limit: "10" } },
        deps,
      )) as { events: Array<{ recordedAt: number }>; count: number };

      expect(result.count).toBe(2);
      expect(result.events.map((e) => e.recordedAt)).toEqual([10, 15]);
    });

    it("get_changes_since defaults to since=0, limit=100 when params missing", async () => {
      const fixture = [
        { recordedAt: 1, sequence: 0 },
        { recordedAt: 2, sequence: 1 },
      ];
      ct.peekBuffer = vi.fn().mockReturnValue(fixture);

      const result = (await handleChangeTrackingCommand(ct, "get_changes_since", {}, deps)) as {
        events: unknown[];
        count: number;
      };

      expect(result.count).toBe(2);
    });

    it("get_changes_since returns empty when peekBuffer is unavailable", async () => {
      // Older SDK builds — peekBuffer not on the tracker. The handler
      // falls back to [] and never throws.
      delete (ct as { peekBuffer?: unknown }).peekBuffer;

      const result = (await handleChangeTrackingCommand(
        ct,
        "get_changes_since",
        { params: { since: 0, limit: 50 } },
        deps,
      )) as { events: unknown[]; count: number };

      expect(result).toEqual({ events: [], count: 0 });
    });

    it("get_element_history returns BufferedChange entries that mention the element id", async () => {
      const target = "btn-save";
      const fixture = [
        // Matches via diff.changes.modified
        {
          recordedAt: 100,
          diff: {
            changes: { modified: [{ elementId: target }], appeared: [], disappeared: [] },
          },
        },
        // Matches via diff.contentChanges.textChanges
        {
          recordedAt: 200,
          diff: {
            changes: { appeared: [], disappeared: [], modified: [] },
            contentChanges: {
              textChanges: [{ elementId: target }],
              metricChanges: [],
              statusChanges: [],
            },
          },
        },
        // Different element — must be excluded
        {
          recordedAt: 300,
          diff: {
            changes: { modified: [{ elementId: "other-id" }], appeared: [], disappeared: [] },
          },
        },
        // Route-change — must be excluded by type discriminator
        {
          recordedAt: 400,
          type: "route-change",
          from: "/a",
          to: "/b",
        },
      ];
      ct.peekBuffer = vi.fn().mockReturnValue(fixture);

      const result = (await handleChangeTrackingCommand(
        ct,
        "get_element_history",
        { params: { id: target } },
        deps,
      )) as Array<{ recordedAt: number }>;

      expect(result).toHaveLength(2);
      expect(result.map((e) => e.recordedAt)).toEqual([100, 200]);
    });

    // The SDK (0.89 and later) buffers every diff uncapped, with an empty
    // summary, and leaves the cut and the summary to whoever answers it.
    describe("a buffered diff, as the SDK buffers it", () => {
      const modified = Array.from({ length: 50 }, (_, i) => ({
        elementId: `row-${i}`,
        description: `Row ${i}`,
        property: "text",
        from: "a",
        to: "b",
        significant: true,
      }));
      const entry = {
        recordedAt: 7,
        sequence: 0,
        category: "minor",
        diff: { summary: "", changes: { appeared: [], disappeared: [], modified } },
      };

      it("get_changes_since answers it cut, counted and summarized", async () => {
        const route = { type: "route-change", from: "/a", to: "/b", at: 8, recordedAt: 8 };
        ct.peekBuffer = vi.fn().mockReturnValue([entry, route]);

        const { events } = (await handleChangeTrackingCommand(
          ct,
          "get_changes_since",
          {},
          deps,
        )) as { events: Array<{ diff: Record<string, unknown> }> };

        expect(events[0].diff).toMatchObject({ modifiedTotal: 50, modifiedTruncated: true });
        expect((events[0].diff.changes as { modified: unknown[] }).modified).toHaveLength(20);
        expect(events[0].diff.summary).not.toBe("");
        expect(events[1]).toEqual(route);
        expect(entry.diff.changes.modified).toHaveLength(50);
      });

      it("get_element_history finds and keeps an element past the cut", async () => {
        ct.peekBuffer = vi.fn().mockReturnValue([entry]);

        const result = (await handleChangeTrackingCommand(
          ct,
          "get_element_history",
          { params: { id: "row-49" } },
          deps,
        )) as Array<{ diff: { changes: { modified: unknown[] } } }>;

        expect(result).toHaveLength(1);
        // The 20 shown, plus the requested element's own row.
        expect(result[0].diff.changes.modified).toHaveLength(21);
        expect(result[0].diff.changes.modified.at(-1)).toEqual(modified[49]);
      });
    });

    it("get_element_history throws when id is missing", async () => {
      ct.peekBuffer = vi.fn().mockReturnValue([]);
      await expect(
        handleChangeTrackingCommand(ct, "get_element_history", {}, deps),
      ).rejects.toThrow(/requires an 'id' parameter/);
    });
  });

  // =========================================================================
  // Unknown Commands
  // =========================================================================

  describe("unknown commands", () => {
    it("returns undefined for unknown action (runner convention)", async () => {
      const result = await handleChangeTrackingCommand(ct, "unknown_action", {}, deps);
      expect(result).toBeUndefined();
    });
  });
});

// ============================================================================
// changeTrackingVerdict — Phase 3 of plan
// 2026-09-10-two-runner-call-sites-still-report-success-for-an-action-that-did-not-happen
// ============================================================================

describe("changeTrackingVerdict", () => {
  const diff = { appeared: [], disappeared: [], modified: [] };

  it("execute_with_diff with actionSuccess:false is an outer failure, diff kept by caller", async () => {
    const ctResult = {
      actionSuccess: false,
      actionResult: { success: false, error: "Element btn not found" },
      diff,
    };
    const tracker = createMockTracker({
      executeWithDiff: vi.fn().mockResolvedValue(ctResult),
    });
    const result = await handleChangeTrackingCommand(
      tracker,
      "execute_with_diff",
      { elementAction: { elementId: "btn", action: "click" } },
      createMockDeps(),
    );
    // Exactly what `useChangeTrackingEvents` sends (plus requestId/type/timestamp).
    const envelope = buildChangeTrackingResponse("execute_with_diff", result);
    expect(envelope.success).toBe(false);
    expect(envelope.error).toBe("ACTION_FAILED: Element btn not found");
    expect(envelope.data).toBe(ctResult);
    expect((envelope.data as typeof ctResult).diff).toBe(diff);
  });

  it("execute_with_diff with actionSuccess:true succeeds", () => {
    expect(changeTrackingVerdict("execute_with_diff", { actionSuccess: true, diff })).toEqual({
      success: true,
    });
  });

  it("execute_with_diff with actionSuccess ABSENT is a failure", () => {
    const v = changeTrackingVerdict("execute_with_diff", { diff });
    expect(v.success).toBe(false);
    expect(v.error).toMatch(/^ACTION_FAILED: /);
  });

  it("does not re-read actionResult.success — actionSuccess is the one definition", () => {
    expect(
      changeTrackingVerdict("execute_with_diff", {
        actionSuccess: false,
        actionResult: { success: true },
      }).success,
    ).toBe(false);
  });

  it("execute_batch_with_diff succeeds only when every op succeeded", async () => {
    const ops = [
      { actionSuccess: true, diff },
      { actionSuccess: false, actionResult: { error: "disabled" }, diff },
    ];
    const tracker = createMockTracker({
      executeWithDiff: vi.fn().mockResolvedValueOnce(ops[0]).mockResolvedValueOnce(ops[1]),
    });
    const result = await handleChangeTrackingCommand(
      tracker,
      "execute_batch_with_diff",
      { operations: [{}, {}] },
      createMockDeps(),
    );
    const v = changeTrackingVerdict("execute_batch_with_diff", result);
    expect(v.success).toBe(false);
    expect(v.error).toBe("ACTION_FAILED: 1 of 2 operations failed (first: operation 2: disabled)");
    expect(
      changeTrackingVerdict("execute_batch_with_diff", { results: [ops[0], ops[0]] }).success,
    ).toBe(true);
  });

  it("an empty batch is vacuously successful", () => {
    expect(changeTrackingVerdict("execute_batch_with_diff", { results: [] })).toEqual({
      success: true,
    });
  });

  it("a successful response also carries the result as data", () => {
    const r = { actionSuccess: true, diff };
    expect(buildChangeTrackingResponse("execute_with_diff", r)).toEqual({ success: true, data: r });
    expect(buildChangeTrackingResponse("list_bookmarks", ["a"])).toEqual({
      success: true,
      data: ["a"],
    });
  });

  it("other change-tracking commands keep success:true", () => {
    expect(changeTrackingVerdict("list_bookmarks", ["a"])).toEqual({ success: true });
    expect(changeTrackingVerdict("wait_for_change", null)).toEqual({ success: true });
  });
});
