/**
 * `useShellIntegration`'s Resume, entered where the page enters it: the
 * hook's own `handleResumeSession` / `resumeClick`. The vitest project runs in
 * `node` with no React renderer, so `react` is replaced by identity hooks
 * (`useCallback` returns its callback, `useRef`/`useState` hold their initial
 * value) — the hook body itself runs unmodified.
 *
 * Contracts pinned:
 * - a Resume opens its tab under the session's real `--resume` name
 *   (`resume_name`), falling back to `claude <id8>` only when the transcript
 *   carries none;
 * - the click gate (plan
 *   `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`,
 *   Phase 3): a click on a LIVE id, or with an unreadable registry, opens the
 *   resume-live dialog and creates no tab, types nothing and records nothing
 *   (`terminal_session_record_open`) until the operator chooses;
 * - the in-flight claim (review M3): two quick clicks on one free conversation
 *   start ONE writer, and a click acknowledges itself before its liveness read.
 */
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("react", () => ({
  useCallback: <T>(fn: T) => fn,
  useRef: <T>(initial: T) => ({ current: initial }),
  useState: <T>(initial: T) => [initial, () => {}],
  // No renderer, so no mount or unmount: effects never run here. The unmount
  // cleanup is pinned with a real renderer in `useShellIntegration.unmount.test.tsx`.
  useEffect: () => {},
}));

const live = vi.hoisted(() => ({ response: null as unknown }));
const invoke = vi.hoisted(() =>
  vi.fn(async (cmd: string, _args?: unknown): Promise<unknown> => {
    if (cmd === "terminal_claude_session_list_live") return live.response;
    return {};
  }),
);
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@/lib/instance-storage", () => ({
  instanceStorage: {
    getItem: () => null,
    setItem: () => {},
    removeItem: () => {},
    getJSON: <T>(_k: string, fallback: T) => fallback,
    setJSON: () => {},
  },
}));
// The verified type-and-check, reduced to what it does on a verified
// handshake that matters here: write the OPEN record.
const runVerifiedResume = vi.hoisted(() =>
  vi.fn(async (p: { recordOpen?: unknown }) => {
    await invoke("terminal_session_record_open", p.recordOpen);
    return "verified" as const;
  }),
);
vi.mock("./useTerminalInitialization", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./useTerminalInitialization")>()),
  runVerifiedResume,
}));
// A fork that verifies, without a pane to type into. `null` runs the real one.
const fork = vi.hoisted(() => ({ attempt: null as ResumeAttempt | null }));
vi.mock("./resumeInNewTab", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./resumeInNewTab")>();
  return {
    ...actual,
    forkInNewTab: async (...args: Parameters<typeof actual.forkInNewTab>) =>
      fork.attempt ?? actual.forkInNewTab(...args),
  };
});

import {
  resumeCheckingNotice,
  useShellIntegration,
  withdrawNoticeUpdate,
} from "./useShellIntegration";
import { clearResumesInFlight } from "./resumeGate";
import { describeResumeFailure, type ResumeAttempt } from "./resumeInNewTab";
import type { TranscriptSession } from "./useTranscriptSessions";
import { PaneOutputStream } from "./paneOutputStream";
import { shellMarksSink } from "./shellIntegrationEvents";
import { RunnerGate, chunk, paneWriter } from "./__fixtures__/runnerGateModel.testkit";
import type { LiveClaudeSession } from "./liveClaudeSessions";
import type { SpawnSource } from "./spawnSource";

const SESSION_ID = "9b40e22d-deec-415c-9379-5f85ae994ad8";
const OTHER_ID = "3da13dea-0000-4000-8000-000000000000";

function transcript(resumeName: string | null, sessionId = SESSION_ID): TranscriptSession {
  return {
    session_id: sessionId,
    project_path: "/repo",
    // A named (non-default) account: the default home is unreadable under the
    // mocked `invoke`, and a resume under it would be refused as needs-account.
    config_dir: "/home/u/.claude-work",
    message_count: 3,
    last_modified: "2026-10-04T00:00:00Z",
    started_at: null,
    first_message_preview: "first message preview",
    has_plans: false,
    display_name: "first message preview",
    resume_name: resumeName,
  };
}

