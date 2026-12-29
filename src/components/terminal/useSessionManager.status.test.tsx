// @vitest-environment jsdom
/**
 * Wiring: the REAL `useSessionManager`, mounted in React, classifies every row
 * through `sessionStatusModel` from the sources the runner serves — the live
 * registry (`terminal_claude_session_list_live`, with `runnerManaged`), the
 * external scan, the lifecycle record's finished marker (`session_info_list`),
 * and digests requested
 * BY ID (plan
 * `2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search`,
 * Phase 1). Only the Tauri boundary is faked.
 */

import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("@/lib/runner-api", () => ({ resolvePort: () => 0 }));
vi.mock("@/lib/instance-storage", () => ({
  instanceStorage: {
    getJSON: (_key: string, fallback: unknown) => fallback,
    setJSON: () => {},
    getItem: () => null,
    setItem: () => {},
  },
}));

import type { SessionInfoBody } from "./useSessionInfo";
import type { TerminalTab } from "./useTerminalManager";
import type { TranscriptSession } from "./useTranscriptSessions";
import { useSessionManager, type UseSessionManagerReturn } from "./useSessionManager";
import { __resetLiveClaudeSessionsForTest } from "./useLiveClaudeSessions";

interface RegistryRow {
  sessionId: string;
  pid: number;
  status: string;
  runnerManaged: boolean;
}

interface Backend {
  registry: RegistryRow[] | "fail";
  externalPids: number[] | "degraded";
  finished?: Record<string, boolean>;
  /** Who wrote the last message of these sessions; the session itself when not said. */
  lastMessageOf?: Record<string, "user">;
  savedDirs?: string[];
  usage?: "fail";
}

let container: HTMLDivElement;
let root: Root;

function transcript(id: string, i = 0): TranscriptSession {
  return {
    session_id: id,
    project_path: "/work/repo",
    config_dir: "/home/u/.claude-gmail",
    message_count: 3,
    last_modified: new Date(Date.UTC(2026, 9, 13, 11, 0, 0) - i * 1000).toISOString(),
    first_message_preview: "hello",
    has_plans: false,
    display_name: id,
  } as TranscriptSession;
}

/** One available `session_info_list` envelope for `id`. */
function infoEnvelope(
  id: string,
  finishedAt: number | null,
): SessionInfoBody & { available: true } {
  return {
    available: true,
    identity: {
      claudeSessionId: id,
      terminalId: `t-${id}`,
      fleetSessionHandle: null,
      tenantId: null,
      taskRunId: null,
    },
    name: { value: id, source: "operator" },
    account: { label: "gmail", wrapper: "clg", configDir: "/home/u/.claude-gmail" },
    placement: { pageId: "p1", zoneIndex: 0, workingDir: "/work/repo" },
    lifecycle: {
      state: "open",
      provider: "claude",
      origin: "authoritative",
      openedAt: 1,
      lastSeenAt: 2,
      closedAt: null,
      closeReason: null,
      confirmed: true,
      transcriptExists: true,
      restorable: true,
      restoredFromBootAt: null,
      restoreTier: null,
      bypassPermissions: null,
      finishedAt,
      finishReason: null,
    },
    prs: {
      status: "ok",
      reason: null,
      opened: [],
      landed: [],
      unknown: [],
      openCount: 0,
      landedCount: 0,
      unknownCount: 0,
      scanned: true,
      scannedRepos: ["/work/repo"],
    },
    tenancy: null,
  };
}

