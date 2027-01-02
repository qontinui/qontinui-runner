// @vitest-environment jsdom
/**
 * The accounts and the latest plan are read once per window, however many
 * Terminal pages need them, and every page shows the same answer.
 */

import { act, createElement, Fragment } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const runner = vi.hoisted(() => ({
  invoke: vi.fn<(cmd: string) => Promise<unknown>>(),
  changed: new Set<() => void>(),
  listenFails: false,
}));
vi.mock("@tauri-apps/api/core", () => ({
  invoke: runner.invoke,
  convertFileSrc: (s: string) => s,
  transformCallback: () => 0,
  isTauri: () => false,
  Channel: class {},
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: async (name: string, handler: () => void) => {
    if (name === "claude-accounts-changed") {
      if (runner.listenFails) throw new Error("no events");
      runner.changed.add(handler);
    }
    return () => {};
  },
  once: async () => () => {},
  emit: async () => {},
}));

import {
  __resetClaudeAccountSettingsForTest,
  useClaudeAccountSettings,
} from "./claudeAccountSettings";
import { __resetLatestPlanForTest } from "./latestPlan";
import { SinceRestartSection } from "./SinceRestartSection";
import { SinceRestartProvider } from "./SinceRestartContext";
import { sinceRestartAccountId } from "./sinceRestart";
import { useSessionManager } from "./useSessionManager";
import { useWorkflowGeneration } from "./useWorkflowGeneration";

const DIRS = "get_claude_config_dirs";
const COMMANDS = "get_claude_account_launch_commands";
const PLAN = "get_latest_plan_content";

type Manager = ReturnType<typeof useSessionManager>;
type Workflow = ReturnType<typeof useWorkflowGeneration>;

let root: Root;
let pages: Shown[];
/** What the runner answers; a command that is not named here fails. */
let answers: Record<string, unknown>;

const params = {
  tabs: [],
  sessionStates: {},
  staleTabs: new Set<string>(),
  transcriptSessions: [],
  sessionsLoading: false,
  desktopNotify: false,
  onRefreshSessions: () => {},
  onResumeSession: async () => "resumed" as const,
  onResumeTarget: async () => "resumed" as const,
  onSelectSession: () => {},
} as unknown as Parameters<typeof useSessionManager>[0];

type Shown = { manager: Manager; workflow: Workflow };
function Page({ n, onShow }: { n: number; onShow: (shown: Shown) => void }) {
  const manager = useSessionManager({ ...params, pageId: `p${n}` });
  const workflow = useWorkflowGeneration({
    activeId: null,
    tabs: [],
    loadMessages: async () => [],
    pageId: `p${n}`,
  });
  onShow({ manager, workflow });
  return null;
}

async function settle() {
  await act(async () => {
    for (let i = 0; i < 20; i++) await Promise.resolve();
    await new Promise((resolve) => setTimeout(resolve));
  });
}
async function show(count: number) {
  act(() =>
    root.render(
      createElement(
        Fragment,
        null,
        Array.from({ length: count }, (_, n) =>
          createElement(Page, { key: n, n, onShow: (shown) => (pages[n] = shown) }),
        ),
      ),
    ),
  );
  await settle();
}
const calls = (cmd: string) => runner.invoke.mock.calls.filter(([c]) => c === cmd).length;
const plan = (content: string) => ({ found: true, filename: `${content}.md`, content });

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  vi.spyOn(console, "warn").mockImplementation(() => {});
  __resetClaudeAccountSettingsForTest();
  __resetLatestPlanForTest();
  runner.changed.clear();
  runner.listenFails = false;
  answers = {
    [DIRS]: { dirs: ["/a"] },
    [COMMANDS]: { commands: { "/a": "cla" } },
    [PLAN]: plan("one"),
  };
  runner.invoke.mockReset();
  runner.invoke.mockImplementation(async (cmd) => {
    if (![DIRS, COMMANDS, PLAN].includes(cmd)) return null;
    return cmd in answers
      ? { success: true, data: answers[cmd] }
      : { success: false, message: "cannot be read" };
  });
  pages = [];
  root = createRoot(document.createElement("div"));
});

afterEach(() => {
  act(() => root.unmount());
  vi.restoreAllMocks();
});