function holder(over: Partial<LiveClaudeSession> = {}): LiveClaudeSession {
  return {
    sessionId: SESSION_ID,
    name: "maxim",
    pid: 49448,
    account: { label: "hotmail", wrapper: "clh" },
    workingDir: "D:/qontinui-root",
    status: "busy",
    kind: "interactive",
    startedAt: 1,
    updatedAt: 2,
    resumeCommand: null,
    terminalId: "09ce90d9-pane",
    pageId: "e7810bcf-page",
    ...over,
  };
}

function registry(rows: LiveClaudeSession[] | null) {
  live.response = rows === null ? {} : { success: true, data: { sessions: rows } };
}

function useShellIntegrationWith(newTab: ReturnType<typeof vi.fn>, notify = vi.fn()) {
  const setRightPanelMode = vi.fn();
  const hook = useShellIntegration({
    tabs: [],
    updateTab: vi.fn(),
    renameTab: vi.fn(),
    createTerminal: newTab as never,
    setSessionStates: vi.fn() as never,
    terminalRefs: { current: new Map() },
    setRightPanelMode: setRightPanelMode as never,
    setSelectedTranscriptSessionId: vi.fn() as never,
    pageId: "default",
    notify,
  });
  return { hook, setRightPanelMode, notify };
}

const flush = () => new Promise((r) => setTimeout(r, 0));
const recordOpens = () =>
  invoke.mock.calls.filter(([cmd]) => cmd === "terminal_session_record_open").length;

beforeEach(() => {
  invoke.mockClear();
  runVerifiedResume.mockClear();
  fork.attempt = null;
  // The in-flight registry is module state; each test starts with none held.
  clearResumesInFlight();
  vi.stubGlobal("navigator", { platform: "Linux x86_64" } as Navigator);
  return () => vi.unstubAllGlobals();
});

describe("useShellIntegration handleResumeSession — a free id", () => {
  it("opens the resumed tab under the session's real --resume name", async () => {
    registry([]);
    // A refused tab (null) ends the resume right after the tab request, so
    // nothing is typed and no verification loop is left running.
    const newTab = vi.fn(async () => null);
    const { hook, notify } = useShellIntegrationWith(newTab);

    // No tab was opened, so the attempt was REFUSED (bulk waits no spacing).
    await expect(hook.handleResumeSession(transcript("  my-renamed-session  "))).resolves.toBe(
      "refused",
    );
    expect(newTab).toHaveBeenCalledTimes(1);
    expect(newTab.mock.calls[0][0]).toBe("my-renamed-session");
    expect(newTab.mock.calls[0][1]).toBe("/repo");
    // The click acknowledged itself first, then said why it did not come back.
    expect(notify.mock.calls[0][0]).toMatch(/Resuming "my-renamed-session" — checking/);
    expect(notify.mock.calls.at(-1)![0]).toMatch(
      /Could not resume "my-renamed-session": no terminal/,
    );
  });

  it("resumes, records the open on verify, and reports `resumed`", async () => {
    registry([holder({ sessionId: "someone-else" })]);
    const { hook } = useShellIntegrationWith(vi.fn(async () => "t-new"));
    await expect(hook.handleResumeSession(transcript("maxim"))).resolves.toBe("resumed");
    expect(recordOpens()).toBe(1);
  });
});