function serve(backend: Backend) {
  invokeMock.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
    switch (cmd) {
      case "terminal_claude_session_list_live":
        if (backend.registry === "fail") return Promise.reject(new Error("snapshot failed"));
        return Promise.resolve({
          success: true,
          data: {
            sessions: backend.registry.map((r) => ({
              ...r,
              name: "",
              account: { label: "gmail", wrapper: "clg" },
              workingDir: "/work/repo",
              kind: "interactive",
              startedAt: 1,
              updatedAt: 1,
              resumeCommand: "",
            })),
          },
        });
      case "transcript_find_external_processes":
        if (backend.externalPids === "degraded") return Promise.resolve({ success: false });
        return Promise.resolve({
          success: true,
          data: {
            processes: backend.externalPids.map((pid) => ({ pid, working_directory: null })),
            stale: false,
            observed_at_ms: 0,
          },
        });
      case "session_info_list": {
        // The finished marker is the lifecycle record's `finishedAt`, read
        // through the batched listing (plan Phase 1, vet correction).
        const ids = (args?.ids as string[]) ?? [];
        return Promise.resolve({
          status: "ok",
          reason: null,
          sessions: ids.map((id) => infoEnvelope(id, backend.finished?.[id] ? 1_000 : null)),
          notFound: [],
          branches: [],
        });
      }
      case "transcript_session_digests": {
        const ids = (args?.sessionIds as string[]) ?? [];
        return Promise.resolve({
          success: true,
          data: ids.map((id) => ({
            session_id: id,
            config_dir: "",
            project_path: "",
            last_message_type: backend.lastMessageOf?.[id] ?? "assistant",
            last_message_timestamp: new Date().toISOString(),
            last_message_preview: `digest of ${id}`,
            last_assistant_had_tool_use: false,
            likely_frozen: false,
            work_summary_hint: "",
          })),
        });
      }
      case "get_claude_config_dirs":
        return Promise.resolve({ success: true, data: { dirs: backend.savedDirs ?? [] } });
      case "check_accounts_usage": {
        if (backend.usage === "fail") return Promise.resolve({ success: false });
        const dirs = args?.configDirs as string[];
        return Promise.resolve({ success: true, data: dirs.map((dir) => ({ config_dir: dir })) });
      }
      default:
        return Promise.resolve(null);
    }
  });
}

async function flush() {
  await act(async () => {
    for (let i = 0; i < 20; i++) await Promise.resolve();
    // The shared polls hand each page its answer in a task of its own.
    await new Promise((resolve) => setTimeout(resolve));
  });
}

interface PageOptions {
  tabs?: TerminalTab[];
  visible?: string[];
  onCloseSessionTab?: (tabId: string) => unknown;
}

function pageOf(transcripts: TranscriptSession[], opts: PageOptions = {}) {
  return {
    tabs: opts.tabs ?? [],
    sessionStates: {},
    staleTabs: new Set<string>(),
    transcriptSessions: transcripts,
    sessionsLoading: false,
    desktopNotify: false,
    onRefreshSessions: () => {},
    onResumeSession: async () => "resumed" as const,
    onResumeTarget: async () => "resumed" as const,
    onSelectSession: () => {},
    onFocusSessionTab: () => {},
    onGoToPane: () => "not-found" as const,
    visibleTabIds: new Set(opts.visible ?? []),
    onCloseSessionTab: opts.onCloseSessionTab as never,
  };
}

async function mount(
  transcripts: TranscriptSession[],
  opts: PageOptions = {},
): Promise<() => UseSessionManagerReturn> {
  let manager: UseSessionManagerReturn | null = null;
  const page = pageOf(transcripts, opts);
  function Page() {
    manager = useSessionManager(page);
    return null;
  }
  act(() => root.render(createElement(Page)));
  await flush();
  await flush();
  return () => manager!;
}

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  vi.stubGlobal(
    "fetch",
    vi.fn(() => Promise.reject(new Error("no runner in a unit test"))),
  );
  invokeMock.mockReset();
  __resetLiveClaudeSessionsForTest();
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

