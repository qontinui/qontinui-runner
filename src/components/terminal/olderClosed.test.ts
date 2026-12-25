/** What was read of the older closed sessions stays in the window's copy of the store. */

import { describe, expect, it } from "vitest";

import { withOlderClosed } from "./olderClosed";
import type { ClosedSession, SessionOrg, SessionOrgSnapshot } from "./sessionOrgTypes";

const closed = (sessionKey: string, closedAt: number): ClosedSession => ({
  sessionKey,
  title: `closed at ${closedAt}`,
  closedAt,
  resumeCmd: null,
  groupId: null,
});

function carrying(recentlyClosed: ClosedSession[], total: number): SessionOrgSnapshot {
  const org: SessionOrg = {
    version: 1,
    revision: 1,
    groups: [],
    members: {},
    recentlyClosed,
    recentlyClosedTotal: total,
    savedViews: [],
    dismissedSuggestions: [],
  };
  return { status: "known", org, reason: null, preservedAt: null };
}
const lines = ({ org }: SessionOrgSnapshot) =>
  org?.recentlyClosed.map(({ sessionKey, closedAt }) => `${sessionKey}@${closedAt}`);

describe("withOlderClosed", () => {
  const whole = carrying([closed("c", 3), closed("b", 2), closed("a", 1)], 3);

  it("keeps the older ones behind the newest few", () => {
    const next = withOlderClosed(carrying([closed("d", 4), closed("c", 3)], 4), whole);
    expect(lines(next)).toEqual(["d@4", "c@3", "b@2", "a@1"]);
    expect(next.org?.recentlyClosedTotal).toBe(4);
  });

  it("has one entry for a session that was closed again, the newer one", () => {
    const next = withOlderClosed(carrying([closed("a", 5), closed("c", 3)], 3), whole);
    expect(lines(next)).toEqual(["a@5", "c@3", "b@2"]);
  });

  it("forgets with the runner: its total says how many of the newest are left", () => {
    expect(lines(withOlderClosed(carrying([closed("c", 3)], 2), whole))).toEqual(["c@3", "b@2"]);
  });

  it("is the newer one itself when there is nothing to add", () => {
    const newest = carrying([closed("d", 4), closed("c", 3)], 4);
    expect(withOlderClosed(newest, carrying([closed("c", 3)], 3))).toBe(newest);
    expect(withOlderClosed(newest, null)).toBe(newest);
  });

  it("invents nothing for a store that could not be read", () => {
    const unread: SessionOrgSnapshot = {
      status: "unknown",
      org: null,
      reason: "unreadable file",
      preservedAt: null,
    };
    expect(withOlderClosed(unread, whole)).toBe(unread);
    expect(withOlderClosed(whole, unread)).toBe(whole);
  });
});