describe("useShellIntegration handleResumeSession — the click gate", () => {
  it("a click on a LIVE id creates no tab and records nothing before a dialog choice", async () => {
    registry([holder()]);
    const newTab = vi.fn(async () => "t-new");
    const { hook, setRightPanelMode } = useShellIntegrationWith(newTab);

    const outcome = hook.handleResumeSession(transcript("maxim"));
    await flush();
    await flush();
    expect(newTab).not.toHaveBeenCalled();
    expect(runVerifiedResume).not.toHaveBeenCalled();
    expect(recordOpens()).toBe(0);
    // The transcript panel stays open while the operator decides.
    expect(setRightPanelMode).not.toHaveBeenCalled();

    hook.answerResumeGate("cancel");
    await expect(outcome).resolves.toBe("cancelled");
    expect(newTab).not.toHaveBeenCalled();
    expect(recordOpens()).toBe(0);
  });

  it("'Resume anyway' on a live id resumes only after the choice", async () => {
    registry([holder()]);
    const newTab = vi.fn(async () => "t-new");
    const { hook } = useShellIntegrationWith(newTab);

    const outcome = hook.handleResumeSession(transcript("maxim"));
    await flush();
    expect(recordOpens()).toBe(0);
    hook.answerResumeGate("resume-anyway");
    await expect(outcome).resolves.toBe("resumed");
    expect(newTab).toHaveBeenCalledTimes(1);
    expect(recordOpens()).toBe(1);
  });

  it("'Fork' opens a 'fork of <name> · <id8>' tab and binds no record to the original id", async () => {
    registry([holder()]);
    const newTab = vi.fn(async () => null);
    const { hook } = useShellIntegrationWith(newTab);

    const outcome = hook.handleResumeSession(transcript(null));
    await flush();
    hook.answerResumeGate("fork");
    await expect(outcome).resolves.toBe("refused"); // the stub created no tab
    // The holder's registry name wins over the (absent) transcript name.
    expect(newTab.mock.calls[0][0]).toBe("fork of maxim · 9b40e22d");
    expect(runVerifiedResume).not.toHaveBeenCalled();
    expect(recordOpens()).toBe(0);
  });

  it("'Go to the existing pane' resumes nothing and reports went-to-pane", async () => {
    registry([holder()]);
    const newTab = vi.fn(async () => "t-new");
    const { hook } = useShellIntegrationWith(newTab);
    const outcome = hook.handleResumeSession(transcript("maxim"));
    await flush();
    hook.answerResumeGate("go-to-pane");
    await expect(outcome).resolves.toBe("went-to-pane");
    expect(newTab).not.toHaveBeenCalled();
  });

  it("an UNREADABLE registry asks too (D2) and never falls through to a resume", async () => {
    registry(null);
    const newTab = vi.fn(async () => "t-new");
    const { hook } = useShellIntegrationWith(newTab);
    const outcome = hook.handleResumeSession(transcript("maxim"));
    await flush();
    await flush();
    expect(newTab).not.toHaveBeenCalled();
    hook.answerResumeGate("cancel");
    await expect(outcome).resolves.toBe("cancelled");
    expect(newTab).not.toHaveBeenCalled();
    expect(recordOpens()).toBe(0);
  });

  it("a newer prompt (another conversation) cancels the older one instead of leaving it awaiting", async () => {
    registry([holder(), holder({ sessionId: OTHER_ID, pid: 50000, terminalId: "other-pane" })]);
    const { hook } = useShellIntegrationWith(vi.fn(async () => "t-new"));
    const first = hook.handleResumeSession(transcript("maxim"));
    await flush();
    const second = hook.handleResumeSession(transcript("other", OTHER_ID));
    await flush();
    await expect(first).resolves.toBe("cancelled");
    hook.answerResumeGate("cancel");
    await expect(second).resolves.toBe("cancelled");
  });

  it("a second click on a conversation whose dialog is open opens no second dialog (in flight)", async () => {
    registry([holder()]);
    const newTab = vi.fn(async () => "t-new");
    const { hook, notify } = useShellIntegrationWith(newTab);
    const first = hook.handleResumeSession(transcript("maxim"));
    await flush();
    await expect(hook.handleResumeSession(transcript("maxim"))).resolves.toBe("in-flight");
    expect(notify.mock.calls.at(-1)![0]).toMatch(/"maxim" is already being resumed/);
    // The first click's dialog is still the one open, and still answerable.
    hook.answerResumeGate("cancel");
    await expect(first).resolves.toBe("cancelled");
    expect(newTab).not.toHaveBeenCalled();
  });

  it("non-interactive (bulk): a live id is skipped-live, an unreadable registry skipped-unknown — no dialog, no tab", async () => {
    const newTab = vi.fn(async () => "t-new");
    const notify = vi.fn();
    const { hook } = useShellIntegrationWith(newTab, notify);
    registry([holder()]);
    await expect(
      hook.handleResumeSession(transcript("maxim"), { interactive: false }),
    ).resolves.toBe("skipped-live");
    registry(null);
    await expect(
      hook.handleResumeSession(transcript("maxim"), { interactive: false }),
    ).resolves.toBe("skipped-unknown");
    expect(newTab).not.toHaveBeenCalled();
    expect(notify).not.toHaveBeenCalled();
  });
});