describe("useSessionManager → sessionStatusModel wiring", () => {
  it("a session with no tab and no live registry pid reads Not running while an unrelated unmanaged claude runs", async () => {
    // pid 4242 is another session's registered process; 999 has no registry
    // row at all. Under the old count heuristic either one flipped every
    // recently-touched transcript to "Active (External)".
    serve({
      registry: [{ sessionId: "s-other", pid: 4242, status: "busy", runnerManaged: false }],
      externalPids: [999, 4242],
    });
    const get = await mount([transcript("s-1"), transcript("s-other", 1)]);
    const s1 = get().sessions.find((s) => s.sessionId === "s-1")!;
    expect(s1.status.location).toBe("not-running");
    const other = get().sessions.find((s) => s.sessionId === "s-other")!;
    expect(other.status.location).toBe("outside-runner");
    // 999 is counted, never attributed.
    expect(get().unidentifiedCount).toBe(1);
  });

  it("an Outside-runner row takes its activity from registry status", async () => {
    serve({
      registry: [{ sessionId: "s-1", pid: 7, status: "waiting", runnerManaged: false }],
      externalPids: [7],
    });
    const get = await mount([transcript("s-1")]);
    expect(get().sessions[0].status).toMatchObject({
      location: "outside-runner",
      activity: "needs-you",
    });
    expect(get().needsInputCount).toBe(1);
  });

  it("a runner-owned process with no tab on this page is Hidden here, never Outside runner", async () => {
    serve({
      registry: [{ sessionId: "s-1", pid: 7, status: "busy", runnerManaged: true }],
      externalPids: [],
    });
    const get = await mount([transcript("s-1")]);
    expect(get().sessions[0].status).toMatchObject({
      location: "hidden-here",
      activity: "working",
    });
    expect(get().outsideWorkingCount).toBe(0);
    expect(get().workingCount).toBe(1);
  });

  it("a failed registry read places a tab-less row Unknown, never Not running", async () => {
    serve({ registry: "fail", externalPids: [] });
    const get = await mount([transcript("s-1")]);
    expect(get().sessions[0].status.location).toBe("unknown");
    expect(get().unidentifiedCount).toBeNull();
  });

  it("a degraded external scan places an unmatched row Unknown", async () => {
    serve({ registry: [], externalPids: "degraded" });
    const get = await mount([transcript("s-1")]);
    expect(get().sessions[0].status.location).toBe("unknown");
  });

  it("a tab here is On screen when visible, Hidden here when not", async () => {
    serve({ registry: [], externalPids: [] });
    const tabs: TerminalTab[] = [
      { id: "t-a", title: "a", pid: 1, isAlive: true, exitCode: null, claudeSessionId: "s-a" },
      { id: "t-b", title: "b", pid: 2, isAlive: true, exitCode: null, claudeSessionId: "s-b" },
    ];
    const get = await mount([transcript("s-a"), transcript("s-b", 1)], { tabs, visible: ["t-a"] });
    const loc = (id: string) => get().sessions.find((s) => s.sessionId === id)!.status.location;
    expect(loc("s-a")).toBe("on-screen");
    expect(loc("s-b")).toBe("hidden-here");
  });

  it("reads the finished marker from the lifecycle record (session_info_list)", async () => {
    serve({ registry: [], externalPids: [], finished: { "s-1": true } });
    const get = await mount([transcript("s-1"), transcript("s-2", 1)]);
    const act_ = (id: string) => get().sessions.find((s) => s.sessionId === id)!.status.activity;
    expect(act_("s-1")).toBe("finished");
    // A recorded "not finished" (`finishedAt: null`): the process is gone,
    // so it reads Exited, not Finished.
    expect(act_("s-2")).toBe("exited");
  });

  it("the 51st and the 200th live session still get a digest — by id, in chunks of ≤100", async () => {
    const ids = Array.from({ length: 200 }, (_, i) => `s-${i}`);
    serve({
      registry: ids.map((sessionId, i) => ({
        sessionId,
        pid: 1000 + i,
        status: "",
        runnerManaged: false,
      })),
      externalPids: ids.map((_, i) => 1000 + i),
    });
    const get = await mount(ids.map((id, i) => transcript(id, i)));
    const calls = invokeMock.mock.calls.filter(([cmd]) => cmd === "transcript_session_digests");
    const requested = new Set<string>();
    for (const [, args] of calls) {
      const chunk = (args as { sessionIds: string[] }).sessionIds;
      expect(chunk.length).toBeLessThanOrEqual(100);
      for (const id of chunk) requested.add(id);
      expect(args).not.toHaveProperty("maxSessions");
    }
    expect(requested.has("s-50")).toBe(true);
    expect(requested.has("s-199")).toBe(true);
    const row = (id: string) => get().sessions.find((s) => s.sessionId === id)!;
    expect(row("s-50").lastMessagePreview).toBe("digest of s-50");
    expect(row("s-199").lastMessagePreview).toBe("digest of s-199");
  });

  it("a dead tab whose lost holder may have left claude running is Unknown, and neither close removes it", async () => {
    serve({ registry: [], externalPids: [] });
    const lost = (reason: "holder-unreachable" | "still-hosted"): TerminalTab => ({
      id: `t-${reason}`,
      title: reason,
      pid: 1,
      isAlive: false,
      exitCode: null,
      claudeSessionId: `s-${reason}`,
      relaunchWithheld: { sessionId: `s-${reason}`, pageId: null, reason },
    });
    const onCloseSessionTab = vi.fn();
    const get = await mount([transcript("s-holder-unreachable"), transcript("s-still-hosted", 1)], {
      tabs: [lost("holder-unreachable"), lost("still-hosted")],
      onCloseSessionTab,
    });
    const row = (id: string) => get().sessions.find((s) => s.sessionId === id)!;
    const held = row("s-holder-unreachable");
    expect(held.status.activity).toBe("unknown");
    for (const close of [get().closeSessions, get().forceCloseSessions]) {
      expect((await close([held]))[0].state).toBe("not-closed");
    }
    expect(onCloseSessionTab).not.toHaveBeenCalled();
    // The registry answered in full without this one: its host is gone.
    const gone = row("s-still-hosted");
    expect(gone.status.activity).toBe("exited");
    await act(async () => {
      expect((await get().closeSessions([gone]))[0].state).toBe("closed");
    });
    expect(onCloseSessionTab).toHaveBeenCalledWith("t-still-hosted");
  });

  it("a close by hand is recorded as a person's, with the last thing the session said", async () => {
    serve({ registry: [], externalPids: [], lastMessageOf: { "s-asked": "user" } });
    const tab = (id: string): TerminalTab => ({
      id: `t-${id}`,
      title: id,
      pid: 1,
      isAlive: true,
      exitCode: null,
      claudeSessionId: id,
    });
    const get = await mount([transcript("s-said"), transcript("s-asked", 1)], {
      tabs: [tab("s-said"), tab("s-asked")],
      onCloseSessionTab: async () => ({ kind: "killed" }),
    });
    await act(async () => {
      await get().forceCloseSessions(get().sessions);
    });
    const [, args] = invokeMock.mock.calls.find(([cmd]) => cmd === "session_org_apply")!;
    expect((args as { ops: unknown[] }).ops).toMatchObject([
      { sessionKey: "s-said", closedBy: "person", lastMessage: "digest of s-said" },
      { sessionKey: "s-asked", closedBy: "person", lastMessage: null },
    ]);
  });
});

