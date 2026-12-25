// @vitest-environment jsdom
/** The reopen shortcut and "Show more" over a list of which only the newest entries are here. */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { anEmptyWindow, type Shown } from "./closing/dom.testkit";
import type { ReopenRow } from "./sessionReopen";
import type { ClosedSession, SessionOrg } from "./sessionOrgTypes";
import { useRecentlyClosed, type UseRecentlyClosedResult } from "./useRecentlyClosed";
import type { SessionOrgView } from "./useSessionOrg";

const closed = (sessionKey: string, resumable = true): ClosedSession => ({
  sessionKey,
  title: sessionKey,
  closedAt: 1,
  resumeCmd: resumable ? `claude --resume ${sessionKey}` : null,
  groupId: null,
});
const row = (sessionId: string): ReopenRow => ({
  sessionId,
  source: "transcript",
  status: { location: "not-running" },
});

const readClosed = vi.fn<(most: number) => Promise<readonly ClosedSession[]>>();
const resume = vi.fn<(row: ReopenRow) => void>();
let page: Shown;
let result: UseRecentlyClosedResult;

async function over(recentlyClosed: ClosedSession[], total: number) {
  const org = { recentlyClosed, recentlyClosedTotal: total } as SessionOrg;
  const view: SessionOrgView = { phase: "known", org, pending: 0, lastError: null };
  const rows = [row("new"), row("old")];
  function Surface() {
    result = useRecentlyClosed({
      org: view,
      readClosed,
      rows,
      applyOrg: vi.fn(),
      resume,
      focus: vi.fn(),
    });
    return null;
  }
  await page.show(<Surface />);
}

beforeEach(() => {
  readClosed.mockReset();
  resume.mockReset();
  page = anEmptyWindow();
});
afterEach(() => page.leave());

describe("the reopen shortcut", () => {
  it("takes the newest that can be reopened, without asking for more", async () => {
    await over([closed("gone", false), closed("new")], 300);
    expect(await result.reopenLastClosed()).toMatchObject({ state: "done" });
    expect(resume.mock.calls).toEqual([[row("new")]]);
    expect(readClosed).not.toHaveBeenCalled();
  });

  it("goes on in the older ones when none of the newest can be", async () => {
    readClosed.mockResolvedValue([closed("gone", false), closed("old")]);
    await over([closed("gone", false)], 300);
    expect(await result.reopenLastClosed()).toMatchObject({ state: "done" });
    expect(readClosed).toHaveBeenCalledWith(300);
    expect(resume.mock.calls).toEqual([[row("old")]]);
  });

  it("does not say that there is none when the older ones could not be read", async () => {
    readClosed.mockRejectedValue(new Error("ipc down"));
    await over([closed("gone", false)], 300);
    expect(await result.reopenLastClosed()).toEqual({
      state: "unknown",
      detail: "Not reopened: the older closed sessions could not be read",
    });
  });

  it("says that there is none when all were looked at", async () => {
    await over([closed("gone", false)], 1);
    expect(await result.reopenLastClosed()).toBeNull();
    expect(readClosed).not.toHaveBeenCalled();
  });
});

it("says how many there are, and whether more could be read", async () => {
  await over([closed("new")], 300);
  expect(result.recentlyClosed).toMatchObject({ entries: [closed("new")], total: 300 });
  readClosed.mockResolvedValueOnce([]).mockRejectedValueOnce(new Error("ipc down"));
  expect(await result.recentlyClosed.readMore(125)).toBe(true);
  expect(await result.recentlyClosed.readMore(125)).toBe(false);
  expect(readClosed.mock.calls).toEqual([[125], [125]]);
});