describe("useShellIntegration — who started the resumed tab", () => {
  /** The webview forgets a click after a few seconds. */
  function personActs(isActive: boolean) {
    vi.stubGlobal("navigator", { platform: "Linux x86_64", userActivation: { isActive } });
  }
  const startedByPerson = (newTab: ReturnType<typeof vi.fn>) =>
    newTab.mock.calls.map(([, , , source]) => source?.startedByPerson);

  it("is the person who clicked, though the read before the resume outlasts the click", async () => {
    registry([]);
    const newTab = vi.fn(async () => null);
    const { hook } = useShellIntegrationWith(newTab);
    personActs(true);
    const outcome = hook.handleResumeSession(transcript("maxim"));
    personActs(false);
    await outcome;
    expect(startedByPerson(newTab)).toEqual([true]);
  });

  it("is the person who answers the dialog, though a script opened it", async () => {
    registry([holder()]);
    const newTab = vi.fn(async () => null);
    const { hook } = useShellIntegrationWith(newTab);
    personActs(false);
    const resumed = hook.handleResumeSession(transcript("maxim"));
    await flush();
    personActs(true);
    hook.answerResumeGate("resume-anyway");
    await resumed;
    personActs(false);
    const forked = hook.handleResumeSession(transcript("other", OTHER_ID));
    await flush();
    await forked;
    expect(startedByPerson(newTab)).toEqual([true, false]);
  });

  it("is the person who asked for many at once, at the last of them too", async () => {
    registry([]);
    const newTab = vi.fn(async () => null);
    const { hook } = useShellIntegrationWith(newTab);
    personActs(false);
    await hook.handleResumeSession(transcript("maxim"), {
      interactive: false,
      startedByPerson: true,
    });
    expect(startedByPerson(newTab)).toEqual([true]);
  });

  it("and whoever wants to hear why no tab was created hears it", async () => {
    registry([]);
    const newTab = vi.fn(async (...[, , , source]: unknown[]) => {
      (source as SpawnSource).onNotCreated?.("The disk is full.");
      return null;
    });
    const { hook } = useShellIntegrationWith(newTab);
    const onNotCreated = vi.fn();
    await hook.handleResumeSession(transcript("maxim"), { onNotCreated });
    expect(onNotCreated.mock.calls).toEqual([["The disk is full."]]);
  });
});

