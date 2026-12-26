// @vitest-environment jsdom
/**
 * What the Session Manager knows about a closed session, over what the runner
 * serves: whether it runs again, and where it is opened again. Only the Tauri
 * boundary is faked.
 */

import { afterEach, beforeEach, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

import { anEmptyWindow, settle, type Shown } from "./closing/dom.testkit";
import served from "../../../src-tauri/tests/fixtures/cli_screens/served_profiles.json";
import { resetCliProfiles } from "./providerAdapter";
import type { ClosedSession, SessionOrg } from "./sessionOrgTypes";
import { __resetLiveClaudeSessionsForTest } from "./useLiveClaudeSessions";
import { useSessionManager, type UseSessionManagerReturn } from "./useSessionManager";
import type { TerminalTab } from "./useTerminalManager";
import type { TranscriptSession } from "./useTranscriptSessions";

const LINE = 'cd "D:/wt/a" && CLAUDE_CONFIG_DIR="C:/claude/.claude-gmail" claude --resume a';
const entry = (over: Partial<ClosedSession> = {}): ClosedSession => ({
  sessionKey: "a",
  title: "Fix the build",
  closedAt: 1,
  resumeCmd: LINE,
  groupId: null,
  ...over,
});
const transcript = {
  session_id: "a",
  project_path: "D:/wt",
  config_dir: "C:/claude/.claude-gmail",
  message_count: 3,
  last_modified: "2026-12-25T00:00:00Z",
  display_name: "a",
} as TranscriptSession;
const tab: TerminalTab = {
  id: "t-a",
  title: "a",
  pid: 1,
  isAlive: true,
  exitCode: null,
  claudeSessionId: "a",
};
/** The session as Claude Code's own registry lists it while it runs in this runner. */
const running = {
  sessionId: "a",
  name: "",
  pid: 7,
  account: { label: "gmail", wrapper: "clg" },
  workingDir: "D:/wt/a",
  status: "idle",
  kind: "interactive",
  startedAt: 1,
  updatedAt: 1,
  resumeCommand: LINE,
  runnerManaged: true,
  terminalId: "t-far",
  pageId: "p-far",
};

const onResumeSession = vi.fn(async () => "resumed" as const);
const onResumeTarget = vi.fn(async () => "resumed" as const);
const onFocusSessionTab = vi.fn();
const onGoToPane = vi.fn((_pane: object): "revealed" | "not-found" => "revealed");
let page: Shown;
let manager: UseSessionManagerReturn;

async function over(window: {
  closed?: ClosedSession;
  live?: (typeof running)[];
  tabs?: TerminalTab[];
  transcripts?: TranscriptSession[];
}) {
  const recentlyClosed = window.closed ? [window.closed] : [];
  const org = { revision: 1, groups: [], members: {}, savedViews: [], dismissedSuggestions: [] };
  const answers: Record<string, unknown> = {
    session_org_get: {
      status: "known",
      org: {
        ...org,
        recentlyClosed,
        recentlyClosedTotal: recentlyClosed.length,
      } as unknown as SessionOrg,
      reason: null,
      preservedAt: null,
    },
    terminal_cli_profiles: served,
    terminal_claude_session_list_live: { success: true, data: { sessions: window.live ?? [] } },
    transcript_find_external_processes: { success: true, data: { processes: [], stale: false } },
  };
  invoke.mockImplementation(async (command: string) => answers[command] ?? null);
  function Page() {
    manager = useSessionManager({
      tabs: window.tabs ?? [],
      sessionStates: {},
      staleTabs: new Set<string>(),
      transcriptSessions: window.transcripts ?? [],
      sessionsLoading: false,
      desktopNotify: false,
      onRefreshSessions: () => {},
      onResumeSession,
      onResumeTarget,
      onSelectSession: () => {},
      onFocusSessionTab,
      onGoToPane,
      onCloseSessionTab: async () => ({ kind: "killed" }),
      visibleTabIds: new Set<string>(),
    });
    return null;
  }
  await page.show(<Page />);
  await settle();
}

async function reopen(closed: ClosedSession) {
  let result: unknown;
  await settle(async () => {
    result = await manager.reopenClosed(closed);
  });
  return result;
}

beforeEach(() => {
  vi.clearAllMocks();
  vi.stubGlobal("fetch", async () => Promise.reject(new Error("no runner in a unit test")));
  __resetLiveClaudeSessionsForTest();
  resetCliProfiles();
  page = anEmptyWindow();
});
afterEach(() => {
  page.leave();
  vi.unstubAllGlobals();
});

it("opens a session of a worktree again in its folder, with its account", async () => {
  await over({ closed: entry() });
  expect(await reopen(entry())).toEqual({ state: "done", detail: "Reopened" });
  expect(onResumeTarget.mock.calls).toEqual([
    [
      {
        claudeSessionId: "a",
        displayName: "Fix the build",
        workingDir: "D:/wt/a",
        configDir: "C:/claude/.claude-gmail",
      },
      expect.objectContaining({ conversationName: "Fix the build" }),
    ],
  ]);
  expect(onResumeSession).not.toHaveBeenCalled();
});

it("shows the tab of one that is open again, also when it closed only a moment ago", async () => {
  await over({ tabs: [tab], live: [running] });
  for (const closedAt of [1, Date.now() + 1]) {
    const result = await reopen(entry({ closedAt }));
    expect(result).toMatchObject({ detail: "Already open — focused it" });
  }
  const shown = ["t-a", "t-a", "tab"];
  expect(onFocusSessionTab.mock.calls).toEqual([shown, shown]);
  expect(onResumeTarget).not.toHaveBeenCalled();
});

it("goes to the tab of a session that runs on another page, and starts no second one", async () => {
  await over({ closed: entry(), live: [running] });
  expect(manager.recentlyClosed.isOpenAgain(entry())).toBe(true);
  expect(await reopen(entry())).toEqual({
    state: "done",
    detail: "Already open — went to its tab",
  });
  expect(onGoToPane).toHaveBeenCalledWith(
    expect.objectContaining({ terminalId: "t-far", pageId: "p-far" }),
  );
  onGoToPane.mockReturnValueOnce("not-found");
  expect(await reopen(entry())).toMatchObject({ state: "not-done" });
  expect(onResumeTarget).not.toHaveBeenCalled();
});

it("reopens one that closed a moment ago, although the last look still saw it running", async () => {
  await over({ transcripts: [transcript], live: [running] });
  expect(await reopen(entry({ closedAt: Date.now() + 1 }))).toMatchObject({ detail: "Reopened" });
  expect(onResumeSession).toHaveBeenCalledTimes(1);
  // Of one that closed before that look, it still counts.
  expect(await reopen(entry())).toMatchObject({ detail: "Already open — went to its tab" });
  expect(onResumeSession).toHaveBeenCalledTimes(1);
});

it("keeps, of a session closed by hand, the line that names its folder", async () => {
  await over({ tabs: [tab], live: [running] });
  await settle(() => manager.forceCloseSessions(manager.sessions));
  const applied = invoke.mock.calls.find(([command]) => command === "session_org_apply");
  expect(applied?.[1].ops).toMatchObject([{ sessionKey: "a", resumeCmd: LINE }]);
});
