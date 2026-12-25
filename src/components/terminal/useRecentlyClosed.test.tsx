// @vitest-environment jsdom
/** Resume, the reopen shortcut and "Show more", over a list of which only the newest entries are here. */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const exists = vi.hoisted(() => vi.fn<(path: string) => Promise<boolean>>());
vi.mock("@tauri-apps/plugin-fs", () => ({ exists }));

import { anEmptyWindow, type Shown } from "./closing/dom.testkit";
import type { ReopenRow } from "./sessionReopen";
import type { ClosedSession, SessionOrg } from "./sessionOrgTypes";
import {
  useRecentlyClosed,
  type UseRecentlyClosedDeps,
  type UseRecentlyClosedResult,
} from "./useRecentlyClosed";
import type { SessionOrgView } from "./useSessionOrg";

interface Row extends ReopenRow {
  sessionKey: string;
}

const closed = (sessionKey: string, resumable = true): ClosedSession => ({
  sessionKey,
  title: sessionKey,
  closedAt: 1,
  resumeCmd: resumable ? `cd "D:/wt/${sessionKey}" && claude --resume ${sessionKey}` : null,
  groupId: null,
});
const row = (sessionKey: string, source: Row["source"] = "transcript"): Row => ({
  sessionKey,
  source,
  status: { location: source === "tab" ? "hidden-here" : "not-running" },
});

const readClosed = vi.fn<(most: number) => Promise<readonly ClosedSession[]>>();
const resume = vi.fn<UseRecentlyClosedDeps<Row>["resume"]>();
const resumeTarget = vi.fn<UseRecentlyClosedDeps<Row>["resumeTarget"]>();
const focus = vi.fn<UseRecentlyClosedDeps<Row>["focus"]>();
let page: Shown;
let result: UseRecentlyClosedResult;

async function over(
  recentlyClosed: ClosedSession[],
  total: number,
  rows = [row("new"), row("old")],
) {
  const org = { recentlyClosed, recentlyClosedTotal: total } as SessionOrg;
  const view: SessionOrgView = { phase: "known", org, pending: 0, lastError: null };
  function Surface() {
    result = useRecentlyClosed({
      org: view,
      readClosed,
      rows,
      keyOf: ({ sessionKey }) => sessionKey,
      locationOf: (_, its) => its?.status.location ?? "not-running",
      applyOrg: vi.fn(),
      resume,
      resumeTarget,
      focus,
    });
    return null;
  }
  await page.show(<Surface />);
}

/** Somebody acted in this window just now, or nobody did. */
const aPersonActs = (isActive: boolean) =>
  vi.stubGlobal("navigator", { userActivation: { isActive } });

beforeEach(() => {
  vi.resetAllMocks();
  resume.mockResolvedValue("resumed");
  resumeTarget.mockResolvedValue("resumed");
  exists.mockResolvedValue(true);
  aPersonActs(true);
  page = anEmptyWindow();
});
afterEach(() => {
  page.leave();
  vi.unstubAllGlobals();
});

describe("the reopen shortcut", () => {
  it("takes the newest that can be reopened, without asking for more", async () => {
    await over([closed("gone", false), closed("new")], 300);
    expect(await result.reopenLastClosed()).toMatchObject({ state: "done" });
    expect(resume.mock.calls).toEqual([[row("new"), { startedByPerson: true }]]);
    expect(readClosed).not.toHaveBeenCalled();
  });

  it("goes on in the older ones when none of the newest can be, for the person who pressed it", async () => {
    readClosed.mockImplementation(async () => {
      // By now the press is long past.
      aPersonActs(false);
      return [closed("gone", false), closed("old")];
    });
    await over([closed("gone", false)], 300);
    expect(await result.reopenLastClosed()).toMatchObject({ state: "done" });
    expect(readClosed).toHaveBeenCalledWith(300);
    expect(resume.mock.calls).toEqual([[row("old"), { startedByPerson: true }]]);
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

  it("passes over a session that is open again in a tab", async () => {
    const rows = [row("again"), row("new"), row("again", "tab")];
    await over([closed("again"), closed("new")], 2, rows);
    expect(await result.reopenLastClosed()).toMatchObject({ state: "done" });
    expect(resume.mock.calls).toEqual([[row("new"), { startedByPerson: true }]]);
    expect(focus).not.toHaveBeenCalled();
  });
});

describe("a session whose transcript this window does not list", () => {
  const inAWorktree = closed("deep");
  const target = {
    claudeSessionId: "deep",
    displayName: "deep",
    workingDir: "D:/wt/deep",
    configDir: undefined,
  };

  it("opens again in the folder its entry names, for the person who pressed Resume", async () => {
    exists.mockImplementation(async () => {
      aPersonActs(false);
      return true;
    });
    await over([inAWorktree], 1);
    expect(await result.reopenClosed(inAWorktree)).toEqual({ state: "done", detail: "Reopened" });
    expect(resumeTarget.mock.calls).toEqual([
      [target, { startedByPerson: true, conversationName: "deep" }],
    ]);
    expect(resume).not.toHaveBeenCalled();
  });

  it("opens nothing when that folder is gone", async () => {
    exists.mockResolvedValue(false);
    await over([inAWorktree], 1);
    expect(await result.reopenClosed(inAWorktree)).toEqual({
      state: "not-done",
      detail: "not reopened: the folder it ran in is gone: D:/wt/deep",
    });
    expect(resumeTarget).not.toHaveBeenCalled();
  });

  it("is tried when nobody can tell whether the folder is there", async () => {
    exists.mockRejectedValue(new Error("forbidden path"));
    await over([inAWorktree], 1);
    expect(await result.reopenClosed(inAWorktree)).toMatchObject({ state: "done" });
    expect(exists).toHaveBeenCalledWith("D:/wt/deep");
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