describe("useShellIntegration handleResumeSession — two quick clicks (review M3)", () => {
  it("two concurrent clicks on one FREE conversation create exactly one tab", async () => {
    // Both clicks would read the registry as free: the new claude has not
    // written its registry file yet. Only the in-flight claim tells them apart.
    registry([]);
    const newTab = vi.fn(async () => "t-new");
    const { hook, notify } = useShellIntegrationWith(newTab);

    const outcomes = await Promise.all([
      hook.handleResumeSession(transcript("maxim")),
      hook.handleResumeSession(transcript("maxim")),
    ]);
    expect([...outcomes].sort()).toEqual(["in-flight", "resumed"]);
    expect(newTab).toHaveBeenCalledTimes(1);
    expect(recordOpens()).toBe(1);
    expect(notify.mock.calls.some(([m]) => /already being resumed/.test(m as string))).toBe(true);

    // Inside the grace after a resume that opened a tab, a third click is
    // still refused: the registry may not show the new holder yet.
    await expect(hook.handleResumeSession(transcript("maxim"))).resolves.toBe("in-flight");
    expect(newTab).toHaveBeenCalledTimes(1);
  });

  it("a click acknowledges itself BEFORE its liveness read resolves", async () => {
    let answer!: (rows: LiveClaudeSession[]) => void;
    const notify = vi.fn();
    const hook = useShellIntegration({
      tabs: [],
      updateTab: vi.fn(),
      renameTab: vi.fn(),
      createTerminal: vi.fn(async () => null) as never,
      setSessionStates: vi.fn() as never,
      terminalRefs: { current: new Map() },
      setRightPanelMode: vi.fn() as never,
      setSelectedTranscriptSessionId: vi.fn() as never,
      pageId: "default",
      notify,
      // The gate's read waits for the test; the pre-type re-read (the same
      // injected oracle) answers at once.
      readLiveSessions: (() => {
        let calls = 0;
        return () =>
          calls++ === 0
            ? new Promise<LiveClaudeSession[]>((r) => (answer = r))
            : Promise.resolve([]);
      })(),
    });
    const outcome = hook.handleResumeSession(transcript("maxim"));
    await flush();
    expect(notify).toHaveBeenCalledTimes(1);
    expect(notify.mock.calls[0]).toEqual([
      'Resuming "maxim" — checking whether it is already open…',
      "success",
    ]);
    answer([]);
    await expect(outcome).resolves.toBe("refused");
  });

  it("withdraws its 'checking…' notice once the read returns, and not before (review r2 finding 4)", async () => {
    let answer!: (rows: LiveClaudeSession[]) => void;
    const order: string[] = [];
    const notify = vi.fn((message: string) => order.push(`notify ${message}`));
    const withdrawNotice = vi.fn((message: string) => order.push(`withdraw ${message}`));
    const hook = useShellIntegration({
      tabs: [],
      updateTab: vi.fn(),
      renameTab: vi.fn(),
      createTerminal: vi.fn(async () => null) as never,
      setSessionStates: vi.fn() as never,
      terminalRefs: { current: new Map() },
      setRightPanelMode: vi.fn() as never,
      setSelectedTranscriptSessionId: vi.fn() as never,
      pageId: "default",
      notify,
      withdrawNotice,
      readLiveSessions: (() => {
        let calls = 0;
        return () =>
          calls++ === 0
            ? new Promise<LiveClaudeSession[]>((r) => (answer = r))
            : Promise.resolve([]);
      })(),
    });
    const checking = resumeCheckingNotice("maxim");
    const outcome = hook.handleResumeSession(transcript("maxim"));
    await flush();
    expect(order).toEqual([`notify ${checking}`]);
    expect(withdrawNotice).not.toHaveBeenCalled();

    answer([]);
    await expect(outcome).resolves.toBe("refused");
    // Withdrawn once, by the very text it posted, before the failure notice
    // (no tab) took its place.
    expect(withdrawNotice.mock.calls).toEqual([[checking]]);
    expect(order[1]).toBe(`withdraw ${checking}`);
    expect(order[2]).toMatch(/^notify Could not resume "maxim": no terminal/);
  });

  it("withdrawNoticeUpdate clears only the notice it names, so a newer one survives", () => {
    const checking = { message: resumeCheckingNotice("maxim"), type: "success" as const };
    const newer = { message: 'Could not resume "maxim": no terminal', type: "error" as const };
    const withdraw = withdrawNoticeUpdate(checking.message);
    expect(withdraw(checking)).toBeNull();
    expect(withdraw(newer)).toBe(newer);
    expect(withdraw(null)).toBeNull();
  });

  it("the 'Since restart' queue's resume is held under the same claim", async () => {
    registry([]);
    const newTab = vi.fn(async () => "t-new");
    const { hook } = useShellIntegrationWith(newTab);
    const target = {
      claudeSessionId: SESSION_ID,
      displayName: "maxim",
      workingDir: "/repo",
      configDir: "/home/u/.claude-work",
    };
    const [click, queued] = await Promise.all([
      hook.handleResumeSession(transcript("maxim")),
      hook.resumeTarget(target),
    ]);
    expect(click).toBe("resumed");
    expect(queued).toEqual({ kind: "failed", failure: "in-flight", tabId: null });
    expect(newTab).toHaveBeenCalledTimes(1);
  });
});

/**
 * The prompt-state witness "Move them" reads (`lastPromptMark`): the LAST of a
 * pane's 633;A (`prompt_start`) and 633;C (`command_execute`) marks, per tab,
 * and nothing for a pane that emitted neither.
 */
