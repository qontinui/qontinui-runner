/**
 * `sessionReopen` — what reopening a recently closed session does (plan
 * `2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search`,
 * Phase 5). The close → reopen round trip through the store is in the gate
 * file, `sessionBulkActions.test.ts`.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";
import served from "../../../src-tauri/tests/fixtures/cli_screens/served_profiles.json";
import { resetCliProfiles, setCliProfiles, type ServedCliProfile } from "./providerAdapter";

import type { ClosedSession, MemberOrg, SessionOrg } from "./sessionOrgTypes";
import {
  groupRestore,
  lastReopenable,
  planReopen,
  reopenClosedSession,
  type ReopenRow,
} from "./sessionReopen";
import type { SessionLocation } from "./sessionStatusModel";

const member = (groupId: string | null): MemberOrg => ({
  groupId,
  order: 0,
  pinned: false,
  tags: [],
  muted: false,
  snoozedUntil: null,
  lastSeenAt: null,
});

const org = (members: Record<string, MemberOrg>, groupIds = ["g", "h"]): SessionOrg => ({
  version: 1,
  revision: 1,
  groups: groupIds.map((id, order) => ({
    id,
    title: `Group ${id}`,
    colorRole: "info",
    collapsed: false,
    order,
    createdAt: 0,
  })),
  members,
  recentlyClosed: [],
  recentlyClosedTotal: 0,
  savedViews: [],
  dismissedSuggestions: [],
});

const closed = (sessionKey: string, over: Partial<ClosedSession> = {}): ClosedSession => ({
  sessionKey,
  title: sessionKey,
  closedAt: 0,
  resumeCmd: `claude --resume ${sessionKey}`,
  groupId: "g",
  ...over,
});

const row = (
  sessionId: string,
  location: SessionLocation,
  source: "transcript" | "tab" = "transcript",
  provider = "claude",
): ReopenRow => ({
  sessionId,
  source,
  provider,
  status: { location },
});

beforeEach(() => setCliProfiles(served as ServedCliProfile[]));
afterEach(() => resetCliProfiles());

describe("groupRestore", () => {
  it("adds it back to the group it closed from", () => {
    expect(groupRestore(closed("a"), org({}))).toEqual({
      ops: [{ op: "addMembers", groupId: "g", sessionKeys: ["a"] }],
      note: null,
    });
  });

  it("nothing to do when it is still there, or closed ungrouped", () => {
    expect(groupRestore(closed("a"), org({ a: member("g") }))).toEqual({ ops: [], note: null });
    expect(groupRestore(closed("a", { groupId: null }), org({}))).toEqual({ ops: [], note: null });
  });

  it("a group deleted since, or an unknown store, is said, not guessed", () => {
    expect(groupRestore(closed("a"), org({}, ["h"])).note).toContain("no longer exists");
    expect(groupRestore(closed("a"), null).note).toContain("unknown");
  });

  it("a later move to another group stands", () => {
    const r = groupRestore(closed("a"), org({ a: member("h") }));
    expect(r.ops).toEqual([]);
    expect(r.note).toContain("Group h");
  });
});

describe("planReopen", () => {
  it("resumes a transcript known not to be running, with its group restore", () => {
    const plan = planReopen(closed("a"), [row("a", "not-running")], org({}));
    expect(plan).toMatchObject({ kind: "resume", ops: [{ op: "addMembers" }] });
  });

  it("focuses one that is already live here — never forks it", () => {
    expect(planReopen(closed("a"), [row("a", "on-screen")], org({})).kind).toBe("focus");
    expect(planReopen(closed("a"), [row("a", "hidden-here")], org({})).kind).toBe("focus");
  });

  it("refuses one running elsewhere, one whose placement is unknown, one with no transcript", () => {
    expect(planReopen(closed("a"), [row("a", "unknown")], org({}))).toMatchObject({
      kind: "refused",
      reason: expect.stringContaining("unknown"),
    });
    expect(planReopen(closed("a"), [row("a", "outside-runner")], org({})).kind).toBe("refused");
    expect(planReopen(closed("a"), [row("a", "not-running", "tab")], org({})).kind).toBe("refused");
    expect(planReopen(closed("a"), [], org({})).kind).toBe("refused");
  });

  it("decides from the row's own CLI, whatever command the close recorded", () => {
    const at = (resumeCmd: string | null, provider: string) =>
      planReopen(
        closed("a", { resumeCmd }),
        [row("a", "not-running", "transcript", provider)],
        org({}),
      );
    expect(at(null, "claude").kind).toBe("resume");
    expect(at("claude --resume a", "unknown")).toMatchObject({
      kind: "refused",
      reason: expect.stringContaining("no known way to resume"),
    });
  });
});

describe("a session closed while the CLI profiles could not be read", () => {
  const entry = closed("a", { resumeCmd: null, groupId: null });
  const rows = [row("a", "not-running")];
  const effects = () => ({ resume: vi.fn(), focus: vi.fn(), applyOrg: vi.fn() });

  it("is refused only while they still cannot be, and reopens once they load", async () => {
    resetCliProfiles();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.mocked(invoke).mockRejectedValueOnce(new Error("ipc down"));
    const failed = effects();
    expect(await reopenClosedSession(entry, rows, org({}), failed)).toMatchObject({
      state: "not-done",
      detail: expect.stringContaining("try again"),
    });
    expect(failed.resume).not.toHaveBeenCalled();

    vi.mocked(invoke).mockResolvedValueOnce(served);
    const loaded = effects();
    expect((await reopenClosedSession(entry, rows, org({}), loaded)).state).toBe("done");
    expect(loaded.resume.mock.calls).toEqual([[rows[0]]]);
    warn.mockRestore();
  });
});

describe("lastReopenable (Ctrl+Shift+Backspace)", () => {
  it("takes the newest entry that would resume, passing over open and refused ones", () => {
    const entries = [closed("open"), closed("refused"), closed("b"), closed("c")];
    const rows = [
      row("open", "on-screen"),
      row("refused", "not-running", "transcript", "unknown"),
      row("b", "not-running"),
      row("c", "not-running"),
    ];
    expect(lastReopenable(entries, rows, org({}))?.entry.sessionKey).toBe("b");
  });

  it("null when nothing can be resumed", () => {
    expect(lastReopenable([closed("a")], [row("a", "on-screen")], org({}))).toBeNull();
    expect(lastReopenable([], [], org({}))).toBeNull();
  });
});
