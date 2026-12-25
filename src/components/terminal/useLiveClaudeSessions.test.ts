import { afterEach, describe, it, expect, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

import {
  __resetLiveClaudeSessionsForTest,
  lastLookAtLiveSessions,
  refreshLiveClaudeSessions,
  sameEntries,
  sameNames,
} from "./useLiveClaudeSessions";

/**
 * `sameNames` is the invariant the whole polling design rests on: the store
 * publishes a NEW map only when the content changed, which is what lets
 * `useSessionManager` list the map directly in its `allSessions` dependency
 * array. If this ever returns `false` for equal content, every 30s poll
 * rebuilds every `UnifiedSession` and the regression is invisible except as
 * jank — so it gets its own tests rather than riding on the callers'.
 *
 * The hook itself is not exercised here: the runner's vitest env is `node`
 * (no jsdom, no `@testing-library/react`), matching `PastSessionsView.test.ts`
 * and `LaunchMenu.test.tsx`. On-device behaviour is verified against a temp
 * runner.
 */
describe("sameNames", () => {
  it("is true for the same reference", () => {
    const m = new Map([["a", "one"]]);
    expect(sameNames(m, m)).toBe(true);
  });

  it("is true for distinct maps with equal content", () => {
    expect(
      sameNames(
        new Map([
          ["a", "one"],
          ["b", "two"],
        ]),
        new Map([
          ["a", "one"],
          ["b", "two"],
        ]),
      ),
    ).toBe(true);
  });

  it("ignores insertion order", () => {
    expect(
      sameNames(
        new Map([
          ["a", "one"],
          ["b", "two"],
        ]),
        new Map([
          ["b", "two"],
          ["a", "one"],
        ]),
      ),
    ).toBe(true);
  });

  it("is false when a name changed — the /rename case that must republish", () => {
    expect(sameNames(new Map([["a", "old"]]), new Map([["a", "new"]]))).toBe(false);
  });

  it("is false when an entry was added or removed", () => {
    expect(sameNames(new Map([["a", "one"]]), new Map())).toBe(false);
    expect(
      sameNames(
        new Map([["a", "one"]]),
        new Map([
          ["a", "one"],
          ["b", "two"],
        ]),
      ),
    ).toBe(false);
  });

  it("is false when a key was swapped for another at the same size", () => {
    // Guards against a size-only comparison.
    expect(sameNames(new Map([["a", "one"]]), new Map([["b", "one"]]))).toBe(false);
  });

  it("is true for two empty maps", () => {
    expect(sameNames(new Map(), new Map())).toBe(true);
  });
});

describe("sameEntries", () => {
  const e = (pid: number, status: string, runnerManaged: boolean, resumeCommand = "resume") => ({
    pid,
    status,
    runnerManaged,
    resumeCommand,
  });

  it("is true for equal content in distinct maps", () => {
    expect(
      sameEntries(new Map([["a", e(1, "idle", true)]]), new Map([["a", e(1, "idle", true)]])),
    ).toBe(true);
  });

  it("is false when a status, pid, runnerManaged or resume line changed — each must republish", () => {
    const base = new Map([["a", e(1, "idle", true)]]);
    expect(sameEntries(base, new Map([["a", e(1, "busy", true)]]))).toBe(false);
    expect(sameEntries(base, new Map([["a", e(2, "idle", true)]]))).toBe(false);
    expect(sameEntries(base, new Map([["a", e(1, "idle", false)]]))).toBe(false);
    expect(sameEntries(base, new Map([["a", e(1, "idle", true, "other")]]))).toBe(false);
  });
});

describe("lastLookAtLiveSessions", () => {
  afterEach(() => vi.useRealTimers());

  /** One look, begun at `began`; the runner takes four seconds over it. */
  async function look(began: number, answer: unknown) {
    vi.setSystemTime(began);
    invoke.mockImplementation(async () => {
      vi.setSystemTime(began + 4_000);
      return answer;
    });
    await refreshLiveClaudeSessions();
  }

  it("is when the last look that was answered began", async () => {
    vi.useFakeTimers();
    __resetLiveClaudeSessionsForTest();
    expect(lastLookAtLiveSessions()).toBeNull();
    await look(1_000, { success: true, data: { sessions: [] } });
    expect(lastLookAtLiveSessions()).toBe(1_000);
    await look(31_000, { success: false });
    await look(61_000, Promise.reject(new Error("no answer")));
    expect(lastLookAtLiveSessions()).toBe(1_000);
  });
});
