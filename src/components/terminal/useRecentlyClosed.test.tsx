// @vitest-environment jsdom
/** Resume, the reopen shortcut and "Show more", over a list of which only the newest entries are here. */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn<(command: string, args: unknown) => Promise<unknown>>());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

import { anEmptyWindow, type Shown } from "./closing/dom.testkit";
import served from "../../../src-tauri/tests/fixtures/cli_screens/served_profiles.json";
import { resetCliProfiles, setCliProfiles, type ServedCliProfile } from "./providerAdapter";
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
  provider: "claude",
  status: { location: source === "tab" ? "hidden-here" : "not-running" },
  zoneTabId: source === "tab" ? `tab-${sessionKey}` : null,
});

const readClosed = vi.fn<(most: number) => Promise<readonly ClosedSession[]>>();
const resume = vi.fn<UseRecentlyClosedDeps<Row>["resume"]>();
const resumeTarget = vi.fn<UseRecentlyClosedDeps<Row>["resumeTarget"]>();
const focus = vi.fn<UseRecentlyClosedDeps<Row>["focus"]>();
const goToTab = vi.fn<UseRecentlyClosedDeps<Row>["goToTab"]>();
let page: Shown;
let result: UseRecentlyClosedResult;

async function over(
  recentlyClosed: ClosedSession[],
  total: number,
  rows = [row("new"), row("old")],
  view: SessionOrgView = {
    phase: "known",
    org: { recentlyClosed, recentlyClosedTotal: total } as SessionOrg,
    pending: 0,
    lastError: null,
  },
) {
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
      folderOf: ({ sessionKey }) => `D:/wt/${sessionKey}`,
      focus,
      goToTab,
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
  setCliProfiles(served as ServedCliProfile[]);
  resume.mockResolvedValue("resumed");
  resumeTarget.mockResolvedValue("resumed");
  invoke.mockResolvedValue(false);
  aPersonActs(true);
  page = anEmptyWindow();
});
afterEach(() => {
  page.leave();
  resetCliProfiles();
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

  it("says to try again when the CLI profiles could not be read, and resumes once they load", async () => {
    resetCliProfiles();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    invoke.mockRejectedValue(new Error("ipc down"));
    await over([closed("new", false)], 1);
    expect(await result.reopenLastClosed()).toEqual({
      state: "not-done",
      detail: expect.stringContaining("try again"),
    });
    expect(resume).not.toHaveBeenCalled();

    invoke.mockImplementation(async (command) =>
      command === "terminal_cli_profiles" ? served : false,
    );
    expect(await result.reopenLastClosed()).toMatchObject({ state: "done" });
    expect(resume).toHaveBeenCalledTimes(1);
    warn.mockRestore();
  });

  it("says that there is none when the only entry is refused for another reason", async () => {
    resetCliProfiles();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    invoke.mockRejectedValue(new Error("ipc down"));
    await over([closed("again", false)], 1, [row("again", "tab")]);
    expect(await result.reopenLastClosed()).toBeNull();
    warn.mockRestore();
  });

  it("says that there is none when all were looked at", async () => {
    await over([closed("gone", false)], 1);
    expect(await result.reopenLastClosed()).toBeNull();
    expect(readClosed).not.toHaveBeenCalled();
  });

  it("does not say that there is none when the store is not known", async () => {
    const reason = "the file could not be read";
    await over([], 0, [], { phase: "unknown", reason } as SessionOrgView);
    expect(await result.reopenLastClosed()).toEqual({
      state: "unknown",
      detail: "Not reopened: the file could not be read",
    });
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
    invoke.mockImplementation(async () => {
      aPersonActs(false);
      return false;
    });
    await over([inAWorktree], 1);
    expect(await result.reopenClosed(inAWorktree)).toEqual({ state: "done", detail: "Reopened" });
    expect(resumeTarget.mock.calls).toEqual([
      [target, { startedByPerson: true, conversationName: "deep" }],
    ]);
    expect(resume).not.toHaveBeenCalled();
  });

  it("opens nothing when that folder is gone", async () => {
    invoke.mockResolvedValue(true);
    await over([inAWorktree], 1);
    expect(await result.reopenClosed(inAWorktree)).toEqual({
      state: "not-done",
      detail: "not reopened: the folder it ran in is gone: D:/wt/deep",
    });
    expect(resumeTarget).not.toHaveBeenCalled();
  });

  it("is tried when nobody can tell whether the folder is there", async () => {
    invoke.mockRejectedValue(new Error("no such command"));
    await over([inAWorktree], 1);
    expect(await result.reopenClosed(inAWorktree)).toMatchObject({ state: "done" });
    expect(invoke.mock.calls).toEqual([["folder_is_gone", { path: "D:/wt/deep" }]]);
  });
});

it("opens nothing for a listed conversation either when its folder is gone", async () => {
  invoke.mockResolvedValue(true);
  await over([closed("new")], 1);
  expect(await result.reopenClosed(closed("new"))).toMatchObject({
    detail: "not reopened: the folder it ran in is gone: D:/wt/new",
  });
  expect(resume).not.toHaveBeenCalled();
});

it("says which of them runs again in this runner", async () => {
  await over([closed("again"), closed("new")], 2, [row("again", "tab"), row("new")]);
  const { entries, isOpenAgain } = result.recentlyClosed;
  expect(entries?.map(isOpenAgain)).toEqual([true, false]);
});

it("says how many there are, and whether more could be read", async () => {
  await over([closed("new")], 300);
  expect(result.recentlyClosed).toMatchObject({ entries: [closed("new")], total: 300 });
  readClosed.mockResolvedValueOnce([]).mockRejectedValueOnce(new Error("ipc down"));
  expect(await result.recentlyClosed.readMore(125)).toBe(true);
  expect(await result.recentlyClosed.readMore(125)).toBe(false);
  expect(readClosed.mock.calls).toEqual([[125], [125]]);
});
