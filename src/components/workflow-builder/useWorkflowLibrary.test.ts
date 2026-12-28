// @vitest-environment jsdom
/**
 * A delete the runner refuses is shown with its reason, and what was refused
 * stays selected. The hook runs in a real React root; only the network is faked.
 */
import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const tracedFetch = vi.fn();
vi.mock("@/lib/runner-api", () => ({
  getApiBase: () => "http://runner",
  tracedFetch: (...args: unknown[]) => tracedFetch(...args),
}));
vi.mock("@/lib/instance-storage", () => ({
  instanceStorage: { getItem: () => null, setItem: () => {} },
}));
vi.mock("./runnableUserSkills", () => ({ registerRunnableUserSkills: () => {} }));

import { createRunnerDataAdapter } from "@/lib/workflow-builder/runner-data-adapter";
import { useWorkflowLibrary } from "./useWorkflowLibrary";

type Library = ReturnType<typeof useWorkflowLibrary>;

function reply(status: number, body: unknown) {
  return { ok: status < 300, status, json: async () => body };
}

const REASON = "Workflow 'Beta' was not deleted: web could not be reached";
let refusal: () => Promise<unknown>;
let library: Library;
let root: Root;
const resetToNew = vi.fn();

async function render(currentWorkflowId: string) {
  const loadWorkflow = async () => true;
  function Probe() {
    library = useWorkflowLibrary(currentWorkflowId, false, resetToNew, loadWorkflow);
    return null;
  }
  root = createRoot(document.createElement("div"));
  await act(async () => root.render(createElement(Probe)));
}

async function deleteBoth() {
  await act(async () => {
    library.setIsWorkflowSelectionMode(true);
    library.setShowBatchDeleteDialog(true);
    library.toggleWorkflowSelection("a");
    library.toggleWorkflowSelection("b");
  });
  await act(async () => library.deleteSelectedWorkflows());
}

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  resetToNew.mockReset();
  refusal = async () => reply(502, { success: false, error: REASON });
  const held = new Map([
    ["a", "Alpha"],
    ["b", "Beta"],
  ]);
  tracedFetch.mockImplementation(async (url: string, init?: RequestInit) => {
    if (init?.method !== "DELETE") {
      return reply(200, {
        success: true,
        data: Array.from(held, ([id, name]) => ({ id, name })),
      });
    }
    if (url.endsWith("/b")) return refusal();
    held.delete("a");
    return reply(200, { success: true });
  });
});

afterEach(async () => {
  await act(async () => root?.unmount());
  vi.unstubAllGlobals();
});

describe("deleteSelectedWorkflows", () => {
  it("shows why a delete was refused and keeps that workflow selected", async () => {
    await render("b");
    await deleteBoth();
    expect(library.workflowImportError).toBe(REASON);
    expect([...library.selectedWorkflowIds]).toEqual(["b"]);
    expect(library.isWorkflowSelectionMode).toBe(true);
    expect(library.showBatchDeleteDialog).toBe(false);
    expect(library.savedWorkflows.map((w) => w.id)).toEqual(["b"]);
    expect(resetToNew).not.toHaveBeenCalled();
  });

  it("names the workflow when the reason does not, and survives a failed request", async () => {
    refusal = async () => {
      throw new Error("connection lost");
    };
    await render("a");
    await deleteBoth();
    expect(library.workflowImportError).toBe("Beta: connection lost");
    expect([...library.selectedWorkflowIds]).toEqual(["b"]);
    expect(resetToNew).toHaveBeenCalledOnce();
  });

  it("takes an already deleted workflow as deleted", async () => {
    refusal = async () => reply(404, { success: false, error: "not found" });
    await render("other");
    await deleteBoth();
    expect(library.workflowImportError).toBeNull();
    expect(library.isWorkflowSelectionMode).toBe(false);
  });
});

describe("the data adapter's deleteWorkflow", () => {
  it("throws the runner's reason", async () => {
    await expect(createRunnerDataAdapter().deleteWorkflow("b")).rejects.toThrow(REASON);
  });
});
