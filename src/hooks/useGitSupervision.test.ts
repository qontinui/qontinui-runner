import { describe, expect, it } from "vitest";
import { __testables, type GitSupervisionEvent } from "./useGitSupervision";

/** A commit event as `git_watcher.rs` writes it (`enrich_commit_metadata`). */
const commit = (path: string): GitSupervisionEvent => ({
  id: "evt-1",
  kind: "commit",
  timestamp: 0,
  provenance: "git-supervised",
  payload: { changed_files: [{ path, status: "modified" }] },
});

const known = new Set(["settings-agentic", "idle"]);

describe("inferStateId on a commit event", () => {
  it("reads changed_files, the name git_watcher.rs writes", () => {
    const event = commit("specs/pages/settings-agentic/spec.uibridge.json");
    expect(__testables.inferStateId(event, known)).toBe("settings-agentic");
  });

  it("does not name a state after a source file that shares its name", () => {
    const event = commit("src-tauri/src/looping_agent/idle.rs");
    expect(__testables.inferStateId(event, known)).toBeUndefined();
  });
});
