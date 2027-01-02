// @vitest-environment jsdom
/** Deleting several workflows at once: each answer counts. */

import { act } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { mountHookWindow, settle, unmountAllWindows } from "@/lib/__test-helpers__/mount-window";
import { useWorkflowLibrary } from "./useWorkflowLibrary";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let library: () => ReturnType<typeof useWorkflowLibrary>;
/** The runner's workflows, and the answers to a delete that is refused. */
let stored: string[];
let refuses: Record<string, () => Response>;
const resetToNew = vi.fn();

beforeEach(async () => {
  localStorage.clear();
  resetToNew.mockClear();
  stored = ["w1", "w2", "w3"];
  refuses = {};
  vi.spyOn(console, "error").mockImplementation(() => {});
  vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
    const id = new URL(String(input)).pathname.split("/")[2];
    if (init?.method === "DELETE") {
      if (refuses[id]) return refuses[id]();
      stored = stored.filter((w) => w !== id);
    }
    const data = stored.map((w) => ({ id: w, name: w }));
    return new Response(JSON.stringify({ success: true, data }));
  });
  const noLoad = async () => true;
  const win = await mountHookWindow(
    () => useWorkflowLibrary("w1", false, resetToNew, noLoad),
    "main",
  );
  library = win.hook;
});
afterEach(() => {
  unmountAllWindows();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

async function deleteAll() {
  await act(async () => {
    library().setIsWorkflowSelectionMode(true);
    for (const id of ["w1", "w2", "w3"]) library().toggleWorkflowSelection(id);
    library().setShowBatchDeleteDialog(true);
  });
  await act(async () => library().deleteSelectedWorkflows());
  await settle();
}
const diskFull = () =>
  new Response(JSON.stringify({ success: false, error: "disk full" }), { status: 500 });

describe("deleting the selected workflows", () => {
  it("leaves the selection when every one is gone", async () => {
    await deleteAll();
    expect(library().savedWorkflows).toEqual([]);
    expect(library().isWorkflowSelectionMode).toBe(false);
    expect(library().selectedWorkflowIds.size).toBe(0);
    expect(library().workflowDeleteResult).toEqual({ ok: true, text: "3 workflows deleted." });
    expect(resetToNew).toHaveBeenCalledOnce();
  });

  it("keeps the refused ones selected and says how many remain", async () => {
    refuses = {
      w1: diskFull,
      w3: () => {
        throw new Error("connection lost");
      },
    };
    await deleteAll();
    expect(library().savedWorkflows.map((w) => w.id)).toEqual(["w1", "w3"]);
    expect([...library().selectedWorkflowIds]).toEqual(["w1", "w3"]);
    expect(library().isWorkflowSelectionMode).toBe(true);
    expect(library().showBatchDeleteDialog).toBe(false);
    expect(library().isDeletingWorkflows).toBe(false);
    expect(library().workflowDeleteResult).toEqual({
      ok: false,
      text: "1 workflow deleted. 2 workflows were not deleted and stay selected: disk full",
    });
    expect(resetToNew, "the open workflow was not deleted").not.toHaveBeenCalled();
  });

  it("names no deletion when there was none", async () => {
    refuses = { w1: diskFull, w2: diskFull, w3: () => new Response("", { status: 503 }) };
    await deleteAll();
    expect(library().workflowDeleteResult?.text).toBe(
      "3 workflows were not deleted and stay selected: disk full",
    );
  });

  it("counts a workflow that was already gone as deleted", async () => {
    refuses = { w2: () => new Response("", { status: 404 }) };
    stored = ["w1", "w3"];
    await deleteAll();
    expect(library().workflowDeleteResult?.ok).toBe(true);
  });
});