describe("the accounts", () => {
  it("are read once for three pages", async () => {
    await show(3);
    expect([calls(DIRS), calls(COMMANDS)]).toEqual([1, 1]);
    expect(calls("get_claude_default_launch_command")).toBe(0);
    for (const { manager } of pages) {
      expect(manager.savedConfigDirs).toEqual(["/a"]);
      expect(manager.launchCommands).toEqual({ "/a": "cla" });
    }
    // Nor again for a page that is added later.
    await show(4);
    expect([calls(DIRS), calls(COMMANDS)]).toEqual([1, 1]);
    expect(pages[3]?.manager.savedConfigDirs).toEqual(["/a"]);
  });

  it("are asked for again by a page mounted after a failed read, for every page", async () => {
    delete answers[DIRS];
    await show(2);
    expect(calls(DIRS)).toBe(1);
    expect(pages[0]?.manager.launchCommands).toEqual({ "/a": "cla" });
    answers[DIRS] = { dirs: ["/a"] };
    await show(3);
    expect(calls(DIRS)).toBe(2);
    for (const { manager } of pages) expect(manager.savedConfigDirs).toEqual(["/a"]);
  });

  it("follow a change in Settings on every page, also down to no account", async () => {
    await show(3);
    expect(runner.changed.size).toBe(1);
    const change = async (dirs: string[]) => {
      answers[DIRS] = { dirs };
      runner.changed.forEach((handler) => handler());
      await settle();
      for (const { manager } of pages) expect(manager.savedConfigDirs).toEqual(dirs);
    };
    await change(["/a", "/b"]);
    await change([]);
    expect(calls(DIRS)).toBe(3);
  });

  it("are read again when the window gets the focus, once for all pages", async () => {
    await show(3);
    let drawn = 0;
    const readers = createRoot(document.createElement("div"));
    const Reader = () => {
      useClaudeAccountSettings();
      drawn++;
      return null;
    };
    act(() => readers.render(createElement(Reader)));
    window.dispatchEvent(new Event("focus"));
    await settle();
    expect([calls(DIRS), calls(COMMANDS)]).toEqual([2, 2]);
    expect(drawn, "the same accounts are not drawn again").toBe(1);
    answers[DIRS] = { dirs: ["/a", "/other-runner"] };
    window.dispatchEvent(new Event("focus"));
    await settle();
    for (const { manager } of pages) {
      expect(manager.savedConfigDirs).toEqual(["/a", "/other-runner"]);
    }
    act(() => readers.unmount());
  });

  it("are followed by a later read when the first could not follow them", async () => {
    runner.listenFails = true;
    await show(1);
    expect(runner.changed.size).toBe(0);
    runner.listenFails = false;
    window.dispatchEvent(new Event("focus"));
    await settle();
    expect(runner.changed.size).toBe(1);
  });

  it("are read once more when they change during a read", async () => {
    let answer = (_: unknown) => {};
    runner.invoke.mockImplementationOnce(async () => new Promise((r) => (answer = r)));
    const { refreshClaudeAccountSettings, loadClaudeAccountSettingsOnce } =
      await import("./claudeAccountSettings");
    loadClaudeAccountSettingsOnce();
    await settle();
    answers[DIRS] = { dirs: ["/new"] };
    refreshClaudeAccountSettings();
    answer({ success: true, data: { dirs: ["/old"] } });
    await show(1);
    expect(pages[0]?.manager.savedConfigDirs).toEqual(["/new"]);
  });
});