/** Every open Terminal page runs a Session Manager of its own. */
describe("the polls of the open pages", () => {
  let manager: UseSessionManagerReturn;
  const pass = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));

  async function open(pages: number) {
    const page = pageOf([transcript("s-1")]);
    function Page() {
      manager = useSessionManager(page);
      return null;
    }
    act(() => root.render(Array.from({ length: pages }, (_, key) => createElement(Page, { key }))));
    await pass(1_000);
  }

  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("ask the runner as often for three pages as for one", async () => {
    serve({ registry: [], externalPids: [] });
    /** What so many pages ask for in ten minutes, once they are open. */
    async function askedBy(pages: number): Promise<string[]> {
      await open(pages);
      invokeMock.mockClear();
      vi.mocked(fetch).mockClear();
      await pass(10 * 60_000);
      act(() => root.render(null));
      const asked = [...invokeMock.mock.calls, ...vi.mocked(fetch).mock.calls];
      return asked.map(([what]) => String(what)).sort();
    }
    const one = await askedBy(1);
    expect(one.filter((command) => command === "check_accounts_usage")).toHaveLength(2);
    expect(await askedBy(3)).toEqual(one);
  });

  it("keep what the accounts have used when it cannot be read again", async () => {
    const backend: Backend = { registry: [], externalPids: [], savedDirs: ["/saved"] };
    serve(backend);
    await open(1);
    const accounts = () => manager.accountUsage.map((account) => account.config_dir);
    expect(accounts()).toEqual(["/saved", transcript("s-1").config_dir].sort());
    backend.usage = "fail";
    await pass(5 * 60_000);
    expect(accounts()).toHaveLength(2);
  });
});