describe("useShellIntegration lastPromptMark", () => {
  it("tracks each pane's last prompt or command-start mark and nothing else", () => {
    const { hook } = useShellIntegrationWith(vi.fn());
    expect(hook.lastPromptMark("a")).toBeUndefined();

    hook.handleShellIntegration("a", { type: "prompt_start" });
    expect(hook.lastPromptMark("a")).toBe("prompt_start");

    hook.handleShellIntegration("a", { type: "command_line", command: "Get-Content -Wait x" });
    hook.handleShellIntegration("a", { type: "command_execute" });
    expect(hook.lastPromptMark("a")).toBe("command_execute");

    // The command ends: 633;D then the next prompt's 633;A.
    hook.handleShellIntegration("a", { type: "command_done", exitCode: 0 });
    expect(hook.lastPromptMark("a")).toBe("command_execute");
    hook.handleShellIntegration("a", { type: "prompt_start" });
    expect(hook.lastPromptMark("a")).toBe("prompt_start");

    // Marks are per pane.
    expect(hook.lastPromptMark("b")).toBeUndefined();
  });
});

/**
 * The capability is judged per prompt: `633;P;CommandMarks=1` covers the prompt
 * it is sent with, and a later prompt without it (a PowerShell nested prompt)
 * withdraws it.
 */
describe("useShellIntegration announcesCommandStarts", () => {
  it("is carried by the prompt it was sent with, and withdrawn by one without it", () => {
    const { hook } = useShellIntegrationWith(vi.fn());
    hook.handleShellIntegration("a", { type: "command_marks" });
    expect(hook.announcesCommandStarts("a")).toBe(false); // not until its prompt
    hook.handleShellIntegration("a", { type: "prompt_start" });
    expect(hook.announcesCommandStarts("a")).toBe(true);
    hook.handleShellIntegration("a", { type: "command_execute" });
    // `$Host.EnterNestedPrompt()`: a prompt, but the outer script is suspended.
    hook.handleShellIntegration("a", { type: "prompt_start" });
    expect(hook.lastPromptMark("a")).toBe("prompt_start");
    expect(hook.announcesCommandStarts("a")).toBe(false);
  });
});

/**
 * The prompt-state readings go stale the moment this window stops parsing the
 * pane, and must be forgotten then; a remount re-derives them from its ring
 * replay. Wired exactly as `TerminalInstance` wires it: the output stream's
 * missed-output hook, the mount's cleanup and the replay bracket all feed the
 * pane's `shellMarksSink`, whose events reach the page's real handler.
 */