describe("the account chooser of the sessions before a restart", () => {
  const lost = {
    claudeSessionId: "s1",
    terminalId: "t1",
    pageId: "p1",
    zoneIndex: 0,
    title: "claude",
    sessionName: "one",
    provider: "claude",
    workingDir: "/r",
    lastSeenAt: 1_000,
    finished: false,
    restorable: true,
    outcome: "missing",
    resumeAccount: { known: false, configDir: null },
  };
  const roster = { returned: [], missing: [lost], finished: [], closedByUser: [] };
  const report = {
    status: "ok",
    verdict: "partial",
    generatedAt: 10_000,
    ...roster,
    expected: [lost],
    current: { capturedAtMs: 10_000, bootAtMs: 9_000, sessions: [] },
    generations: [
      {
        ...roster,
        file: "g1",
        thisBoot: true,
        verdict: "partial",
        bootAtMs: 1_000,
        capturedAtMs: 4_000,
        rotatedAtMs: 5_000,
      },
    ],
  };
  const chooser = () =>
    document.querySelector<HTMLSelectElement>(
      `[data-ui-bridge-id="${sinceRestartAccountId("s1")}"]`,
    );

  it("says that the accounts could not be read, and asks again when it is opened", async () => {
    delete answers[DIRS];
    const answer = runner.invoke.getMockImplementation();
    runner.invoke.mockImplementation(async (cmd) =>
      cmd === "session_ledger_report" ? report : answer?.(cmd),
    );
    const pagesRestored = new Set(["p1"]);
    const none = new Set<string>();
    const host = document.body.appendChild(document.createElement("div"));
    const chooserRoot = createRoot(host);
    act(() =>
      chooserRoot.render(
        <SinceRestartProvider
          needsAccountRecords={[]}
          restoreCompletePages={pagesRestored}
          restoreDeferredPages={none}
          resume={async () => ({}) as never}
          openPrevious={() => {}}
        >
          <SinceRestartSection />
        </SinceRestartProvider>,
      ),
    );
    await settle();
    expect(chooser()?.options[0]?.text).toBe("Accounts could not be read");

    answers[DIRS] = { dirs: ["/acct-x"] };
    act(() => chooser()?.focus());
    await settle();
    expect([...(chooser()?.options ?? [])].map((o) => o.text)).toEqual([
      "Choose account…",
      "acct-x",
      "default (~/.claude)",
    ]);
    act(() => chooserRoot.unmount());
    host.remove();
  });
});

describe("the latest plan", () => {
  it("is read once for three pages", async () => {
    await show(3);
    expect(calls(PLAN)).toBe(1);
    for (const { workflow } of pages) expect(workflow.planFileName).toBe("one.md");
  });

  it("is asked for again by a page mounted after a failed read, for every page", async () => {
    delete answers[PLAN];
    await show(2);
    expect(calls(PLAN)).toBe(1);
    answers[PLAN] = plan("one");
    await show(3);
    expect(calls(PLAN)).toBe(2);
    for (const { workflow } of pages) expect(workflow.latestPlanContent).toBe("one");
  });

  it("is read anew by a refresh, which reports it and hands it to every page", async () => {
    await show(3);
    answers[PLAN] = plan("two");
    let found: unknown;
    await act(async () => {
      found = await pages[1]?.workflow.loadPlanContent();
    });
    expect(found).toEqual({ filename: "two.md", chars: 3 });
    for (const { workflow } of pages) expect(workflow.latestPlanContent).toBe("two");

    // A failure is reported, and the plan stays.
    delete answers[PLAN];
    await act(async () => {
      found = await pages[1]?.workflow.loadPlanContent();
    });
    expect(found).toMatchObject({ filename: null, error: "cannot be read" });
    for (const { workflow } of pages) {
      expect([workflow.planFileName, workflow.isPlanLoading]).toEqual(["two.md", false]);
    }

    // No plan at all clears it, and is not a failure.
    runner.invoke.mockImplementationOnce(async () => ({
      success: false,
      message: "No plan files found",
      data: { found: false },
    }));
    await act(async () => {
      found = await pages[1]?.workflow.loadPlanContent();
    });
    expect(found).toEqual({ filename: null, chars: 0 });
    for (const { workflow } of pages) expect(workflow.planFileName).toBeNull();
  });

  it("shows the newer of two reads, whichever answers last", async () => {
    await show(1);
    const answer: ((v: unknown) => void)[] = [];
    for (let i = 0; i < 2; i++) {
      runner.invoke.mockImplementationOnce(() => new Promise((r) => answer.push(r)));
      act(() => void pages[0]?.workflow.loadPlanContent());
    }
    answer[1]?.({ success: true, data: plan("new") });
    answer[0]?.({ success: true, data: plan("old") });
    await settle();
    expect(pages[0]?.workflow.latestPlanContent).toBe("new");
  });
});
