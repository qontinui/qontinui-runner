/**
 * The reopen chord (Ctrl+Shift+Backspace) when the CLI profiles cannot be read:
 * a resumable entry is held back for that reason, which is not "nothing can be
 * reopened".
 */
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("react", async () => {
  const { hooksHarness } = await import("@/lib/__test-helpers__/hooks-harness");
  return hooksHarness.reactMock;
});
const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

import { hooksHarness as harness } from "@/lib/__test-helpers__/hooks-harness";
import servedProfiles from "../../../src-tauri/tests/fixtures/cli_screens/served_profiles.json";
import { resetCliProfiles } from "./providerAdapter";
import type { ReopenRow } from "./sessionReopen";
import type { SessionOrg } from "./sessionOrgTypes";
import type { SessionOrgView } from "./useSessionOrg";
import { useRecentlyClosed, type UseRecentlyClosedResult } from "./useRecentlyClosed";

const ID = "11111111-1111-4111-8111-111111111111";

const org: SessionOrg = {
  version: 1,
  revision: 1,
  groups: [],
  members: {},
  recentlyClosed: [
    { sessionKey: ID, title: "closed", closedAt: 0, resumeCmd: null, groupId: null },
  ],
  recentlyClosedTotal: 1,
  savedViews: [],
  dismissedSuggestions: [],
};

async function pressChord(location: ReopenRow["status"]["location"]) {
  const resume = vi.fn();
  const row: ReopenRow = {
    sessionId: ID,
    source: "transcript",
    provider: "claude",
    status: { location },
  };
  let hook: UseRecentlyClosedResult | null = null;
  harness.reset();
  harness.renderSettled(() => {
    harness.beginRender();
    hook = useRecentlyClosed({
      org: { phase: "known", org } as SessionOrgView,
      rows: [row],
      applyOrg: vi.fn(),
      resume,
      focus: vi.fn(),
    });
  });
  const mounted = hook as unknown as UseRecentlyClosedResult;
  return { result: await mounted.reopenLastClosed(), resume };
}

afterEach(() => {
  resetCliProfiles();
  vi.restoreAllMocks();
});

describe("reopenLastClosed", () => {
  it("says to try again when the CLI profiles could not be read", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    invoke.mockRejectedValue(new Error("ipc down"));
    const { result, resume } = await pressChord("not-running");
    expect(result).toEqual({ state: "not-done", detail: expect.stringContaining("try again") });
    expect(resume).not.toHaveBeenCalled();
  });

  it("answers null when the only entry is refused for another reason", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    invoke.mockRejectedValue(new Error("ipc down"));
    expect((await pressChord("on-screen")).result).toBeNull();
  });

  it("resumes the entry once the profiles load", async () => {
    invoke.mockResolvedValue(servedProfiles);
    const { result, resume } = await pressChord("not-running");
    expect(result?.state).toBe("done");
    expect(resume).toHaveBeenCalledTimes(1);
  });
});