describe("useShellIntegration tracks marks across loss and remount", () => {
  function usePane() {
    const { hook } = useShellIntegrationWith(vi.fn());
    const queued: Array<() => void> = [];
    const marks = shellMarksSink(
      () => (event) => hook.handleShellIntegration("t", event),
      (cb) => queued.push(cb),
    );
    const state = { paused: false };
    const stream = new PaneOutputStream(paneWriter(new RunnerGate()).queue, {
      isPaused: () => state.paused,
      hasBackend: () => true,
      noteMissedOutput: () => marks.outputDropped(),
      requestResync: vi.fn(),
      scheduleFlush: vi.fn(),
    });
    // The pane's shell drew a prompt that carried the capability.
    marks.osc633("P;CommandMarks=1");
    marks.osc633("A");
    expect(hook.lastPromptMark("t")).toBe("prompt_start");
    expect(hook.announcesCommandStarts("t")).toBe(true);
    const runQueued = () => queued.splice(0).forEach((cb) => cb());
    return { hook, marks, stream, state, runQueued };
  }

  it("a chunk dropped while the pane is hidden clears its prompt mark and capability", () => {
    const { hook, stream, state, runQueued } = usePane();
    // Hidden: e.g. `Get-Content -Wait` typed into it — echo and 633;C unparsed.
    state.paused = true;
    expect(stream.receive(chunk(0, 64))).toBe("drop");
    expect(hook.lastPromptMark("t")).toBeUndefined();
    expect(hook.announcesCommandStarts("t")).toBe(false);
    runQueued();
    expect(hook.lastPromptMark("t")).toBeUndefined();
  });

  it("an unmount clears its prompt mark and capability", () => {
    const { hook, marks } = usePane();
    marks.unmounted();
    expect(hook.lastPromptMark("t")).toBeUndefined();
    expect(hook.announcesCommandStarts("t")).toBe(false);
  });

  it("a chunk routed to the pane's write path (not dropped) leaves them", () => {
    const { hook, stream } = usePane();
    stream.drainPending(); // the backend is ready: chunks route to "write"
    expect(stream.receive(chunk(0, 64))).toBe("write");
    expect(hook.lastPromptMark("t")).toBe("prompt_start");
    expect(hook.announcesCommandStarts("t")).toBe(true);
  });

  it("a remount whose ring replay ends at a covered prompt reads current", () => {
    const { hook, marks } = usePane();
    marks.unmounted(); // page switch: this mount goes…
    marks.beginReplay(); // …and the next one replays the ring
    for (const m of ["E;make", "C", "D;0", "P;CommandMarks=1", "A", "B"]) marks.osc633(m);
    marks.endReplay();
    expect(hook.lastPromptMark("t")).toBe("prompt_start");
    expect(hook.announcesCommandStarts("t")).toBe(true);
  });

  it("a remount whose ring replay ends mid-command reads busy", () => {
    const { hook, marks } = usePane();
    marks.unmounted();
    marks.beginReplay();
    for (const m of ["P;CommandMarks=1", "A", "E;Get-Content -Wait log", "C"]) marks.osc633(m);
    marks.endReplay();
    expect(hook.lastPromptMark("t")).toBe("command_execute");
  });

  it("a replay that ended on a capability before its A credits the live A that follows", () => {
    const { hook, marks } = usePane();
    marks.unmounted();
    marks.beginReplay();
    for (const m of ["A", "C", "D;0", "P;CommandMarks=1"]) marks.osc633(m);
    marks.endReplay();
    expect(hook.announcesCommandStarts("t")).toBe(false);
    marks.osc633("A"); // live: the prompt the replayed capability belongs to
    expect(hook.lastPromptMark("t")).toBe("prompt_start");
    expect(hook.announcesCommandStarts("t")).toBe(true);
  });
});

describe("resumeClickInTab (restart-in-zone)", () => {
  const target = {
    claudeSessionId: SESSION_ID,
    displayName: "fix the bug",
    workingDir: "/repo",
    configDir: "/home/u/.claude-work",
  };

  it("names the tab a verified resume opened", async () => {
    registry([]);
    const { hook } = useShellIntegrationWith(vi.fn(async () => "tab-new"));

    expect(await hook.resumeClickInTab(target)).toStrictEqual({
      outcome: "resumed",
      tabId: "tab-new",
      tookOver: true,
    });
  });

  it("names the tab a resume that did not verify left behind", async () => {
    registry([]);
    runVerifiedResume.mockImplementationOnce((async () => "failed") as never);
    const { hook } = useShellIntegrationWith(vi.fn(async () => "tab-new"));

    expect(await hook.resumeClickInTab(target)).toStrictEqual({
      outcome: "failed",
      tabId: "tab-new",
      tookOver: false,
      detail: describeResumeFailure("not-verified"),
    });
  });

  it.each([
    ["fork", "forked"],
    ["resume-anyway", "resumed"],
  ] as const)("does not take over from a live original on '%s'", async (choice, outcome) => {
    registry([holder()]);
    fork.attempt = { kind: "verified", tabId: "tab-new" };
    const { hook } = useShellIntegrationWith(vi.fn(async () => "tab-new"));

    const result = hook.resumeClickInTab(target);
    await flush();
    hook.answerResumeGate(choice);

    expect(await result).toStrictEqual({
      outcome,
      tabId: "tab-new",
      tookOver: false,
    });
  });

  it("names no tab when nothing was opened", async () => {
    registry([holder()]);
    const newTab = vi.fn(async () => "tab-new");
    const { hook } = useShellIntegrationWith(newTab);

    expect(await hook.resumeClickInTab(target, { interactive: false })).toStrictEqual({
      outcome: "skipped-live",
      tabId: null,
      tookOver: false,
    });
    expect(newTab).not.toHaveBeenCalled();
  });
});
